//! Acceptance tests for the daemon-record conversion (issue #13,
//! ADR-0001 F3): field routing, stage mapping, UTC normalisation,
//! redaction, and the ledger-row conversion. Pure: only inline fixture
//! strings, the file system is never touched.

use serde_json::{json, Value};
use spiral_core::ingest_daemon::{daemon_line_to_span, ledger_run_to_span, DAEMON_SOURCE};
use spiral_core::span::{span_id, ItemRef, SpanError, Stage};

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
    let keys: Vec<&String> = span.attrs.keys().collect();
    assert_eq!(keys, vec!["event", "action", "models"]);
    assert_eq!(
        span.attrs.get("event").and_then(Value::as_str),
        Some("issues")
    );
    assert_eq!(
        span.attrs.get("action").and_then(Value::as_str),
        Some("opened")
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

    // Same rule for `:` with trailing spaces and CRLF endings.
    let span = detail_span("api_key: \t\r\nsecond_line_untouched");
    assert_eq!(
        detail_text(&span),
        format!("api_key: \t{REDACTED}\r\nsecond_line_untouched")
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
