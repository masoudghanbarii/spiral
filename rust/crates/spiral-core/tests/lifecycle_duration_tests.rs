//! Issue #140 — the canonical run-duration fields (`total_run_s`, `queue_s`,
//! `execution_s`, `wait_s`) settle on every run record in the trace-store
//! fold, so the live view and the historical view display the same value
//! for the same run. One test per acceptance row: the three-phase sum, the
//! deterministic out-of-order clamp, the no-queued fallback, and the live
//! tick (now-based total) matching the finished-record total.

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

/// The canonical ship: queue 10:00→10:05 (300s), execution 10:05→11:00
/// (3300s), wait 11:00→11:05 (300s, the exit→finished gap) — total 3900s.
#[test]
fn the_three_phase_sum_equals_the_total() {
    let entries = vec![
        entry("2026-12-13T10:00:00Z", "queued", 1, json!({})),
        entry("2026-12-13T10:05:00Z", "run_started", 1, json!({})),
        entry(
            "2026-12-13T11:00:00Z",
            "agent_exit",
            1,
            json!({ "exit_code": 0 }),
        ),
        entry(
            "2026-12-13T11:05:00Z",
            "run_finished",
            1,
            json!({ "status": "success" }),
        ),
    ];
    let runs = pair_runs(&entries, &[ledger_row(1)], None);
    let r = &runs[0];
    eprintln!("DEBUG1: {:?}", serde_json::to_string(r).unwrap());
    assert_eq!(r.get("total_run_s").and_then(|v| v.as_f64()), Some(3900.0));
    assert_eq!(r.get("queue_s").and_then(|v| v.as_f64()), Some(300.0));
    assert_eq!(r.get("execution_s").and_then(|v| v.as_f64()), Some(3300.0));
    assert_eq!(r.get("wait_s").and_then(|v| v.as_f64()), Some(300.0));
}

/// The acceptance row that started the issue: the live fold (a `now`
/// refresh) and the historical fold return the SAME total for a finished
/// run — the number never changes with the viewing time.
#[test]
fn a_finished_run_reads_the_same_total_in_both_views() {
    let entries = vec![
        entry("2026-12-13T10:00:00Z", "queued", 1, json!({})),
        entry("2026-12-13T10:05:00Z", "run_started", 1, json!({})),
        entry(
            "2026-12-13T11:00:00Z",
            "agent_exit",
            1,
            json!({ "exit_code": 0 }),
        ),
        entry(
            "2026-12-13T11:05:00Z",
            "run_finished",
            1,
            json!({ "status": "success" }),
        ),
    ];
    // 1797160000 ≈ 2026-12-13T13:46:40Z — far past the run's finish.
    let live = pair_runs(&entries, &[ledger_row(1)], Some(1797160000.0));
    let historical = pair_runs(&entries, &[ledger_row(1)], None);
    let live_total = live[0].get("total_run_s").cloned().unwrap();
    let hist_total = historical[0].get("total_run_s").cloned().unwrap();
    assert_eq!(live_total, hist_total);
    assert_eq!(live_total.as_f64(), Some(3900.0));
}

/// An in-flight run's total ticks server-side from the same stamps:
/// queue 10:00→10:05 (300s), execution 10:05→10:20 (900s), total 1200s —
/// the deterministic partition the live view displays.
#[test]
fn an_in_flight_run_ticks_the_same_partition() {
    // 1797157200 = 2026-12-13T10:20:00Z.
    let now = 1797157200.0;
    let entries = vec![
        entry("2026-12-13T10:00:00Z", "queued", 1, json!({})),
        entry("2026-12-13T10:05:00Z", "run_started", 1, json!({})),
    ];
    let runs = pair_runs(&entries, &[ledger_row(1)], Some(now));
    let r = &runs[0];
    eprintln!("DEBUG: {:?}", serde_json::to_string(r).unwrap());
    assert_eq!(r.get("total_run_s").and_then(|v| v.as_f64()), Some(1200.0));
    assert_eq!(r.get("queue_s").and_then(|v| v.as_f64()), Some(300.0));
    assert_eq!(r.get("execution_s").and_then(|v| v.as_f64()), Some(900.0));
    assert_eq!(r.get("wait_s").and_then(|v| v.as_f64()), Some(0.0));
}

/// Deterministic overlap (the issue's pitfall 2): every timestamp equal —
/// zero-length segments, zero-length phases, never negative, never a
/// different number between two folds of the same spans.
#[test]
fn overlapping_stamps_yield_a_deterministic_zero_duration() {
    let entries = vec![
        entry("2026-12-13T10:00:00Z", "queued", 1, json!({})),
        entry("2026-12-13T10:00:00Z", "run_started", 1, json!({})),
        entry(
            "2026-12-13T10:00:00Z",
            "agent_exit",
            1,
            json!({ "exit_code": 0 }),
        ),
        entry(
            "2026-12-13T10:00:00Z",
            "run_finished",
            1,
            json!({ "status": "success" }),
        ),
    ];
    let first = pair_runs(&entries, &[ledger_row(1)], None);
    let second = pair_runs(&entries, &[ledger_row(1)], None);
    let r = &first[0];
    assert_eq!(r.get("total_run_s").and_then(|v| v.as_f64()), Some(0.0));
    assert_eq!(r.get("queue_s").and_then(|v| v.as_f64()), Some(0.0));
    assert_eq!(r.get("execution_s").and_then(|v| v.as_f64()), Some(0.0));
    assert_eq!(r.get("wait_s").and_then(|v| v.as_f64()), Some(0.0));
    assert_eq!(
        first[0].get("total_run_s").cloned().unwrap(),
        second[0].get("total_run_s").cloned().unwrap()
    );
}

/// A ledger-only run (no queued stamp in the visible window) reports no
/// `total_run_s` (the view falls back to the ledger's own duration) — the
/// honest null beats an invented number.
#[test]
fn a_ledger_only_run_keeps_the_honest_null() {
    let runs = pair_runs(&[], &[ledger_row(1)], None);
    let r = &runs[0];
    assert!(r.get("total_run_s").and_then(|v| v.as_f64()).is_none());
    assert_eq!(
        r.get("queue_s").cloned().unwrap_or(serde_json::json!(1.0)),
        serde_json::Value::Null
    );
}
