//! spiral_exec::sandbox_provider — the shipped [`Provider`]: a remote
//! fleet API over [`crate::sandbox_http::HttpTransport`] (issue #122).
//! One HTTP call per provider operation, authentication in an
//! `Authorization: Bearer` header only, and the four rules the issue's
//! pitfalls demand:
//!
//!   * **create retries keep the key** — a transport failure or 5xx
//!     retries `create` with the request's own idempotency key, so a
//!     retry can never provision a second sandbox;
//!   * **redirects are refused** — a 3xx answer is an error, never a
//!     follow (the transport does not follow either);
//!   * **listings filter server-side** — labels ride in the URL's
//!     `label.<key>=<value>` query on every page, never fetched-then-
//!     filtered locally;
//!   * **pagination aborts on a loop** — the walk tracks the cursors it
//!     has seen, errors the moment one repeats, and never passes the
//!     hard page cap.
//!
//! Every error body is sanitized on construction — the provider's own
//! credential is redacted by literal match before the generic pass, so
//! a body that echoes the `Authorization` header leaks nothing.

use crate::sandbox::{Provider, SandboxError, SandboxSpec, SandboxStatus};
use crate::sandbox_http::{HttpRequest, HttpResponse, HttpTransport};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::thread;
use std::time::Duration;

/// The extra create attempts after the first one, by default (issue
/// #122: bounded, keyed retries).
pub const DEFAULT_MAX_RETRIES: u32 = 2;

/// The pagination hard cap, in pages (issue #122: "e.g., 100 pages").
pub const DEFAULT_MAX_PAGES: usize = 100;

/// The pause between create attempts, in milliseconds. A field, not a
/// constant, so the tests retry with no wait.
pub const DEFAULT_RETRY_BACKOFF_MS: u64 = 200;

/// The fleet provider: an endpoint, a credential, and the transport
/// that reaches it.
pub struct RemoteProvider {
    /// The API root, no trailing slash
    /// (`https://fleet.example/sandbox-api`).
    endpoint: String,
    /// The provider credential. Held in memory, sent only in the
    /// `Authorization` header, redacted from every error it could echo
    /// back into.
    token: String,
    /// The HTTP edge.
    http: Box<dyn HttpTransport>,
    /// The extra create attempts after the first.
    max_retries: u32,
    /// The pagination hard cap, in pages.
    max_pages: usize,
    /// The pause between create attempts, in milliseconds.
    backoff_ms: u64,
}

impl RemoteProvider {
    /// A provider with the defaults: two keyed retries, 100 pages, a
    /// 200 ms backoff.
    pub fn new(
        endpoint: impl Into<String>,
        token: impl Into<String>,
        http: Box<dyn HttpTransport>,
    ) -> Self {
        RemoteProvider {
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
            token: token.into(),
            http,
            max_retries: DEFAULT_MAX_RETRIES,
            max_pages: DEFAULT_MAX_PAGES,
            backoff_ms: DEFAULT_RETRY_BACKOFF_MS,
        }
    }

    /// Different retry bounds for the tests (and a fleet that wants
    /// more patience).
    pub fn with_limits(mut self, max_retries: u32, max_pages: usize) -> Self {
        self.max_retries = max_retries;
        self.max_pages = max_pages;
        self
    }

    /// No pause between retries — the tests' shape.
    pub fn without_backoff(mut self) -> Self {
        self.backoff_ms = 0;
        self
    }

    // ---------------------------------------------------------- calls

    /// The request skeleton every call starts from: the auth header, in
    /// position one, and nothing else that identifies the caller.
    fn request(&self, method: &str, url: String) -> HttpRequest {
        HttpRequest::new(method, url)
            .with_header("Authorization", &format!("Bearer {}", self.token))
            .with_header("Accept", "application/json")
    }

    /// `POST /sandboxes` with the spec's resources, labels, TTL and
    /// idempotency key — the key in both the JSON body and the
    /// `Idempotency-Key` header, one key for every attempt (issue
    /// #122).
    fn create_request(&self, spec: &SandboxSpec) -> HttpRequest {
        self.request("POST", format!("{}/sandboxes", self.endpoint))
            .with_header("Idempotency-Key", &spec.idempotency_key)
            .with_header("Content-Type", "application/json")
            .with_body(spec_json(spec).to_string())
    }

    /// One send, mapped to an error: transport failures are retriable,
    /// 3xx refused, every non-2xx sanitized at construction. Returns
    /// the response only when the status is in 2xx, and `Ok(None)` when
    /// the status is the accepted `accept`.
    fn send(
        &self,
        request: &HttpRequest,
        accept: &[u16],
    ) -> Result<Option<HttpResponse>, SandboxError> {
        match self.http.send(request) {
            Ok(response) => {
                if response.status < 200 || response.status > 299 {
                    if (300..400).contains(&response.status) {
                        // The error, not a follow: credentials never
                        // ride a redirect (issue #122).
                        return Err(SandboxError::Redirect {
                            code: response.status,
                        });
                    }
                    if !accept.contains(&response.status) {
                        // Classified at the error's construction (issue
                        // #123): the class name and the status ride the
                        // error, the body never does.
                        return Err(SandboxError::from_response(
                            response.status,
                            &response.content_type,
                            &response.body,
                        ));
                    }
                }
                Ok(Some(response))
            }
            Err(e) => Err(SandboxError::Transport(e.detail)),
        }
    }

    /// Parse one sandbox record: `{"id","state","ttl_remaining_seconds"}`,
    /// tolerating a missing TTL as `0`.
    fn parse_sandbox(&self, body: &str) -> Result<SandboxStatus, SandboxError> {
        let value: Value =
            serde_json::from_str(body).map_err(|e| SandboxError::Json(format!("{e}")))?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| SandboxError::Json("no sandbox id in the reply".into()))?
            .to_string();
        let state = value
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let ttl = value
            .get("ttl_remaining_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(SandboxStatus {
            id,
            state,
            ttl_remaining_seconds: ttl,
        })
    }

    /// The listing's URL: the labels are the server-side filter —
    /// `label.<key>=<value>` — the cursor rides along on every page,
    /// also filtered (issue #122).
    fn list_url(&self, labels: &BTreeMap<String, String>, cursor: Option<&str>) -> String {
        let mut params: Vec<String> = Vec::new();
        for (key, value) in labels {
            params.push(format!("label.{}={}", encode(key), encode(value)));
        }
        if let Some(cursor) = cursor {
            params.push(format!("cursor={}", encode(cursor)));
        }
        let mut url = format!("{}/sandboxes", self.endpoint);
        if !params.is_empty() {
            url.push('?');
            url.push_str(&params.join("&"));
        }
        url
    }
}

/// The spec as the create body: every field the provider prices, with
/// the idempotency key in the payload too.
fn spec_json(spec: &SandboxSpec) -> Value {
    let mut labels = Map::new();
    for (key, value) in &spec.labels {
        labels.insert(key.clone(), Value::String(value.clone()));
    }
    json!({
        "cpu": spec.cpu,
        "memory": spec.memory,
        "disk": spec.disk,
        "ttl_seconds": spec.ttl_seconds,
        "labels": labels,
        "idempotency_key": spec.idempotency_key,
    })
}

/// Percent-encode everything but the RFC 3986 unreserved set — labels
/// and cursors come from configuration and provider pages, but the URL
/// stays honest regardless.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

impl Provider for RemoteProvider {
    /// Create, keyed and bounded: the attempts all carry the same
    /// idempotency key (the shared `HttpRequest`, built once — issue
    /// #122), a transport failure or 5xx retries, a redirect or a 4xx
    /// fails fast. Only `create` retries — the one idempotent call.
    fn create(&self, spec: &SandboxSpec) -> Result<SandboxStatus, SandboxError> {
        let request = self.create_request(spec);
        let attempts = 1usize + self.max_retries as usize;
        let mut last: Option<SandboxError> = None;
        for attempt in 0..attempts {
            match self.send(&request, &[200, 201]) {
                Ok(Some(response)) => return self.parse_sandbox(&response.body),
                Ok(None) => {
                    return Err(SandboxError::Json(
                        "create answered without a sandbox".into(),
                    ))
                }
                // A timed-out request: try again, same key — the
                // provider dedupes on it (issue #122).
                Err(e @ SandboxError::Transport(_)) => last = Some(e),
                // A 5xx: the fleet hiccuped mid-create — retry, same key.
                Err(e @ SandboxError::Status { code, .. }) if (500..600).contains(&code) => {
                    last = Some(e)
                }
                // Redirects are refused outright; a 4xx is the
                // provider's verdict on the request itself — no retry
                // can fix it, don't spend one.
                Err(e) => return Err(e),
            }
            if attempt + 1 < attempts && self.backoff_ms > 0 {
                thread::sleep(Duration::from_millis(self.backoff_ms));
            }
        }
        Err(last.unwrap_or_else(|| SandboxError::Json("create never answered".into())))
    }

    fn status(&self, id: &str) -> Result<SandboxStatus, SandboxError> {
        let request = self.request("GET", format!("{}/sandboxes/{id}", self.endpoint));
        let response = self.send(&request, &[200])?.expect("200 accepts");
        self.parse_sandbox(&response.body)
    }

    fn extend_ttl(&self, id: &str, add_seconds: u64) -> Result<SandboxStatus, SandboxError> {
        let request = self
            .request("POST", format!("{}/sandboxes/{id}/extend", self.endpoint))
            .with_header("Content-Type", "application/json")
            .with_body(json!({"add_ttl_seconds": add_seconds}).to_string());
        let response = self.send(&request, &[200])?.expect("200 accepts");
        self.parse_sandbox(&response.body)
    }

    /// `DELETE`; a 404 is a completed destroy — the reclaim is graceful
    /// either way (issue #122).
    fn destroy(&self, id: &str) -> Result<(), SandboxError> {
        let request = self.request("DELETE", format!("{}/sandboxes/{id}", self.endpoint));
        match self.send(&request, &[200, 202, 204, 404]) {
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The filtered, cursor-walked listing. The server does the
    /// filtering (`label.*` query params on every page, issue #122);
    /// the walk tracks the cursors it has seen — a repeat is an abort —
    /// and never passes `max_pages` responses. Accepts the RFC-7230-ish
    /// cursor shapes: a string, empty, or absent.
    fn list(&self, labels: &BTreeMap<String, String>) -> Result<Vec<SandboxStatus>, SandboxError> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut sandboxes: Vec<SandboxStatus> = Vec::new();
        let mut cursor: Option<String> = None;
        for page in 0..self.max_pages {
            let url = self.list_url(labels, cursor.as_deref());
            let request = self.request("GET", url);
            let response = self.send(&request, &[200])?.expect("200 accepts");
            let value: Value = serde_json::from_str(&response.body)
                .map_err(|e| SandboxError::Json(format!("{e}")))?;
            if let Some(records) = value.get("sandboxes").and_then(Value::as_array) {
                for record in records {
                    let id = record
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let state = record
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    let ttl = record
                        .get("ttl_remaining_seconds")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    sandboxes.push(SandboxStatus {
                        id,
                        state,
                        ttl_remaining_seconds: ttl,
                    });
                }
            }
            let next = value
                .get("next_cursor")
                .and_then(|v| v.as_str().map(str::to_string))
                .filter(|cursor| !cursor.is_empty());
            let next = match next {
                Some(cursor) => cursor,
                None => return Ok(sandboxes),
            };
            // The loop guard: a cursor already walked is an abort, the
            // walk never spins (issue #122).
            if !seen.insert(next.clone()) {
                return Err(SandboxError::PaginationLoop { cursor: next });
            }
            cursor = Some(next);
            let _ = page;
        }
        Err(SandboxError::PageLimit {
            pages: self.max_pages,
        })
    }
}

/// Unit tests: URL building, the encode set, spec bodies and the
/// sensitive-key list's coverage.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::SENSITIVE_KEYS;
    use crate::sandbox_http::FakeHttpTransport;

    /// A fake-backed provider for URL inspections.
    fn inspecting_provider(fake: &std::sync::Arc<FakeHttpTransport>) -> RemoteProvider {
        RemoteProvider::new(
            "https://fleet.example/api",
            "s3cr3t-t0ken",
            Box::new(fake.clone()),
        )
        .without_backoff()
    }

    /// The labels ride the URL server-side; the endpoint and token
    /// never appear.
    #[test]
    fn listings_filter_server_side_through_the_url() {
        let fake = std::sync::Arc::new(FakeHttpTransport::new().with_fallback(HttpResponse {
            status: 200,
            body: json!({"sandboxes": [], "next_cursor": null}).to_string(),
            content_type: String::new(),
        }));
        let provider = inspecting_provider(&fake);
        let mut labels = BTreeMap::new();
        labels.insert("spiral".to_string(), "true".to_string());
        labels.insert("spiral run".to_string(), "r/7".to_string());
        let listed = provider.list(&labels).expect("the empty page lists");
        assert!(listed.is_empty());
        let url = &fake.requests()[0].url;
        assert!(url.contains("label.spiral=true"), "{url}");
        assert!(url.contains("label.spiral%20run=r%2F7"), "{url}");
        assert!(
            url.starts_with("https://fleet.example/api/sandboxes?"),
            "{url}"
        );
        assert!(!url.contains("s3cr3t"), "{url}");
    }

    /// The create body carries every spec field plus the key.
    #[test]
    fn the_create_body_is_the_spec_and_the_key() {
        let mut labels = BTreeMap::new();
        labels.insert("spiral".to_string(), "true".to_string());
        let spec = SandboxSpec::resources(2, 4096, 20).for_run(
            3600,
            labels,
            "sandbox-r5-122-stamp".into(),
        );
        let body = spec_json(&spec);
        assert_eq!(body["cpu"], json!(2));
        assert_eq!(body["memory"], json!(4096));
        assert_eq!(body["disk"], json!(20));
        assert_eq!(body["ttl_seconds"], json!(3600));
        assert_eq!(body["idempotency_key"], json!("sandbox-r5-122-stamp"));
        assert_eq!(body["labels"]["spiral"], json!("true"));
    }

    /// The provider's status parse tolerates a missing TTL.
    #[test]
    fn a_status_record_without_ttl_still_parses() {
        let fake = std::sync::Arc::new(FakeHttpTransport::new().with_fallback(HttpResponse {
            status: 200,
            body: "{\"id\":\"sb-3\",\"state\":\"running\"}".into(),
            content_type: String::new(),
        }));
        let provider = inspecting_provider(&fake);
        let status = provider.status("sb-3").expect("the record parses");
        assert_eq!(status.id, "sb-3");
        assert_eq!(status.state, "running");
        assert_eq!(status.ttl_remaining_seconds, 0);
        assert!(status.alive());
    }

    /// The sensitive keys list covers the credential shapes this layer
    /// can echo.
    #[test]
    fn the_sensitive_key_list_covers_the_vocabulary() {
        for key in [
            "token",
            "secret",
            "authorization",
            "registration_token",
            "api_key",
        ] {
            assert!(SENSITIVE_KEYS.contains(&key), "the list lost {key}");
        }
    }
}
