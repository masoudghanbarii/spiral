//! PEM redaction regressions (issue #2422): digit/dot labels, truncated
//! tails, shared label constant, negative controls and context keeping.

use serde_json::{json, Map, Value};
use spiral_core::redact::{
    redact_json, redact_pem, redact_span, PEM_LABEL_CLASS, PEM_LABEL_PATTERN, REDACTED,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};

const PKCS7_BODY: &str = "MIIEpAIBAAKCAQEA7PkcsSevenBodySentinel111122223333444455556666";
const DOT_LABEL_BODY: &str = "MIIBx509DotBodySentinel999988887777666655554444333322221111";
const CRL_BODY: &str = "MIIBX509CRLBodySentinel555544443333222211110000aaaaBBBBcccc";

fn span_with(attrs: Map<String, Value>) -> Span {
    let item = ItemRef::parse("octo/widget#2422").unwrap_or_else(|e| panic!("item: {e}"));
    Span::new(
        span_id("daemon", &format!("{attrs:?}")),
        "2027-01-02T03:04:05Z".to_string(),
        Some(item),
        Some(7),
        Stage::Run,
        "agent_exit".to_string(),
        "daemon".to_string(),
        "1e2f3a4b5c6d".to_string(),
        attrs,
    )
}

#[test]
fn complete_digit_and_dot_labelled_blocks_redact_end_to_end() {
    for label in ["PKCS7", "X.509 CERTIFICATE", "X509 CRL", "SSH2 PUBLIC KEY"] {
        let raw = format!(
            "-----BEGIN {label}-----\n{PKCS7_BODY}\n{DOT_LABEL_BODY}\n-----END {label}-----"
        );
        let (clean, count) = redact_pem(&raw);
        assert_eq!(count, 1, "label {label}");
        assert_eq!(clean, REDACTED, "label {label}");
        assert!(!clean.contains(PKCS7_BODY) && !clean.contains(DOT_LABEL_BODY));
        // Idempotence: the placeholder carries no BEGIN marker.
        let (again, again_count) = redact_pem(&clean);
        assert_eq!(again, clean);
        assert_eq!(again_count, 0);
    }
}

#[test]
fn truncated_tail_with_dotted_label_redacts_to_chunk_end() {
    let raw = format!(
        "2027-01-02T03:04:05Z INFO agent output follows\n-----BEGIN X.509 CERTIFICATE-----\n{DOT_LABEL_BODY}\n{CRL_BODY}"
    );
    let (clean, count) = redact_pem(&raw);
    assert_eq!(count, 1);
    assert_eq!(
        clean,
        format!("2027-01-02T03:04:05Z INFO agent output follows\n{REDACTED}")
    );
    assert!(!clean.contains(DOT_LABEL_BODY) && !clean.contains(CRL_BODY));
    assert!(!clean.contains("BEGIN") && !clean.contains("X.509"));
}

#[test]
fn complete_and_truncated_paths_share_one_label_constant_and_rule() {
    // One label class feeds both matchers; guard the constant's contract.
    assert_eq!(PEM_LABEL_PATTERN, r"[A-Z0-9.]+( [A-Z0-9.]+)*");
    for required in ["A", "Z", "0", "9", "."] {
        assert!(PEM_LABEL_CLASS.contains(required), "{required}");
    }
    // Every label accepted on the complete-block path must behave
    // identically on the truncated-tail path (and vice versa), so the two
    // paths cannot drift apart.
    let labels = [
        "CERTIFICATE",
        "PRIVATE KEY",
        "PKCS7",
        "X509 CRL",
        "X.509 CERTIFICATE",
        "SSH2 PUBLIC KEY",
        "OPENSSH PRIVATE KEY",
        "ENCRYPTED PRIVATE KEY",
    ];
    for label in labels {
        let complete =
            format!("-----BEGIN {label}-----\n{PKCS7_BODY}\n-----END {label}-----\nafter");
        let truncated = format!("-----BEGIN {label}-----\n{PKCS7_BODY}");
        let (complete_out, complete_n) = redact_pem(&complete);
        let (truncated_out, truncated_n) = redact_pem(&truncated);
        assert_eq!(complete_n, 1, "complete {label}");
        assert_eq!(truncated_n, 1, "truncated {label}");
        assert_eq!(complete_out, format!("{REDACTED}\nafter"));
        assert_eq!(truncated_out, REDACTED);
    }
}

#[test]
fn negative_controls_leave_uppercase_prose_and_non_pem_markers_verbatim() {
    let pure_prose = "2027-01-02T03:04:05Z WARN X509 CRL check failed for PKCS7 bundle: \
        CERTIFICATE EXPIRED; SSH2 PUBLIC KEY rotation is OVERDUE. \
        See X.509 CERTIFICATE and PKCS7 diagnostics. \
        -----BEGIN----- -----BEGIN lowercase key----- -----BEGIN ...-----";
    let (clean, count) = redact_pem(pure_prose);
    assert_eq!(count, 0);
    assert_eq!(clean, pure_prose);

    // A complete marker-looking prose token with lowercase/mixed label is
    // not a PEM marker.
    let lowercase = format!("-----BEGIN Private Key-----\n{PKCS7_BODY}\n-----END Private Key-----");
    let (lower_out, lower_n) = redact_pem(&lowercase);
    assert_eq!(lower_n, 0);
    assert_eq!(lower_out, lowercase);
}

#[test]
fn diagnostic_context_around_redacted_blocks_is_preserved() {
    let raw = format!(
        "2027-01-02T03:04:00Z INFO build started for octo/widget#2422\n\
         2027-01-02T03:04:01Z DEBUG openssl output:\n\
         -----BEGIN PKCS7-----\n{PKCS7_BODY}\n-----END PKCS7-----\n\
         2027-01-02T03:04:02Z INFO verifying chain: CERTIFICATE verify ok\n\
         2027-01-02T03:04:03Z ERROR exit status 1"
    );
    let (clean, count) = redact_pem(&raw);
    assert_eq!(count, 1);
    assert_eq!(
        clean,
        format!(
            "2027-01-02T03:04:00Z INFO build started for octo/widget#2422\n\
             2027-01-02T03:04:01Z DEBUG openssl output:\n\
             {REDACTED}\n\
             2027-01-02T03:04:02Z INFO verifying chain: CERTIFICATE verify ok\n\
             2027-01-02T03:04:03Z ERROR exit status 1"
        )
    );
}

#[test]
fn multiple_blocks_in_one_field_redact_independently() {
    let raw = format!(
        "-----BEGIN PKCS7-----\n{PKCS7_BODY}\n-----END PKCS7-----\ncontext\n-----BEGIN RSA PRIVATE KEY-----\n{DOT_LABEL_BODY}\n-----END RSA PRIVATE KEY-----"
    );
    let (clean, count) = redact_pem(&raw);
    assert_eq!(count, 2);
    assert_eq!(clean, format!("{REDACTED}\ncontext\n{REDACTED}"));
    assert!(!clean.contains(PKCS7_BODY) && !clean.contains(DOT_LABEL_BODY));
}

#[test]
fn span_redaction_counts_and_stores_pem_in_nested_attrs() {
    let mut attrs = Map::new();
    attrs.insert(
        "output".to_string(),
        json!(format!(
            "-----BEGIN PKCS7-----\n{PKCS7_BODY}\n-----END PKCS7-----"
        )),
    );
    attrs.insert(
        "nested".to_string(),
        json!({ "tail": format!("-----BEGIN X.509 CERTIFICATE-----\n{DOT_LABEL_BODY}") }),
    );
    let span = span_with(attrs);
    let clean = redact_span(&span);
    assert_eq!(clean.attrs["redactions"], json!(2));
    assert!(clean.validate().is_ok(), "redacted span re-validates");
    assert_eq!(clean.id, span.id, "span id stays stable");
    let serialised = serde_json::to_string(&clean).unwrap_or_default();
    assert!(!serialised.contains(PKCS7_BODY) && !serialised.contains(DOT_LABEL_BODY));
    assert_eq!(redact_span(&clean), clean, "span redaction is idempotent");

    // Negative control on a whole span: prose attrs unchanged, no count key.
    let mut prose_attrs = Map::new();
    prose_attrs.insert(
        "output".into(),
        json!("X509 CRL PKCS7 X.509 CERTIFICATE ok"),
    );
    let prose_span = redact_span(&span_with(prose_attrs));
    assert_eq!(
        prose_span.attrs["output"],
        json!("X509 CRL PKCS7 X.509 CERTIFICATE ok")
    );
    assert!(prose_span.attrs.get("redactions").is_none());

    // JSON leaves are scrubbed on decoded strings, never by breaking JSON.
    let value =
        json!({ "pem": format!("-----BEGIN PKCS7-----\n{PKCS7_BODY}\n-----END PKCS7-----") });
    let clean_value: Value = redact_json(&value);
    assert_eq!(clean_value["pem"], json!(REDACTED));
}
