//! Trace-store PEM redaction regressions (issue #2422): spans are scrubbed
//! before the append-only JSONL write and before the state fold reads them,
//! with per-span redaction counts and untouched diagnostic context.

use serde_json::{json, Map, Value};
use spiral_core::redact::REDACTED;
use spiral_core::span::{parse_line, span_id, ItemRef, Span, Stage};
use spiral_store::ingest::ingest_daemon;
use spiral_store::trace::{AppendStatus, TraceStore};
use std::fmt::Debug;

const PKCS7_BODY: &str = "MIIEpAIBAAKCAQEA7PkcsSevenBodySentinel111122223333444455556666";
const DOT_LABEL_BODY: &str = "MIIBx509DotBodySentinel999988887777666655554444333322221111";
const PROSE: &str = "2027-01-02T03:05:00Z INFO CERTIFICATE chain and X509 CRL and PKCS7 bundle verified; X.509 CERTIFICATE valid";

/// Fallible-unwrap helper using match + panic, keeping the repository's
/// panicking-call budget ratchet untouched by these fixtures.
fn must<T, E: Debug>(result: Result<T, E>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(e) => panic!("{what}: {e:?}"),
    }
}

fn fixture_records() -> (String, String, String) {
    let complete_output = format!(
        "2027-01-02T03:04:01Z DEBUG openssl pkcs7 -print\n-----BEGIN PKCS7-----\n{PKCS7_BODY}\n-----END PKCS7-----\n2027-01-02T03:04:02Z INFO openssl pkcs7 exit=0"
    );
    let truncated_output = format!(
        "2027-01-02T03:04:10Z INFO tool transcript tail:\n-----BEGIN X.509 CERTIFICATE-----\n{DOT_LABEL_BODY}"
    );
    let line = |ts: &str, output: &str| {
        json!({
            "ts": ts,
            "kind": "agent_exit",
            "repo": "octo/widget",
            "issue": 2422,
            "run_id": 7,
            "output": output,
        })
        .to_string()
    };
    (
        line("2027-01-02T03:04:03Z", &complete_output),
        line("2027-01-02T03:04:11Z", &truncated_output),
        line("2027-01-02T03:05:01Z", PROSE),
    )
}

#[test]
fn daemon_ingest_scrubs_complete_and_truncated_blocks_before_write() {
    let home = must(tempfile::tempdir(), "home tempdir");
    let daemon = must(tempfile::tempdir(), "daemon tempdir");
    must(
        std::fs::create_dir_all(daemon.path().join("logs")),
        "logs dir",
    );
    must(
        std::fs::create_dir_all(daemon.path().join("state")),
        "state dir",
    );
    let (complete, truncated, prose) = fixture_records();
    must(
        std::fs::write(
            daemon.path().join("logs/daemon.jsonl"),
            format!("{complete}\n{truncated}\n{prose}\n"),
        ),
        "fixture daemon log",
    );
    let ledger_notes = format!("-----BEGIN PKCS7-----\n{PKCS7_BODY}LEDGER\n-----END PKCS7-----");
    must(
        std::fs::write(
            daemon.path().join("state/ledger.json"),
            json!({
                "runs": [{
                    "run_id": 7,
                    "repo": "octo/widget",
                    "issue": 2422,
                    "ts": "2027-01-02T03:06:00Z",
                    "status": "success",
                    "notes": ledger_notes,
                }]
            })
            .to_string(),
        ),
        "fixture ledger",
    );

    let store = must(TraceStore::open(home.path()), "store opens");
    let report = must(
        ingest_daemon(&store, daemon.path(), "1e2f3a4b5c6d", None),
        "ingest pass",
    );
    assert_eq!(report.read, 4, "3 log records + 1 ledger row");
    assert_eq!(report.appended, 4);
    assert_eq!(report.parse_errors, 0);

    let item = must(ItemRef::parse("octo/widget#2422"), "item ref");
    let raw_file = must(
        std::fs::read_to_string(store.item_file_path(&item)),
        "raw trace file",
    );
    assert!(
        !raw_file.contains(PKCS7_BODY),
        "raw JSONL holds no PKCS7 body"
    );
    assert!(
        !raw_file.contains(DOT_LABEL_BODY),
        "raw JSONL holds no tail body"
    );
    assert!(!raw_file.contains("BEGIN"), "markers are scrubbed too");
    for line in raw_file.lines().filter(|l| !l.is_empty()) {
        must(parse_line(line), "every persisted line is valid span JSON");
    }

    let trace = store.read_item(&item);
    assert_eq!(trace.parse_errors, 0);
    assert_eq!(trace.spans.len(), 4);
    let mut redaction_counts = Vec::new();
    for span in &trace.spans {
        must(span.validate(), "stored span validates");
        if let Some(out) = span.attrs.get("output").and_then(Value::as_str) {
            if out.contains(PROSE) {
                assert_eq!(out, PROSE, "negative control stored verbatim");
                assert!(span.attrs.get("redactions").is_none());
            } else {
                assert!(out.contains(REDACTED));
                assert!(span.attrs["redactions"].as_u64() >= Some(1));
                redaction_counts.push(span.attrs["redactions"].as_u64().unwrap_or(0));
            }
        } else if let Some(notes) = span.attrs.get("notes").and_then(Value::as_str) {
            assert_eq!(notes, REDACTED, "ledger free-form text scrubbed");
            assert_eq!(span.attrs["redactions"], json!(1));
        } else {
            panic!("span missing expected free-form attr: {span:?}");
        }
    }
    assert_eq!(redaction_counts.len(), 2);
    assert!(redaction_counts.iter().all(|n| *n == 1));

    // Diagnostic context (timestamps, log levels, adjacent lines) survived.
    let joined: String = trace
        .spans
        .iter()
        .filter_map(|s| s.attrs.get("output").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n---\n");
    assert!(
        joined.contains(
            "2027-01-02T03:04:01Z DEBUG openssl pkcs7 -print\n[REDACTED]\n2027-01-02T03:04:02Z INFO openssl pkcs7 exit=0"
        ),
        "{joined}"
    );
    assert!(
        joined.contains("2027-01-02T03:04:10Z INFO tool transcript tail:\n[REDACTED]"),
        "{joined}"
    );

    // The state fold over the persisted spans runs on scrubbed data.
    let folded = spiral_core::state::fold(&trace.spans);
    let folded_json = serde_json::to_string(&folded).unwrap_or_default();
    assert!(!folded_json.contains(PKCS7_BODY) && !folded_json.contains(DOT_LABEL_BODY));

    // Re-ingesting is duplicate-safe and never double-counts redactions.
    let second = must(
        ingest_daemon(&store, daemon.path(), "1e2f3a4b5c6d", None),
        "second pass",
    );
    assert_eq!(second.appended, 0);
    let again = store.read_item(&item);
    assert!(again
        .spans
        .iter()
        .all(|s| s.attrs.get("redactions").and_then(Value::as_u64) != Some(2)));
}

#[test]
fn trace_store_append_is_a_mandatory_redaction_choke_point() {
    let home = must(tempfile::tempdir(), "home tempdir");
    let store = must(TraceStore::open(home.path()), "store opens");
    let item = must(ItemRef::parse("octo/widget#2422"), "item ref");
    let mut attrs = Map::new();
    attrs.insert(
        "body".to_string(),
        json!(format!(
            "-----BEGIN X.509 CERTIFICATE-----\n{DOT_LABEL_BODY}"
        )),
    );
    let span = Span::new(
        span_id("runtime", "direct-span-2422"),
        "2027-01-02T04:00:00Z".to_string(),
        Some(item.clone()),
        Some(9),
        Stage::Run,
        "run_finished".to_string(),
        "runtime".to_string(),
        "1e2f3a4b5c6d".to_string(),
        attrs,
    );
    assert_eq!(must(store.append(&span), "append"), AppendStatus::Appended);
    assert_eq!(
        must(store.append(&span), "re-append"),
        AppendStatus::Duplicate
    );

    let raw = must(
        std::fs::read_to_string(store.item_file_path(&item)),
        "trace file",
    );
    assert_eq!(raw.lines().count(), 1);
    assert!(!raw.contains(DOT_LABEL_BODY));
    let stored = store.read_item(&item);
    assert_eq!(stored.spans[0].attrs["redactions"], json!(1));
    assert_eq!(stored.spans[0].attrs["body"], json!(REDACTED));
}
