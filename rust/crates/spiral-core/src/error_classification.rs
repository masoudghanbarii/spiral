//! spiral_core::error_classification - structured classification of
//! failed HTTP responses (issue #123). The daemon and the fleet's
//! HTTP edges (`spiral-exec`'s sandbox provider, the intake's relay
//! stream) currently surface raw error bodies: a firewall's HTML 403
//! page, a load balancer's 502 apology, or an API's permission denial
//! all collapse into one opaque string. This module sits between the
//! HTTP client layer and the error reporting / span emission paths and
//! turns one failed response into one classified summary:
//!
//!   - [`classify`] inspects a failed response by status code, content
//!     type and a bounded prefix of the body ([`HTML_SNIFF_PREFIX`])
//!     and produces a [`ClassifiedError`] - the [`ErrorClass`]
//!     variant, the original status code as a `u16`, a concise
//!     human-readable message and an optional target identifier;
//!   - [`classify_transport`] classifies the no-response failures -
//!     curl exit classes such as `curl_exit_7` (connect refused) and
//!     `curl_exit_28` (timeout) - into the same shape;
//!   - [`ClassifiedError::to_attrs`] is the structured field set the
//!     span emission paths merge into their spans (`class`, `status`,
//!     `message`, `target`), replacing any raw body content;
//!   - `to_attrs`' `error_source` field (issue #256) attributes the
//!     failure's plane: provider quota (429, quota- or credit-named
//!     bodies), platform billing (402 billing-named bodies), provider
//!     application error - a provider-side quota refusal is never
//!     misread as the platform's own billing refusing to pay;
//!   - `to_attrs`' `provider_detail` field (issue #256) preserves the
//!     original non-HTML error body's bounded opening, so root-cause
//!     work reads the provider's own words - HTML page bodies stay
//!     discarded at the boundary.
//!
//! The six pitfalls of the issue are contracts here:
//!
//!   * firewall/WAF blocks and gateway errors get distinct, specific
//!     messages - never a catch-all "request failed";
//!   * an HTML error page is never mistaken for an application error -
//!     the content type and the body prefix decide, and the page body
//!     is discarded before any message exists;
//!   * a 403 with an HTML body is an [`ErrorClass::InfrastructureBlock`]
//!     (the load balancer decided), a 403 with a JSON body is an
//!     [`ErrorClass::PermissionDenied`] (the API decided) - the content type
//!     disambiguates them;
//!   * the original status code rides on every classification as a
//!     typed `status` field, so retry logic, metrics and dashboards
//!     can act on it.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2). The message never embeds a byte of the response
//! body.

use serde_json::{Map, Value};

use crate::span::{span_id, Span, Stage};

/// How much of the body the HTML sniff may read, in bytes (issue
/// #123: "the first 256 bytes"). A bounded prefix - a huge HTML page
/// is never read whole, and an API error is judged by its opening
/// bytes, not by a stray tag deep inside it.
pub const HTML_SNIFF_PREFIX: usize = 256;

// ------------------------------------------------------------- classes

/// The attribution of one failed run step (issue #256): which plane owns
/// the failure. The provider's quota and credit errors - the AI API's
/// own throttling, exhausted credits, expired subscriptions - must never
/// be misread as the platform's own billing refusing to pay, and both are
/// distinct from the provider's application refusing the call and from
/// the agent's own failure. The spelling is the `error_source` field
/// failure spans carry - snake_case so dashboards aggregate by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorSource {
    /// The provider throttled the call or ran out of credit/quota:
    /// HTTP 429, a 402 carrying quota/credit markers, or a quota-named
    /// body on any refused status.
    ProviderQuota,
    /// The platform's own billing plane refused: a payment-required
    /// answer naming billing/subscription/payment without quota markers.
    PlatformBilling,
    /// The provider's application refused or failed for any other
    /// reason (permission, capacity, its own faults).
    ProviderError,
    /// The agent itself failed (its exit code, its own action record) -
    /// the classification of non-HTTP agent exits.
    AgentError,
}

impl ErrorSource {
    /// The structured `error_source` field the attrs carry.
    pub fn name(self) -> &'static str {
        match self {
            ErrorSource::ProviderQuota => "provider_quota",
            ErrorSource::PlatformBilling => "platform_billing",
            ErrorSource::ProviderError => "provider_error",
            ErrorSource::AgentError => "agent_error",
        }
    }
}

/// The quota/credit markers the bodies of quota and credit errors name
/// (issue #256). Matched case-insensitively against the bounded body
/// prefix - providers spell them in JSON messages and prose alike. A
/// substring of a provider's error text decides attribution, never a
/// substring of an HTML page (page bodies are discarded first).
const QUOTA_MARKERS: [&str; 8] = [
    "insufficient_quota",
    "quota_exceeded",
    "exceeded your current quota",
    "credit balance is too low",
    "rate limit exceeded",
    "usage_limit_reached",
    "billing_hard_limit",
    "payment_required",
];

/// The billing/subscription markers of a platform-facing billing
/// refusal (issue #256): the platform's billing plane speaks these,
/// without the quota spelling - a quota match wins over these any day.
const BILLING_MARKERS: [&str; 5] = [
    "subscription",
    "upgrade your plan",
    "billing",
    "payment method",
    "suspended",
];

/// The quota/credit marker an agent attempt's (bounded) output names,
/// or `None` (issue #158): the first marker the taxonomy recognises,
/// matched case-insensitively over the text the caller brings - the
/// probe the runner's chain walk reads on every failed attempt, the
/// quota-aware retry's class decision taken from the provider's own
/// words. Pure text in, pure text out.
pub fn quota_marker_in(text: &str) -> Option<&'static str> {
    let lowered = text.to_lowercase();
    QUOTA_MARKERS
        .iter()
        .copied()
        .find(|marker| lowered.contains(marker))
}

/// Whether the closing words of a failed agent attempt name a rejected
/// credential (issue #5188). Only the last bytes are read: the harness
/// prints the refusal as it exits, and anything earlier may be the work
/// under review talking.
pub fn credential_rejected_in(text: &str) -> bool {
    let mut start = text.len().saturating_sub(HTML_SNIFF_PREFIX * 2);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let closing = text[start..].to_ascii_lowercase();
    TOKEN_REJECTIONS.iter().any(|code| closing.contains(code))
}

/// How much of the body the provider detail preserves (issue #256): a
/// bounded prefix keeps the original provider error readable for
/// root-cause work without ever storing the whole response.
pub const PROVIDER_DETAIL_PREFIX: usize = 256;

/// The original provider error, as far as the detail field keeps it
/// (issue #256): the body's bounded opening, lossy-UTF-8, control
/// characters dropped (a diagnostic record, not a byte copy), an HTML
/// page body always `None` - a firewall page explains nothing about the
/// provider's error. Empty bodies yield `None`.
pub fn provider_detail(content_type: Option<&str>, body: &[u8]) -> Option<String> {
    if is_html_response(content_type, body) || body.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(body);
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > PROVIDER_DETAIL_PREFIX {
            break;
        }
        out.push(ch);
    }
    let trimmed = out.trim_end();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// The error-source attribution of one failed HTTP exchange (issue
/// #256): the status code and the bounded body decide.
///
///   - `429` is always a provider quota (the provider throttled);
///   - any other refused status whose body names a quota/credit marker
///     (and is not an HTML page) is a provider quota too;
///   - `402` whose body names billing, not quota, is the platform's
///     billing plane;
///   - everything else is a provider application error.
fn infer_error_source(status: u16, content_type: Option<&str>, body: &[u8]) -> ErrorSource {
    let clean = !is_html_response(content_type, body);
    let lower = if clean {
        let prefix_len = body.len().min(HTML_SNIFF_PREFIX);
        String::from_utf8_lossy(&body[..prefix_len]).to_ascii_lowercase()
    } else {
        String::new()
    };
    let quota_named = clean && QUOTA_MARKERS.iter().any(|marker| lower.contains(marker));
    if status == 429 || quota_named {
        return ErrorSource::ProviderQuota;
    }
    if status == 402 {
        if clean && BILLING_MARKERS.iter().any(|marker| lower.contains(marker)) {
            return ErrorSource::PlatformBilling;
        }
        return ErrorSource::ProviderQuota;
    }
    ErrorSource::ProviderError
}

/// The machine error codes and phrases that name a rejected credential
/// (issue #5070), matched over the bounded, lowercased body prefix.
const TOKEN_REJECTIONS: [&str; 8] = [
    "invalid_token",
    "expired_token",
    "token_expired",
    "token_revoked",
    "invalid_grant",
    "invalid_api_key",
    "authentication_error",
    "bad credentials",
];

/// The class of one failed HTTP exchange (issue #123's variants).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// An infrastructure-level block: a firewall, WAF or edge proxy
    /// denied the request before it reached the application - the
    /// classic HTML 403 page from a load balancer.
    InfrastructureBlock,
    /// A gateway or load balancer answered with its own error (502,
    /// 503, 504 - or their HTML error pages): the hop failed, the
    /// application may never have seen the request.
    GatewayError,
    /// The provider throttled the request (429).
    RateLimited,
    /// The API rejected the credential itself (issue #5070): a 401, or a
    /// refusal whose body names a missing, expired or revoked token. Only
    /// signing in again fixes it.
    AuthenticationFailed,
    /// The API accepted the credential and refused the action (403,
    /// issue #5070): the remedy is a permission grant.
    PermissionDenied,
    /// The provider's application failed (5xx with non-HTML content).
    ServerInternal,
    /// The request timed out before any answer arrived.
    Timeout,
    /// The connection was refused outright; nothing was ever served.
    ConnectionRefused,
    /// Everything the other variants do not yet name.
    Unknown,
}

impl ErrorClass {
    /// The variant's name, the structured `class` field spans carry -
    /// snake_case so dashboards can aggregate by it without quoting.
    pub fn name(self) -> &'static str {
        match self {
            ErrorClass::InfrastructureBlock => "infrastructure_block",
            ErrorClass::GatewayError => "gateway_error",
            ErrorClass::RateLimited => "rate_limited",
            ErrorClass::AuthenticationFailed => "authentication_failed",
            ErrorClass::PermissionDenied => "permission_denied",
            ErrorClass::ServerInternal => "server_internal",
            ErrorClass::Timeout => "timeout",
            ErrorClass::ConnectionRefused => "connection_refused",
            ErrorClass::Unknown => "unknown",
        }
    }
}

/// One classified failure: the class, the original HTTP status code
/// (`0` when no answer ever arrived), a concise message that never
/// embeds body content, the optional target identifier (an
/// endpoint category or host label - never the full URL when the
/// caller's contract keeps URLs out of spans), the attribution of
/// which plane failed (issue #256) and the body's bounded provider
/// detail (issue #256).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedError {
    /// The classification.
    pub class: ErrorClass,
    /// The response's HTTP status code, as the response said it.
    pub status: u16,
    /// The concise summary. Preserves the status code and the target
    /// context; never a body fragment.
    pub message: String,
    /// The target identifier, when the caller has one.
    pub target: Option<String>,
    /// Which plane owns the failure (issue #256): provider quota,
    /// platform billing, provider application error.
    pub source: ErrorSource,
    /// The original provider error's opening bytes (issue #256): the
    /// bounded, control-stripped body prefix root-cause work reads -
    /// `None` for HTML page bodies (a firewall page explains nothing),
    /// empty answers and transport failures.
    pub provider_detail: Option<String>,
}

// ---------------------------------------------------------- HTML sniff

/// The HTML markers the body prefix is sniffed for: an opening angle
/// bracket followed by a common HTML tag (issue #123). Lowercased -
/// the sniff compares against a lowercase prefix.
const HTML_MARKERS: [&str; 13] = [
    "<!doctype",
    "<html",
    "<body",
    "<head",
    "<title",
    "<meta",
    "<h1",
    "<h2",
    "<div",
    "<br>",
    "<p>",
    "<script",
    "<a href",
];

/// Whether the response looks like an HTML page: its content type
/// names `text/html`, or its first [`HTML_SNIFF_PREFIX`] bytes carry
/// an HTML marker. The content type is inspected case-insensitively
/// and only by its media type - a `; charset=utf-8` suffix is noise.
pub fn is_html_response(content_type: Option<&str>, body: &[u8]) -> bool {
    if let Some(ct) = content_type {
        if ct.to_ascii_lowercase().split(';').any(|part| {
            let part = part.trim();
            part == "text/html" || part == "application/xhtml+xml"
        }) {
            return true;
        }
    }
    is_html_body(body)
}

/// Whether the body's bounded opening looks like an HTML page.
pub fn is_html_body(body: &[u8]) -> bool {
    let prefix_len = body.len().min(HTML_SNIFF_PREFIX);
    let prefix = &body[..prefix_len];
    let lower: Vec<u8> = prefix.iter().map(|b| b.to_ascii_lowercase()).collect();
    for marker in HTML_MARKERS {
        let marker = marker.as_bytes();
        if lower.windows(marker.len()).any(|w| w == marker) {
            return true;
        }
    }
    false
}

// ------------------------------------------------------------ classify

/// Classify one failed HTTP response (issue #123): status code in, the
/// `Content-Type` header (or `None`) in, the body in - one
/// [`ClassifiedError`] out. Callers only classify non-2xx responses
/// and refused redirects; a 2xx or a 3xx handed here still yields a
/// classification, but the edge layers decline to call it.
///
/// The message embeds the status code and the target context, and
/// never a byte of the body - HTML pages are recognised and their
/// content is discarded at the classification boundary itself.
pub fn classify(
    status: u16,
    content_type: Option<&str>,
    body: &[u8],
    target: Option<&str>,
) -> ClassifiedError {
    let html = is_html_response(content_type, body);
    let class = if html {
        // The application never answered; the page's status range
        // names which hop did (issue #123: "InfrastructureBlock or
        // GatewayError based on status code range").
        if (500..600).contains(&status) {
            ErrorClass::GatewayError
        } else if (400..500).contains(&status) {
            ErrorClass::InfrastructureBlock
        } else {
            ErrorClass::Unknown
        }
    } else {
        let prefix = &body[..body.len().min(HTML_SNIFF_PREFIX)];
        let text = String::from_utf8_lossy(prefix).to_ascii_lowercase();
        let token_rejected = TOKEN_REJECTIONS.iter().any(|code| text.contains(code));
        match status {
            429 => ErrorClass::RateLimited,
            // A throttle answered as 403 is neither sign-in nor permission.
            403 if text.contains("rate limit")
                || text.contains("rate_limit")
                || quota_marker_in(&text).is_some() =>
            {
                ErrorClass::RateLimited
            }
            401 => ErrorClass::AuthenticationFailed,
            400 | 403 if token_rejected => ErrorClass::AuthenticationFailed,
            403 => ErrorClass::PermissionDenied,
            502..=504 => ErrorClass::GatewayError,
            500..=599 => ErrorClass::ServerInternal,
            _ => ErrorClass::Unknown,
        }
    };
    let message = match (html, class) {
        (true, ErrorClass::GatewayError) => message(
            format!(
                "gateway error: HTTP {status} - the gateway or load balancer answered with its \
                 own error page; the page body is discarded"
            ),
            target,
        ),
        (true, ErrorClass::InfrastructureBlock) => message(
            format!(
                "infrastructure block: HTTP {status} - a firewall/WAF page answered before the \
                 application; the page body is discarded"
            ),
            target,
        ),
        (true, _) => message(
            format!(
                "request failed: HTTP {status} - an error page (HTML) arrived where the \
                 application's answer was expected; the page body is discarded"
            ),
            target,
        ),
        (false, ErrorClass::GatewayError) => message(
            format!("gateway error: HTTP {status} - the gateway or an upstream hop failed"),
            target,
        ),
        (false, ErrorClass::InfrastructureBlock) => message(
            format!(
                "infrastructure block: HTTP {status} - the request was denied at the edge before \
                 the application was reached"
            ),
            target,
        ),
        (false, ErrorClass::RateLimited) => message(
            format!("rate limited: HTTP {status} - the provider throttled the request"),
            target,
        ),
        (false, ErrorClass::AuthenticationFailed) => message(
            format!(
                "authentication failed: HTTP {status} - the credential is missing, expired or \
                 revoked; re-authentication is required (sign in again)"
            ),
            target,
        ),
        (false, ErrorClass::PermissionDenied) => message(
            format!(
                "permission denied: HTTP {status} - the credential was accepted but lacks \
                 permission for this action; grant the access (application-level, not a \
                 firewall)"
            ),
            target,
        ),
        (false, ErrorClass::ServerInternal) => message(
            format!("server error: HTTP {status} - the provider's application failed"),
            target,
        ),
        (false, ErrorClass::Timeout) => {
            message(format!("timeout: HTTP {status} arrived late"), target)
        }
        (false, ErrorClass::ConnectionRefused) => {
            message(format!("connection refused: HTTP {status}"), target)
        }
        (false, ErrorClass::Unknown) => message(
            format!("request failed: HTTP {status} - unclassified response"),
            target,
        ),
    };
    ClassifiedError {
        class,
        status,
        message,
        target: target.map(str::to_string),
        source: infer_error_source(status, content_type, body),
        provider_detail: provider_detail(content_type, body),
    }
}

/// The message assembled with the target clause, when the caller
/// supplied one.
fn message(base: String, target: Option<&str>) -> String {
    match target {
        Some(t) if !t.trim().is_empty() => format!("{base} from {t}"),
        _ => base,
    }
}

/// Classify the no-response failures: the transport-level classes the
/// edges already speak (`curl_exit_7`, `curl_exit_28`,
/// `stream_closed`, …). No HTTP answer existed - the classification
/// carries `status = 0`.
pub fn classify_transport(transport_class: &str, target: Option<&str>) -> ClassifiedError {
    // An HTTP refusal of the relay (issue #4681) did get an answer.
    if let Some(status) = transport_class
        .strip_prefix("http_")
        .and_then(|status| status.parse().ok())
    {
        return classify(status, None, b"", target);
    }
    let class = match transport_class {
        "curl_exit_7" => ErrorClass::ConnectionRefused,
        "curl_exit_28" => ErrorClass::Timeout,
        other => {
            if other.contains("timeout") || other.contains("timedout") {
                ErrorClass::Timeout
            } else {
                ErrorClass::Unknown
            }
        }
    };
    let message = match class {
        ErrorClass::Timeout => message(
            format!(
                "timeout: no answer within the request's budget (transport class \
                 {transport_class})"
            ),
            target,
        ),
        ErrorClass::ConnectionRefused => message(
            format!(
                "connection refused: the peer refused the connection (transport class \
                 {transport_class})"
            ),
            target,
        ),
        _ => message(
            format!("request failed: HTTP status 0 - no answer ever arrived ({transport_class})"),
            target,
        ),
    };
    ClassifiedError {
        class,
        status: 0,
        message,
        target: target.map(str::to_string),
        // No answer ever arrived: nothing the provider said can be
        // quoted back - the attribution is the provider's, though; the
        // call it failed was the provider's to serve.
        source: ErrorSource::ProviderError,
        provider_detail: None,
    }
}

impl ClassifiedError {
    /// The structured field set the span emission paths merge into
    /// their spans (issue #123: the class variant name and the status
    /// code as structured fields, replacing any raw body content):
    /// `class`, `status` (a number), `message` and, when the caller
    /// had one, `target`.
    pub fn to_attrs(&self) -> Map<String, Value> {
        let mut attrs = Map::new();
        attrs.insert("class".into(), Value::String(self.class.name().into()));
        attrs.insert("status".into(), Value::from(self.status));
        attrs.insert("message".into(), Value::String(self.message.clone()));
        if let Some(target) = &self.target {
            attrs.insert("target".into(), Value::String(target.clone()));
        }
        // The failure's plane (issue #256): provider quota vs platform
        // billing vs provider application error - dashboards aggregate
        // by it instead of reading a message.
        attrs.insert(
            "error_source".into(),
            Value::String(self.source.name().into()),
        );
        // The original provider error's bounded detail (issue #256):
        // preserved only when the body was a non-HTML application
        // answer - the record a root-cause read expands.
        if let Some(detail) = &self.provider_detail {
            attrs.insert("provider_detail".into(), Value::String(detail.clone()));
        }
        attrs
    }
}

// --------------------------------------------------------------- spans

/// A fleet-level `http_error` span carrying the classification: the
/// class, the status code and the concise message as structured
/// `attrs`, and never a byte of any response body. Time, identity and
/// factory version are the caller's - the core takes no clock
/// (ADR-0001 D2).
pub fn http_error_span(classified: &ClassifiedError, ts: &str, factory: &str) -> Span {
    let attrs = classified.to_attrs();
    Span::new(
        span_id(
            "spiral",
            &format!("http_error|{ts}|{}", classified.class.name()),
        ),
        ts.to_string(),
        None,
        None,
        Stage::Run,
        "http_error",
        "spiral",
        factory,
        attrs,
    )
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn f(status: u16, content_type: Option<&str>, body: &str) -> ClassifiedError {
        classify(status, content_type, body.as_bytes(), None)
    }

    #[test]
    fn a_firewall_html_403_is_an_infrastructure_block_with_a_specific_message() {
        let page = "<!DOCTYPE html><html><body><h1>403 Forbidden</h1>request blocked by rule 7</body></html>";
        let c = f(403, Some("text/html"), page);
        assert_eq!(c.class, ErrorClass::InfrastructureBlock);
        assert!(c.message.contains("infrastructure block"), "{c:?}");
        assert!(c.message.contains("firewall"), "{c:?}");
        assert!(!c.message.contains("request failed"), "{c:?}");
    }

    #[test]
    fn a_firewall_page_is_detected_from_the_body_prefix_alone() {
        // No content type at all: the bounded prefix decides.
        let c = f(403, None, "<HTML><BODY>denied</BODY></HTML>");
        assert_eq!(c.class, ErrorClass::InfrastructureBlock, "{c:?}");
        // The markers are case-insensitive and content-type driven.
        let c = f(403, Some("text/html; charset=utf-8"), "denied");
        assert_eq!(c.class, ErrorClass::InfrastructureBlock, "{c:?}");
    }

    #[test]
    fn an_html_gateway_page_never_surfaces_its_body() {
        let page =
            "<html><head><title>502 Bad Gateway</title></head><body><p>nginx</p></body></html>";
        let c = classify(
            502,
            Some("text/html"),
            page.as_bytes(),
            Some("fleet.example"),
        );
        assert_eq!(c.class, ErrorClass::GatewayError);
        assert!(!c.message.contains('<'), "{c:?}");
        assert!(!c.message.to_ascii_lowercase().contains("html"), "{c:?}");
        assert!(!c.message.to_ascii_lowercase().contains("nginx"), "{c:?}");
        assert!(c.message.contains("502"), "{c:?}");
    }

    #[test]
    fn an_infrastructure_403_and_an_api_403_are_different_classes() {
        let page = classify(
            403,
            Some("text/html"),
            b"<html><body>blocked</body></html>",
            None,
        );
        let api = classify(
            403,
            Some("application/json"),
            br#"{"error":"forbidden"}"#,
            None,
        );
        assert_eq!(page.class, ErrorClass::InfrastructureBlock);
        assert_eq!(api.class, ErrorClass::PermissionDenied);
        assert_ne!(page.class, api.class);
        assert_ne!(page.message, api.message);
    }

    #[test]
    fn the_original_status_rides_on_every_classification() {
        for (status, ct, body, expected) in [
            (
                403u16,
                "text/html",
                "<html>blocked</html>",
                ErrorClass::InfrastructureBlock,
            ),
            (
                401,
                "application/json",
                r#"{"error":"unauthorized"}"#,
                ErrorClass::AuthenticationFailed,
            ),
            (
                403,
                "application/json",
                r#"{"error":"forbidden"}"#,
                ErrorClass::PermissionDenied,
            ),
            (
                429,
                "application/json",
                r#"{"error":"slow down"}"#,
                ErrorClass::RateLimited,
            ),
            (
                500,
                "application/json",
                r#"{"error":"boom"}"#,
                ErrorClass::ServerInternal,
            ),
            (
                502,
                "application/json",
                "hop failed",
                ErrorClass::GatewayError,
            ),
            (
                503,
                "text/html",
                "<html>maintenance</html>",
                ErrorClass::GatewayError,
            ),
            (
                504,
                "application/json",
                "upstream timeout",
                ErrorClass::GatewayError,
            ),
            (
                404,
                "application/json",
                r#"{"error":"no such sandbox"}"#,
                ErrorClass::Unknown,
            ),
            (
                400,
                "application/json",
                r#"{"error":"bad spec"}"#,
                ErrorClass::Unknown,
            ),
        ] {
            let c = f(status, Some(ct), body);
            assert_eq!(c.class, expected, "status {status}: {c:?}");
            assert_eq!(c.status, status, "the status code propagates typed: {c:?}");
            assert!(c.message.contains(&status.to_string()), "{c:?}");
            assert!(
                !c.message.contains('<'),
                "no body content in the message: {c:?}"
            );
        }
    }

    #[test]
    fn html_pages_outside_the_named_ranges_degrade_to_unknown_without_leaking() {
        // A 301 with an HTML body and a 200 handed in by mistake: the
        // page body is still discarded from the message.
        for status in [301u16, 200, 100] {
            let c = f(status, Some("text/html"), "<html>redirect page</html>");
            assert_eq!(c.class, ErrorClass::Unknown, "{c:?}");
            assert!(!c.message.contains('<'), "{c:?}");
            assert!(!c.message.contains("redirect page"), "{c:?}");
        }
    }

    #[test]
    fn transport_classes_map_to_connection_refused_and_timeout() {
        let refused = classify_transport("curl_exit_7", Some("smee-relay"));
        assert_eq!(refused.class, ErrorClass::ConnectionRefused);
        assert_eq!(refused.status, 0, "no HTTP answer existed");
        assert!(
            refused.message.contains("connection refused"),
            "{refused:?}"
        );
        let timeout = classify_transport("curl_exit_28", None);
        assert_eq!(timeout.class, ErrorClass::Timeout);
        assert!(timeout.message.contains("timeout"), "{timeout:?}");
        let other = classify_transport("curl_exit_56", None);
        assert_eq!(other.class, ErrorClass::Unknown);
        assert!(other.message.contains("HTTP status 0"), "{other:?}");
    }

    #[test]
    fn the_attrs_carry_the_class_status_and_message_as_structured_fields() {
        let c = classify(
            503,
            Some("text/html"),
            b"<html>down</html>",
            Some("fleet-api"),
        );
        let attrs = c.to_attrs();
        assert_eq!(attrs.get("class"), Some(&json!("gateway_error")));
        assert_eq!(attrs.get("status"), Some(&json!(503)));
        assert_eq!(
            attrs.get("message").and_then(Value::as_str).unwrap_or(""),
            c.message
        );
        assert_eq!(attrs.get("target"), Some(&json!("fleet-api")));
        // No target: the key is simply absent, never null.
        let attrs = classify_transport("curl_exit_7", None).to_attrs();
        assert!(attrs.get("target").is_none(), "{attrs:?}");
        assert_eq!(attrs.get("class"), Some(&json!("connection_refused")));
    }

    #[test]
    fn the_http_error_span_carries_the_classification_and_no_body() {
        let page = "<html><head><title>504 Gateway Timeout</title></head><body><h1>too slow</h1></body></html>";
        let c = classify(504, Some("text/html"), page.as_bytes(), Some("fleet"));
        let span = http_error_span(&c, "2026-12-13T07:00:00Z", "abc123def456");
        assert_eq!(span.kind, "http_error");
        assert_eq!(span.item, None);
        assert_eq!(span.attrs.get("class"), Some(&json!("gateway_error")));
        assert_eq!(span.attrs.get("status"), Some(&json!(504)));
        let line = crate::span::to_line(&span);
        assert!(
            !line.contains('<'),
            "raw HTML may never reach a span: {line}"
        );
        assert!(
            !line.contains("too slow"),
            "body content may never reach a span: {line}"
        );
        assert!(span.validate().is_ok());
    }

    #[test]
    fn the_sniff_bounded_prefix_never_reads_past_it() {
        // A JSON answer with an HTML marker deeper than the prefix is
        // not an HTML page.
        let late_html = format!("{} <html>", "x".repeat(400));
        assert!(!is_html_body(late_html.as_bytes()));
        assert!(!is_html_body(br#"{"error":"just json"}"#));
    }
}

#[cfg(test)]
mod credential_tail_tests {
    use super::credential_rejected_in;

    #[test]
    fn only_the_closing_words_name_a_rejected_credential() {
        assert!(credential_rejected_in(
            "API Error: 401 authentication_error"
        ));
        let earlier = format!("authentication_error{}", "é".repeat(600));
        assert!(!credential_rejected_in(&earlier));
    }
}
