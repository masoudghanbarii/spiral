//! Acceptance tests for the work-item state fold (issue #14, ADR-0001
//! F4/D5): one test per row of the kind → state table, plus the fold's
//! view fields (`runs`, `last_ts`, `retries`, `pr`, `head_sha`,
//! `unreleased`, `reopened`) and the snake_case serialisation.

use serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState, ItemView};

const ITEM: &str = "masoudghanbarii/spiral#14";

/// One span of the test item, with a run number and arbitrary attrs.
fn sp(ts: &str, kind: &str, run: Option<u64>, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().unwrap()),
        run,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// A one-span fold, for the per-row table tests.
fn one(ts: &str, kind: &str, attrs: serde_json::Value) -> ItemView {
    fold(&[sp(ts, kind, Some(11), attrs)])
}

fn state_of(view: &ItemView) -> Option<ItemState> {
    view.state
}

// ------------------------------------------------- the table, row by row

/// `event_seen` → `Seen`, only when there is no state yet.
#[test]
fn table_row_event_seen_from_no_state_is_seen() {
    let view = one("2026-12-10T21:00:00Z", "event_seen", json!({}));
    assert_eq!(state_of(&view), Some(ItemState::Seen));
}

/// An `event_seen` after a state exists leaves the state unchanged.
#[test]
fn table_row_event_seen_after_a_state_is_ignored() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "event_seen", Some(11), json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
}

/// `queued` → `Queued`.
#[test]
fn table_row_queued_is_queued() {
    assert_eq!(
        state_of(&one("2026-12-10T21:00:00Z", "queued", json!({}))),
        Some(ItemState::Queued)
    );
}

/// `run_started` → `Building`.
#[test]
fn table_row_run_started_is_building() {
    assert_eq!(
        state_of(&one("2026-12-10T21:00:00Z", "run_started", json!({}))),
        Some(ItemState::Building)
    );
}

/// `pr_opened` → `Verifying`.
#[test]
fn table_row_pr_opened_is_verifying() {
    let view = one(
        "2026-12-10T21:00:00Z",
        "pr_opened",
        json!({"pr": 77, "sha": "abc123"}),
    );
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
    assert_eq!(view.pr, Some(77));
    assert_eq!(view.head_sha.as_deref(), Some("abc123"));
}

/// `verdict` with `attrs.overall == "fail"` → `Building`.
#[test]
fn table_row_failed_verdict_is_building() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "verdict",
            Some(11),
            json!({"overall": "fail"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
}

/// `run_finished` with `status == "success"` and no `pr_opened` so far →
/// `Answered`.
#[test]
fn table_row_successful_run_finished_without_pr_is_answered() {
    let view = one(
        "2026-12-10T21:00:00Z",
        "run_finished",
        json!({"status": "success"}),
    );
    assert_eq!(state_of(&view), Some(ItemState::Answered));
}

/// `run_finished` with any other status, from `Building` → `Failed`.
#[test]
fn table_row_unsuccessful_run_finished_from_building_is_failed() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "failed"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

/// `pr_merged` → `Merged`.
#[test]
fn table_row_pr_merged_is_merged() {
    assert_eq!(
        state_of(&one("2026-12-10T21:00:00Z", "pr_merged", json!({}))),
        Some(ItemState::Merged)
    );
}

/// `release_published` → `Released`, only from `Merged`.
#[test]
fn table_row_release_published_from_merged_is_released() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "pr_merged", None, json!({})),
        sp("2026-12-10T21:01:00Z", "release_published", None, json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Released));
    assert!(!view.unreleased);
}

/// A `release_published` while the state is not `Merged` leaves it alone.
#[test]
fn table_row_release_published_off_merged_is_ignored() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "release_published", None, json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
}

/// `deploy_healthy` → `Live`.
#[test]
fn table_row_deploy_healthy_is_live() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "pr_merged", None, json!({})),
        sp("2026-12-10T21:01:00Z", "release_published", None, json!({})),
        sp("2026-12-10T21:02:00Z", "deploy_healthy", None, json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Live));
}

/// `rolled_back` → `RolledBack`.
#[test]
fn table_row_rolled_back_is_rolled_back() {
    assert_eq!(
        state_of(&one("2026-12-10T21:00:00Z", "rolled_back", json!({}))),
        Some(ItemState::RolledBack)
    );
}

/// `parked` → `Parked`.
#[test]
fn table_row_parked_is_parked() {
    assert_eq!(
        state_of(&one("2026-12-10T21:00:00Z", "parked", json!({}))),
        Some(ItemState::Parked)
    );
}

/// `issue_closed` → `Closed`.
#[test]
fn table_row_issue_closed_is_closed() {
    assert_eq!(
        state_of(&one("2026-12-10T21:00:00Z", "issue_closed", json!({}))),
        Some(ItemState::Closed)
    );
}

/// `issue_reopened` → `Seen`.
#[test]
fn table_row_issue_reopened_is_seen() {
    assert_eq!(
        state_of(&one("2026-12-10T21:00:00Z", "issue_reopened", json!({}))),
        Some(ItemState::Seen)
    );
}

// ------------------------------------------------------------- the guards

/// A `queued` after `run_started` leaves the state at `Building` (the
/// queue was for the run already going).
#[test]
fn queued_after_run_started_stays_building() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "queued", Some(11), json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
}

/// A `queued` after `pr_opened` leaves the state at `Verifying` too.
#[test]
fn queued_after_pr_opened_stays_verifying() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "pr_opened", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "queued", Some(11), json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
}

/// A successful `run_finished` with an earlier `pr_opened` leaves the
/// state unchanged (CI green, the verifier still has to speak).
#[test]
fn successful_run_finished_with_a_pr_leaves_the_state_unchanged() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "success"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
}

/// An unsuccessful `run_finished` from a non-`Building` state leaves the
/// state unchanged (e.g. from `Queued`).
#[test]
fn unsuccessful_run_finished_off_building_leaves_the_state_unchanged() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "queued", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "failed"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Queued));
}

// ----------------------------------------------------------- the view

/// `issue_reopened` after `issue_closed` gives `Seen` and `reopened`.
#[test]
fn reopened_after_closed_marks_reopened() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "issue_closed", None, json!({})),
        sp("2026-12-10T21:01:00Z", "issue_reopened", None, json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Seen));
    assert!(view.reopened);
    // An `issue_reopened` anywhere sets the flag.
    let only = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "issue_reopened",
        None,
        json!({}),
    )]);
    assert!(only.reopened);
    assert_eq!(only.state, Some(ItemState::Seen));
    // No reopen, no flag.
    let none = fold(&[sp("2026-12-10T21:00:00Z", "issue_closed", None, json!({}))]);
    assert!(!none.reopened);
}

/// `unreleased` is true after `pr_merged` and false after a later
/// `release_published`.
#[test]
fn unreleased_flips_when_the_release_lands() {
    let merged = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp("2026-12-10T21:01:00Z", "pr_merged", None, json!({})),
    ]);
    assert_eq!(state_of(&merged), Some(ItemState::Merged));
    assert!(merged.unreleased);

    let released = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp("2026-12-10T21:01:00Z", "pr_merged", None, json!({})),
        sp("2026-12-10T21:02:00Z", "release_published", None, json!({})),
    ]);
    assert!(!released.unreleased);

    // A fresh merge starts a new unreleased window.
    let merged_again = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp("2026-12-10T21:01:00Z", "pr_merged", None, json!({})),
        sp("2026-12-10T21:02:00Z", "release_published", None, json!({})),
        sp(
            "2026-12-10T21:03:00Z",
            "pr_opened",
            Some(12),
            json!({"pr": 78}),
        ),
        sp("2026-12-10T21:04:00Z", "pr_merged", None, json!({})),
    ]);
    assert_eq!(state_of(&merged_again), Some(ItemState::Merged));
    assert!(merged_again.unreleased);

    // Never merged, never unreleased.
    let never = fold(&[sp("2026-12-10T21:00:00Z", "issue_closed", None, json!({}))]);
    assert!(!never.unreleased);
}

/// `retries` counts only failed verdicts.
#[test]
fn retries_counts_only_failed_verdicts() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "verdict",
            Some(11),
            json!({"overall": "fail"}),
        ),
        sp(
            "2026-12-10T21:02:00Z",
            "verdict",
            Some(11),
            json!({"overall": "pass"}),
        ),
        sp(
            "2026-12-10T21:03:00Z",
            "verdict",
            Some(11),
            json!({"overall": "fail"}),
        ),
        sp("2026-12-10T21:04:00Z", "verdict", Some(11), json!({})), // no overall: not a fail
        sp(
            "2026-12-10T21:05:00Z",
            "verdict",
            Some(11),
            json!({"overall": "fail"}),
        ),
    ]);
    assert_eq!(view.retries, 3);
}

/// `runs` lists distinct run numbers in first-appearance order; `pr` is
/// the latest `pr_opened`'s; `head_sha` the latest sha on `pr_opened` or
/// `ci_completed`; `last_ts` the newest span's ts.
#[test]
fn view_collects_runs_pr_sha_and_last_ts() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "queued", Some(7), json!({})),
        sp("2026-12-10T21:01:00Z", "run_started", Some(7), json!({})),
        sp(
            "2026-12-10T21:02:00Z",
            "pr_opened",
            Some(7),
            json!({"pr": 77, "sha": "aaa"}),
        ),
        sp(
            "2026-12-10T21:03:00Z",
            "verdict",
            Some(7),
            json!({"overall": "fail"}),
        ),
        sp("2026-12-10T21:04:00Z", "run_started", Some(9), json!({})),
        sp(
            "2026-12-10T21:05:00Z",
            "pr_opened",
            Some(9),
            json!({"pr": 78, "sha": "bbb"}),
        ),
        sp(
            "2026-12-10T21:06:00Z",
            "ci_completed",
            Some(9),
            json!({"sha": "ccc"}),
        ),
        sp("2026-12-10T21:07:00Z", "ci_completed", Some(9), json!({})), // no sha: latest sha stays
    ]);
    assert_eq!(view.runs, vec![7, 9]);
    assert_eq!(view.pr, Some(78)); // the latest pr_opened
    assert_eq!(view.head_sha.as_deref(), Some("ccc"));
    assert_eq!(view.last_ts.as_deref(), Some("2026-12-10T21:07:00Z"));
    assert_eq!(view.item.map(|i| i.to_string()), Some(ITEM.to_string()));
}

/// Kinds the fold does not know change nothing and error nowhere.
#[test]
fn unknown_kinds_leave_the_state_unchanged() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "ledger_run",
            Some(11),
            json!({"status": "failed"}),
        ),
        sp(
            "2026-12-10T21:02:00Z",
            "totally_unheard_of",
            Some(11),
            json!({}),
        ),
        sp(
            "2026-12-10T21:03:00Z",
            "ci_finished",
            Some(11),
            json!({"status": "success"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
    assert_eq!(view.retries, 0);
    assert!(!view.unreleased);
}

/// An empty slice folds to the no-state default view.
#[test]
fn folding_no_spans_gives_the_default_view() {
    let view = fold(&[]);
    assert_eq!(view, ItemView::default());
    assert_eq!(view.state, None);
    assert_eq!(view.runs, Vec::<u64>::new());
    assert_eq!(view.last_ts, None);
    assert!(!view.unreleased);
    assert!(!view.reopened);
}

/// The state serialises in snake_case.
#[test]
fn item_state_serialises_in_snake_case() {
    let cases: [(ItemState, Value); 6] = [
        (ItemState::Seen, json!("seen")),
        (ItemState::Building, json!("building")),
        (ItemState::Answered, json!("answered")),
        (ItemState::RolledBack, json!("rolled_back")),
        (ItemState::Released, json!("released")),
        (ItemState::Parked, json!("parked")),
    ];
    for (state, expected) in cases {
        assert_eq!(serde_json::to_value(state).unwrap(), expected);
    }
}
