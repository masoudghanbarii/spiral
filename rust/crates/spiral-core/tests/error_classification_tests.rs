//! Spiral's structured error classification regression tests (issue
//! #123): one test per known pitfall, over the public contract of
//! [`spiral_core::error_classification`] and the span it feeds. Pure
//! data in, pure data out - no test touches a network (ADR-0001 D2).
//!
//! The six pitfalls under regression guard:
//!
//!   1. generic messages hide root causes - firewall blocks get
//!      specific words, never a catch-all;
//!   2. an HTML error page is never mistaken for an application error;
//!   3. an infrastructure 403 (HTML) and an API 403 (JSON) are
//!      different classes;
//!   4. the HTTP status propagates as a typed field;
//!   5. raw HTML reaches no span error field;
//!   6. a failed refresh retains the cached state (the module-side
//!      piece of test 6 lives with the catalog's own refresh cycle:
//!      `capabilities::tests::
//!      a_failed_provider_call_leaves_the_cache_whole`).

use spiral_core::error_classification::{
    classify, classify_transport, http_error_span, is_html_response, ErrorClass,
};
use spiral_core::intake::stream_error_classified_span;

#[test]
fn a_firewall_403_html_page_produces_a_specific_message_not_a_catch_all() {
    let page = b"<!DOCTYPE html><html><head><title>Access Denied</title></head>\
<body><div>Request blocked. Reference 18.91c2d17.</div></body></html>";
    let c = classify(403, Some("text/html"), page, Some("fleet-api"));
    assert_eq!(c.class, ErrorClass::InfrastructureBlock);
    assert!(
        c.message.contains("infrastructure block") || c.message.contains("firewall"),
        "the message names the block, specifically: {}",
        c.message
    );
    assert!(
        !c.message.contains("request failed"),
        "the generic fallback is reserved for the unclassifiable: {}",
        c.message
    );
}

#[test]
fn an_html_gateway_page_is_gateway_error_and_never_rides_its_own_tags() {
    let page = b"<html><head><title>502 Bad Gateway</title></head><body><h1>nginx/1.25</h1>\
<p>The proxy received an invalid response from an upstream.</p></body></html>";
    let c = classify(502, Some("application/xhtml+xml"), page, None);
    assert_eq!(c.class, ErrorClass::GatewayError);
    assert!(
        !c.message.contains('<'),
        "no HTML tag survives: {}",
        c.message
    );
    assert!(
        !c.message.contains("nginx"),
        "no page content survives: {}",
        c.message
    );
    assert!(
        !c.message.contains("upstream"),
        "no page sentence survives: {}",
        c.message
    );
    assert!(
        c.message.contains("502"),
        "the status is preserved: {}",
        c.message
    );
}

#[test]
fn an_infrastructure_403_and_an_api_403_classify_differently() {
    let page = classify(
        403,
        Some("text/html"),
        b"<html><body>blocked by WAF</body></html>",
        Some("fleet-api"),
    );
    let api = classify(
        403,
        Some("application/json"),
        br#"{"error":"forbidden","message":"write access denied"}"#,
        Some("fleet-api"),
    );
    assert_eq!(page.class, ErrorClass::InfrastructureBlock);
    assert_eq!(api.class, ErrorClass::PermissionDenied);
    assert_ne!(
        page.class, api.class,
        "the load balancer's verdict and the API's verdict are not the same failure"
    );
    // And the content type alone decided: identical bodies' status, but
    // the HTML one was sniffed from the body when no header arrived.
    let sniffed = classify(403, None, b"<html><body>blocked</body></html>", None);
    assert_eq!(sniffed.class, ErrorClass::InfrastructureBlock);
    assert!(is_html_response(
        Some("text/html; charset=utf-8"),
        b"blocked"
    ));
}

#[test]
fn the_original_status_rides_every_classification_as_a_typed_field() {
    let cases: [(u16, Option<&str>, &[u8], ErrorClass); 6] = [
        (
            403,
            Some("text/html"),
            b"<html>blocked</html>",
            ErrorClass::InfrastructureBlock,
        ),
        (
            401,
            Some("application/json"),
            br#"{"error":"unauthorized"}"#,
            ErrorClass::AuthenticationFailed,
        ),
        (
            429,
            Some("application/json"),
            br#"{"error":"throttled"}"#,
            ErrorClass::RateLimited,
        ),
        (
            500,
            Some("application/json"),
            br#"{"error":"boom"}"#,
            ErrorClass::ServerInternal,
        ),
        (
            504,
            Some("application/json"),
            b"upstream timeout",
            ErrorClass::GatewayError,
        ),
        (
            503,
            Some("text/html"),
            b"<html>down</html>",
            ErrorClass::GatewayError,
        ),
    ];
    for (status, ct, body, expected) in cases {
        let c = classify(status, ct, body, Some("fleet-api"));
        assert_eq!(c.class, expected, "status {status}: {:?}", c);
        assert_eq!(c.status, status, "the status propagates typed: {:?}", c);
        let attrs = c.to_attrs();
        assert_eq!(
            attrs
                .get("status")
                .and_then(spiral_core::serde_json::Value::as_u64),
            Some(status as u64),
            "the structured field carries the status: {attrs:?}"
        );
    }
}

#[test]
fn the_full_span_emission_path_never_carries_raw_html() {
    // A 502 with a full HTML error page, through the classified span
    // builder the edges emit with: the span's error-side fields carry
    // the classification only.
    let page = b"<html><head><title>502 Bad Gateway</title></head><body>\n\
<div class=\"error\">error</div><img src=x onerror=alert(1)></body></html>";
    let c = classify(502, Some("text/html"), page, None);
    let span = stream_error_classified_span(
        "transport_failed",
        &c,
        "2026-12-13T07:00:00Z",
        "abc123def456",
    );
    assert_eq!(span.kind, "stream_error");
    assert_eq!(
        span.attrs.get("class"),
        Some(&spiral_core::serde_json::json!("gateway_error"))
    );
    assert_eq!(
        span.attrs.get("status"),
        Some(&spiral_core::serde_json::json!(502))
    );
    let line = spiral_core::span::to_line(&span);
    assert!(
        !line.contains('<'),
        "raw HTML may never reach a span error field: {line}"
    );
    assert!(
        !line.contains("onerror"),
        "page content may never reach a span error field: {line}"
    );
    assert!(span.validate().is_ok());

    // The fleet-level `http_error` span: the same rule.
    let span = http_error_span(&c, "2026-12-13T07:00:00Z", "abc123def456");
    let line = spiral_core::span::to_line(&span);
    assert!(
        !line.contains('<'),
        "raw HTML may never reach a span error field: {line}"
    );
    assert!(span.validate().is_ok());
}

#[test]
fn the_transport_classes_classify_the_no_response_failures() {
    let refused = classify_transport("curl_exit_7", None);
    assert_eq!(refused.class, ErrorClass::ConnectionRefused);
    assert_eq!(refused.status, 0, "no HTTP answer existed: {:?}", refused);
    let timeout = classify_transport("curl_exit_28", None);
    assert_eq!(timeout.class, ErrorClass::Timeout);
    assert_eq!(timeout.status, 0);
    let unknown = classify_transport("curl_exit_56", None);
    assert_eq!(unknown.class, ErrorClass::Unknown);
    assert_eq!(unknown.status, 0);
}

#[test]
fn a_rejected_token_is_authentication_failed_never_unknown_or_permission() {
    for (status, body) in [
        (401, r#"{"error":"unauthorized"}"#),
        (403, r#"{"error":"expired_token"}"#),
        (403, r#"{"message":"Bad credentials"}"#),
        (400, r#"{"error":"invalid_grant"}"#),
    ] {
        let c = classify(status, Some("application/json"), body.as_bytes(), None);
        assert_eq!(c.class, ErrorClass::AuthenticationFailed, "{status} {body}");
        assert!(c.message.contains("re-authentication is required"), "{c:?}");
        assert_eq!(c.to_attrs()["class"], "authentication_failed");
    }
}

#[test]
fn a_permission_refusal_and_a_throttle_are_not_sign_in_failures() {
    let denied = classify(403, None, br#"{"error":"insufficient_scope"}"#, None);
    assert_eq!(denied.class, ErrorClass::PermissionDenied);
    assert!(!denied.message.contains("re-authentication"), "{denied:?}");
    for body in [
        r#"{"message":"API rate limit exceeded"}"#,
        r#"{"message":"You have exceeded a secondary rate limit."}"#,
        r#"{"error":"rate_limit_exceeded"}"#,
    ] {
        let throttled = classify(403, None, body.as_bytes(), None);
        assert_eq!(throttled.class, ErrorClass::RateLimited, "{body}");
    }
}
