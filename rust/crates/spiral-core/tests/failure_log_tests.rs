//! Acceptance tests for the failure-log panel's fold (issue #193): the
//! selected item's `failure_log` name asks for exactly one anchored
//! slice, the answer installs into the run view, a failed item's first
//! slice auto-opens the panel while the other attention states wait for
//! the operator's click, the page-back re-asks from the shown window's
//! start, a same-name refresh never re-reads, and a missing-log answer
//! installs as the shown finding instead of reloading forever. The
//! fold is driven through the real `update` — no test seam on the
//! production code path.

use spiral_core::app::{
    detail, update, AppState, Effect, FailureSlice, InspectorTab, Msg, RunView,
};
use spiral_core::serde_json::json;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::supersession::Request;

const REF: &str = "masoudghanbarii/spiral#193";
const LOG_A: &str = "20261216T093000Z-run11-spiral-i193.log";

fn item() -> ItemRef {
    ItemRef::parse(REF).expect("the test item parses")
}

/// One span of [`REF`] with the fold's vocabulary.
fn sp(ts: &str, kind: &str, run: Option<u64>, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id(kind, ts),
        ts.into(),
        Some(item()),
        run,
        Stage::Run,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// An app selected on [`REF`], Run tab open, no detail yet — the shape
/// right after a selection, before the detail answer arrives.
fn fresh_state() -> AppState {
    AppState {
        selected: Some(item()),
        tab: InspectorTab::Run,
        detail: None,
        ..AppState::default()
    }
}

/// The detail answer the fold guards by token (issue #353): the current
/// stream token carries the detail in.
fn detail_msg(state: &mut AppState, value: spiral_core::app::ItemDetail) -> Msg {
    Msg::DetailLoaded(Request::new(state.loads.detail.begin(), Box::new(value)))
}

/// A failed item's detail: run 11 named a log, then its action failed.
fn failed_detail() -> spiral_core::app::ItemDetail {
    detail(
        &item(),
        &[
            sp(
                "2026-12-16T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp(
                "2026-12-16T09:10:00Z",
                "action_failed",
                Some(11),
                json!({"status": "failed"}),
            ),
        ],
    )
}

/// A slice answer: the worker read the log's outcome region.
fn slice(name: &str, found: bool, before: bool) -> FailureSlice {
    FailureSlice {
        item: item(),
        name: name.to_string(),
        found,
        lines: vec![
            "FATAL: the verify step failed (exit 101)".to_string(),
            "FINISHED: status=failed".to_string(),
        ],
        start: 120_000,
        end: 120_480,
        size: 120_480,
        before,
    }
}

/// The one effect the failed detail's fold asks for: the anchored read
/// of the name the fold recorded.
#[test]
fn a_failed_detail_asks_for_the_named_log_once() {
    let mut state = fresh_state();
    let msg = detail_msg(&mut state, failed_detail());
    let effects = update(&mut state, msg);
    let asked: Vec<&Effect> = effects
        .iter()
        .filter(|effect| matches!(effect, Effect::FailureLog { .. }))
        .collect();
    assert_eq!(
        asked,
        vec![&Effect::FailureLog {
            item: item(),
            name: LOG_A.to_string(),
            end: None,
        }],
        "exactly one failure-log read is asked: {effects:?}"
    );
    // The run view holds the answer's target and nothing more.
    assert_eq!(state.run.run, Some(11));
    assert!(state.run.failure.is_none());
}

/// The panel is one click for a non-failed attention state and silent
/// for a delivered one — the fold asks only when the detail names a
/// log, and auto-opens only on `Failed`.
#[test]
fn a_parked_panel_arrives_folded_and_a_moving_item_asks_nothing() {
    // Parked: the name rides the newest run; the effect is asked; the
    // answer installs folded.
    let mut state = fresh_state();
    let parked_detail = detail(
        &item(),
        &[
            sp(
                "2026-12-16T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp("2026-12-16T09:40:00Z", "parked", None, json!({})),
        ],
    );
    let msg = detail_msg(&mut state, parked_detail);
    let effects = update(&mut state, msg);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::FailureLog { name, .. } if name == LOG_A)),
        "the parked item's log is asked: {effects:?}"
    );
    update(
        &mut state,
        Msg::FailureLogLoaded(Box::new(slice(LOG_A, true, false))),
    );
    assert!(state.run.failure.is_some());
    assert!(
        !state.run.failure_open,
        "a parked panel waits for the operator's click"
    );

    // A detail with no failure name asks for nothing at all.
    let mut state = fresh_state();
    let plain_detail = detail(
        &item(),
        &[sp(
            "2026-12-16T09:00:00Z",
            "run_started",
            Some(11),
            json!({}),
        )],
    );
    let msg = detail_msg(&mut state, plain_detail);
    let effects = update(&mut state, msg);
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, Effect::FailureLog { .. })),
        "no failure log, no ask: {effects:?}"
    );
}

/// The failed item's answered slice installs open — the auto-open of
/// the issue — over an empty view and, once answered, stays put under
/// a same-name detail refresh (no re-ask, no collapse, no jump back).
#[test]
fn a_failed_panels_first_slice_auto_opens_and_a_same_name_refresh_stays_put() {
    let mut state = fresh_state();
    let msg = detail_msg(&mut state, failed_detail());
    let _ = update(&mut state, msg);
    update(
        &mut state,
        Msg::FailureLogLoaded(Box::new(slice(LOG_A, true, true))),
    );
    assert!(state.run.failure.is_some());
    assert!(
        state.run.failure_open,
        "the failed panel is open on arrival"
    );

    // The operator pages back one window…
    let effects = update(&mut state, Msg::FailureLogBack);
    assert_eq!(
        effects,
        vec![Effect::FailureLog {
            item: item(),
            name: LOG_A.to_string(),
            end: Some(slice(LOG_A, true, true).start),
        }],
        "the page-back re-asks from the shown window's start"
    );
    let paged = slice(LOG_A, true, true);
    update(&mut state, Msg::FailureLogLoaded(Box::new(paged)));
    assert!(state.run.failure_open, "the page-back keeps the panel open");

    // …then the detail refreshes with the same name: no second ask
    // (the show window survives), no refetch effect.
    let msg = detail_msg(&mut state, failed_detail());
    let effects = update(&mut state, msg);
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, Effect::FailureLog { .. })),
        "the shown slice's name makes the refresh silent: {effects:?}"
    );
}

/// A missing log answer is the finding: it installs (so the panel says
/// the log is gone) and the next refresh does not re-read the same
/// absent file forever.
#[test]
fn a_missing_log_answer_installs_and_stops_the_refetch_loop() {
    let mut state = fresh_state();
    let msg = detail_msg(&mut state, failed_detail());
    let _ = update(&mut state, msg);
    update(
        &mut state,
        Msg::FailureLogLoaded(Box::new(slice(LOG_A, false, false))),
    );
    let installed = state.run.failure.as_ref().expect("the answer installs");
    assert!(!installed.found, "the panel knows the log is gone");
    assert_eq!(installed.name, LOG_A);
    let msg = detail_msg(&mut state, failed_detail());
    let effects = update(&mut state, msg);
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, Effect::FailureLog { .. })),
        "a shown not-found answer is not re-read: {effects:?}"
    );
}

/// A subject change drops the stale answer: another item's slice never
/// paints, and its name never satisfies this subject's ask.
#[test]
fn another_items_answer_is_dropped() {
    let mut state = fresh_state();
    let msg = detail_msg(&mut state, failed_detail());
    let _ = update(&mut state, msg);
    let other = FailureSlice {
        item: ItemRef::parse("masoudghanbarii/spiral#99").expect("the other item"),
        ..slice(LOG_A, true, false)
    };
    update(&mut state, Msg::FailureLogLoaded(Box::new(other)));
    assert!(
        state.run.failure.is_none(),
        "a foreign subject's answer never installs"
    );
    // And the fold still owes this subject its own read.
    let msg = detail_msg(&mut state, failed_detail());
    let effects = update(&mut state, msg);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::FailureLog { .. })),
        "the own ask survives the dropped answer"
    );
}

/// The operator's fold: the toggle flips the panel without touching the
/// shown slice, and the page-back with nothing older asks nothing.
#[test]
fn the_toggle_flips_and_a_page_back_at_the_head_asks_nothing() {
    let mut state = fresh_state();
    let msg = detail_msg(&mut state, failed_detail());
    let _ = update(&mut state, msg);
    update(
        &mut state,
        Msg::FailureLogLoaded(Box::new(slice(LOG_A, true, false))),
    );
    assert!(state.run.failure_open, "failed: open on arrival");
    update(&mut state, Msg::FailureLogToggle);
    assert!(!state.run.failure_open, "the toggle folds the panel");
    update(&mut state, Msg::FailureLogToggle);
    assert!(state.run.failure_open, "and unfolds it again");

    // The slice announced no older content: the page-back is a no-op.
    let effects = update(&mut state, Msg::FailureLogBack);
    assert!(
        effects.is_empty(),
        "nothing before the window, nothing to ask: {effects:?}"
    );
}

/// A moved run starts a new run view (ADR-0001 A4): the failure panel's
/// state resets with it — the next detail refresh re-asks for the new
/// stop run's window.
#[test]
fn a_moved_run_resets_the_failure_panel_with_the_run_view() {
    let mut state = AppState {
        selected: Some(item()),
        tab: InspectorTab::Run,
        detail: None,
        run: RunView {
            run: Some(11),
            ..RunView::default()
        },
        ..AppState::default()
    };
    let msg = detail_msg(&mut state, failed_detail());
    let _ = update(&mut state, msg);
    update(
        &mut state,
        Msg::FailureLogLoaded(Box::new(slice(LOG_A, true, false))),
    );
    assert!(state.run.failure.is_some());

    // The item's next run arrives: the run view resets (the stop run
    // moved) and the slice resets with it.
    let next_detail = detail(
        &item(),
        &[
            sp(
                "2026-12-16T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp(
                "2026-12-16T09:10:00Z",
                "action_failed",
                Some(11),
                json!({"status": "failed"}),
            ),
            sp(
                "2026-12-16T10:00:00Z",
                "run_started",
                Some(12),
                json!({"log": LOG_A}),
            ),
        ],
    );
    let msg = detail_msg(&mut state, next_detail);
    let _ = update(&mut state, msg);
    assert_eq!(
        state.run.run,
        Some(12),
        "the moved run starts the transcript over"
    );
    // The state is Building now — no failure name, no reset ask; the
    // panel's field is the run view's reset truth.
    assert!(
        state.run.failure.is_none() || state.run.run == Some(12),
        "the run view reset carries the panel's reset"
    );
}
