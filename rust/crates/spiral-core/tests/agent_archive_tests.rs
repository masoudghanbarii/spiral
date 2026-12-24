//! Agent-archive tests (issue #2115) — the agent run's guarded
//! archival of a work item it created, the pure half:
//!
//!   - the capability ladder (`[modes] agent_archive`): `off` refuses
//!     with the capability refusal, `shadow` evaluates every guard and
//!     answers the decision with no trace to append (the server's own
//!     job, under the row lock), `on` archives when the guards pass;
//!   - the result restriction: only `archived` is a legal result;
//!   - the ownership guard: only the run that created the task may
//!     archive it — a different caller and an unknown creator are
//!     both forbidden;
//!   - the idle-work guards: an active run, an open pull request and
//!     an in-flight stage each block with their own conflict;
//!   - the body gate: the literal confirmation and the caller's run
//!     are required, a bad result is a bad request;
//!   - the span: the same `archived` record the operator's board
//!     appends, the run mark and the caller riding the attrs, the
//!     fold's answer deterministic (archived, restorable).

use spiral_core::agent_archive::{
    agent_archive_span, agent_archive_span_for, plan, AGENT_ARCHIVE_ATTR, AGENT_ARCHIVE_VALUE,
    CALLER_RUN_ATTR, REASON_ATTR, RESULT_ARCHIVED, RESULT_ATTR,
};
use spiral_core::archive::ARCHIVE_KIND;
use spiral_core::factory::Mode;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};

use serde_json::json;

const ITEM: &str = "masoudghanbarii/spiral#2115";
const ORPHAN: &str = "masoudghanbarii/spiral#2101";
const TS: f64 = 1_765_000_000.0;

/// One span of one item's trace; the stamps are explicit, the ts
/// strings all distinct, so store order equals the order the tests
/// spell. `created_by_run` rides the span field (issue #113): the
/// fixture's creator is run 7 unless the item's ref says orphan.
fn span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    let mut built = Span::new(
        span_id("test", &format!("{item}:{run:?}:{ts}:{kind}:{attrs}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        Stage::Run,
        kind,
        "test",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    );
    built.created_by_run = if item == ORPHAN { None } else { Some(7) };
    built
}

/// A run still building (queued → run_started, no finish).
fn building_run(item: &str) -> Vec<Span> {
    vec![
        span(item, Some(7), "2026-12-20T21:00:00Z", "queued", json!({})),
        span(
            item,
            Some(7),
            "2026-12-20T21:30:00Z",
            "run_started",
            json!({}),
        ),
    ]
}

/// The idle fixture: one closing span, nothing in flight.
fn idle_spans(item: &str) -> Vec<Span> {
    vec![span(
        item,
        None,
        "2026-12-20T20:00:00Z",
        "issue_closed",
        json!({}),
    )]
}

// ------------------------------------------------------------ the ladder

#[test]
fn test_off_mode_refuses_before_any_guard_runs() {
    let refusal = plan(&idle_spans(ITEM), Some(7), None, true, Mode::Off)
        .err()
        .unwrap();
    assert_eq!(refusal.code(), "capability_off");
    assert_eq!(refusal.http(), 403);
    let message = refusal.message();
    assert!(message.contains("agent_archive"), "{message}");
}

#[test]
fn test_shadow_mode_evaluates_the_guards_and_appends_nothing() {
    let spans = idle_spans(ITEM);
    let decision = plan(&spans, Some(7), None, true, Mode::Shadow).unwrap();
    assert!(decision.shadow);
    assert_eq!(decision.state, ItemState::Archived);
    // The shadow refusal still refuses — a shadow guard that never
    // says no is not a shadow, it is an on.
    let refusal = plan(&spans, Some(8), None, true, Mode::Shadow)
        .err()
        .unwrap();
    assert_eq!(refusal.code(), "ownership");
    // And the shadow mode's answer is the same the on mode answers.
    let on = plan(&spans, Some(7), None, true, Mode::On).unwrap();
    assert!(!on.shadow);
    assert_eq!(on.state, ItemState::Archived);
}

#[test]
fn test_on_mode_archives_an_idle_item_the_asking_run_created() {
    let mut spans = idle_spans(ITEM);
    spans.push(span(
        ITEM,
        Some(7),
        "2026-12-20T20:10:00Z",
        "run_started",
        json!({}),
    ));
    spans.push(span(
        ITEM,
        Some(7),
        "2026-12-20T20:20:00Z",
        "run_finished",
        json!({"status": "success"}),
    ));
    let decision =
        plan(&spans, Some(7), None, true, Mode::On).expect("the creating run archives its own");
    assert!(!decision.shadow);
    assert_eq!(decision.state, ItemState::Archived);
    // Once the span is appended no later run re-archives: the item is
    // on the archived board, the restore is the way back.
    let mut archived = spans.clone();
    archived.push(agent_archive_span(&ITEM.parse().unwrap(), TS, 7, None));
    let refusal = plan(&archived, Some(7), None, true, Mode::On)
        .err()
        .unwrap();
    assert_eq!(refusal.code(), "already_archived");
    assert_eq!(refusal.http(), 409);
}

// ------------------------------------------------------------ ownership

#[test]
fn test_a_run_that_did_not_create_the_item_is_forbidden() {
    let refusal = plan(&idle_spans(ITEM), Some(8), None, true, Mode::On)
        .err()
        .unwrap();
    assert_eq!(refusal.code(), "ownership");
    assert_eq!(refusal.http(), 403);
    let message = refusal.message();
    assert!(message.contains("created by run 7"), "{message}");
}

#[test]
fn test_an_item_no_run_created_is_forbidden_to_agent_archival() {
    let refusal = plan(&idle_spans(ORPHAN), Some(7), None, true, Mode::On)
        .err()
        .unwrap();
    assert_eq!(refusal.code(), "ownership");
    assert_eq!(refusal.http(), 403);
    let message = refusal.message();
    assert!(message.contains("no recorded creator"), "{message}");
}

// ------------------------------------------------------------ idle work

#[test]
fn test_an_active_run_blocks_the_archival() {
    let refusal = plan(&building_run(ITEM), Some(7), None, true, Mode::On)
        .err()
        .unwrap();
    assert_eq!(refusal.code(), "active_run");
    assert_eq!(refusal.http(), 409);
    let message = refusal.message();
    assert!(message.contains("active run"), "{message}");
}

#[test]
fn test_a_finished_run_and_a_closed_stage_pass_together() {
    let mut spans = building_run(ITEM);
    // The newest run is still in flight: the active-run guard fires
    // first.
    let refusal = plan(&spans, Some(7), None, true, Mode::On).err().unwrap();
    assert_eq!(refusal.code(), "active_run");
    assert_eq!(refusal.http(), 409);
    // With the run finished and no closing span yet the fold may still
    // hold `queued` — the in-flight stage guard would fire — but a
    // successful run's own fold answers the done state, so the
    // archival walks through on the run record alone in this fixture.
    spans.push(span(
        ITEM,
        Some(7),
        "2026-12-20T21:40:00Z",
        "run_finished",
        json!({"status": "success"}),
    ));
    let decision = plan(&spans, Some(7), None, true, Mode::On).unwrap();
    assert_eq!(decision.state, ItemState::Archived);
}

#[test]
fn test_an_open_pull_request_blocks_the_archival() {
    let spans = vec![
        span(
            ITEM,
            None,
            "2026-12-20T20:00:00Z",
            "issue_closed",
            json!({}),
        ),
        span(
            ITEM,
            None,
            "2026-12-20T20:10:00Z",
            "pr_opened",
            json!({"pr": 42}),
        ),
    ];
    let refusal = plan(&spans, Some(7), None, true, Mode::On).err().unwrap();
    assert_eq!(refusal.code(), "open_pr");
    assert_eq!(refusal.http(), 409);
    let message = refusal.message();
    assert!(message.contains("pull request"), "{message}");
}

#[test]
fn test_an_in_flight_stage_blocks_the_archival() {
    let spans = vec![span(
        ITEM,
        None,
        "2026-12-20T21:00:00Z",
        "queued",
        json!({}),
    )];
    let refusal = plan(&spans, Some(7), None, true, Mode::On).err().unwrap();
    assert_eq!(refusal.code(), "in_flight_stage");
    assert_eq!(refusal.http(), 409);
}

// ------------------------------------------------------------ the body gate

#[test]
fn test_only_the_archived_result_is_accepted() {
    let spans = idle_spans(ITEM);
    let refusal = plan(&spans, Some(7), Some("closed"), true, Mode::On)
        .err()
        .unwrap();
    assert_eq!(refusal.code(), "bad_result");
    assert_eq!(refusal.http(), 400);
    let message = refusal.message();
    assert!(message.contains(RESULT_ARCHIVED), "{message}");
    let decision = plan(&spans, Some(7), Some("archived"), true, Mode::On).unwrap();
    assert_eq!(decision.state, ItemState::Archived);
    assert_eq!(RESULT_ATTR, "result");
}

#[test]
fn test_the_body_gate_demands_the_confirmation_and_the_run() {
    let spans = idle_spans(ITEM);
    let refusal = plan(&spans, Some(7), None, false, Mode::On).err().unwrap();
    assert_eq!(refusal.code(), "unconfirmed");
    assert_eq!(refusal.http(), 400);
    let refusal = plan(&spans, None, None, true, Mode::On).err().unwrap();
    assert_eq!(refusal.code(), "missing_caller");
    assert_eq!(refusal.http(), 400);
}

// ------------------------------------------------------------ the span

#[test]
fn test_the_archival_span_is_the_operators_word_with_the_run_mark() {
    let item: ItemRef = ITEM.parse().unwrap();
    let span = agent_archive_span(&item, TS, 7, Some("stale work"));
    assert_eq!(span.kind, ARCHIVE_KIND, "the operator's kind");
    assert_eq!(span.source, "spiral");
    assert!(span.attrs.get("confirm").and_then(|v| v.as_bool()).unwrap());
    assert_eq!(
        span.attrs.get(AGENT_ARCHIVE_ATTR).and_then(|v| v.as_str()),
        Some(AGENT_ARCHIVE_VALUE)
    );
    assert_eq!(
        span.attrs.get(CALLER_RUN_ATTR).and_then(|v| v.as_u64()),
        Some(7)
    );
    assert_eq!(
        span.attrs.get(REASON_ATTR).and_then(|v| v.as_str()),
        Some("stale work")
    );
    assert_eq!(
        span.factory, "unknown",
        "the bare builder leaves the factory stamp to the server"
    );
    // The explicit-factory spelling names the definition the guards
    // ran under, and drops the reason when none was asked.
    let stamped = agent_archive_span_for(&item, TS, 7, None, "3fa9c1e2b7d0");
    assert_eq!(stamped.factory, "3fa9c1e2b7d0");
    assert!(!stamped.attrs.contains_key(REASON_ATTR));
}

#[test]
fn test_the_fold_answers_archived_and_the_restore_returns_the_past() {
    // The same deterministic answer the operator archive rides
    // (issue #189): the span folds to archived, every later ambient
    // span clamps there, and the restore returns the state the item
    // held at the archive moment.
    let mut spans = vec![
        span(
            ITEM,
            None,
            "2026-12-20T20:00:00Z",
            "issue_closed",
            json!({}),
        ),
        span(
            ITEM,
            Some(7),
            "2026-12-20T20:10:00Z",
            "pr_opened",
            json!({"pr": 42}),
        ),
    ];
    spans.push(agent_archive_span(&ITEM.parse().unwrap(), TS, 7, None));
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Archived));
    assert!(view.archived);
    // A re-opened issue (an ambient span) cannot pull the archive
    // back out.
    spans.push(span(
        ITEM,
        None,
        "2026-12-20T20:20:00Z",
        "issue_reopened",
        json!({}),
    ));
    assert_eq!(fold(&spans).state, Some(ItemState::Archived));
    // The restore brings the item back to the pre-archive state.
    let mut restored = spans.clone();
    restored.push(Span::new(
        span_id("spiral", "restore"),
        "2026-12-20T20:30:00Z".into(),
        Some(ITEM.parse().unwrap()),
        None,
        Stage::Run,
        spiral_core::archive::RESTORE_KIND,
        "spiral",
        "unknown",
        serde_json::Map::new(),
    ));
    let view = fold(&restored);
    // The pre-archive state this fixture held: the opened pull
    // request's own (the verifying stage).
    assert_eq!(view.state, Some(ItemState::Verifying));
    assert!(!view.archived);
}
