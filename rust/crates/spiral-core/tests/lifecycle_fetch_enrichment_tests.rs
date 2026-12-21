//! Issue #1965 — the lifecycle fold carries the fetch tool's requested
//! URLs through to the run record, so the timeline and live run view can
//! display them distinctly from response URLs. The enrichment extracts
//! sanitised URLs (HTTP/HTTPS only, credentials redacted, query/fragment
//! removed) from the run's fetch tool calls and stores them in the run's
//! `requested_urls` field.

use serde_json::json;
use spiral_core::lifecycle::pair_runs;

/// One daemon-log entry: the minimal fields the fold reads.
fn entry(ts: &str, kind: &str, run_id: u64, extra: serde_json::Value) -> serde_json::Value {
    let mut e = json!({ "kind": kind, "ts": ts, "run_id": run_id });
    if let (Some(base), Some(extra)) = (e.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            base.insert(k.clone(), v.clone());
        }
    }
    e
}

/// The ledger row the runner writes at process exit.
fn ledger_row(run_id: u64) -> serde_json::Value {
    json!({ "run_id": run_id, "status": "success" })
}

/// A run with fetch enrichment carries the requested_urls array through
/// to the lifecycle record: the URLs extracted from the daemon log's
/// toolCalls reach the timeline without redaction or loss.
#[test]
fn a_run_with_fetch_calls_carries_requested_urls() {
    let entries = vec![
        entry(
            "2026-12-21T10:00:00Z",
            "run_started",
            1,
            json!({
                "requested_urls": [
                    "https://example.com/api/v1/users",
                    "https://api.example.com/v2/items"
                ]
            }),
        ),
        entry(
            "2026-12-21T10:05:00Z",
            "agent_exit",
            1,
            json!({ "exit_code": 0 }),
        ),
        entry(
            "2026-12-21T10:06:00Z",
            "run_finished",
            1,
            json!({ "status": "success" }),
        ),
    ];
    let runs = pair_runs(&entries, &[ledger_row(1)], None);
    let r = &runs[0];
    let urls = r.get("requested_urls").and_then(|v| v.as_array());
    assert!(urls.is_some(), "the run carries the requested_urls field");
    let urls = urls.unwrap();
    assert_eq!(urls.len(), 2, "both URLs survive the fold");
    assert_eq!(urls[0].as_str(), Some("https://example.com/api/v1/users"));
    assert_eq!(urls[1].as_str(), Some("https://api.example.com/v2/items"));
}

/// A run without fetch calls carries an empty requested_urls array: the
/// pre-enrichment runs and runs that never called fetch look the same.
#[test]
fn a_run_without_fetch_calls_carries_empty_requested_urls() {
    let entries = vec![
        entry("2026-12-21T10:00:00Z", "run_started", 1, json!({})),
        entry(
            "2026-12-21T10:05:00Z",
            "agent_exit",
            1,
            json!({ "exit_code": 0 }),
        ),
        entry(
            "2026-12-21T10:06:00Z",
            "run_finished",
            1,
            json!({ "status": "success" }),
        ),
    ];
    let runs = pair_runs(&entries, &[ledger_row(1)], None);
    let r = &runs[0];
    let urls = r.get("requested_urls").and_then(|v| v.as_array());
    assert!(urls.is_some(), "the run carries the requested_urls field");
    assert_eq!(urls.unwrap().len(), 0, "no fetch calls means no URLs");
}

/// The ledger merge does not overwrite the requested_urls field: a run
/// that started with enrichment keeps its URLs even when the ledger row
/// merges in finish truth.
#[test]
fn the_ledger_merge_preserves_requested_urls() {
    let entries = vec![entry(
        "2026-12-21T10:00:00Z",
        "run_started",
        1,
        json!({
            "requested_urls": ["https://docs.example.com/guide"]
        }),
    )];
    let mut ledger = ledger_row(1);
    // The ledger row carries no requested_urls — it only knows about status.
    ledger.as_object_mut().unwrap().remove("requested_urls");
    let runs = pair_runs(&entries, &[ledger], None);
    let r = &runs[0];
    let urls = r.get("requested_urls").and_then(|v| v.as_array());
    assert!(urls.is_some());
    assert_eq!(urls.unwrap().len(), 1, "the ledger merge keeps the URLs");
}

/// An orphan finish (run_finished without run_started) carries the
/// requested_urls field: even a malformed run shape exposes the field.
#[test]
fn an_orphan_finish_carries_requested_urls() {
    let entries = vec![entry(
        "2026-12-21T10:05:00Z",
        "run_finished",
        1,
        json!({
            "status": "success",
            "requested_urls": ["https://orphan.example.com/data"]
        }),
    )];
    let runs = pair_runs(&entries, &[], None);
    let r = &runs[0];
    let urls = r.get("requested_urls").and_then(|v| v.as_array());
    assert!(urls.is_some());
    assert_eq!(urls.unwrap().len(), 1, "the orphan finish carries its URLs");
}
