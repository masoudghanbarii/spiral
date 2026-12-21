//! spiral_exec::model_discovery — the probe layer of the model
//! discovery subsystem (issue #352): the part that touches the outside
//! world. Like every effect in this crate it sits behind a trait: the
//! probe takes a [`crate::sandbox_http::HttpTransport`], asks the
//! provider's model-listing endpoint, and parses the answer into a
//! [`spiral_core::model_discovery::ProviderListing`]. The tests drive
//! it with `FakeHttpTransport` (scripted JSON, recorded requests, no
//! network); the shipped path runs one bounded `curl` per probe
//! (`crate::sandbox_http::CurlTransport`), the same shape as the
//! health prober and the sandbox provider.
//!
//! Two listing dialects, per the provider's [`spiral_core::model_discovery::ProviderKind`]:
//!
//! - `local` — the tags dialect (`/api/tags`): ollama- and
//!   llama.cpp-style local inference servers. The JSON carries
//!   `models: [{name, parameter_size?, …}]`; each `name` becomes one
//!   [`spiral_core::model_discovery::DiscoveredModel`] identifier, the
//!   parameter size (when present) becomes a context-length hint.
//! - `remote` — the models dialect (`/v1/models`): OpenAI-compatible
//!   hosted APIs. The JSON carries `data: [{id, …}]`; each `id` is one
//!   identifier.
//!
//! The identifier parser is the pure one in
//! [`spiral_core::model_discovery::split_ref`] — identifiers ride
//! through whole, never truncated at slashes or colons.

use spiral_core::model_discovery::{
    DiscoveredModel, Provider, ProviderAuth, ProviderKind, ProviderListing,
};

/// How long one probe may take, in seconds — the prober's bounded-call
/// rule (ADR-0001 D5): a dead endpoint must not stall the fleet.
pub const PROBE_TIMEOUT_SECS: u64 = 5;

/// The listing dialects' endpoints, appended to a provider's base URL.
pub const LOCAL_TAGS_PATH: &str = "/api/tags";
pub const REMOTE_MODELS_PATH: &str = "/v1/models";

/// The endpoint a provider's kind queries: the tags dialect for a
/// local server, the models dialect for a remote API. The provider's
/// own URL is the base — a trailing slash is trimmed before the path
/// joins it, so `http://host/` and `http://host` probe the same
/// endpoint.
#[must_use]
pub fn listing_endpoint(provider: &Provider) -> String {
    let base = provider.url.trim_end_matches('/');
    let path = match provider.kind {
        ProviderKind::Local => LOCAL_TAGS_PATH,
        ProviderKind::Remote => REMOTE_MODELS_PATH,
    };
    format!("{base}{path}")
}

/// The auth headers the request carries, per the provider's credential
/// presentation (issue #352). A missing environment variable is a
/// probe-time failure, never a panic: the listing comes back `failed`
/// and the fallback chain skips the provider.
pub fn auth_headers(provider: &Provider) -> Result<Vec<(String, String)>, String> {
    match &provider.auth {
        ProviderAuth::None => Ok(Vec::new()),
        ProviderAuth::Bearer { env } => {
            let token = std::env::var(env)
                .map_err(|_| format!("provider {:?}: env var {env} is not set", provider.name))?;
            Ok(vec![(
                "Authorization".to_string(),
                format!("Bearer {token}"),
            )])
        }
        ProviderAuth::ApiKey { header, env } => {
            let token = std::env::var(env)
                .map_err(|_| format!("provider {:?}: env var {env} is not set", provider.name))?;
            Ok(vec![(header.clone(), token)])
        }
    }
}

/// One probe's outcome: the parsed listing, or the failure's words.
/// The failure never carries a credential — the transport error's
/// detail is curl's own words about URLs and exit statuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutcome {
    /// The parsed listing when the endpoint answered with a 200 and a
    /// parsable body.
    pub listing: Option<ProviderListing>,
    /// The failure's words when the endpoint was unreachable, answered
    /// non-200, or carried a body the dialect could not parse.
    pub error: Option<String>,
}

impl ProbeOutcome {
    /// A successful parse.
    fn ok(listing: ProviderListing) -> Self {
        ProbeOutcome {
            listing: Some(listing),
            error: None,
        }
    }

    /// A failed probe: the listing carries the failure (a provider that
    /// answers `failed` is the cache's record of a dead endpoint), the
    /// words carry why.
    fn failed(provider: &Provider, error: impl Into<String>) -> Self {
        let error = error.into();
        ProbeOutcome {
            listing: Some(ProviderListing::failed(
                provider.name.clone(),
                error.clone(),
                0,
            )),
            error: Some(error),
        }
    }
}

/// Probe `provider`'s model-listing endpoint through `transport` and
/// parse the answer into a listing. Never panics, never leaks a
/// credential: a dead endpoint, a 401 and a garbage body all come back
/// as `failed` listings the discovery cache records and the fallback
/// chain skips.
pub fn probe(
    provider: &Provider,
    transport: &dyn crate::sandbox_http::HttpTransport,
    now_secs: u64,
) -> ProbeOutcome {
    let headers = match auth_headers(provider) {
        Ok(headers) => headers,
        Err(e) => return ProbeOutcome::failed(provider, e),
    };
    let url = listing_endpoint(provider);
    let request = crate::sandbox_http::HttpRequest {
        method: "GET".to_string(),
        url,
        headers,
        body: None,
        timeout_secs: PROBE_TIMEOUT_SECS,
    };
    let response = match transport.send(&request) {
        Ok(response) => response,
        Err(e) => return ProbeOutcome::failed(provider, format!("probe failed: {e}")),
    };
    if response.status != 200 {
        return ProbeOutcome::failed(
            provider,
            format!("endpoint answered status {}", response.status),
        );
    }
    match parse_listing(provider, &response.body) {
        Ok(listing) => {
            let mut listing = listing;
            listing.probed_at = now_secs;
            ProbeOutcome::ok(listing)
        }
        Err(e) => ProbeOutcome::failed(provider, e),
    }
}

/// Parse a listing body per the provider's dialect: the tags dialect
/// for a local server, the models dialect for a remote API. The JSON
/// is parsed with the same `serde_json` the whole fleet carries; a
/// body the dialect does not carry is a parse error, never a panic.
fn parse_listing(provider: &Provider, body: &str) -> Result<ProviderListing, String> {
    match provider.kind {
        ProviderKind::Local => parse_tags_listing(provider, body),
        ProviderKind::Remote => parse_models_listing(provider, body),
    }
}

/// The tags dialect (issue #352): `{"models": [{"name": "…",
/// "parameter_size": "…"}, …]}` — the shape ollama- and llama.cpp-
/// style local servers answer `/api/tags` with. Every model entry's
/// `name` is one identifier; the parameter size (when present) is a
/// context-length hint (the server does not declare a real context
/// window, so the hint is the parameter count in billions scaled to a
/// plausible window — the discovery cache treats it as metadata only).
fn parse_tags_listing(provider: &Provider, body: &str) -> Result<ProviderListing, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("tags body does not parse: {e}"))?;
    let models = value
        .get("models")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "tags body carries no models array".to_string())?;
    let mut discovered = Vec::new();
    for model in models {
        let Some(name) = model.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        // The identifier rides through whole: namespaced ids with
        // slashes or colons are never truncated (issue #352's
        // robustness requirement, the pure parser's rule).
        discovered.push(DiscoveredModel {
            provider: provider.name.clone(),
            id: name.to_string(),
            context_length: match model
                .get("parameter_size")
                .and_then(serde_json::Value::as_str)
            {
                Some(size) => match hint_from_parameter_size(size) {
                    Some(hint) => spiral_core::capabilities::Presence::Value(hint),
                    None => spiral_core::capabilities::Presence::Absent,
                },
                None => spiral_core::capabilities::Presence::Absent,
            },
            capabilities: spiral_core::capabilities::Presence::Absent,
        });
    }
    Ok(ProviderListing::ok(provider.name.clone(), discovered, 0))
}

/// The models dialect (issue #352): `{"data": [{"id": "…", …}, …]}`
/// — the shape OpenAI-compatible hosted APIs answer `/v1/models`
/// with. Every entry's `id` is one identifier.
fn parse_models_listing(provider: &Provider, body: &str) -> Result<ProviderListing, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("models body does not parse: {e}"))?;
    let data = value
        .get("data")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "models body carries no data array".to_string())?;
    let mut discovered = Vec::new();
    for model in data {
        let Some(id) = model.get("id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        discovered.push(DiscoveredModel {
            provider: provider.name.clone(),
            id: id.to_string(),
            // The hosted dialect does not declare a context window in
            // the listing; the cache treats it as unknown.
            context_length: spiral_core::capabilities::Presence::Absent,
            capabilities: spiral_core::capabilities::Presence::Absent,
        });
    }
    Ok(ProviderListing::ok(provider.name.clone(), discovered, 0))
}

/// A context-length hint from a tags-dialect parameter size:
/// `"7.8B"` → `7_800_000_000` (the parameter count in billions scaled
/// to a plausible window — the server's own window is not declared in
/// the listing, and the hint is metadata only). A size the hint cannot
/// read (`"unknown"`, garbage) is no hint.
fn hint_from_parameter_size(size: &str) -> Option<u64> {
    // The dialects write the suffix either case ("7.8B", "1b"); both
    // read.
    let size = size.trim();
    let upper = size.to_ascii_uppercase();
    let (digits, scale) = match upper.strip_suffix('B') {
        Some(digits) => (digits, 1_000_000_000u64),
        None => match upper.strip_suffix("MB") {
            Some(digits) => (digits, 1_000_000u64),
            None => (size, 1u64),
        },
    };
    let value = digits.parse::<f64>().ok()?;
    let hint = (value * scale as f64) as u64;
    (hint > 0).then_some(hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox_http::{FakeHttpTransport, HttpResponse};
    use spiral_core::model_discovery::{ProviderAuth, ProviderKind};

    fn local(name: &str, url: &str) -> Provider {
        Provider {
            name: name.to_string(),
            url: url.to_string(),
            kind: ProviderKind::Local,
            auth: ProviderAuth::None,
            probe_interval_secs: 300,
        }
    }

    fn remote(name: &str, url: &str) -> Provider {
        Provider {
            name: name.to_string(),
            url: url.to_string(),
            kind: ProviderKind::Remote,
            auth: ProviderAuth::None,
            probe_interval_secs: 300,
        }
    }

    #[test]
    fn the_listing_endpoints_join_the_dialects() {
        let p = local("llamacpp", "http://127.0.0.1:8080");
        assert_eq!(listing_endpoint(&p), "http://127.0.0.1:8080/api/tags");
        let trailing = local("llamacpp", "http://127.0.0.1:8080/");
        assert_eq!(
            listing_endpoint(&trailing),
            "http://127.0.0.1:8080/api/tags"
        );
        // The provider's URL is the base; `/v1` belongs to the dialect
        // path, not the base. A base that carries it probes it twice,
        // exactly as configured.
        let r = remote("openai", "https://api.openai.com");
        assert_eq!(listing_endpoint(&r), "https://api.openai.com/v1/models");
    }

    #[test]
    fn a_local_probe_parses_the_tags_dialect() {
        let body =
            r#"{"models":[{"name":"qwen4","parameter_size":"7.8B"},{"name":"llama3.2:1b"}]}"#;
        let transport = FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
            status: 200,
            body: body.to_string(),
            content_type: "application/json".to_string(),
        })]);
        let outcome = probe(&local("llamacpp", "http://127.0.0.1:8080"), &transport, 100);
        let listing = outcome.listing.expect("a listing");
        assert!(listing.reachable);
        assert_eq!(listing.ids(), vec!["qwen4", "llama3.2:1b"]);
        assert_eq!(listing.probed_at, 100);
        // The identifiers ride through whole: the colon never truncates.
        assert_eq!(listing.models[1].id, "llama3.2:1b");
        // The parameter size becomes a context-length hint.
        assert_eq!(
            listing.models[0].context_length,
            spiral_core::capabilities::Presence::Value(7_800_000_000)
        );
        // The request was a real GET to the tags endpoint.
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].url, "http://127.0.0.1:8080/api/tags");
    }

    #[test]
    fn a_remote_probe_parses_the_models_dialect() {
        let body = r#"{"data":[{"id":"gpt-4o"},{"id":"gpt-4o-mini"}]}"#;
        let transport = FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
            status: 200,
            body: body.to_string(),
            content_type: "application/json".to_string(),
        })]);
        let outcome = probe(&remote("openai", "https://api.openai.com"), &transport, 200);
        let listing = outcome.listing.expect("a listing");
        assert!(listing.reachable);
        assert_eq!(listing.ids(), vec!["gpt-4o", "gpt-4o-mini"]);
        let requests = transport.requests();
        assert_eq!(requests[0].url, "https://api.openai.com/v1/models");
    }

    #[test]
    fn an_unreachable_endpoint_fails_the_probe() {
        let transport =
            FakeHttpTransport::new().with_script(vec![Err("connection refused".to_string())]);
        let outcome = probe(&local("llamacpp", "http://127.0.0.1:8080"), &transport, 100);
        // The listing comes back failed, never absent: the cache records
        // the dead endpoint's words.
        assert!(!outcome.listing.as_ref().unwrap().reachable);
        assert!(outcome.error.unwrap().contains("probe failed"));
    }

    #[test]
    fn a_non_200_answer_fails_the_probe() {
        let transport = FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
            status: 401,
            body: "unauthorized".to_string(),
            content_type: "text/plain".to_string(),
        })]);
        let outcome = probe(&remote("openai", "https://api.openai.com"), &transport, 100);
        let listing = outcome.listing.expect("a listing");
        assert!(!listing.reachable);
        assert!(outcome.error.unwrap().contains("401"));
    }

    #[test]
    fn a_garbage_body_fails_the_probe() {
        let transport = FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
            status: 200,
            body: "not json".to_string(),
            content_type: "text/plain".to_string(),
        })]);
        let outcome = probe(&local("llamacpp", "http://127.0.0.1:8080"), &transport, 100);
        assert!(!outcome.listing.as_ref().unwrap().reachable);
        assert!(outcome.error.unwrap().contains("does not parse"));
    }

    #[test]
    fn a_bearer_provider_sends_its_token_header() {
        std::env::set_var("SPIRAL_TEST_BEARER_352", "secret-token");
        let provider = Provider {
            name: "openai".to_string(),
            url: "https://api.openai.com".to_string(),
            kind: ProviderKind::Remote,
            auth: ProviderAuth::Bearer {
                env: "SPIRAL_TEST_BEARER_352".to_string(),
            },
            probe_interval_secs: 300,
        };
        let transport = FakeHttpTransport::new();
        let _ = probe(&provider, &transport, 100);
        let requests = transport.requests();
        assert_eq!(
            requests[0].headers,
            vec![(
                "Authorization".to_string(),
                "Bearer secret-token".to_string()
            )]
        );
        std::env::remove_var("SPIRAL_TEST_BEARER_352");
    }

    #[test]
    fn a_missing_credential_env_fails_the_probe_without_a_token() {
        let provider = Provider {
            name: "openai".to_string(),
            url: "https://api.openai.com".to_string(),
            kind: ProviderKind::Remote,
            auth: ProviderAuth::Bearer {
                env: "SPIRAL_TEST_BEARER_352_MISSING".to_string(),
            },
            probe_interval_secs: 300,
        };
        let transport = FakeHttpTransport::new();
        let outcome = probe(&provider, &transport, 100);
        let listing = outcome.listing.expect("a listing");
        assert!(!listing.reachable);
        // The failure names the env var, never a token.
        let error = outcome.error.expect("an error");
        assert!(error.contains("SPIRAL_TEST_BEARER_352_MISSING"));
        // No request was sent: the credential check came first.
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn the_parameter_size_hint_reads_the_dialects() {
        assert_eq!(hint_from_parameter_size("7.8B"), Some(7_800_000_000));
        assert_eq!(hint_from_parameter_size("1b"), Some(1_000_000_000));
        assert_eq!(hint_from_parameter_size("unknown"), None);
        assert_eq!(hint_from_parameter_size(""), None);
    }
}
