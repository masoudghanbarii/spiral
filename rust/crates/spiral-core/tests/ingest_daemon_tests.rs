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
    daemon_line_to_span(&line(json_like), FACTORY, None)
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
    let span = daemon_line_to_span(raw, FACTORY, None)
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
        // event like the run lifecycle kinds - it is emitted inside a run.
        "action_failed",
        // The credential-resolution records (issue #357): emitted inside
        // a run, carrying that run's number - build-stage records.
        "credential_resolved",
        "credential_divergence_warning",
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
// credential-resolution records (issue #357)
// ---------------------------------------------------------------------------

/// The credential-resolved record (issue #357): a run whose credential
/// resolved through the ambient environment default. The span ingests
/// with the resolution's kind and non-sensitive identifier only - the
/// secret value is never a field of the record, and a `secret`-shaped
/// key in the record is redacted at ingest like every other record.
#[test]
fn a_credential_resolved_record_ingests_with_its_source_and_never_a_secret() {
    let span = convert(json!({
        "ts": "2026-12-13T10:30:00+00:00",
        "kind": "credential_resolved",
        "repo": "masoudghanbarii/spiral",
        "issue": 357,
        "run_id": 11,
        "source_kind": "environment_default",
        "identifier": "ambient",
    }))
    .expect("converts")
    .expect("not blank");

    assert_eq!(span.kind, "credential_resolved");
    assert_eq!(
        span.stage,
        Stage::Build,
        "an in-run credential record is a build record"
    );
    assert_eq!(
        span.item,
        Some(ItemRef::parse("masoudghanbarii/spiral#357").unwrap())
    );
    assert_eq!(span.run, Some(11));
    // The resolution's kind and identifier survive; the value never does.
    assert_eq!(
        span.attrs.get("source_kind").and_then(Value::as_str),
        Some("environment_default")
    );
    assert_eq!(
        span.attrs.get("identifier").and_then(Value::as_str),
        Some("ambient")
    );
    // The redaction discipline: a `secret` key at any depth is gone, so
    // even a malformed record that tried to carry one drops it.
    let tainted = convert(json!({
        "ts": "2026-12-13T10:30:00+00:00",
        "kind": "credential_resolved",
        "repo": "masoudghanbarii/spiral",
        "issue": 357,
        "run_id": 11,
        "source_kind": "saved_secret",
        "identifier": "secret-42",
        "secret": "ghp_realtokenvalue",
    }))
    .expect("converts")
    .expect("not blank");
    assert!(tainted.attrs.get("secret").is_none());
}

/// The divergence-warning record (issue #357): the factory's
/// `credential_binding` named one credential and the resolution picked
/// another. The span ingests with both spellings - the binding's name
/// and the resolved source kind - and no values.
#[test]
fn a_credential_divergence_warning_record_ingests_with_both_spellings() {
    let span = convert(json!({
        "ts": "2026-12-13T10:31:00+00:00",
        "kind": "credential_divergence_warning",
        "repo": "masoudghanbarii/spiral",
        "issue": 357,
        "run_id": 11,
        "binding": "github-api",
        "source_kind": "saved_secret",
    }))
    .expect("converts")
    .expect("not blank");

    assert_eq!(span.kind, "credential_divergence_warning");
    assert_eq!(
        span.stage,
        Stage::Build,
        "an in-run credential record is a build record"
    );
    assert_eq!(span.run, Some(11));
    assert_eq!(
        span.attrs.get("binding").and_then(Value::as_str),
        Some("github-api")
    );
    assert_eq!(
        span.attrs.get("source_kind").and_then(Value::as_str),
        Some("saved_secret")
    );
}

// ---------------------------------------------------------------------------
// in-run action records (issue #151)
// ---------------------------------------------------------------------------

/// One `action_failed` daemon record: the run log line for a discrete
/// agent action that failed - a file edit whose patch did not apply. No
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
/// failed status, and the item fold's state reflects the failure - the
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
    // The same story folded into the work item - the run started, the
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
        let converted =
            daemon_line_to_span(raw, FACTORY, None).expect("blank lines are not errors");
        assert_eq!(converted, None, "{raw:?} is padding, not a record");
    }
}

#[test]
fn non_json_and_kindless_records_are_errors() {
    let err = daemon_line_to_span("this is not json", FACTORY, None).expect_err("not JSON");
    assert!(matches!(err, SpanError::Line(_)));

    let err = daemon_line_to_span("[1, 2, 3]", FACTORY, None).expect_err("not an object");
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
    let span = ledger_run_to_span(&row, FACTORY, None).expect("a well-timestamped row converts");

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
    let span = ledger_run_to_span(&row, FACTORY, None).expect("converts");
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
    let other = ledger_run_to_span(&reordered, FACTORY, None).expect("converts");
    assert_eq!(span.id, other.id, "canonicalisation is order-independent");
}

#[test]
fn a_ledger_row_without_a_usable_timestamp_is_none() {
    let no_ts = json!({"run_id": 2, "repo": "masoudghanbarii/NyxProtocol", "issue": 24});
    assert_eq!(ledger_run_to_span(&no_ts, FACTORY, None), None);

    let bad_ts = json!({"run_id": 2, "ts": "not-a-timestamp"});
    assert_eq!(ledger_run_to_span(&bad_ts, FACTORY, None), None);

    let bad_epoch = json!({"run_id": 2, "ts_epoch": true});
    assert_eq!(ledger_run_to_span(&bad_epoch, FACTORY, None), None);
}

#[test]
fn a_non_object_ledger_row_is_none() {
    assert_eq!(ledger_run_to_span(&json!(42), FACTORY, None), None);
    assert_eq!(ledger_run_to_span(&json!("row"), FACTORY, None), None);
    assert_eq!(ledger_run_to_span(&Value::Null, FACTORY, None), None);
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
    let span = ledger_run_to_span(&row, FACTORY, None).expect("converts");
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

// ---------------------------------------------------------------------------
// inline credential text redaction (issue #5940, ADR-0001 D12)
// ---------------------------------------------------------------------------

use spiral_core::redaction::{redact_secrets, REDACTED};

fn detail_span(detail: &str) -> spiral_core::span::Span {
    match convert(json!({
        "ts": "2026-12-08T22:10:01+00:00",
        "kind": "agent_exit",
        "detail": detail,
    })) {
        Ok(Some(span)) => span,
        Ok(None) => panic!("detail fixture converted to no span"),
        Err(err) => panic!("detail fixture failed to convert: {err:?}"),
    }
}

fn detail_text(span: &spiral_core::span::Span) -> &str {
    span.attrs
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("detail string stays in attrs"))
}

fn serialise(span: &spiral_core::span::Span) -> String {
    serde_json::to_string(span).unwrap_or_else(|err| panic!("span serialises: {err}"))
}

#[test]
fn empty_credential_label_never_consumes_the_following_line() {
    // Pitfall shape: a naive `\s*` matcher crosses `\n`, eats the next
    // line's `password` label as the `token` value, and leaves its secret
    // value behind on a line that looks handled.
    let span = detail_span("token=\npassword: hunter2-line-two-live");
    assert_eq!(
        detail_text(&span),
        format!("token={REDACTED}\npassword: {REDACTED}")
    );
    let serialised = serialise(&span);
    assert!(
        !serialised.contains("hunter2-line-two-live"),
        "{serialised}"
    );

    // A second line holding bare credential material is not swallowed into
    // the empty label's marker either: line 2 stays byte-for-byte intact.
    let span = detail_span("secret:\nraw-second-line-material");
    assert_eq!(
        detail_text(&span),
        format!("secret:{REDACTED}\nraw-second-line-material")
    );

    // Same rule for `:` with trailing spaces and CRLF endings (`\r` is later
    // stripped from attrs by `untrusted::clean_attrs`, not crossed).
    let span = detail_span("api_key: \t\r\nsecond_line_untouched");
    assert_eq!(
        detail_text(&span),
        format!("api_key: \t{REDACTED}\nsecond_line_untouched")
    );
}

#[test]
fn redaction_is_idempotent_over_a_mixed_fixture() {
    let fixture = concat!(
        "token=\n",
        "password: \"name=admin,role=superuser\"\n",
        "api_key: |\n  block-secret-one\n  block-secret-two\n",
        "already: [REDACTED]\n",
        "secret: [REDACTED]\n",
        "keep=42 Authorization: Bearer abc.def.ghi\n"
    );
    let once = redact_secrets(fixture);
    let twice = redact_secrets(&once);
    assert_eq!(once, twice, "second pass must be byte-for-byte identical");

    // Conversion itself is idempotent when handed already-redacted text.
    let span = detail_span(&once);
    assert_eq!(detail_text(&span), once);
}

#[test]
fn ordinary_prose_after_an_empty_label_is_not_over_redacted_across_lines() {
    // Explicit policy: cross-line over-redaction is absent. Prose on the
    // line after an empty label is preserved byte for byte.
    let input = "token:\nordinary prose about the deployment window\nmore context";
    let span = detail_span(input);
    assert_eq!(
        detail_text(&span),
        format!("token:{REDACTED}\nordinary prose about the deployment window\nmore context")
    );

    // Deliberate same-line policy: a non-empty value on the label's own
    // line is the label's value, so it is redacted up to the delimiter.
    assert_eq!(
        redact_secrets("token: ordinaryword rest"),
        format!("token: {REDACTED} rest")
    );
}

#[test]
fn block_scalar_credential_values_are_redacted_with_their_body() {
    let input = "password: |\n  first-block-secret-111\n  second-block-secret-222\nkeep: visible\n";
    let span = detail_span(input);
    assert_eq!(
        detail_text(&span),
        format!("password: {REDACTED}\nkeep: visible\n")
    );
    let serialised = serialise(&span);
    assert!(
        !serialised.contains("first-block-secret-111"),
        "{serialised}"
    );
    assert!(
        !serialised.contains("second-block-secret-222"),
        "{serialised}"
    );

    // Folded `>` indicator with a chomp modifier, and an indicator with an
    // empty body before non-indented prose.
    assert_eq!(
        redact_secrets("token: >-\n    folded-body-secret\nnext: ok"),
        format!("token: {REDACTED}\nnext: ok")
    );
    assert_eq!(
        redact_secrets("token: |\nnext: ok"),
        format!("token: {REDACTED}\nnext: ok")
    );
}

#[test]
fn quoted_values_containing_separators_redact_whole_without_spurious_assignments() {
    let input = r#"token = "name=admin,secret=inner-secret" and password: 'p=q:r' keep=1"#;
    let expected = format!("token = {REDACTED} and password: {REDACTED} keep=1");
    let span = detail_span(input);
    assert_eq!(detail_text(&span), expected);

    let serialised = serialise(&span);
    assert!(!serialised.contains("admin"), "{serialised}");
    assert!(!serialised.contains("inner-secret"), "{serialised}");
    // No tail of the quoted string was re-parsed as its own assignment.
    assert_eq!(detail_text(&span).matches(REDACTED).count(), 2);

    // Escaped quotes inside the quoted value stay part of that one value.
    assert_eq!(
        redact_secrets(r#""token": "a=\"b\"=c""#),
        format!(r#""token": {REDACTED}"#)
    );
}

#[test]
fn combined_fixture_leaks_no_credential_into_serialised_span() {
    let detail = concat!(
        // 1. Empty label followed by a labelled credential on the next line.
        "token=\n",
        "password: pw-line-two-4f9c8e\n",
        // 2. Quoted value containing an `=` separator.
        "secret=\"label=tail-quoted-secret-77\"\n",
        // 3. Block scalar body.
        "api_key: |\n  block-body-secret-abc123\n",
        // 4. Already-redacted marker (idempotence).
        "registration_token: [REDACTED]\n",
        // 5. Ordinary prose after an empty label.
        "credential:\nordinary closing prose\n"
    );
    let record = json!({
        "ts": "2026-12-08T22:10:01+00:00",
        "kind": "run_finished",
        "secret": "whole-field-secret-999",
        "token": "whole-field-token-888",
        "hook_secret": "whole-field-hook-777",
        "detail": detail,
        "nested": [{"secret": "nested-field-secret-666", "note": "stays"}],
    });
    let span = match convert(record) {
        Ok(Some(span)) => span,
        Ok(None) => panic!("combined fixture converted to no span"),
        Err(err) => panic!("combined fixture failed to convert: {err:?}"),
    };

    let expected_detail = format!(
        "token={REDACTED}\npassword: {REDACTED}\nsecret={REDACTED}\napi_key: {REDACTED}\nregistration_token: {REDACTED}\ncredential:{REDACTED}\nordinary closing prose\n"
    );
    assert_eq!(detail_text(&span), expected_detail);
    assert_eq!(redact_secrets(detail_text(&span)), detail_text(&span));

    let serialised = serialise(&span);
    for secret in [
        "pw-line-two-4f9c8e",
        "tail-quoted-secret-77",
        "block-body-secret-abc123",
        "whole-field-secret-999",
        "whole-field-token-888",
        "whole-field-hook-777",
        "nested-field-secret-666",
    ] {
        assert!(
            !serialised.contains(secret),
            "{secret} leaked in {serialised}"
        );
    }
    assert!(
        serialised.contains("ordinary closing prose"),
        "{serialised}"
    );
    assert!(serialised.contains("stays"), "{serialised}");
}

// ---------------------------------------------------------------------------
// safe time parsing: malformed timestamps never panic (issue #176)
//
// The daemon's clock handling is hand-rolled (no chrono, ADR-0001 D13), so
// these regression tests pin the parse paths' safety contract in place:
// every malformed, hostile or multibyte timestamp shape arrives through the
// ingest edges as a typed error / `None` - a row that drops and a line
// counted and carried on - and never as a panic, an unwrap, a raw byte
// slice that would truncate a code point, or year arithmetic that
// overflows.
// ---------------------------------------------------------------------------

/// Raw `ts` field values a broken or hostile producer may emit for a
/// record. Every one is rejected by the normalisation layer (a typed
/// `BadTs` / a dropped row) and by the pure parser (`to_epoch` → `None`).
fn hostile_ts_values() -> Vec<Value> {
    vec![
        Value::Null,
        Value::Bool(true),
        json!({}),
        json!({"nested": "object"}),
        json!(["array"]),
        // Multibyte payloads: a byte-slice parser (as this ISO parser is)
        // would truncate mid-code-point or index past a char boundary here.
        json!("🕒📅⏰"),
        json!("2026-12-08T22:10:01 UTC 🕒"),
        json!("日本暦2026年"),
        // Stringly shapes that pass neither validate_ts nor epoch conversion.
        json!(""),
        json!("   "),
        json!("22:10:01"),
        json!("T22:10:01Z"),
        json!("2026-12-08T22:10:01 UTC"),
        // Non-finite numbers, spelled the way their producers spell them.
        json!("NaN"),
        json!("Infinity"),
        json!("-Infinity"),
    ]
}

/// Finite epochs of absurd magnitude: the pure parser answers `Some`
/// (finite is its only numeric contract), and the normalisation layer -
/// the one that must name a timestamp - refuses the out-of-range year with
/// a typed error. The layered contract, both halves asserted.
const ABSURD_EPOCHS: &[f64] = &[1e300, -1e300];

#[test]
fn every_hostile_ts_shape_is_a_typed_error_never_a_panic() {
    for shape in &hostile_ts_values() {
        let line = line(json!({ "ts": shape, "kind": "queued" }));
        let shape = shape.clone();
        let err = std::panic::catch_unwind(move || daemon_line_to_span(&line, FACTORY, None))
            .expect("a malformed ts must never panic the ingest thread")
            .expect_err("a malformed ts is a typed error");
        match err {
            SpanError::BadTs { text, reason } => {
                assert!(!reason.is_empty(), "typed reason present");
                if shape.is_string() {
                    assert_eq!(text, shape.to_string(), "text names the raw value");
                }
            }
            other => panic!("expected BadTs for {shape}, got {other:?}"),
        }
    }
}

/// The ledger-row edge answers the same shapes with `None` - a row whose
/// clock is unusable is dropped, never a panic and never a fabricated span.
#[test]
fn the_ledger_edge_drops_malformed_ts_rows_without_panicking() {
    for shape in &hostile_ts_values() {
        for key in ["ts_epoch", "ts"] {
            let mut row = serde_json::Map::new();
            row.insert(key.to_string(), shape.clone());
            row.insert("run_id".to_string(), json!(3));
            row.insert("repo".to_string(), json!("o/r"));
            row.insert("issue".to_string(), json!(1));
            let row = Value::Object(row);
            let span = std::panic::catch_unwind(move || ledger_run_to_span(&row, FACTORY, None))
                .expect("a malformed ts must never panic the ledger edge");
            assert!(
                span.is_none(),
                "row with {key}={shape} is dropped, not fabricated"
            );
        }
    }
}

/// The pure parser answers `None` on every hostile shape - its `Option`
/// surface is what keeps the callers free of panics.
#[test]
fn to_epoch_answers_none_on_every_hostile_shape() {
    for shape in &hostile_ts_values() {
        let owned = shape.clone();
        let outcome = std::panic::catch_unwind(move || spiral_core::lifecycle::to_epoch(&owned));
        let epoch = outcome.expect("to_epoch must never panic");
        assert!(epoch.is_none(), "hostile shape {shape} parses to nothing");
    }
    // And the scalar (missing-field) variant too.
    assert_eq!(spiral_core::lifecycle::to_epoch_scalar(None), None);
}

/// Finite epochs of absurd magnitude: the pure parser answers `Some`
/// (finite is its only numeric contract - it has no calendar), and the
/// normalisation layer - the one that must name a timestamp - refuses the
/// out-of-range year with a typed `BadTs`. Both halves of the layered
/// contract asserted, neither panicking.
#[test]
fn absurd_epochs_parse_to_some_pure_and_normalise_to_a_typed_error() {
    for epoch in ABSURD_EPOCHS {
        let shape = json!(epoch);
        let outcome = std::panic::catch_unwind(move || {
            (
                spiral_core::lifecycle::to_epoch(&shape),
                daemon_line_to_span(&line(json!({"ts": shape, "kind": "queued"})), FACTORY, None),
            )
        });
        let (parsed, converted) = outcome.expect("neither layer may panic");
        assert_eq!(parsed, Some(*epoch), "finite epoch parses to itself");
        let err = converted.expect_err("absurd epoch is a typed error at the edge");
        assert!(matches!(err, SpanError::BadTs { .. }), "got {err:?}");
    }
}

/// Clock shapes the strict span schema refuses but the parser's looser
/// contract still keeps usable: a date-only stamp parses as midnight and
/// an extreme-offset stamp shifts into range - both normalise to a real
/// instant on the edge instead of erroring or panicking.
#[test]
fn date_only_and_extreme_offset_stamps_normalise_instead_of_erroring() {
    let span = convert(json!({"ts": "2026-12-08", "kind": "queued"}))
        .expect("converts")
        .expect("not blank");
    assert_eq!(span.ts, "2026-12-08T00:00:00Z");
    let span = convert(json!({"ts": "2026-12-08T22:10:01+99:00", "kind": "queued"}))
        .expect("converts")
        .expect("not blank");
    assert_eq!(span.ts, "2026-12-04T19:10:01Z");
}

/// `validate_ts` and `ts_key` - the span's own clock checks - answer typed
/// errors and `None` on every hostile string: no panic, no indexing past a
/// code-point boundary, no year arithmetic that overflows.
#[test]
fn the_span_clock_checks_answer_typed_results_on_hostile_shapes() {
    for shape in &hostile_ts_values() {
        let Some(text) = shape.as_str() else { continue };
        let text = text.to_string();
        let for_assert = text.clone();
        let outcome = std::panic::catch_unwind(move || {
            (
                spiral_core::span::validate_ts(&text).is_err(),
                spiral_core::span::ts_key(&text).is_none(),
            )
        });
        let (rejected, unsortable) = outcome.expect("neither clock check may panic");
        assert!(
            rejected,
            "hostile string {for_assert:?} is a validation error"
        );
        assert!(unsortable, "hostile string {for_assert:?} has no sort key");
    }

    // The valid clock still works beside the hostile one: a real UTC
    // instant keeps validating and keeps sorting.
    spiral_core::span::validate_ts("2026-12-08T22:10:01Z").expect("the real clock validates");
    assert!(spiral_core::span::ts_key("2026-12-08T22:10:01Z").is_some());
}

/// Extreme but well-formed fractional seconds round-trip: the ISO parser
/// accepts any fraction length (the Python port's parity contract) and the
/// epoch conversion stays exact - no float drift, no panic.
#[test]
fn any_fraction_length_parses_exactly_across_utc_shifts() {
    let span = convert(json!({
        "ts": "2026-12-31T23:59:59.123456789123Z",
        "kind": "queued",
    }))
    .expect("converts")
    .expect("not blank");
    assert_eq!(span.ts, "2026-12-31T23:59:59.123456789123Z");
    // The negative side of the epoch (pre-1970) parses too.
    let span = convert(json!({
        "ts": "1969-12-31T23:59:59Z",
        "kind": "queued",
    }))
    .expect("converts")
    .expect("not blank");
    assert_eq!(span.ts, "1969-12-31T23:59:59Z");
}
