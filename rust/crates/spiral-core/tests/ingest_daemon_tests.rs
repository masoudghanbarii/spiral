//! Acceptance tests for the daemon-record conversion (issue #13,
//! ADR-0001 F3): field routing, stage mapping, UTC normalisation,
//! redaction, and the ledger-row conversion. Pure: only inline fixture
//! strings, the file system is never touched.

use serde_json::{json, Value};
use spiral_core::ingest_daemon::{daemon_line_to_span, ledger_run_to_span, DAEMON_SOURCE};
use spiral_core::runner::MODEL_SOURCE_FACTORY_CHAIN;
use spiral_core::span::{span_id, ItemRef, SpanError, Stage};
use spiral_core::state::{fold, ItemState};

const FACTORY: &str = "unversioned";

fn line(json_like: Value) -> String {
    serde_json::to_string(&json_like).expect("fixture serialises")
}

fn convert(json_like: Value) -> Result<Option<spiral_core::span::Span>, SpanError> {
    daemon_line_to_span(&line(json_like), FACTORY)
}

// ---------------------------------------------------------------------------
// field routing: run_started
// ---------------------------------------------------------------------------

#[test]
fn run_started_becomes_a_build_span_with_item_run_and_source() {
    let span = convert(json!({
        "ts": "2026-12-08T22:10:01+00:00",
        "kind": "run_started",
        "run_id": 11,
        "repo": "masoudghanbarii/spiral",
        "issue": 13,
        "event": "issues",
        "action": "opened",
        "models": ["ollama-cloud/glm-5.3-flash:cloud"],
    }))
    .expect("a well-formed run_started record converts")
    .expect("it is not blank");

    assert_eq!(
        span.item,
        Some(ItemRef::parse("masoudghanbarii/spiral#13").unwrap())
    );
    assert_eq!(span.run, Some(11));
    assert_eq!(span.stage, Stage::Build);
    assert_eq!(span.kind, "run_started");
    assert_eq!(span.source, DAEMON_SOURCE);
    assert_eq!(span.source, "daemon");
    assert_eq!(span.factory, FACTORY);
    // `ts` normalised to UTC with a `Z` suffix, digits kept exactly.
    assert_eq!(span.ts, "2026-12-08T22:10:01Z");
    // Routed fields left attrs; everything else stayed, in record order.
    // The model snapshot (issue #256) rides beside the chain, derived the
    // same way the runner derives it: the resolved first-attempt entry and
    // its source.
    let keys: Vec<&String> = span.attrs.keys().collect();
    assert_eq!(
        keys,
        vec!["event", "action", "models", "model", "model_source"]
    );
    assert_eq!(
        span.attrs.get("event").and_then(Value::as_str),
        Some("issues")
    );
    assert_eq!(
        span.attrs.get("action").and_then(Value::as_str),
        Some("opened")
    );
    assert_eq!(
        span.attrs.get("model").and_then(Value::as_str),
        Some("ollama-cloud/glm-5.3-flash:cloud")
    );
    assert_eq!(
        span.attrs.get("model_source").and_then(Value::as_str),
        Some(MODEL_SOURCE_FACTORY_CHAIN)
    );
    // The span is valid against the span schema as written.
    span.validate().expect("converted span passes validation");
}

#[test]
fn id_is_the_fnv_of_the_daemon_source_and_raw_line() {
    let raw = r#"{"ts":"2026-12-08T22:10:01+00:00","kind":"run_started","repo":"masoudghanbarii/spiral","issue":13,"run_id":11}"#;
    let span = daemon_line_to_span(raw, FACTORY)
        .expect("converts")
        .expect("not blank");
    assert_eq!(span.id, span_id("daemon", raw));
}

// ---------------------------------------------------------------------------
// intake stages and unknown kinds
// ---------------------------------------------------------------------------

#[test]
fn smee_stream_open_has_null_item_and_no_url_in_attrs() {
    let span = convert(json!({
        "ts": "2026-12-08T22:10:01+00:00",
        "kind": "smee_stream_open",
        "url": "https://smee.io/HZvkDPDg9cz1oxxs",
        "pid": 7671,
    }))
    .expect("converts")
    .expect("not blank");

    assert_eq!(span.item, None);
    assert_eq!(span.run, None);
    assert_eq!(span.stage, Stage::Intake);
    assert!(span.attrs.get("url").is_none());
    assert_eq!(span.attrs.get("pid").and_then(Value::as_i64), Some(7671));
}

#[test]
fn unknown_kind_is_an_intake_span_that_loses_nothing_but_redacted_keys() {
    let span = convert(json!({
        "ts": "2026-12-08T22:10:01+00:00",
        "kind": "brand_new_kind_from_a_future_daemon",
        "delivery": "20bc375e-f355",
        "detail": {"url": "https://hook.example", "secret": "s3cret", "keep": 1},
        "token": "t0ken",
        "hook_secret": "h00k",
        "nested_list": [{"secret": "deep", "note": "stays"}],
    }))
    .expect("converts")
    .expect("not blank");

    assert_eq!(span.stage, Stage::Intake);
    assert_eq!(span.kind, "brand_new_kind_from_a_future_daemon");
    // Unredacted fields survive at any depth; redacted keys are gone.
    assert_eq!(
        span.attrs.get("delivery").and_then(Value::as_str),
        Some("20bc375e-f355")
    );
    let detail = span.attrs.get("detail").expect("detail stayed");
    assert_eq!(detail.get("keep").and_then(Value::as_i64), Some(1));
    assert!(detail.get("url").is_none());
    assert!(detail.get("secret").is_none());
    assert!(span.attrs.get("token").is_none());
    assert!(span.attrs.get("hook_secret").is_none());
    let list = span
        .attrs
        .get("nested_list")
        .and_then(Value::as_array)
        .unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].get("secret").is_none());
    assert_eq!(list[0].get("note").and_then(Value::as_str), Some("stays"));
}

#[test]
fn all_build_kinds_map_to_build_and_everything_else_to_intake() {
    for kind in [
        "run_started",
        "model_retry",
        "agent_exit",
        "run_finished",
        "run_elapsed_warning",
        // The in-run discrete-action record (issue #151): a build-stage
        // event like the run lifecycle kinds — it is emitted inside a run.
        "action_failed",
    ] {
        let span = convert(json!({"ts": "2026-12-08T22:10:01+00:00", "kind": kind}))
            .expect("converts")
            .expect("not blank");
        assert_eq!(span.stage, Stage::Build, "{kind} is a build record");
    }
    for kind in [
        "started",
        "queued",
        "event_seen",
        "smee_ready",
        "smee_stream_error",
        "totally_unknown",
    ] {
        let span = convert(json!({"ts": "2026-12-08T22:10:01+00:00", "kind": kind}))
            .expect("converts")
            .expect("not blank");
        assert_eq!(span.stage, Stage::Intake, "{kind} is an intake record");
    }
}

// ---------------------------------------------------------------------------
// in-run action records (issue #151)
// ---------------------------------------------------------------------------

/// One `action_failed` daemon record: the run log line for a discrete
/// agent action that failed — a file edit whose patch did not apply. No
/// exit code exists for a file edit: the status in the record is the
/// authoritative outcome, and ingest must keep it verbatim, never
/// overwrite or infer it.
#[test]
fn a_failed_file_edit_line_keeps_its_explicit_status_and_becomes_a_build_span() {
    let span = convert(json!({
        "ts": "2026-12-13T10:30:00+00:00",
        "kind": "action_failed",
        "repo": "masoudghanbarii/spiral",
        "issue": 151,
        "run_id": 11,
        "action": "file_edit",
        "target": "rust/crates/spiral-core/src/state.rs",
        "status": "failed",
        "reason": "patch does not apply",
    }))
    .expect("converts")
    .expect("not blank");

    assert_eq!(span.kind, "action_failed");
    assert_eq!(
        span.stage,
        Stage::Build,
        "an in-run action is a build record"
    );
    assert_eq!(
        span.item,
        Some(ItemRef::parse("masoudghanbarii/spiral#151").unwrap())
    );
    assert_eq!(span.run, Some(11));
    // The recorded status is the only outcome: present, authoritative,
    // never inferred from an exit code (there is none).
    assert_eq!(
        span.attrs.get("status").and_then(Value::as_str),
        Some("failed")
    );
    assert_eq!(
        span.attrs.get("action").and_then(Value::as_str),
        Some("file_edit")
    );
    assert_eq!(
        span.attrs.get("target").and_then(Value::as_str),
        Some("rust/crates/spiral-core/src/state.rs")
    );
    assert_eq!(
        span.attrs.get("reason").and_then(Value::as_str),
        Some("patch does not apply")
    );
}

/// The criterion-5 regression (issue #151): a tool call that returns an
/// error in its `status` field with no exit code. The span records the
/// failed status, and the item fold's state reflects the failure — the
/// daemon log path carries the failure through to the work item, not
/// just to the stream.
#[test]
fn a_failed_tool_call_without_an_exit_code_records_failure_and_fails_the_item() {
    let record = json!({
        "ts": "2026-12-13T10:31:00+00:00",
        "kind": "action_failed",
        "repo": "masoudghanbarii/spiral",
        "issue": 151,
        "run_id": 11,
        "action": "tool_call",
        "target": "verifier:pr-90",
        "status": "failed",
        "reason": "tool returned an error",
    });
    let span = convert(record).expect("converts").expect("not blank");
    assert_eq!(span.kind, "action_failed");
    assert_eq!(
        span.attrs.get("status").and_then(Value::as_str),
        Some("failed"),
        "the span records the failed status it was given"
    );
    // The same story folded into the work item — the run started, the
    // tool call inside it failed with no exit code anywhere: the failure
    // lands on the item's state, not just in the stream.
    let started = convert(json!({
        "ts": "2026-12-13T10:00:00+00:00",
        "kind": "run_started",
        "repo": "masoudghanbarii/spiral",
        "issue": 151,
        "run_id": 11,
    }))
    .expect("converts")
    .expect("not blank");
    let view = fold(&[started, span]);
    assert_eq!(view.state, Some(ItemState::Failed));
    assert_eq!(view.action_failures, 1);
}

// ---------------------------------------------------------------------------
// lossless leftovers
// ---------------------------------------------------------------------------

#[test]
fn a_lone_repo_stays_in_attrs_when_no_item_can_be_built() {
    let span = convert(json!({
        "ts": "2026-12-08T22:10:01+00:00",
        "kind": "event_seen",
        "repo": "masoudghanbarii/spiral",
        "event": "star",
    }))
    .expect("converts")
    .expect("not blank");
    assert_eq!(span.item, None);
    assert!(
        span.attrs.get("repo").is_some(),
        "repo was not consumed, so it stays"
    );
    assert!(span.attrs.get("event").is_some());
}

#[test]
fn an_unusable_run_id_stays_in_attrs() {
    let span = convert(json!({
        "ts": "2026-12-08T22:10:01+00:00",
        "kind": "run_started",
        "repo": "masoudghanbarii/spiral",
        "issue": 13,
        "run_id": "not-a-number",
    }))
    .expect("converts")
    .expect("not blank");
    // item still builds: repo + issue were routed, run_id was not.
    assert_eq!(
        span.item,
        Some(ItemRef::parse("masoudghanbarii/spiral#13").unwrap())
    );
    assert_eq!(span.run, None);
    assert_eq!(
        span.attrs.get("run_id").and_then(Value::as_str),
        Some("not-a-number")
    );
}

#[test]
fn a_numeric_string_run_id_becomes_the_run() {
    let span = convert(json!({
        "ts": "2026-12-08T22:10:01+00:00",
        "kind": "run_finished",
        "repo": "masoudghanbarii/spiral",
        "issue": 13,
        "run_id": "12",
    }))
    .expect("converts")
    .expect("not blank");
    assert_eq!(span.run, Some(12));
}

#[test]
fn a_malformed_repo_issue_pair_is_a_bad_item_error() {
    let err = convert(json!({
        "ts": "2026-12-08T22:10:01+00:00",
        "kind": "run_started",
        "repo": "no-slash-here",
        "issue": 13,
    }))
    .expect_err("a repo without '/' cannot build an item ref");
    match err {
        SpanError::BadItem { text, .. } => assert_eq!(text, "no-slash-here#13"),
        other => panic!("expected BadItem, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// timestamps
// ---------------------------------------------------------------------------

#[test]
fn epoch_number_ts_normalises_to_utc_z() {
    // Mirrors a real ledger row: {"ts": "2026-12-08T22:44:35+00:00",
    // "ts_epoch": 1796769875.7210948}.
    let span = convert(json!({
        "ts": 1796769875.7210948,
        "kind": "queued",
    }))
    .expect("converts")
    .expect("not blank");
    assert_eq!(span.ts, "2026-12-08T22:44:35.7210948Z");
    assert_eq!(span.ts_key().map(|k| k.0), Some(2026));
}

#[test]
fn a_non_utc_offset_ts_is_shifted_to_utc() {
    let span = convert(json!({
        "ts": "2026-12-08T23:44:35+01:00",
        "kind": "queued",
    }))
    .expect("converts")
    .expect("not blank");
    assert_eq!(span.ts, "2026-12-08T22:44:35Z");
}

#[test]
fn a_fractional_plus_offset_ts_round_trips_exactly() {
    let span = convert(json!({
        "ts": "2026-12-08T22:44:35.25-00:00",
        "kind": "queued",
    }))
    .expect("converts")
    .expect("not blank");
    assert_eq!(span.ts, "2026-12-08T22:44:35.25Z");
}

#[test]
fn missing_and_unusable_ts_are_typed_errors() {
    let err = convert(json!({"kind": "queued"})).expect_err("no ts at all");
    match err {
        SpanError::BadTs { text, reason } => {
            assert_eq!(text, "(missing)");
            assert!(reason.contains("no ts"), "{reason}");
        }
        other => panic!("expected BadTs, got {other:?}"),
    }
    let err = convert(json!({"ts": "garbage", "kind": "queued"})).expect_err("garbage ts");
    match err {
        SpanError::BadTs { text, .. } => assert_eq!(text, "\"garbage\""),
        other => panic!("expected BadTs, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// malformed lines
// ---------------------------------------------------------------------------

#[test]
fn a_blank_line_is_ok_none() {
    for raw in ["", "   ", "\t"] {
        let converted = daemon_line_to_span(raw, FACTORY).expect("blank lines are not errors");
        assert_eq!(converted, None, "{raw:?} is padding, not a record");
    }
}

#[test]
fn non_json_and_kindless_records_are_errors() {
    let err = daemon_line_to_span("this is not json", FACTORY).expect_err("not JSON");
    assert!(matches!(err, SpanError::Line(_)));

    let err = daemon_line_to_span("[1, 2, 3]", FACTORY).expect_err("not an object");
    assert!(matches!(err, SpanError::Line(_)));

    let err = convert(json!({"ts": "2026-12-08T22:10:01+00:00"})).expect_err("no kind field");
    assert!(matches!(err, SpanError::Line(_)));

    let err =
        convert(json!({"ts": "2026-12-08T22:10:01+00:00", "kind": null})).expect_err("null kind");
    assert!(matches!(err, SpanError::Line(_)));
}

// ---------------------------------------------------------------------------
// ledger rows
// ---------------------------------------------------------------------------

#[test]
fn a_ledger_row_becomes_a_build_span_with_kind_ledger_run() {
    let row = json!({
        "run_id": 1,
        "repo": "masoudghanbarii/NyxProtocol",
        "issue": 24,
        "ts": "2026-12-08T22:44:35+00:00",
        "ts_epoch": 1796769875.7210948,
        "event": "issues",
        "action": "labeled",
        "status": "success",
    });
    let span = ledger_run_to_span(&row, FACTORY).expect("a well-timestamped row converts");

    assert_eq!(span.kind, "ledger_run");
    assert_eq!(span.stage, Stage::Build);
    assert_eq!(span.source, "daemon");
    assert_eq!(
        span.item,
        Some(ItemRef::parse("masoudghanbarii/NyxProtocol#24").unwrap())
    );
    assert_eq!(span.run, Some(1));
    // ts_epoch won the timestamp race; the raw ts spelling stays in attrs.
    assert_eq!(span.ts, "2026-12-08T22:44:35.7210948Z");
    assert_eq!(
        span.attrs.get("ts").and_then(Value::as_str),
        Some("2026-12-08T22:44:35+00:00")
    );
    assert_eq!(
        span.attrs.get("status").and_then(Value::as_str),
        Some("success")
    );
    span.validate().expect("ledger span passes validation");
}

#[test]
fn the_ledger_id_is_derived_from_the_canonical_json_of_the_row() {
    let row = json!({
        "run_id": 1,
        "repo": "masoudghanbarii/NyxProtocol",
        "issue": 24,
        "ts": "2026-12-08T22:44:35+00:00",
        "status": "success",
    });
    let span = ledger_run_to_span(&row, FACTORY).expect("converts");
    // Canonical JSON sorts the keys: issue, repo, run_id, status, ts.
    let canonical = r#"{"issue":24,"repo":"masoudghanbarii/NyxProtocol","run_id":1,"status":"success","ts":"2026-12-08T22:44:35+00:00"}"#;
    assert_eq!(span.id, span_id("daemon", canonical));
    // Key order in the row must not change the id.
    let reordered = json!({
        "ts": "2026-12-08T22:44:35+00:00",
        "status": "success",
        "run_id": 1,
        "repo": "masoudghanbarii/NyxProtocol",
        "issue": 24,
    });
    let other = ledger_run_to_span(&reordered, FACTORY).expect("converts");
    assert_eq!(span.id, other.id, "canonicalisation is order-independent");
}

#[test]
fn a_ledger_row_without_a_usable_timestamp_is_none() {
    let no_ts = json!({"run_id": 2, "repo": "masoudghanbarii/NyxProtocol", "issue": 24});
    assert_eq!(ledger_run_to_span(&no_ts, FACTORY), None);

    let bad_ts = json!({"run_id": 2, "ts": "not-a-timestamp"});
    assert_eq!(ledger_run_to_span(&bad_ts, FACTORY), None);

    let bad_epoch = json!({"run_id": 2, "ts_epoch": true});
    assert_eq!(ledger_run_to_span(&bad_epoch, FACTORY), None);
}

#[test]
fn a_non_object_ledger_row_is_none() {
    assert_eq!(ledger_run_to_span(&json!(42), FACTORY), None);
    assert_eq!(ledger_run_to_span(&json!("row"), FACTORY), None);
    assert_eq!(ledger_run_to_span(&Value::Null, FACTORY), None);
}

#[test]
fn redacted_keys_never_reach_the_ledger_attrs() {
    let row = json!({
        "run_id": 3,
        "repo": "masoudghanbarii/NyxProtocol",
        "issue": 24,
        "ts": "2026-12-08T22:44:35+00:00",
        "log": "/Users/hmac/repositories/issue-agent/logs/r.log",
        "hook": {"token": "secret", "url": "https://smee.io/x", "keep": true},
    });
    let span = ledger_run_to_span(&row, FACTORY).expect("converts");
    assert!(span
        .attrs
        .get("hook")
        .and_then(|h| h.get("token"))
        .is_none());
    assert!(span.attrs.get("hook").and_then(|h| h.get("url")).is_none());
    assert_eq!(
        span.attrs
            .get("hook")
            .and_then(|h| h.get("keep"))
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        span.attrs.get("log").and_then(Value::as_str),
        Some("/Users/hmac/repositories/issue-agent/logs/r.log")
    );
}
