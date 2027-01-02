//! Issue #216 - the progress-query regression tests over the run state
//! fold (`lifecycle::pair_runs` and the `parse_logs` pipeline that feeds
//! it). One test per known pitfall:
//!
//!   1. the full in-order trail folds into **one** complete snapshot;
//!   2. sources ingested out of **stamp** order still fold by stamp
//!      (the query pipeline sorts, the fold never follows arrival order);
//!   3. a partially ingested trail reports the **honest partial** state
//!      (in-flight, flagged) - never an invented finish;
//!   4. entries for a run this fold never opened **never attach** to an
//!      open run of another id (the finish stays an orphan record);
//!   5. byte-identical duplicate lines ingest **once** per source and the
//!      fold is **deterministic** - two folds of the same window agree;
//!   6. the same lines arriving from **two sources** still fold into one
//!      run record - the queued claim is never taken twice.

use serde_json::{json, Value};
use spiral_core::lifecycle::{pair_runs, parse_log_line, parse_logs};

/// The epoch second of an ISO stamp (the fold's scalar ts).
fn epoch(iso: &str) -> f64 {
    parse_log_line(&json!({ "kind": "x", "ts": iso }).to_string())
        .expect("the stamp parses")
        .get("ts_epoch")
        .and_then(Value::as_f64)
        .expect("ts_epoch is a number")
}

/// One daemon-log entry: the minimal fields the fold reads plus extras.
fn entry(
    ts: &str,
    kind: &str,
    repo: &str,
    issue: u64,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut e = json!({ "kind": kind, "ts": ts, "repo": repo, "issue": issue });
    if let (Some(base), Some(extra)) = (e.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            base.insert(k.clone(), v.clone());
        }
    }
    e
}

/// The full trail of one run, five lines in stamp order - the shape the
/// sorted window feeds the fold. The daemon logs the event seen before
/// it enqueues, so the delivery-id pairing is chronological.
fn full_trail() -> Vec<serde_json::Value> {
    vec![
        entry(
            "2026-12-13T09:59:00Z",
            "event_seen",
            "octo/spiral",
            41,
            json!({ "delivery": "d-1" }),
        ),
        entry(
            "2026-12-13T10:00:00Z",
            "queued",
            "octo/spiral",
            41,
            json!({ "queue_size": 3, "delivery": "d-1" }),
        ),
        entry(
            "2026-12-13T10:05:00Z",
            "run_started",
            "octo/spiral",
            41,
            json!({ "run_id": 1, "event": "issues", "action": "opened" }),
        ),
        // agent_exit carries NO run_id (the daemon's shape): it attaches
        // by repo+issue to the newest open run.
        entry(
            "2026-12-13T11:00:00Z",
            "agent_exit",
            "octo/spiral",
            41,
            json!({ "exit_code": 0 }),
        ),
        entry(
            "2026-12-13T11:05:00Z",
            "run_finished",
            "octo/spiral",
            41,
            json!({ "run_id": 1, "status": "success" }),
        ),
    ]
}

/// 1. The canonical chronological trail folds into ONE complete progress
///    snapshot: the seen→queued pairing (by delivery id), the queue
///    position, the exit headline and the finish all on a single closed
///    record - and a clean finish is never flagged nor ticked.
#[test]
fn a_full_in_order_trail_folds_into_one_progress_snapshot() {
    let runs = pair_runs(&full_trail(), &[], None);
    assert_eq!(runs.len(), 1, "five entries, one run: {:?}", runs);
    let r = &runs[0];
    assert_eq!(r["run_id"], json!(1));
    assert_eq!(r["repo"], json!("octo/spiral"));
    assert_eq!(r["issue"], json!(41));
    assert_eq!(r["seen_ts"].as_f64(), Some(epoch("2026-12-13T09:59:00Z")));
    assert_eq!(r["queued_ts"].as_f64(), Some(epoch("2026-12-13T10:00:00Z")));
    assert_eq!(r["queue_position"], json!(3));
    assert_eq!(r["delivery"], json!("d-1"));
    assert_eq!(r["exit_code"], json!(0));
    assert_eq!(r["exits"].as_array().map(Vec::len), Some(1));
    assert_eq!(r["status"], json!("success"));
    assert_eq!(r["in_flight"], json!(false));
    assert_eq!(r["flagged"], Value::Null, "a clean run is never flagged");
    assert_eq!(r["elapsed_s"], Value::Null, "a finished run needs no tick");
}

/// 2. Out-of-order sources (issue #216's pitfall 2): the same trail
///    ingested from two sources whose lines arrive reverse-shuffled still
///    folds by stamp - the fold snapshots are identical to the in-order
///    fold, byte for byte.
#[test]
fn out_of_order_sources_still_fold_by_stamp_not_by_arrival() {
    let ordered = parse_logs(&[lines(&full_trail())], 0).0;
    let ordered_runs = pair_runs(&ordered, &[], None);

    // Source A carries the trail in reverse; source B carries the two
    // bookend lines in yet another order. Arrival order ≠ stamp order.
    let mut shuffled = full_trail();
    shuffled.reverse();
    // Swap two entries so the reversal is not the only permuted shape.
    shuffled.swap(1, 3);
    let sources = vec![lines(&shuffled[..2]), lines(&shuffled[2..])];
    let shuffled_entries = parse_logs(&sources, 0).0;
    let shuffled_runs = pair_runs(&shuffled_entries, &[], None);

    assert_eq!(shuffled_entries.len(), ordered.len(), "every line survives");
    assert_eq!(
        serde_json::to_string(&shuffled_runs).unwrap(),
        serde_json::to_string(&ordered_runs).unwrap(),
        "the snapshot never depends on arrival order"
    );
    let r = &ordered_runs[0];
    assert_eq!(r["status"], json!("success"));
    assert_eq!(r["exit_code"], json!(0));
}

/// 3. A partially ingested trail reports the honest partial state:
///    queued+started stays in-flight and ticks from `now`; started+exited
///    without a finish is flagged `exited_not_recorded`, in_flight false;
///    neither ever invents a status.
#[test]
fn a_partially_ingested_trail_reports_the_honest_partial_state() {
    let now = epoch("2026-12-13T10:20:00Z");
    let queued = pair_runs(
        &[
            entry(
                "2026-12-13T10:00:00Z",
                "queued",
                "octo/spiral",
                41,
                json!({ "run_id": 1 }),
            ),
            entry(
                "2026-12-13T10:05:00Z",
                "run_started",
                "octo/spiral",
                41,
                json!({ "run_id": 1 }),
            ),
        ],
        &[],
        Some(now),
    );
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["status"], Value::Null, "no invented finish");
    assert_eq!(queued[0]["in_flight"], json!(true));
    assert_eq!(queued[0]["exit_code"], Value::Null);
    // The live tick: 10:05 start → the `now` 10:20 query.
    assert_eq!(queued[0]["elapsed_s"].as_f64(), Some(900.0));

    let exited = pair_runs(
        &[
            entry(
                "2026-12-13T10:05:00Z",
                "run_started",
                "octo/spiral",
                41,
                json!({ "run_id": 2 }),
            ),
            entry(
                "2026-12-13T11:00:00Z",
                "agent_exit",
                "octo/spiral",
                41,
                json!({ "exit_code": 3 }),
            ),
        ],
        &[],
        None,
    );
    assert_eq!(exited.len(), 1);
    assert_eq!(
        exited[0]["status"],
        Value::Null,
        "the finish never invents itself"
    );
    assert_eq!(exited[0]["flagged"], json!("exited_not_recorded"));
    assert_eq!(exited[0]["in_flight"], json!(false));
    assert_eq!(exited[0]["exit_code"], json!(3));
}

/// 4. Entries for a run the fold never opened never attach to an open
///    run of another id: the unknown finish stays an ORPHAN record (the
///    truth is recorded, not dropped, and never merged into the live
///    run), and the unknown retry is dropped without a panic.
#[test]
fn entries_for_an_unknown_run_never_attach_to_the_open_run() {
    let entries = vec![
        entry(
            "2026-12-13T10:00:00Z",
            "queued",
            "octo/spiral",
            41,
            json!({ "run_id": 1 }),
        ),
        entry(
            "2026-12-13T10:05:00Z",
            "run_started",
            "octo/spiral",
            41,
            json!({ "run_id": 1 }),
        ),
        entry(
            "2026-12-13T10:50:00Z",
            "model_retry",
            "octo/spiral",
            41,
            json!({ "run_id": 99, "model": "m", "exit_code": 7 }),
        ),
        entry(
            "2026-12-13T11:05:00Z",
            "run_finished",
            "octo/spiral",
            41,
            json!({ "run_id": 99, "status": "success" }),
        ),
    ];
    let runs = pair_runs(&entries, &[], None);
    assert_eq!(
        runs.len(),
        2,
        "the live run + the orphan finish: {:?}",
        runs
    );
    let live = runs
        .iter()
        .find(|r| r["run_id"] == json!(1))
        .expect("the live run stays in the snapshot");
    assert_eq!(
        live["status"],
        Value::Null,
        "the other run's finish never closes it"
    );
    assert_eq!(live["in_flight"], json!(true));
    assert_eq!(
        live["model_retries"].as_array().map(Vec::len),
        Some(0) // run 1's record carries the empty retry list, never run 99's
    );
    let orphan = runs
        .iter()
        .find(|r| r["run_id"] == json!(99))
        .expect("the unknown finish is recorded as an orphan record, never dropped");
    assert_eq!(orphan["status"], json!("success"));
    assert_eq!(
        orphan["started_ts"],
        Value::Null,
        "an orphan never invents a start"
    );
}

/// 5. Byte-identical duplicate lines (a retried window re-reads the same
///    log) ingest ONCE per source, and the fold is deterministic -
///    folding the deduped entries gives the same snapshot both times.
#[test]
fn duplicate_lines_ingest_once_and_the_fold_is_deterministic() {
    let text = lines(&full_trail());
    let with_duplicates = format!("{text}\n{text}");
    let (entries_once, errors_once, _) = parse_logs(std::slice::from_ref(&text), 0);
    let (entries_twice, errors_twice, _) = parse_logs(&[with_duplicates], 0);
    assert_eq!(errors_once, 0);
    assert_eq!(errors_twice, 0);
    assert_eq!(
        entries_twice.len(),
        entries_once.len(),
        "a byte-identical re-read never doubles the entries"
    );
    assert_eq!(entries_twice.len(), full_trail().len());

    let first = pair_runs(&entries_once, &[], None);
    let second = pair_runs(&entries_once, &[], None);
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap(),
        "two folds of the same window agree"
    );
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["status"], json!("success"));
}

/// 6. The same lines arriving from two sources (issue #216's pitfall 3):
///    a duplicated seen/queued prefix is claimed once, so the fold still
///    yields exactly ONE run record with the pairing intact - never two.
#[test]
fn cross_source_repeated_lines_still_fold_into_one_run_record() {
    let trail = full_trail();
    // Source A carries the full trail; source B re-delivers its seen and
    // queued lines (the pairing prefix it also ingested) - the shape a
    // retried window or an overlapping re-read produces. The start line
    // is deliberately not re-delivered: the fold's own identity rule is
    // one record per opened run, and the pitfall here is the queue/seen
    // pairing being taken twice.
    let source_a = &trail;
    let source_b = &trail[..2];
    let (deduped, _, _) = parse_logs(&[lines(source_a), lines(source_b)], 0);

    // The fold sees the prefix twice (its per-source dedup is by source),
    // but the run claims one queued row, and the duplicated rows never
    // open a second run record nor unset the pairing.
    let runs = pair_runs(&deduped, &[], None);
    assert_eq!(runs.len(), 1, "two sources, one run record: {:?}", runs);
    assert_eq!(runs[0]["run_id"], json!(1));
    assert_eq!(runs[0]["status"], json!("success"));
    assert_eq!(runs[0]["exit_code"], json!(0));
    assert_eq!(
        runs[0]["queued_ts"].as_f64(),
        Some(epoch("2026-12-13T10:00:00Z")),
        "the pairing survives the duplicated prefix"
    );
    assert_eq!(
        runs[0]["seen_ts"].as_f64(),
        Some(epoch("2026-12-13T09:59:00Z"))
    );
}

/// 7. The invocation tuning (issue #213): an `agent_exit` line whose log
///    record carries the step's resolved effort and advisor folds that
///    pair into the run's exits record - and an untuned exit folds the
///    same record with neither value (nulls, the dashboard's omission
///    convention for per-attempt records).
#[test]
fn the_agent_exit_folds_the_step_tuning_into_the_exit_record() {
    let tuned = pair_runs(
        &[
            entry(
                "2026-12-13T10:05:00Z",
                "run_started",
                "octo/spiral",
                41,
                json!({ "run_id": 1, "event": "issues", "action": "opened" }),
            ),
            entry(
                "2026-12-13T11:00:00Z",
                "agent_exit",
                "octo/spiral",
                41,
                json!({
                    "exit_code": 0,
                    "effort": "medium",
                    "requested_effort": "high",
                    "advisor": "advisor/base",
                }),
            ),
        ],
        &[],
        None,
    );
    assert_eq!(tuned.len(), 1, "one run: {:?}", tuned);
    let exits = tuned[0]["exits"].as_array().expect("the exits list");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["effort"], json!("medium"));
    assert_eq!(exits[0]["advisor"], json!("advisor/base"));
    assert_eq!(exits[0]["requested_effort"], json!("high"));
    assert_eq!(
        exits[0]["exit_code"],
        json!(0),
        "the exit rides beside them"
    );

    // An invocation with neither (the harness default) folds the record
    // with the nulls - present keys, absent values.
    let plain = pair_runs(
        &[
            entry(
                "2026-12-13T10:05:00Z",
                "run_started",
                "octo/spiral",
                41,
                json!({ "run_id": 1, "event": "issues", "action": "opened" }),
            ),
            entry(
                "2026-12-13T11:00:00Z",
                "agent_exit",
                "octo/spiral",
                41,
                json!({ "exit_code": 0 }),
            ),
        ],
        &[],
        None,
    );
    let exits = plain[0]["exits"].as_array().expect("the exits list");
    assert_eq!(exits[0]["effort"], Value::Null);
    assert!(exits[0].get("requested_effort").is_none());
    assert_eq!(exits[0]["advisor"], Value::Null);
}

/// 8. The run finish (issue #213) backfills the headline with the
///    producing step's resolved pair - the model and session's shape:
///    the keys exist when the finish names the pair, and are absent
///    (never invented) when it does not.
#[test]
fn the_run_finish_backfills_the_resolved_tuning_headline() {
    let tuned = pair_runs(
        &[
            entry(
                "2026-12-13T10:05:00Z",
                "run_started",
                "octo/spiral",
                41,
                json!({ "run_id": 1, "event": "issues", "action": "opened" }),
            ),
            entry(
                "2026-12-13T11:00:00Z",
                "agent_exit",
                "octo/spiral",
                41,
                json!({
                    "exit_code": 0,
                    "effort": "low",
                    "advisor": "advisor/base",
                }),
            ),
            entry(
                "2026-12-13T11:05:00Z",
                "run_finished",
                "octo/spiral",
                41,
                json!({
                    "run_id": 1,
                    "status": "success",
                    "effort": "low",
                    "advisor": "advisor/base",
                }),
            ),
        ],
        &[],
        None,
    );
    assert_eq!(tuned.len(), 1);
    assert_eq!(tuned[0]["status"], json!("success"));
    assert_eq!(
        tuned[0]["effort"],
        json!("low"),
        "the headline names the level"
    );
    assert_eq!(
        tuned[0]["advisor"],
        json!("advisor/base"),
        "the headline names the advisor"
    );

    // A finish that names neither (the harness-default invocation)
    // backfills nothing: the headline keys stay absent, never nulls
    // dressed as values.
    let plain = pair_runs(&full_trail(), &[], None);
    assert_eq!(plain[0]["status"], json!("success"));
    assert_eq!(
        plain[0].get("effort"),
        None,
        "no headline effort without a tuned step"
    );
    assert_eq!(
        plain[0].get("advisor"),
        None,
        "no headline advisor without a tuned step"
    );
}

// ---------------------------------------------------------------- helpers

/// One JSONL text out of entries, in the given order.
fn lines(entries: &[serde_json::Value]) -> String {
    entries
        .iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}
