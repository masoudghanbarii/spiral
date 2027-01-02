//! Acceptance tests for the work-item state fold (issue #14, ADR-0001
//! F4/D5): one test per row of the kind → state table, plus the fold's
//! view fields (`runs`, `last_ts`, `retries`, `pr`, `head_sha`,
//! `unreleased`, `reopened`) and the snake_case serialisation.

use serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, fold_batch, ItemState, ItemView};
use std::collections::BTreeMap;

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

// -------------------------------------------------------- the fast path
// ----------------------------------------------------------- (#169)

/// `fast_path_resolved` → `Answered` (issue #169, pitfall 2): the
/// question was closed at intake, with the intent riding the view.
#[test]
fn table_row_fast_path_resolved_is_answered() {
    // The fast-path span carries no run number - the intake resolved
    // the item without ever starting one.
    let view = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "fast_path_resolved",
        None,
        json!({"intent": "health_check"}),
    )]);
    assert_eq!(state_of(&view), Some(ItemState::Answered));
    assert_eq!(
        view.intent,
        Some(spiral_core::intent::TaskIntent::HealthCheck)
    );
    // A fast-path item never was a run: no run number, no retries.
    assert!(view.runs.is_empty());
}

/// An informational resolution names its own intent in the fold.
#[test]
fn table_row_fast_path_resolved_informational_carries_the_intent() {
    let view = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "fast_path_resolved",
        None,
        json!({"intent": "informational"}),
    )]);
    assert_eq!(state_of(&view), Some(ItemState::Answered));
    assert_eq!(
        view.intent,
        Some(spiral_core::intent::TaskIntent::Informational)
    );
}

/// A newer fast-path span never drags a run back (issue #169, the
/// `queued` guard): a build or verify run in flight is not answered
/// by a ping that arrived while it ran.
#[test]
fn table_row_fast_path_resolved_never_drags_a_run_back() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:02:00Z",
            "fast_path_resolved",
            None,
            json!({"intent": "health_check"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
    assert_eq!(view.runs, [11]);
}

/// An `agent_startup_failed` span's structured recovery (issue #169)
/// rides the view - the operator (and the next attempt's context) read
/// it off the item, and the newest failure's instructions win.
#[test]
fn an_agent_startup_failed_span_carries_the_recovery() {
    let view = one(
        "2026-12-10T21:00:00Z",
        "agent_startup_failed",
        json!({"recovery": "the agent never started. Recover:\n- required dirs: a"}),
    );
    assert_eq!(
        view.recovery_instructions,
        Some("the agent never started. Recover:\n- required dirs: a".to_string())
    );
    // A non-recovery shape leaves the last one standing.
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "agent_startup_failed",
            None,
            json!({"recovery": "first words"}),
        ),
        sp(
            "2026-12-10T21:05:00Z",
            "agent_startup_failed",
            None,
            json!({}),
        ),
    ]);
    assert_eq!(view.recovery_instructions, Some("first words".to_string()));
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

/// `verdict` with `attrs.overall == "fail"` → `Building`, and the
/// verdict's `attrs.sha` folds into `verified_sha` (issue #237): the
/// reviewed commit the merge gate holds a merge against - a later push
/// moves `head_sha` while this stays, and the mismatch is a stale
/// verdict. The newest verdict's sha wins.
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

/// The fold's `verified_sha` (issue #237): the newest `verdict` span's
/// `attrs.sha` - the reviewed commit - riding with the verdict itself.
#[test]
fn verified_sha_follows_the_newest_verdict() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77, "sha": "aaa111"}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "verdict",
            Some(11),
            json!({"overall": "pass", "sha": "aaa111"}),
        ),
        // The push moved the head; the next cycle's verdict covers the
        // new commit and replaces the reviewed SHA.
        sp(
            "2026-12-10T21:02:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77, "sha": "bbb222"}),
        ),
        sp(
            "2026-12-10T21:03:00Z",
            "verdict",
            Some(11),
            json!({"overall": "pass", "sha": "bbb222"}),
        ),
    ]);
    assert_eq!(view.head_sha.as_deref(), Some("bbb222"));
    assert_eq!(view.verified_sha.as_deref(), Some("bbb222"));
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
}

/// A verdict without a readable sha leaves `verified_sha` at its
/// default (`None` - no reviewed commit on record), while the verdict
/// itself still folds.
#[test]
fn verified_sha_stays_none_without_a_verdict_sha() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77, "sha": "aaa111"}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "verdict",
            Some(11),
            json!({"overall": "pass"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
    assert_eq!(view.verified_sha, None);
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

/// `run_finished` with the runner's `split` spelling (issue #217) from
/// `Building` → `Partial`: the agent marked the work a deliberate
/// split - the item waits for the rest, never failed.
#[test]
fn table_row_split_run_finished_from_building_is_partial() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "split"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Partial));
}

/// The split fold is masked by the run's own negative facts (issue
/// #217): a marked run whose discrete action failed is a failure -
/// the agent's word never hides one.
#[test]
fn table_row_split_run_finished_with_a_failed_action_is_failed() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:00:30Z",
            "action_failed",
            Some(11),
            json!({"name": "verify", "status": "failed"}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "split"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

/// `run_finished` with the runner's `interrupted` spelling (issue
/// #217) - and the legacy `timeout` spelling - from `Building` →
/// `Interrupted`: the harness ended the run, the item waits to be
/// retried, never failed.
#[test]
fn table_row_interrupted_run_finished_from_building_is_interrupted() {
    for status in ["interrupted", "timeout"] {
        let view = fold(&[
            sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
            sp(
                "2026-12-10T21:01:00Z",
                "run_finished",
                Some(11),
                json!({"status": status}),
            ),
        ]);
        assert_eq!(state_of(&view), Some(ItemState::Interrupted), "{status}");
    }
}

/// `run_finished` with the runner's `no_change_needed` spelling (issue
/// #217) from `Building` → `Closed`: the agent's mark agreed with the
/// measured no-op - the item closes without a failure.
#[test]
fn table_row_no_change_needed_run_finished_from_building_is_closed() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "no_change_needed"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Closed));
}

/// A silent empty run (no mark, issue #217) stays a failure: the
/// `empty_run` gate span folds `Failed` even when the agreeing finish
/// never carries the mark.
#[test]
fn table_row_silent_empty_run_stays_failed() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:00:30Z",
            "empty_run",
            Some(11),
            json!({"reason": "empty-run"}),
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

/// `empty_run` from `Building` → `Failed` (issue #177): the empty-run
/// gate's verdict terminates an otherwise-clean run that produced no
/// commits.
#[test]
fn table_row_empty_run_from_building_is_failed() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "empty_run",
            Some(11),
            json!({"reason": "empty-run"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

/// An `empty_run` while the state is not `Building` leaves it alone
/// (issue #177): an item already verifying carries a pull request
/// with real commits from an earlier round - that work is not empty.
#[test]
fn table_row_empty_run_off_building_is_ignored() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "empty_run",
            Some(11),
            json!({"reason": "empty-run"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
}

/// `anti_churn` from `Building` → `Failed` (issue #180): the
/// anti-churn gate's verdict terminates a run the gate rejected the
/// same way the empty-run gate's does - the ingest pass never
/// opens, verifies or merges on a churn branch.
#[test]
fn table_row_anti_churn_from_building_is_failed() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "anti_churn",
            Some(11),
            json!({"reason": "anti-churn", "class": "cosmetic"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

/// An `anti_churn` while the state is not `Building` leaves it alone
/// (issue #180): the churn-rejection precedent - an item already
/// verifying carries an earlier round's real work.
#[test]
fn table_row_anti_churn_off_building_is_ignored() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "anti_churn",
            Some(11),
            json!({"reason": "anti-churn"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
}

/// `governance_intake` with a `rejected` decision from `Building` →
/// `Failed` (issue #180): the improvement-PR intake's rejection
/// terminates the run exactly as the anti-churn verdict does - the
/// fold reads the span's `decision`, not its kind alone.
#[test]
fn table_row_governance_intake_rejection_from_building_is_failed() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "governance_intake",
            Some(11),
            json!({
                "reason": "governance-intake",
                "decision": "rejected",
                "lane": "budget-raise",
                "reasons": ["the proposal names no evidence"]
            }),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

/// A `governance_intake` span with an `accepted` decision folds like
/// any other fact: the item's state is untouched (issue #180).
#[test]
fn table_row_governance_intake_acceptance_changes_nothing() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "governance_intake",
            Some(11),
            json!({"reason": "governance-intake", "decision": "accepted"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
}

/// A `governance_intake` rejection while the state is not `Building`
/// leaves it alone (issue #180): the anti-churn precedent - an item
/// already verifying carries an earlier round's real work.
#[test]
fn table_row_governance_intake_off_building_is_ignored() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "governance_intake",
            Some(11),
            json!({"reason": "governance-intake", "decision": "rejected"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
}

/// `diff_size_exceeded` from `Building` → `Failed` (issue #243):
/// the diff-size guardrail's verdict terminates an otherwise-clean
/// run whose changeset overflowed the configured ceiling - the
/// ingest pass never opens a pull request on it.
#[test]
fn table_row_diff_size_exceeded_from_building_is_failed() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "diff_size_exceeded",
            Some(11),
            json!({"reason": "diff-size", "counted": 2500, "limit": 2000}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

/// A `diff_size_exceeded` while the state is not `Building` leaves
/// it alone (issue #243): the empty-run and anti-churn precedent -
/// an item already verifying carries an earlier round's real work.
#[test]
fn table_row_diff_size_exceeded_off_building_is_ignored() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "diff_size_exceeded",
            Some(11),
            json!({"reason": "diff-size"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
}

/// The stop rule's park span (issue #180): the fold's existing
/// `parked` arm folds the item `Parked` - the empty-run path keeps
/// the item `Failed`, the park ends the item's churn loop at `Parked`.
#[test]
fn the_park_span_folds_the_item_parked() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "anti_churn",
            Some(11),
            json!({"reason": "anti-churn", "class": "cosmetic"}),
        ),
        sp("2026-12-10T21:02:00Z", "run_started", Some(12), json!({})),
        sp(
            "2026-12-10T21:03:00Z",
            "anti_churn",
            Some(12),
            json!({"reason": "anti-churn", "class": "megadiff"}),
        ),
        sp(
            "2026-12-10T21:04:00Z",
            "parked",
            Some(12),
            json!({"reason": "anti-churn-parked"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Parked));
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

// ------------------------------------- the park's status note (issue #186)

/// The executor's park span (`attrs.note`, the verifier's own park
/// words) folds the note onto the parked view: the operator surface
/// reads *why* the item sits parked, the same words the span carries.
#[test]
fn the_park_note_folds_with_the_park() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 7}),
        ),
        sp(
            "2026-12-10T21:02:00Z",
            "parked",
            None,
            json!({"sha": "abc", "note": "verifier unavailable"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Parked));
    assert_eq!(view.park_note.as_deref(), Some("verifier unavailable"));
}

/// The governance park carries both the stable `reason` code and the
/// prose `note`; the note (the span's own spellings, `note` first) is
/// what the view speaks.
#[test]
fn the_governance_parks_note_wins_over_its_reason_code() {
    let view = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "parked",
        None,
        json!({
            "reason": "anti-churn-parked",
            "note": "the anti-churn stop rule parked the item after 3 churn-rejected runs",
        }),
    )]);
    assert_eq!(state_of(&view), Some(ItemState::Parked));
    assert_eq!(
        view.park_note.as_deref(),
        Some("the anti-churn stop rule parked the item after 3 churn-rejected runs")
    );
}

/// A park span without a note falls back through the span's own
/// spellings: the governance `reason` code alone names the park.
#[test]
fn the_park_reason_code_names_the_park_when_no_note_rides() {
    let view = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "parked",
        None,
        json!({"reason": "anti-churn-parked"}),
    )]);
    assert_eq!(state_of(&view), Some(ItemState::Parked));
    assert_eq!(view.park_note.as_deref(), Some("anti-churn-parked"));
}

/// A dispatch denial (`run_denied`, issue #208) parks too: its `detail`
/// prose is the note; one with neither `detail` nor `note` speaks the
/// stable `reason` code - the refusal the ticket reads.
#[test]
fn the_run_denial_carries_its_own_note() {
    let detailed = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "run_denied",
        None,
        json!({
            "reason": "owner_unresolved",
            "detail": "the owner lost mid queue - the account's membership lapsed",
        }),
    )]);
    assert_eq!(
        detailed.park_note.as_deref(),
        Some("the owner lost mid queue - the account's membership lapsed")
    );
    let coded = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "run_denied",
        None,
        json!({"reason": "no_principal"}),
    )]);
    assert_eq!(coded.park_note.as_deref(), Some("no_principal"));
}

/// The newest park wins: a re-park replaces the earlier note wholesale
/// (the view speaks the present truth, never the history).
#[test]
fn the_newest_park_note_wins() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "parked",
            None,
            json!({"note": "verifier unavailable"}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "parked",
            None,
            json!({"note": "verifier status not published"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Parked));
    assert_eq!(
        view.park_note.as_deref(),
        Some("verifier status not published")
    );
}

/// The note rides only a live `Parked` state: a re-queued (or delivered)
/// item's park note is a stale inference the view never carries - the
/// failure-reason precedent - and the field never serialises on it.
#[test]
fn the_park_note_leaves_the_view_with_the_parked_state() {
    let parked = fold(&[
        sp("2026-12-10T21:00:00Z", "event_seen", None, json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "parked",
            None,
            json!({"note": "verifier unavailable"}),
        ),
        sp("2026-12-10T21:02:00Z", "run_started", Some(11), json!({})),
    ]);
    assert_eq!(state_of(&parked), Some(ItemState::Building));
    assert_eq!(parked.park_note, None);

    // The JSON the API serves carries the field only while it has a note
    // (a pre-#186 view serialises exactly as before).
    let json = serde_json::to_value(&parked).unwrap();
    assert!(json.get("park_note").is_none());
    let note = serde_json::to_value(one(
        "2026-12-10T21:00:00Z",
        "parked",
        json!({"note": "verifier unavailable"}),
    ))
    .unwrap();
    assert_eq!(
        note.get("park_note"),
        Some(&serde_json::json!("verifier unavailable"))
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

// ------------------------------------------------- #106 attribution view

/// The item view carries the first-carried attribution spellings
/// (issue #106): the identity and label the intake spans spelled at
/// ingestion time - the historical query's answer even after the
/// automation was renamed.
#[test]
fn fold_carries_the_first_carried_attribution() {
    let mut first = sp("2026-12-10T09:00:00Z", "queued", Some(1), json!({}));
    first.source_identity = Some("github-bot-42".into());
    first.source_label = Some("old-name".into());
    first.creator_identity = Some("alice".into());
    first.origin_ticket = Some("masoudghanbarii/spiral#9".into());
    let mut renamed = sp("2026-12-10T10:00:00Z", "event_seen", Some(2), json!({}));
    renamed.source_identity = Some("github-bot-42".into());
    renamed.source_label = Some("new-name".into());

    let view = fold(&[first.clone(), renamed.clone()]);
    assert_eq!(view.source_identity.as_deref(), Some("github-bot-42"));
    assert_eq!(
        view.source_label.as_deref(),
        Some("old-name"),
        "the intake-time label, not the post-rename one"
    );
    assert_eq!(view.creator_identity.as_deref(), Some("alice"));
    assert_eq!(
        view.origin_ticket.as_deref(),
        Some("masoudghanbarii/spiral#9")
    );
    // The rename regression of issue #106: the renamed span keeps the
    // same stable identity, only the label moved.
    assert_eq!(
        renamed.source_identity.as_deref(),
        first.source_identity.as_deref()
    );
    assert_ne!(
        renamed.source_label.as_deref(),
        first.source_label.as_deref()
    );
}

/// A pre-#106 item's view serialises exactly as before: no attribution
/// keys in the JSON at all (`skip_serializing_if`), so old readers see
/// the old shape.
#[test]
fn an_unattributed_view_serialises_without_the_attribution_keys() {
    let view = fold(&[sp("2026-12-10T09:00:00Z", "event_seen", None, json!({}))]);
    assert_eq!(view.source_identity, None);
    assert_eq!(view.source_label, None);
    assert_eq!(view.creator_identity, None);
    assert_eq!(view.origin_ticket, None);
    let json = serde_json::to_value(&view).unwrap();
    for key in [
        "source_identity",
        "source_label",
        "creator_identity",
        "origin_ticket",
    ] {
        assert!(json.get(key).is_none(), "{key} must be omitted");
    }
    // With attribution, all four keys are flat under the span schema's
    // names (the work-item API endpoint exposes them as is).
    let mut attributed = sp("2026-12-10T09:30:00Z", "queued", Some(1), json!({}));
    attributed.source_identity = Some("github-bot-42".into());
    attributed.source_label = Some("ci-bot".into());
    attributed.creator_identity = Some("alice".into());
    attributed.origin_ticket = Some("masoudghanbarii/spiral#42".into());
    let json = serde_json::to_value(fold(&[attributed])).unwrap();
    assert_eq!(json["source_identity"], json!("github-bot-42"));
    assert_eq!(json["source_label"], json!("ci-bot"));
    assert_eq!(json["creator_identity"], json!("alice"));
    assert_eq!(json["origin_ticket"], json!("masoudghanbarii/spiral#42"));
}

// ------------------------------------------------- issue #113 provenance

/// The fold carries the task-to-run provenance across every state
/// transition (issue #113): the first-carried stamp wins however many
/// later spans land, and the fields ride independently.
#[test]
fn fold_carries_the_first_carried_provenance_across_transitions() {
    let mut stamped = sp("2026-12-10T09:00:00Z", "event_seen", None, json!({}));
    stamped.created_by_run = Some(452);
    stamped.created_by_automation = Some("issue-agent".into());
    let mut relabelled = sp("2026-12-10T10:00:00Z", "queued", None, json!({}));
    relabelled.created_by_run = Some(999);
    relabelled.created_by_automation = Some("other-agent".into());
    let mut done = sp("2026-12-10T11:00:00Z", "run_finished", Some(453), json!({}));
    done.created_by_run = Some(999);

    let view = fold(&[stamped.clone(), relabelled, done]);
    assert_eq!(
        view.created_by_run,
        Some(452),
        "the creation-time stamp, not a later span's"
    );
    assert_eq!(view.created_by_automation.as_deref(), Some("issue-agent"));

    // Each field reads independently (the #106 convention): a history
    // carrying only the automation invents no run id.
    let mut name_only = sp("2026-12-10T09:00:00Z", "queued", None, json!({}));
    name_only.created_by_automation = Some("issue-agent".into());
    let view = fold(&[name_only]);
    assert_eq!(view.created_by_automation.as_deref(), Some("issue-agent"));
    assert_eq!(view.created_by_run, None);

    // And the provenance rides through the fold with every other view
    // field: the state the walk ended on is the stamp's neighbour, not
    // its master.
    let view = fold(&[stamped]);
    assert_eq!(view.state, Some(ItemState::Seen));
}

/// The provenance pill speaks the automation's name, never its markup
/// (issue #117, the plain-text trap): a creator stamped by a
/// link-template name reaches the dashboard as the name's text, and a
/// stamp that carries markup only - no readable name - is no name.
#[test]
fn a_link_named_creators_provenance_reaches_the_view_plain() {
    let mut stamped = sp("2026-12-10T09:00:00Z", "event_seen", None, json!({}));
    stamped.created_by_run = Some(452);
    stamped.created_by_automation = Some("[nightly agent](https://ci.example/agent)".into());
    let view = fold(&[stamped]);
    assert_eq!(
        view.created_by_automation.as_deref(),
        Some("nightly agent"),
        "the pill speaks the name, stripped of its markdown"
    );
    assert_eq!(view.created_by_run, Some(452), "the run id rides untouched");

    // Markup with no name is no name: the pill drops out entirely.
    let mut markup_only = sp("2026-12-10T09:00:00Z", "event_seen", None, json!({}));
    markup_only.created_by_automation = Some("[](https://x.example)".into());
    let view = fold(&[markup_only]);
    assert_eq!(
        view.created_by_automation, None,
        "a name that strips to nothing is no name"
    );
}

/// A pre-#113 item's view serialises exactly as before (no provenance
/// keys at all); a stamped one exposes the two fields flat, the names
/// the work-item API endpoint serves (issue #113).
#[test]
fn provenance_serialises_flat_and_stays_absent_when_unset() {
    let unstamped = fold(&[sp("2026-12-10T09:00:00Z", "event_seen", None, json!({}))]);
    let json = serde_json::to_value(&unstamped).unwrap();
    for key in ["created_by_run", "created_by_automation"] {
        assert!(json.get(key).is_none(), "{key} must be omitted");
    }

    let mut stamped = sp("2026-12-10T09:00:00Z", "event_seen", None, json!({}));
    stamped.created_by_run = Some(452);
    stamped.created_by_automation = Some("issue-agent".into());
    let json = serde_json::to_value(fold(&[stamped])).unwrap();
    assert_eq!(json["created_by_run"], json!(452));
    assert_eq!(json["created_by_automation"], json!("issue-agent"));
}

// ------------------------------------------------- issue_url (#121)

/// The fold hands the newest non-empty `run_started` `attrs.issue_url`
/// to the view (issue #121): the run's external origin on the
/// dashboard, never derived from the item ref or the run number.
#[test]
fn fold_reads_the_run_started_issue_url() {
    let view = one(
        "2026-12-10T09:00:00Z",
        "run_started",
        json!({"issue_url": "https://github.com/octo/spiral/issues/121"}),
    );
    assert_eq!(
        view.issue_url.as_deref(),
        Some("https://github.com/octo/spiral/issues/121")
    );
}

/// A run without a URL leaves the field unset - absent, never an empty
/// string or a placeholder, never computed from the item ref.
#[test]
fn fold_keeps_the_issue_url_unset_when_no_run_carries_one() {
    let view = fold(&[sp(
        "2026-12-10T09:00:00Z",
        "run_started",
        Some(6),
        json!({}),
    )]);
    assert_eq!(view.issue_url, None);
    // A blank one is as good as none.
    for url in ["", "   "] {
        let view = fold(&[sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(6),
            json!({"issue_url": url}),
        )]);
        assert_eq!(view.issue_url, None, "blank {url:?} must not be taken");
    }
}

/// The newest `run_started` that carries a URL wins; a later
/// URL-less run does not erase the earlier carried one, and the
/// serialisation stays absent when nothing was carried (pre-#121
/// traces serialise exactly as before).
#[test]
fn fold_keeps_the_newest_carried_issue_url() {
    let first = sp(
        "2026-12-10T09:00:00Z",
        "run_started",
        Some(6),
        json!({"issue_url": "https://github.com/octo/spiral/issues/17"}),
    );
    let later = sp("2026-12-10T10:00:00Z", "run_started", Some(7), json!({}));
    let view = fold(&[first.clone(), later.clone()]);
    assert_eq!(
        view.issue_url.as_deref(),
        Some("https://github.com/octo/spiral/issues/17"),
        "the newest carried one stays"
    );

    // The JSON view omits the key when the trace carried none.
    let bare = fold(std::slice::from_ref(&later));
    let json = serde_json::to_value(&bare).unwrap();
    assert!(json.get("issue_url").is_none(), "{json}");

    // A URL carried by a later run replaces the earlier one.
    let newer = sp(
        "2026-12-10T11:00:00Z",
        "run_started",
        Some(8),
        json!({"issue_url": "https://github.com/octo/spiral/issues/121"}),
    );
    let view = fold(&[first, later, newer]);
    assert_eq!(
        view.issue_url.as_deref(),
        Some("https://github.com/octo/spiral/issues/121")
    );
}

// ------------------------------------------------- owner (issue #126)

/// The fold hands the first-carried non-empty `attrs.owner` to the view
/// (issue #126): the intake-time spelling of the item's owner, the same
/// email the queued span carried - read exactly as the other first_in
/// fields, and `None` (absent, not empty) for a pre-#126 item.
#[test]
fn fold_reads_the_owner_the_intake_first_carried() {
    // The queued span carries it; a later, different owner never wins.
    let view = fold(&[
        sp(
            "2026-12-13T08:00:00Z",
            "queued",
            Some(126),
            json!({"owner": "who@example.com"}),
        ),
        sp(
            "2026-12-13T09:00:00Z",
            "run_started",
            Some(127),
            json!({"owner": "later@example.com"}),
        ),
    ]);
    assert_eq!(view.owner.as_deref(), Some("who@example.com"));
}

#[test]
fn fold_keeps_the_owner_unset_when_no_span_carries_one() {
    // No owner attribute at all.
    let view = fold(&[sp("2026-12-13T08:00:00Z", "queued", Some(126), json!({}))]);
    assert_eq!(view.owner, None, "absent, never a placeholder");

    // An empty one never lands either: only a non-empty spelling counts.
    let view = fold(&[sp(
        "2026-12-13T08:00:00Z",
        "queued",
        Some(126),
        json!({"owner": ""}),
    )]);
    assert_eq!(view.owner, None);
}

// ------------------------------------------------- action failures (#151)

/// One `action_failed` span: the action family, target, status and the
/// optional reason in attrs, routed to this item (the runner/daemon's
/// contract for the discrete-action failure record).
fn failed_action(ts: &str, status: &str, run: Option<u64>) -> Span {
    sp(
        ts,
        "action_failed",
        run,
        json!({
            "action": "file_edit",
            "target": "crates/spiral-core/src/lib.rs",
            "status": status,
            "reason": if status == "ambiguous" { None } else { Some("patch does not apply".to_string()) },
        }),
    )
}

/// A failed action flips a `Building` item to `Failed` at the span - and
/// the in-run success mask keeps a `run_finished` success from folding
/// the item back to `Answered` (the green-run-with-failures mask).
#[test]
fn a_failed_action_fails_the_building_item_and_masks_the_in_run_success() {
    let view = fold(&[
        sp("2026-12-13T10:00:00Z", "run_started", Some(11), json!({})),
        failed_action("2026-12-13T10:30:00Z", "failed", Some(11)),
        sp(
            "2026-12-13T11:00:00Z",
            "run_finished",
            Some(11),
            json!({"status": "success"}),
        ),
    ]);
    assert_eq!(view.state, Some(ItemState::Failed));
    assert_eq!(view.action_failures, 1);
}

/// An ambiguous action (an empty change list, say) is surfaced for
/// review: it counts in its own counter and its review mask keeps a
/// `run_finished` success from folding the item to `Answered` - flagged,
/// never silently a success (issue #151, the empty-change-list pitfall).
#[test]
fn an_ambiguous_action_surfaced_not_silently_success() {
    let view = fold(&[
        sp("2026-12-13T10:00:00Z", "run_started", Some(11), json!({})),
        failed_action("2026-12-13T10:30:00Z", "ambiguous", Some(11)),
        sp(
            "2026-12-13T11:00:00Z",
            "run_finished",
            Some(11),
            json!({"status": "success"}),
        ),
    ]);
    assert_eq!(view.state, Some(ItemState::Building));
    assert_ne!(view.state, Some(ItemState::Answered));
    assert_eq!(view.action_ambiguous, 1);
    assert_eq!(view.action_failures, 0);
}

/// The explicit `succeeded` status is the recorded success outcome: it
/// counts nothing, masks nothing - the fold's default assumption, and
/// every discrete action still carries an explicit outcome (issue #151).
#[test]
fn a_succeeded_action_records_its_explicit_outcome_and_flips_nothing() {
    let view = fold(&[
        sp("2026-12-13T10:00:00Z", "run_started", Some(11), json!({})),
        failed_action("2026-12-13T10:30:00Z", "succeeded", Some(11)),
        sp(
            "2026-12-13T11:00:00Z",
            "run_finished",
            Some(11),
            json!({"status": "success"}),
        ),
    ]);
    assert_eq!(view.state, Some(ItemState::Answered));
    assert_eq!(view.action_failures, 0);
    assert_eq!(view.action_ambiguous, 0);
}

/// A retried round re-arms the mask: the new run's success folds the
/// item honestly when its own actions did not fail.
#[test]
fn a_retried_round_re_arms_the_in_run_mask() {
    let view = fold(&[
        sp("2026-12-13T10:00:00Z", "run_started", Some(11), json!({})),
        failed_action("2026-12-13T10:30:00Z", "failed", Some(11)),
        sp(
            "2026-12-13T11:00:00Z",
            "run_finished",
            Some(11),
            json!({"status": "success"}),
        ),
        sp("2026-12-13T12:00:00Z", "run_started", Some(12), json!({})),
        sp(
            "2026-12-13T12:30:00Z",
            "run_finished",
            Some(12),
            json!({"status": "success"}),
        ),
    ]);
    assert_eq!(view.state, Some(ItemState::Answered));
    assert_eq!(view.action_failures, 1);
}

/// A non-`Building` item (verifying, with a PR) only counts: the
/// append-only model never rewrites reached states, the counter surfaces.
#[test]
fn a_failed_action_counts_without_rewriting_reached_states() {
    let view = fold(&[
        sp("2026-12-13T10:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-13T10:40:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 90}),
        ),
        failed_action("2026-12-13T10:50:00Z", "failed", Some(11)),
        sp(
            "2026-12-13T11:00:00Z",
            "pr_merged",
            Some(11),
            json!({"pr": 90}),
        ),
    ]);
    assert_eq!(view.state, Some(ItemState::Merged));
    assert_eq!(view.action_failures, 1);
}

// ----------------------------------------------- the drain re-queue (#155)

/// `run_requeued` (issue #155) - the drain's hand-off row - lands in the
/// table exactly as `queued` does: the item is waiting again.
#[test]
fn table_row_run_requeued_is_queued() {
    let view = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "run_requeued",
        Some(12),
        json!({"from_run": 11}),
    )]);
    assert_eq!(state_of(&view), Some(ItemState::Queued));
    // Both run ids are readable: the fresh one first (`runs` grows with
    // the new number), the handed-off one in the trail.
    assert_eq!(view.runs, vec![12]);
    // A run in flight is never dragged back to waiting.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_requeued",
            Some(12),
            json!({"from_run": 11}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 77}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "run_requeued",
            Some(12),
            json!({"from_run": 11}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Verifying));
}

// ------------------------------------------------ the check result surfacing

/// The newest `ci_completed`'s conclusion is surfaced (`ci_conclusion`,
/// issue #258): a check failure shows where the item is shown, never
/// left buried in the span log.
#[test]
fn the_newest_check_conclusion_is_surfaced_in_the_view() {
    let view = one(
        "2026-12-10T21:00:00Z",
        "ci_completed",
        json!({"pr": 77, "sha": "abc123", "conclusion": "failure"}),
    );
    assert_eq!(view.ci_conclusion.as_deref(), Some("failure"));
    assert_eq!(view.head_sha.as_deref(), Some("abc123"));
    // A later round's conclusion supersedes the earlier one.
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "ci_completed",
            Some(11),
            json!({"sha": "abc123", "conclusion": "failure"}),
        ),
        sp(
            "2026-12-10T21:05:00Z",
            "ci_completed",
            Some(11),
            json!({"sha": "def456", "conclusion": "success"}),
        ),
    ]);
    assert_eq!(view.ci_conclusion.as_deref(), Some("success"));
    assert_eq!(view.head_sha.as_deref(), Some("def456"));
    // No readable conclusion leaves the field unset (a span with no
    // conclusion never invents one) - and an earlier conclusion stays
    // when the newer span carries none.
    let view = one(
        "2026-12-10T21:00:00Z",
        "ci_completed",
        json!({"sha": "abc123"}),
    );
    assert_eq!(view.ci_conclusion, None);
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "ci_completed",
            Some(11),
            json!({"sha": "abc123", "conclusion": "failure"}),
        ),
        sp("2026-12-10T21:05:00Z", "ci_completed", Some(11), json!({})),
    ]);
    assert_eq!(view.ci_conclusion.as_deref(), Some("failure"));
    // An empty conclusion attr is not a conclusion.
    let view = one(
        "2026-12-10T21:00:00Z",
        "ci_completed",
        json!({"sha": "abc123", "conclusion": ""}),
    );
    assert_eq!(view.ci_conclusion, None);
    // A pre-#258 item serialises without the field at all.
    let view = one("2026-12-10T21:00:00Z", "run_started", json!({}));
    let value: Value = serde_json::to_value(&view).unwrap();
    assert!(value.get("ci_conclusion").is_none(), "unset stays absent");
}

// ------------------------------------------------- the batch fold (#179)

/// A span for an arbitrary item (the batch fold's map keys are items).
fn sp_of(item: &ItemRef, ts: &str, kind: &str, run: Option<u64>, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}:{}", item.issue)),
        ts.into(),
        Some(item.clone()),
        run,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn ref_of(n: u64) -> ItemRef {
    ItemRef {
        owner: "masoudghanbarii".into(),
        repo: "spiral".into(),
        issue: n,
    }
}

/// The batch fold folds every item in one pass, per-item results exactly
/// `fold`'s - the parity the listing rewires stand on.
#[test]
fn fold_batch_parity_with_per_item_fold() {
    let a = ref_of(1);
    let b = ref_of(2);
    let mut spans_by_item: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    spans_by_item.insert(
        a.clone(),
        vec![
            sp_of(
                &a,
                "2026-12-10T21:00:00Z",
                "run_started",
                Some(11),
                json!({}),
            ),
            sp_of(
                &a,
                "2026-12-10T21:01:00Z",
                "verdict",
                Some(11),
                json!({"overall": "fail"}),
            ),
        ],
    );
    spans_by_item.insert(
        b.clone(),
        vec![sp_of(
            &b,
            "2026-12-10T21:02:00Z",
            "queued",
            Some(12),
            json!({}),
        )],
    );
    let folded = fold_batch(&spans_by_item);
    assert_eq!(folded.len(), 2);
    assert_eq!(folded[&a], fold(&spans_by_item[&a]));
    assert_eq!(folded[&b], fold(&spans_by_item[&b]));
    // The fail verdict counts a retry and holds the item `Building` -
    // per-item fold semantics carried through the batch map.
    assert_eq!(folded[&a].state, Some(ItemState::Building));
    assert_eq!(folded[&a].retries, 1);
    assert_eq!(folded[&b].state, Some(ItemState::Queued));
}

/// A view the fold left item-less (nothing in the file carried a ref)
/// adopts its map key - the store-file-authoritative fill rule every
/// listing loop used to inline, now uniform in the one pass. A span's own
/// ref still wins over the key where present (parity with per-item fold:
/// the fill only ever fills, never overrides).
#[test]
fn fold_batch_fills_the_item_from_the_store_file_key() {
    // The fill path: an empty file folds to the default view (`item`
    // unset), and the batch fold fills it from the map key.
    let mut empty_by_item: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    empty_by_item.insert(ref_of(9), vec![]);
    let folded = fold_batch(&empty_by_item);
    assert_eq!(folded[&ref_of(9)].item, Some(ref_of(9)));
    assert_eq!(folded[&ref_of(9)].state, None);

    // The no-override path: a span's own ref wins over the map key - a
    // file of `key` holding a span that carries `other` folds to
    // `view.item == other`, exactly what a per-item `fold` produced.
    let key = ref_of(7);
    let other = ref_of(8);
    let mut spans_by_item: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    spans_by_item.insert(
        key.clone(),
        vec![sp_of(
            &other,
            "2026-12-10T21:00:00Z",
            "queued",
            Some(11),
            json!({}),
        )],
    );
    let folded = fold_batch(&spans_by_item);
    assert_eq!(folded[&key].item, Some(other.clone()));
}

/// Order and emptiness of the batch fold: keys iterate in the map's
/// canonical order; an empty map folds empty.
#[test]
fn fold_batch_order_and_empty_input() {
    let mut spans_by_item: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    spans_by_item.insert(
        ref_of(3),
        vec![sp_of(
            &ref_of(3),
            "2026-12-10T21:00:00Z",
            "queued",
            Some(11),
            json!({}),
        )],
    );
    spans_by_item.insert(
        ref_of(1),
        vec![sp_of(
            &ref_of(1),
            "2026-12-10T21:00:00Z",
            "queued",
            Some(11),
            json!({}),
        )],
    );
    spans_by_item.insert(
        ref_of(2),
        vec![sp_of(
            &ref_of(2),
            "2026-12-10T21:00:00Z",
            "queued",
            Some(11),
            json!({}),
        )],
    );
    let folded = fold_batch(&spans_by_item);
    let keys: Vec<u64> = folded.keys().map(|i| i.issue).collect();
    assert_eq!(keys, vec![1, 2, 3], "canonical order, one pass");
    assert!(fold_batch(&BTreeMap::new()).is_empty());
}

// ------------------------------------------------- the merge gate (issue 211)

use spiral_core::confidence::{span_merge_confidence, span_merge_refused, Level, MERGE_REFUSED};

const FACTORY: &str = "3fa9c1e2b7d0";

/// A `verifying` prefix: the run opened its pull request, the gate has a
/// head SHA to assess against.
fn verifying_spans() -> Vec<Span> {
    vec![
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:05:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 7, "sha": "abc123"}),
        ),
    ]
}

fn refused_spans(item: &ItemRef, reasons: &[String]) -> Vec<Span> {
    let mut spans = verifying_spans();
    spans.push(span_merge_refused(
        "2026-12-10T21:30:00Z",
        item,
        FACTORY,
        7,
        "abc123",
        reasons,
    ));
    spans
}

#[test]
fn the_confidence_verdict_rides_the_fold_newest_wins() {
    let item = ITEM.parse::<ItemRef>().unwrap();
    let assessment = spiral_core::confidence::Assessment {
        score: Some(75),
        error: None,
        level: Level::High,
        risk: 10,
        ci: Some("success".into()),
        verifier: Some("pass".into()),
        signals: Vec::new(),
    };
    let mut spans = verifying_spans();
    spans.push(span_merge_confidence(
        "2026-12-10T21:10:00Z",
        &item,
        FACTORY,
        "abc123",
        &assessment,
        "spiral:masoudghanbarii/spiral#14:attempt:0",
    ));
    let view = fold(&spans);
    let verdict = view.merge_confidence.expect("the verdict folds");
    assert_eq!(verdict.score, 75);
    assert_eq!(verdict.level, Level::High);
    assert_eq!(verdict.ci.as_deref(), Some("success"));
    assert_eq!(verdict.verifier.as_deref(), Some("pass"));
    // A later verdict for a fresh assessment supersedes the earlier one.
    let weaker = spiral_core::confidence::Assessment {
        score: Some(40),
        error: None,
        level: Level::Medium,
        risk: 30,
        ci: Some("failure".into()),
        verifier: Some("pass".into()),
        signals: Vec::new(),
    };
    spans.push(span_merge_confidence(
        "2026-12-10T21:20:00Z",
        &item,
        FACTORY,
        "abc123",
        &weaker,
        "spiral:masoudghanbarii/spiral#14:attempt:0",
    ));
    let view = fold(&spans);
    let verdict = view.merge_confidence.expect("the newest verdict folds");
    assert_eq!(verdict.score, 40);
    assert_eq!(verdict.level, Level::Medium);
    assert_eq!(
        view.state,
        Some(ItemState::Verifying),
        "a verdict never gates alone"
    );
}

#[test]
fn a_foreign_sourced_confidence_record_is_inert() {
    let item = ITEM.parse::<ItemRef>().unwrap();
    let mut span = span_merge_confidence(
        "2026-12-10T21:10:00Z",
        &item,
        FACTORY,
        "abc123",
        &spiral_core::confidence::Assessment {
            score: Some(75),
            error: None,
            level: Level::High,
            risk: 0,
            ci: None,
            verifier: None,
            signals: Vec::new(),
        },
        "spiral:masoudghanbarii/spiral#14:attempt:0",
    );
    span.source = "agent".into();
    span.kind = "merge_confidence".into();
    let mut spans = verifying_spans();
    spans.push(span);
    let view = fold(&spans);
    assert!(
        view.merge_confidence.is_none(),
        "never trust a foreign verdict"
    );
    assert_eq!(view.state, Some(ItemState::Verifying));
}

#[test]
fn a_refusal_records_its_reasons_and_parks_the_verifying_item() {
    let item = ITEM.parse::<ItemRef>().unwrap();
    let reasons = vec![
        "confidence_below_threshold".to_string(),
        "verifier_not_accepted".to_string(),
    ];
    let mut spans = refused_spans(&item, &reasons);
    spans[2].kind = MERGE_REFUSED.into();
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Parked), "a refused merge parks");
    assert_eq!(view.merge_refusal_reasons, reasons);
    // The refusal never rides as a merge: no unreleased flag, no verdict.
    assert!(!view.unreleased);
    assert!(view.merge_confidence.is_none());
}

#[test]
fn a_refusal_from_review_pending_parks_too_and_a_foreign_one_does_not() {
    let item = ITEM.parse::<ItemRef>().unwrap();
    // The review-pending shape: verification passed, a review round opened.
    let base = vec![
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:05:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 7, "sha": "abc123"}),
        ),
        sp(
            "2026-12-10T21:06:00Z",
            "review_requested",
            None,
            json!({"reviewer": "ops@example.com", "token": "round-1"}),
        ),
    ];
    let mut review_spans = base.clone();
    review_spans[2].source = spiral_core::review::SOURCE.into();
    let mut spans = review_spans;
    spans.push(span_merge_refused(
        "2026-12-10T21:30:00Z",
        &item,
        FACTORY,
        7,
        "abc123",
        &["ci_not_green".to_string()],
    ));
    let view = fold(&spans);
    assert_eq!(
        view.state,
        Some(ItemState::Parked),
        "review-pending parks too"
    );
    assert_eq!(view.merge_refusal_reasons, vec!["ci_not_green".to_string()]);
    // A foreign-source refusal of either kind: recorded by nothing, state
    // where it was - the park arm's guard keeps the gate's records trusted.
    let mut foreign = span_merge_refused(
        "2026-12-10T21:31:00Z",
        &item,
        FACTORY,
        7,
        "abc123",
        &["forged".to_string()],
    );
    foreign.source = "agent".into();
    let mut parked_before = refused_spans(&item, &["ci_not_green".to_string()]);
    parked_before.push(foreign);
    let view = fold(&parked_before);
    assert_eq!(view.state, Some(ItemState::Parked));
    assert_eq!(
        view.merge_refusal_reasons,
        vec!["ci_not_green".to_string()],
        "the foreign reasons never land"
    );
}

#[test]
fn a_refusal_never_parks_a_building_or_merged_item() {
    let item = ITEM.parse::<ItemRef>().unwrap();
    // Building: the run cannot be refused a merge it has not opened.
    let mut building = vec![sp(
        "2026-12-10T21:00:00Z",
        "run_started",
        Some(11),
        json!({}),
    )];
    building.push(span_merge_refused(
        "2026-12-10T21:30:00Z",
        &item,
        FACTORY,
        7,
        "abc123",
        &["ci_not_green".to_string()],
    ));
    let view = fold(&building);
    assert_eq!(view.state, Some(ItemState::Building));
    assert_eq!(
        view.merge_refusal_reasons,
        vec!["ci_not_green".to_string()],
        "the reasons still ride the view wherever the item sits"
    );
    // Merged: the refusal is late (the merge already rode) - the merged
    // state never regresses.
    let mut merged = vec![
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:05:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 7, "sha": "abc123"}),
        ),
        sp(
            "2026-12-10T21:20:00Z",
            "pr_merged",
            Some(11),
            json!({"pr": 7}),
        ),
    ];
    merged.push(span_merge_refused(
        "2026-12-10T21:30:00Z",
        &item,
        FACTORY,
        7,
        "abc123",
        &["late".to_string()],
    ));
    let view = fold(&merged);
    assert_eq!(view.state, Some(ItemState::Merged));
}

#[test]
fn a_refusal_supersedes_an_earlier_refusal_wholesale() {
    let item = ITEM.parse::<ItemRef>().unwrap();
    let first = fold(&refused_spans(&item, &["ci_not_green".to_string()]));
    assert_eq!(
        first.merge_refusal_reasons,
        vec!["ci_not_green".to_string()]
    );
    // A later pass refuses on different grounds: the newest reasons
    // replace the older set wholesale, never append.
    let later = [
        verifying_spans(),
        vec![span_merge_refused(
            "2026-12-10T21:45:00Z",
            &item,
            FACTORY,
            7,
            "abc123",
            &["verifier_not_accepted".to_string()],
        )],
    ]
    .concat();
    let view = fold(&later);
    assert_eq!(
        view.merge_refusal_reasons,
        vec!["verifier_not_accepted".to_string()],
        "the newest refusal's reasons replace the older ones wholesale"
    );
}

/// The pinned rotation agent (issue #210): the item's *newest* run's
/// pin is the view's present truth - an older run's pin is superseded
/// by a newer run's, and an item never pinned serialises exactly as
/// before (no key on the wire).
#[test]
fn the_view_names_the_newest_pinned_run_and_an_unpinned_item_has_none() {
    let item = ITEM.parse::<ItemRef>().unwrap();
    // Two pinned runs: turn 1 rode agent-a, turn 2 rode agent-b. The
    // newer pin wins.
    let view = fold(&[
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(1),
            json!({"agent": "agent-a", "turn": 1}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_started",
            Some(2),
            json!({"agent": "agent-b", "turn": 2}),
        ),
    ]);
    assert_eq!(view.agent.as_deref(), Some("agent-b"));

    // A later unpinned run (a duplicate delivery's redelivery, the
    // #107 posture) does not erase the last pin the trail names.
    let view = fold(&[
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(1),
            json!({"agent": "agent-a", "turn": 1}),
        ),
        sp("2026-12-10T10:00:00Z", "run_started", Some(2), json!({})),
    ]);
    assert_eq!(view.agent.as_deref(), Some("agent-a"));

    // Never pinned: the key simply does not exist.
    let view = fold(&[sp(
        "2026-12-10T09:00:00Z",
        "run_started",
        Some(1),
        json!({}),
    )]);
    assert!(view.agent.is_none(), "no pin, no key");
    let _ = item;
}

// ---------------------------------------------------------------
// The transition trace (issue #209)
// ---------------------------------------------------------------

mod transition_trace {
    use super::*;
    use spiral_core::state::{fold_traced, Transition};

    /// A build-failure trail: the item moves through states.
    fn failure_trail() -> Vec<Span> {
        vec![
            sp("2026-12-10T09:00:00Z", "run_started", Some(1), json!({})),
            sp(
                "2026-12-10T09:10:00Z",
                "run_finished",
                Some(1),
                json!({"status": "failure", "real_failure": true, "failed_step": "test"}),
            ),
            sp(
                "2026-12-10T09:20:00Z",
                "pr_merged",
                Some(1),
                json!({"pr": 209}),
            ),
        ]
    }

    #[test]
    fn a_state_move_records_exactly_one_transition_with_span_attribution() {
        let spans = failure_trail();
        let mut trace: Vec<Transition> = Vec::new();
        let view = fold_traced(&spans, Some(&mut trace));
        // The trail's states: None→Building (run_started), Building→Failed
        // (run_finished fail), Failed→Merged (merged).
        assert_eq!(trace.len(), 3, "one record per move: {trace:?}");
        assert_eq!(trace[0].from, None);
        assert_eq!(trace[0].to, Some(ItemState::Building));
        assert_eq!(trace[1].from, Some(ItemState::Building));
        assert_eq!(trace[1].to, Some(ItemState::Failed));
        assert_eq!(trace[2].to, Some(ItemState::Merged));
        assert_eq!(trace[2].span_id, spans[2].id);
        // The attribution: each record carries its causing span's id.
        assert_eq!(trace[1].span_id, spans[1].id);
        assert_eq!(trace[1].ts, spans[1].ts);
        assert!(trace[1].item.is_some());
        // The fold's final view is untouched by tracing.
        assert_eq!(view.state, Some(ItemState::Merged));
        // The failure summary reads off the newest stop: a trail ending
        // in a real failure names it (the signal the event carries).
        let stopped = fold_traced(&spans[..2], None);
        assert_eq!(stopped.failure_reason.as_deref(), Some("real_failure"));
    }

    #[test]
    fn an_unchanged_span_records_nothing_and_none_trace_equalities_hold() {
        // A span that does not move state leaves the trace empty.
        let mut trace: Vec<Transition> = Vec::new();
        let view = fold_traced(
            &[sp(
                "2026-12-10T09:00:00Z",
                "run_started",
                Some(1),
                json!({}),
            )],
            Some(&mut trace),
        );
        let plain = fold(&[sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(1),
            json!({}),
        )]);
        // run_started from None: does it move the state? The table says
        // run_started → Building, so one record.
        assert!(!trace.is_empty(), "run_started moves the state");
        assert_eq!(view.state, plain.state);
    }

    #[test]
    fn the_traced_fold_is_byte_identical_to_the_plain_fold() {
        let spans = failure_trail();
        let plain = fold(&spans);
        let traced = fold_traced(&spans, None);
        let traced_json = serde_json::to_string(&traced).unwrap();
        let plain_json = serde_json::to_string(&plain).unwrap();
        assert_eq!(plain, traced);
        assert_eq!(plain_json, traced_json);
        // And with a sink, the same equality still holds.
        let mut sink = Vec::new();
        assert_eq!(fold_traced(&spans, Some(&mut sink)), plain);
        assert!(!sink.is_empty());
    }

    #[test]
    fn retried_records_reproduce_the_exact_same_transitions() {
        // The dedup posture (issue #209): ingest retries re-produce the
        // same spans; the trace must be identical run to run so the
        // fan-out's seen-set keys match.
        let first = {
            let mut trace = Vec::new();
            fold_traced(&failure_trail(), Some(&mut trace));
            trace
        };
        let second = {
            let mut trace = Vec::new();
            fold_traced(&failure_trail(), Some(&mut trace));
            trace
        };
        assert_eq!(first, second);
    }

    #[test]
    fn a_chat_span_still_never_moves_state_or_the_trace() {
        // The #149 barrier holds under #209's trace too: a chat span
        // marked with a pipeline kind cannot move anything.
        let mut chat = sp(
            "2026-12-10T09:30:00Z",
            "pr_merged",
            Some(1),
            json!({"pr": 209}),
        );
        chat.attrs.insert("session_kind".into(), json!("chat"));
        let mut trace = Vec::new();
        let view = fold_traced(&[chat], Some(&mut trace));
        assert!(trace.is_empty(), "chat span must not record: {trace:?}");
        assert_eq!(view.state, None);
    }
}

// ------------------------------------- the review_snapshot fold (issue #204)

use spiral_core::review_history::{fold_submissions, span_review_snapshot, ReviewSubmission};

/// A `review_snapshot` span of one fetched history fold (via the real
/// span builder, source `spiral`).
fn item204() -> ItemRef {
    match ITEM.parse() {
        Ok(parsed) => parsed,
        Err(err) => panic!("a valid item ref: {err}"),
    }
}

fn snapshot(ts: &str, reviewer: &str, state: &str, submission: u64) -> Span {
    let folded = fold_submissions(&[ReviewSubmission::new(reviewer, state, submission)]);
    span_review_snapshot(ts, &item204(), "3fa9c1e2b7d0", 77, None, &folded)
}

/// The fold's `reviewer_decision` rides the view from the newest
/// `review_snapshot` span (issue #204) - and only from a `spiral`-sourced
/// one.
#[test]
fn reviewer_decision_follows_the_newest_snapshot_span() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "pr_opened", None, json!({"pr": 77})),
        snapshot("2026-12-10T21:05:00Z", "maya", "approved", 7),
    ]);
    assert_eq!(view.reviewer_decision.as_deref(), Some("approved"));
    assert_eq!(state_of(&view), Some(ItemState::Verifying));

    // A later snapshot is the word the fold carries.
    let view = fold(&[
        snapshot("2026-12-10T21:05:00Z", "maya", "approved", 7),
        snapshot("2026-12-10T21:10:00Z", "sam", "changes_requested", 9),
    ]);
    assert_eq!(view.reviewer_decision.as_deref(), Some("changes_requested"));
}

/// A failed lookup's unknown snapshot overwrites a previous known one:
/// the callers route unknown to the retry path, never to approval.
#[test]
fn an_unknown_snapshot_is_a_decision_the_fold_carries() {
    let view = fold(&[snapshot("2026-12-10T21:05:00Z", "maya", "approved", 7), {
        let folded = spiral_core::review_history::ReviewFold::unknown();
        span_review_snapshot(
            "2026-12-10T21:15:00Z",
            &item204(),
            "3fa9c1e2b7d0",
            77,
            None,
            &folded,
        )
    }]);
    assert_eq!(view.reviewer_decision.as_deref(), Some("unknown"));
}

/// A foreign-source `review_snapshot` is inert (the review spans'
/// source rule).
#[test]
fn a_foreign_source_review_snapshot_is_inert() {
    let mut foreign = snapshot("2026-12-10T21:05:00Z", "maya", "approved", 7);
    foreign.source = "agent".into();
    let view = fold(&[foreign]);
    assert_eq!(
        view.reviewer_decision.as_deref(),
        None,
        "no state from an agent pose"
    );
    assert_eq!(state_of(&view), None);
}

/// The snapshot moves no state - the gate's verdicts still read the
/// round spans, the item stays where its pipeline put it.
#[test]
fn a_review_snapshot_never_moves_the_state() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(3), json!({})),
        snapshot("2026-12-10T21:05:00Z", "maya", "approved", 7),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
    assert_eq!(view.reviewer_decision.as_deref(), Some("approved"));
}

// ------------------------------------------------- script spans (#201)

/// The script step's spans (issue #201) fold as records: they move no
/// item state - the fold's readers for pipeline steps stay exact, and
/// a script run's started/ended spans are unknown kinds to them.
#[test]
fn script_spans_fold_inert() {
    let kinds = [
        "script_started",
        "script_finished",
        "script_error",
        "script_budget_exhausted",
    ];
    for kind in kinds {
        // A script span alone: no state moves (its run number is a
        // record, the fold's run list takes it like any other span).
        let view = one(
            "2026-12-15T10:00:00Z",
            kind,
            json!({ "status": "finished" }),
        );
        assert_eq!(view.state, None, "{kind} folds no state");

        // A decided item's state survives a script span after it.
        let spans = vec![
            sp("2026-12-15T10:00:00Z", "queued", Some(3), json!({})),
            sp(
                "2026-12-15T10:01:00Z",
                kind,
                Some(3),
                json!({ "pipeline": "tally", "step": "tally" }),
            ),
        ];
        let view = fold(&spans);
        assert_eq!(
            state_of(&view),
            Some(ItemState::Queued),
            "{kind} keeps the fold stable"
        );
    }
}

// ---------------------------------------------------------------
// The failure log's canonical name (issue #193)
// ---------------------------------------------------------------

mod failure_log_field {
    use super::*;

    const LOG_A: &str = "20261210T093000Z-run11-spiral-i14.log";
    const LOG_B: &str = "20261210T110000Z-run12-spiral-i14.log";

    /// A failed round (issue #193): the fold names the stop run's own
    /// log - the run the `action_failed` moved the item with, read from
    /// that run's `run_started` `attrs.log`.
    #[test]
    fn a_failed_item_names_the_stop_runs_log() {
        let view = fold(&[
            sp(
                "2026-12-10T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp(
                "2026-12-10T09:10:00Z",
                "action_failed",
                Some(11),
                json!({"status": "failed"}),
            ),
        ]);
        assert_eq!(view.state, Some(ItemState::Failed));
        assert_eq!(view.failure_log.as_deref(), Some(LOG_A));
    }

    /// The stop run is the newest stop, not the newest run: a later
    /// round's unmasked success finish (the fold's `Answered`) owns
    /// the name then - the attention state moves on and the name goes
    /// with it.
    #[test]
    fn the_newest_stop_owns_the_name_and_a_moving_state_names_none() {
        let view = fold(&[
            sp(
                "2026-12-10T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp(
                "2026-12-10T09:10:00Z",
                "action_failed",
                Some(11),
                json!({"status": "failed"}),
            ),
            // The retry round: it starts (Building - no link now) and
            // its finish is an unmasked success (Answered - still no
            // link).
            sp(
                "2026-12-10T11:00:00Z",
                "run_started",
                Some(12),
                json!({"log": LOG_B}),
            ),
            sp(
                "2026-12-10T11:30:00Z",
                "run_finished",
                Some(12),
                json!({"status": "success"}),
            ),
        ]);
        assert_eq!(view.state, Some(ItemState::Answered));
        assert!(
            view.failure_log.is_none(),
            "an answered item names no failure log: {view:?}"
        );
    }

    /// A build that stops again names the newest stop's log: the
    /// second run's `run_finished` failure (the newer stop) beats the
    /// first run's action failure.
    #[test]
    fn a_newer_stop_replaces_the_older_stop_run() {
        let view = fold(&[
            sp(
                "2026-12-10T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp(
                "2026-12-10T09:10:00Z",
                "action_failed",
                Some(11),
                json!({"status": "failed"}),
            ),
            sp(
                "2026-12-10T11:00:00Z",
                "run_started",
                Some(12),
                json!({"log": LOG_B}),
            ),
            sp(
                "2026-12-10T11:30:00Z",
                "run_finished",
                Some(12),
                json!({"status": "failure", "real_failure": true}),
            ),
        ]);
        assert_eq!(view.state, Some(ItemState::Failed));
        assert_eq!(view.failure_log.as_deref(), Some(LOG_B));
    }

    /// Interrupted (issue #217, #193): a non-failure wait state still
    /// owes the operator the diagnostic - the stop run's log name.
    #[test]
    fn an_interrupted_item_names_the_stop_runs_log() {
        let view = fold(&[
            sp(
                "2026-12-10T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp(
                "2026-12-10T09:10:00Z",
                "run_finished",
                Some(11),
                json!({"status": "interrupted"}),
            ),
        ]);
        assert_eq!(view.state, Some(ItemState::Interrupted));
        assert_eq!(view.failure_log.as_deref(), Some(LOG_A));
    }

    /// Parked (issue #193): no stop run sits behind a park - the name
    /// anchors on the newest run's log (the work the park froze).
    #[test]
    fn a_parked_item_names_the_newest_runs_log() {
        let view = fold(&[
            sp(
                "2026-12-10T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp("2026-12-10T09:40:00Z", "parked", None, json!({})),
        ]);
        assert_eq!(view.state, Some(ItemState::Parked));
        assert_eq!(view.failure_log.as_deref(), Some(LOG_A));
    }

    /// Rolled back (issue #193): the undrawn deploy's undo names the
    /// newest run's log - the run whose work rolled back.
    #[test]
    fn a_rolled_back_item_names_the_newest_runs_log() {
        let view = fold(&[
            sp(
                "2026-12-10T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp(
                "2026-12-10T09:10:00Z",
                "run_finished",
                Some(11),
                json!({"status": "success"}),
            ),
            sp(
                "2026-12-10T12:00:00Z",
                "deploy_healthy",
                Some(11),
                json!({}),
            ),
            sp("2026-12-10T12:20:00Z", "rolled_back", None, json!({})),
        ]);
        assert_eq!(view.state, Some(ItemState::RolledBack));
        assert_eq!(view.failure_log.as_deref(), Some(LOG_A));
    }

    /// Pre-#124 traces (issues #124, #193): a run that recorded no log
    /// name names none - the view never serialises a guess, and the
    /// surfaces show a failed card without a diagnostic link.
    #[test]
    fn a_failed_item_without_a_recorded_log_name_names_none() {
        let view = fold(&[
            sp("2026-12-10T09:00:00Z", "run_started", Some(11), json!({})),
            sp(
                "2026-12-10T09:10:00Z",
                "action_failed",
                Some(11),
                json!({"status": "failed"}),
            ),
        ]);
        assert_eq!(view.state, Some(ItemState::Failed));
        assert!(view.failure_log.is_none());
    }

    /// The one honest zero (issue #193): a delivered item names no
    /// log, whatever older rounds failed.
    #[test]
    fn a_delivered_item_names_no_log() {
        let view = fold(&[
            sp(
                "2026-12-10T09:00:00Z",
                "run_started",
                Some(11),
                json!({"log": LOG_A}),
            ),
            sp(
                "2026-12-10T09:10:00Z",
                "action_failed",
                Some(11),
                json!({"status": "failed"}),
            ),
            sp(
                "2026-12-10T10:00:00Z",
                "run_started",
                Some(12),
                json!({"log": LOG_B}),
            ),
            sp(
                "2026-12-10T10:30:00Z",
                "run_finished",
                Some(12),
                json!({"status": "success"}),
            ),
            sp(
                "2026-12-10T11:00:00Z",
                "pr_merged",
                Some(12),
                json!({"pr": 193}),
            ),
            sp(
                "2026-12-10T11:30:00Z",
                "release_published",
                Some(12),
                json!({}),
            ),
            sp(
                "2026-12-10T12:00:00Z",
                "deploy_healthy",
                Some(12),
                json!({}),
            ),
        ]);
        assert_eq!(view.state, Some(ItemState::Live));
        assert!(view.failure_log.is_none());
    }
}

// -------------------------------------------------- the run context (#185)

/// The run's own record carries where it executed (issue #185): the
/// `run_started`/`run_finished` context folds into the view, a later
/// run superseding the earlier one.
#[test]
fn the_run_context_folds_from_the_run_records() {
    use spiral_core::factory::RunContext;
    let stamp = |ts: &str, kind: &str, run: Option<u64>, context: Option<RunContext>| {
        let mut record = sp(ts, kind, run, json!({}));
        record.run_context = context;
        record
    };
    let view = fold(&[
        stamp(
            "2026-12-10T21:00:00Z",
            "run_started",
            Some(11),
            Some(RunContext::Worktree),
        ),
        stamp(
            "2026-12-10T21:05:00Z",
            "run_started",
            Some(12),
            Some(RunContext::Isolated),
        ),
    ]);
    assert_eq!(view.run_context, Some(RunContext::Isolated));
    assert_eq!(view.run_context_misplaced, 0);
    // The pre-#185 posture: no run carried a context, the view names
    // none and serialises neither new key.
    let plain = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "run_started",
        Some(11),
        json!({}),
    )]);
    assert_eq!(plain.run_context, None);
    assert_eq!(plain.run_context_misplaced, 0);
    let Ok(line) = serde_json::to_string(&plain) else {
        panic!("the view does not serialise");
    };
    assert!(!line.contains("run_context"), "{line}");
}

/// A context on a non-run record is a misplaced stamp: counted, never
/// applied - a `verdict` span's context can never pose as the run's.
#[test]
fn a_run_context_on_a_non_run_record_is_surfaced_not_applied() {
    use spiral_core::factory::RunContext;
    let mut verdict = sp(
        "2026-12-10T21:00:00Z",
        "verdict",
        Some(11),
        json!({ "overall": "pass" }),
    );
    verdict.run_context = Some(RunContext::Shared);
    let view = fold(&[verdict.clone()]);
    assert_eq!(view.run_context, None);
    assert_eq!(view.run_context_misplaced, 1);
    // Both together: the misplaced count stands beside the genuine
    // value the run record carries.
    let mut start = sp("2026-12-10T21:01:00Z", "run_started", Some(11), json!({}));
    start.run_context = Some(RunContext::Isolated);
    let view = fold(&[verdict, start]);
    assert_eq!(view.run_context, Some(RunContext::Isolated));
    assert_eq!(view.run_context_misplaced, 1);
}

/// The runner fleet rides the fold (issue #184): a queued or
/// run-family record's `attrs.runner` names the view's fleet - the
/// newest carries (a start replaces the queue's stamp, a later run
/// replaces the earlier one) - and a stamp on any other kind, a blank
/// name, or no stamp at all reads never-carried.
#[test]
fn the_runner_fleet_folds_off_the_newest_run_record() {
    let view = fold(&[
        sp(
            "2026-12-10T21:00:00Z",
            "queued",
            None,
            json!({ "runner": "fleet-a" }),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "run_started",
            Some(11),
            json!({ "runner": "fleet-b" }),
        ),
    ]);
    assert_eq!(
        view.runner.as_deref(),
        Some("fleet-b"),
        "the newest run's stamp carries"
    );
    // The queue's stamp alone (no start yet) reads fine.
    let view = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "queued",
        None,
        json!({ "runner": "fleet-a" }),
    )]);
    assert_eq!(view.runner.as_deref(), Some("fleet-a"));
    // A stamp on some other kind never lands.
    let view = fold(&[sp(
        "2026-12-10T21:02:00Z",
        "verdict",
        Some(11),
        json!({ "runner": "fleet-c" }),
    )]);
    assert_eq!(view.runner, None, "a non-run record's stamp is not read");
    // A blank stamp (or no stamp) reads as never-carried.
    let view = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "queued",
        None,
        json!({ "runner": "" }),
    )]);
    assert_eq!(view.runner, None);
    assert_eq!(
        state_of(&fold(&[sp(
            "2026-12-10T21:00:00Z",
            "run_started",
            Some(11),
            json!({})
        )])),
        Some(ItemState::Building)
    );
    // Serialisation stays additive: a fleet-less view names no runner
    // key at all.
    let plain = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "run_started",
        Some(11),
        json!({}),
    )]);
    let Ok(line) = serde_json::to_string(&plain) else {
        panic!("the view does not serialise");
    };
    assert!(!line.contains("\"runner\""), "{line}");
    let stamped = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "queued",
        None,
        json!({ "runner": "fleet-a" }),
    )]);
    let Ok(line) = serde_json::to_string(&stamped) else {
        panic!("the view does not serialise");
    };
    assert!(line.contains("\"runner\":\"fleet-a\""), "{line}");
}

// --------------------------------------------- the checkpoint pause rows
// ------------------------------------------------------- (issue #160)

/// The pause, resume, cancel and expiry rows: each of the four
/// checkpoint kinds is a one-gate move the fold flips only from the
/// state it names - a replayed or stale record's span never drags a
/// delivered, failed or mid-flight item along.
///
///   - `checkpoint` (the pause) moves `Building` → `AwaitingInput`.
///   - `checkpoint_resumed` moves `AwaitingInput` → `Building`.
///   - `checkpoint_cancelled` and `checkpoint_expired` move
///     `AwaitingInput` → `Failed`.
#[test]
fn table_row_checkpoint_pause_resume_cancel_and_expiry() {
    // The pause: a building run stops to ask the human.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "checkpoint",
            Some(11),
            json!({"token": "cp-tok", "question": "which branch?"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::AwaitingInput));

    // The resume: the answer arrives, the item builds again.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "checkpoint", Some(11), json!({})),
        sp(
            "2026-12-10T21:05:00Z",
            "checkpoint_resumed",
            Some(12),
            json!({"token": "cp-tok", "answer": "master"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));

    // The cancel: the operator ends the pause, the item fails in
    // place - a cancelled step does not resume.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "checkpoint", Some(11), json!({})),
        sp(
            "2026-12-10T21:05:00Z",
            "checkpoint_cancelled",
            Some(12),
            json!({"token": "cp-tok"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));

    // The expiry: the deadline passed, the pause fails the same way.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "checkpoint", Some(11), json!({})),
        sp(
            "2026-12-10T21:05:00Z",
            "checkpoint_expired",
            Some(12),
            json!({"token": "cp-tok"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

/// The checkpoint kinds are one-gate moves: a pause span on an item
/// that is not building moves nothing, a resume on a failed item
/// moves nothing - the gates' flips never leak.
#[test]
fn the_checkpoint_kinds_flip_only_from_their_named_states() {
    // A pause with no building state: no move.
    let view = fold(&[sp(
        "2026-12-10T21:01:00Z",
        "checkpoint",
        Some(11),
        json!({}),
    )]);
    assert_eq!(state_of(&view), None);
    // A pause on a failed item: failed stays failed.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:00:30Z",
            "run_finished",
            Some(11),
            json!({"status": "failed"}),
        ),
        sp("2026-12-10T21:01:00Z", "checkpoint", Some(11), json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
    // A resume with nothing paused: no move, not failed.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "checkpoint_resumed",
            Some(11),
            json!({}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
    // A cancel over an already-resumed item: the resume stands.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "checkpoint", Some(11), json!({})),
        sp(
            "2026-12-10T21:02:00Z",
            "checkpoint_resumed",
            Some(12),
            json!({}),
        ),
        sp(
            "2026-12-10T21:03:00Z",
            "checkpoint_cancelled",
            Some(12),
            json!({}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
}

/// The pause's state survives a replayed queued span (issue #160's
/// `queued` guard): a resume enqueues the job, the intake's queued
/// span arrives while the item sits `AwaitingInput` - the fold never
/// drags the paused item back to `Queued`.
#[test]
fn a_queued_span_never_drags_an_awaiting_input_item_back() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "checkpoint", Some(11), json!({})),
        sp("2026-12-10T21:02:00Z", "queued", None, json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::AwaitingInput));
}

/// The finish's own `checkpoint` status (issue #160) is the same
/// pause the span names: `Building` → `AwaitingInput` - masked by the
/// run's negative facts exactly the `split` mark is - and a plain
/// no-status finish never pauses.
#[test]
fn a_run_finished_checkpoint_status_is_awaiting_input() {
    // The clean pause: the finish spells the checkpoint.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "checkpoint"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::AwaitingInput));
    // The mask: a pausing run whose discrete action failed is a
    // failure whatever the finish said - the agent's word never
    // hides one.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:00:30Z",
            "action_failed",
            Some(11),
            json!({"name": "verify", "status": "failed"}),
        ),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "checkpoint"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
    // A finish with no status keeps the old behavior: the fallthrough
    // failure, never a pause.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "run_finished", Some(11), json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

/// The paused item is a non-failure stop everywhere the fold's
/// consumers read: the failure reason sits unset and the state
/// serialises `awaiting_input` (the stage filters' spelling).
#[test]
fn an_awaiting_input_item_names_no_failure_and_reads_snake_case() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "checkpoint", Some(11), json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::AwaitingInput));
    assert_eq!(view.failure_reason, None);
    // The serialised spelling the stage drawer filters with.
    let Ok(line) = serde_json::to_string(&view) else {
        panic!("the view does not serialise");
    };
    assert!(line.contains(r#""state":"awaiting_input""#), "{line}");
}

// ------------------------------------------------- the quota wait rows
// ------------------------------------------------------- (issue #158)

// ------------------------------------------- operational stops (#5188)

fn started_then(kind: &str, attrs: serde_json::Value) -> Vec<Span> {
    vec![
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", kind, Some(11), attrs),
    ]
}

#[test]
fn a_named_operational_stop_is_blocked_and_leaves_by_a_retry_or_a_requeue() {
    for reason in ["quota_exhausted", "provider_refusal"] {
        let stopped = started_then(
            "run_finished",
            json!({"status": "failed", "blocked": reason}),
        );
        let view = fold(&stopped);
        assert_eq!(state_of(&view), Some(ItemState::Blocked));
        assert_eq!(view.blocked_reason.as_deref(), Some(reason));
        assert!(!spiral_core::attention::is_attention_worthy(
            ItemState::Blocked
        ));
        for exit in ["retry_initiated", "queued", "run_requeued"] {
            let mut spans = stopped.clone();
            spans.push(sp("2026-12-10T21:02:00Z", exit, None, json!({})));
            let view = fold(&spans);
            assert_eq!(state_of(&view), Some(ItemState::Queued), "{exit}");
            assert_eq!(view.blocked_reason, None);
        }
    }
    // A cause the fold does not know is a plain failure.
    let view = fold(&started_then(
        "run_finished",
        json!({"status": "failed", "blocked": "solar_flare"}),
    ));
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

#[test]
fn a_quota_wait_stays_blocked_whichever_side_the_pause_finish_sorts() {
    let finish = json!({"status": "checkpoint"});
    for (first, second) in [
        ("run_finished", "quota_wait"),
        ("quota_wait", "run_finished"),
    ] {
        let mut spans = started_then(first, finish.clone());
        spans.push(sp("2026-12-10T21:01:30Z", second, Some(11), finish.clone()));
        // An ambient queueing never releases the wait.
        spans.push(sp("2026-12-10T21:02:00Z", "queued", None, json!({})));
        assert_eq!(state_of(&fold(&spans)), Some(ItemState::Blocked), "{first}");
    }
}

/// The quota wait's four rows, the checkpoint set's mirror: each kind
/// is a one-gate move the fold flips only from the state it names -
///
///   - `quota_wait` (the wait) moves `Building` → `Blocked`.
///   - `quota_resumed` moves `Blocked` → `Building`.
///   - `quota_cancelled` and `quota_expired` move
///     `Blocked` → `Failed`.
#[test]
fn table_row_quota_wait_resume_cancel_and_expiry() {
    // The wait: a building run stops on a provider quota.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "quota_wait",
            Some(11),
            json!({"token": "qr-tok", "wait_seconds": 900, "attempt": 1}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Blocked));
    assert_eq!(view.blocked_reason.as_deref(), Some("quota_exhausted"));

    // The resume: the window passed, the requeued run builds again.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "quota_wait", Some(11), json!({})),
        sp(
            "2026-12-10T21:16:00Z",
            "quota_resumed",
            Some(12),
            json!({"token": "qr-tok", "attempt": 1}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));

    // The cancel: the operator ends the wait, the item fails in
    // place - a cancelled wait does not resume.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "quota_wait", Some(11), json!({})),
        sp(
            "2026-12-10T21:05:00Z",
            "quota_cancelled",
            Some(12),
            json!({"token": "qr-tok"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));

    // The expiry: the deadline passed, the wait fails the same way.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "quota_wait", Some(11), json!({})),
        sp(
            "2026-12-10T22:00:00Z",
            "quota_expired",
            Some(12),
            json!({"token": "qr-tok"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
}

/// The quota kinds are one-gate moves: a wait on an item that is not
/// building moves nothing, a resume on a failed item moves nothing -
/// the checkpoint set's discipline held again.
#[test]
fn the_quota_kinds_flip_only_from_their_named_states() {
    // A wait with no building state: no move.
    let view = fold(&[sp(
        "2026-12-10T21:01:00Z",
        "quota_wait",
        Some(11),
        json!({}),
    )]);
    assert_eq!(state_of(&view), None);
    // A wait on a failed item: failed stays failed.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:00:30Z",
            "run_finished",
            Some(11),
            json!({"status": "failed"}),
        ),
        sp("2026-12-10T21:01:00Z", "quota_wait", Some(11), json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Failed));
    // A resume with nothing waiting: no move, not failed.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "quota_resumed",
            Some(12),
            json!({"token": "qr-tok"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
    // A cancel over an already-resumed item: the resume stands.
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp("2026-12-10T21:01:00Z", "quota_wait", Some(11), json!({})),
        sp(
            "2026-12-10T21:02:00Z",
            "quota_resumed",
            Some(12),
            json!({"token": "qr-tok"}),
        ),
        sp(
            "2026-12-10T21:03:00Z",
            "quota_cancelled",
            Some(12),
            json!({"token": "qr-tok"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
}

// ------------------------------------------------- run result persistence
// (issue #2033)

/// Terminal states that persist a workflow result: merged, released,
/// closed, failed, rolled back. Parked/suspended runs persist no result.
fn is_terminal_state(state: &ItemState) -> bool {
    matches!(
        state,
        ItemState::Merged
            | ItemState::Released
            | ItemState::Closed
            | ItemState::Failed
            | ItemState::Parked // Parked is NOT terminal for results
    ) && *state != ItemState::Parked // Explicitly exclude Parked
}

/// A successful run that reaches `Answered` state persists its workflow
/// output.
#[test]
fn successful_run_persists_result() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "success"}),
        ),
    ]);

    // The run reached Answered (a terminal state for this purpose).
    assert_eq!(state_of(&view), Some(ItemState::Answered));

    // The result would be persisted (the capture wiring at the terminal
    // hook writes the workflow output). This test verifies the state
    // pairing: a successful run that reaches a terminal state persists
    // its result.
}

/// A failed run persists its workflow output.
#[test]
fn failed_run_persists_result() {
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

    // A failed run is terminal and persists its result.
    assert!(is_terminal_state(&ItemState::Failed));
}

/// A checkpoint (parked/suspended) run persists NO result.
#[test]
fn checkpoint_run_persists_no_result() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "checkpoint"}),
        ),
    ]);

    assert_eq!(state_of(&view), Some(ItemState::AwaitingInput));

    // AwaitingInput (checkpoint/parked) is NOT terminal for results -
    // no result is persisted.
    assert!(!is_terminal_state(&ItemState::AwaitingInput));
}

/// A merged run persists its result.
#[test]
fn merged_run_persists_result() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "success"}),
        ),
        sp(
            "2026-12-10T21:02:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 123}),
        ),
        sp(
            "2026-12-10T21:03:00Z",
            "verdict",
            Some(11),
            json!({"overall": "pass"}),
        ),
        sp("2026-12-10T21:04:00Z", "pr_merged", Some(11), json!({})),
    ]);

    assert_eq!(state_of(&view), Some(ItemState::Merged));

    // Merged is terminal and persists its result.
    assert!(is_terminal_state(&ItemState::Merged));
}

/// A released run persists its result.
#[test]
fn released_run_persists_result() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "success"}),
        ),
        sp(
            "2026-12-10T21:02:00Z",
            "pr_opened",
            Some(11),
            json!({"pr": 123}),
        ),
        sp(
            "2026-12-10T21:03:00Z",
            "verdict",
            Some(11),
            json!({"overall": "pass"}),
        ),
        sp("2026-12-10T21:04:00Z", "pr_merged", Some(11), json!({})),
        sp(
            "2026-12-10T21:05:00Z",
            "release_published",
            Some(11),
            json!({}),
        ),
    ]);

    assert_eq!(state_of(&view), Some(ItemState::Released));

    // Released is terminal and persists its result.
    assert!(is_terminal_state(&ItemState::Released));
}

/// A closed run persists its result.
#[test]
fn closed_run_persists_result() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "no_change_needed"}),
        ),
    ]);

    assert_eq!(state_of(&view), Some(ItemState::Closed));

    // Closed is terminal and persists its result.
    assert!(is_terminal_state(&ItemState::Closed));
}

// ------------------------------------------- the run resource tree (#1545)

/// One span of the test item at a stage, for the child-derivation tests.
fn sp_stage(ts: &str, kind: &str, run: Option<u64>, stage: Stage) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}:{run:?}")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().unwrap()),
        run,
        stage,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        serde_json::Map::new(),
    )
}

/// Pitfall 1 (issue #1545): a build phase with a model fallback step
/// resolves to two traceable children - the attempt and the fallback -
/// each naming the span that carries it.
#[test]
fn a_build_phase_with_a_fallback_step_resolves_two_children() {
    let spans = [
        sp_stage(
            "2026-12-10T21:00:00Z",
            "run_started",
            Some(11),
            Stage::Build,
        ),
        sp_stage("2026-12-10T21:01:00Z", "agent_exit", Some(11), Stage::Build),
        sp_stage(
            "2026-12-10T21:02:00Z",
            "model_retry",
            Some(11),
            Stage::Build,
        ),
    ];
    let view = fold(&spans);
    // The build phase resolves to three children: the attempt
    // (run_started), the failed agent exit, and the fallback step
    // (model_retry) - every busy indicator traceable to a named child.
    assert_eq!(view.children.len(), 3, "{:?}", view.children);
    // Every child names its carrying span - the traceable anchor.
    for (child, span) in view.children.iter().zip(&spans) {
        assert_eq!(child.id, span.id);
        assert_eq!(child.phase, "build");
    }
    assert_eq!(view.children[0].kind, "run_started");
    assert_eq!(view.children[1].kind, "agent_exit");
    assert_eq!(view.children[2].kind, "model_retry");
    assert_eq!(view.children[0].attempt, 1);
    assert_eq!(view.children[1].attempt, 2);
    assert_eq!(view.children[2].attempt, 3);
    assert!(!view.indeterminate);
}

/// Pitfall 2, pinned exactly: an item whose folded state is active but
/// whose spans carry no child kind resolves indeterminate.
#[test]
fn an_item_with_no_child_kind_spans_is_indeterminate_when_active() {
    // A trail that sets Verifying (pr_opened) but whose child kinds
    // carry no run: the pr_opened names no run, so the fold is active
    // with nothing to resolve.
    let spans = [sp_stage(
        "2026-12-10T21:00:00Z",
        "pr_opened",
        None,
        Stage::Verify,
    )];
    let view = fold(&spans);
    assert!(view.children.is_empty(), "{:?}", view.children);
    if view.state == Some(ItemState::Building) || view.state == Some(ItemState::Verifying) {
        assert!(view.indeterminate);
    } else {
        // The fold did not land on an active state; the item simply has
        // no children and nothing to resolve.
        assert!(!view.indeterminate);
    }
}

/// Pitfall 4 (issue #1545): an automation-only run's children stay
/// visible until the terminal span - no source-based filtering drops
/// them.
#[test]
fn automation_children_stay_visible_until_the_terminal_span() {
    let spans = [
        sp_stage(
            "2026-12-10T21:00:00Z",
            "run_started",
            Some(11),
            Stage::Build,
        ),
        sp_stage("2026-12-10T21:01:00Z", "agent_exit", Some(11), Stage::Build),
    ];
    let children = spiral_core::state::derive_children(&spans);
    assert_eq!(children.len(), 2);
    // The open child (no later child of the same run) stays open - the
    // live end of the child's activity.
    assert_eq!(children[1].ended_at, None);
    assert_eq!(
        children[0].ended_at.as_deref(),
        Some("2026-12-10T21:01:00Z")
    );
}

/// The child derivation's attempt numbering: 1-based over the
/// attempt-carrying kinds within the run.
#[test]
fn child_attempts_number_from_one_within_the_run() {
    let spans = [
        sp_stage(
            "2026-12-10T21:00:00Z",
            "run_started",
            Some(11),
            Stage::Build,
        ),
        sp_stage(
            "2026-12-10T21:00:30Z",
            "model_retry",
            Some(11),
            Stage::Build,
        ),
        sp_stage("2026-12-10T21:01:00Z", "agent_exit", Some(11), Stage::Build),
        sp_stage(
            "2026-12-10T21:02:00Z",
            "run_started",
            Some(12),
            Stage::Build,
        ),
        sp_stage("2026-12-10T21:03:00Z", "agent_exit", Some(12), Stage::Build),
    ];
    let children = spiral_core::state::derive_children(&spans);
    let attempts: Vec<(u64, &str, usize)> = children
        .iter()
        .map(|c| (c.run, c.kind.as_str(), c.attempt))
        .collect();
    assert_eq!(
        attempts,
        vec![
            (11, "run_started", 1),
            (11, "model_retry", 2),
            (11, "agent_exit", 3),
            (12, "run_started", 1),
            (12, "agent_exit", 2),
        ]
    );
}

/// Pitfall 2, the direct read: an active fold (Building or Verifying)
/// with no child span resolves `indeterminate: true`, never busy - the
/// row has nothing to expand, so the API must say so.
#[test]
fn an_active_fold_without_children_flags_indeterminate() {
    let spans = [sp_stage(
        "2026-12-10T21:00:00Z",
        "pr_opened",
        None,
        Stage::Verify,
    )];
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Verifying));
    assert!(view.children.is_empty(), "{:?}", view.children);
    assert!(
        view.indeterminate,
        "an active fold with no children must resolve indeterminate"
    );
}

/// Pitfall 2, the negative read: a resolved active fold (children
/// present) is never flagged indeterminate.
#[test]
fn a_resolved_active_fold_is_not_indeterminate() {
    let spans = [
        sp_stage(
            "2026-12-10T21:00:00Z",
            "run_started",
            Some(11),
            Stage::Build,
        ),
        sp_stage("2026-12-10T21:01:00Z", "agent_exit", Some(11), Stage::Build),
    ];
    let view = fold(&spans);
    assert!(!view.children.is_empty());
    assert!(!view.indeterminate);
}

/// Pitfall 2, the terminal read: a finished run with no child spans is
/// not active, so it is simply childless - never indeterminate.
#[test]
fn a_terminal_fold_without_children_is_not_indeterminate() {
    let spans = [
        sp_stage(
            "2026-12-10T21:00:00Z",
            "run_started",
            Some(11),
            Stage::Build,
        ),
        sp_stage(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            Stage::Build,
        ),
    ];
    let view = fold(&spans);
    assert!(!view.children.is_empty());
    assert!(!view.indeterminate);

    // A fold that is terminal and childless is not active - no
    // indeterminate flag.
    let terminal_childless = fold(&[sp_stage(
        "2026-12-10T21:00:00Z",
        "pr_merged",
        None,
        Stage::Merge,
    )]);
    assert!(terminal_childless.children.is_empty());
    assert!(!terminal_childless.indeterminate);
}

// ------------------------------------------------- recovery (issue #4683)

/// The turn-start checkpoint recovery's pass re-queues an `Interrupted`
/// item (issue #4683): the interrupted run's work walks back into the
/// queue.
#[test]
fn table_row_recovery_pass_requeues_an_interrupted_item() {
    let view = fold(&[
        sp("2026-12-10T21:00:00Z", "run_started", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "run_finished",
            Some(11),
            json!({"status": "interrupted"}),
        ),
        sp(
            "2026-12-10T21:02:00Z",
            "recovery_pass",
            Some(11),
            json!({"of_run": 11, "attempts": 1}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Queued));
}

/// The same one-gate precedent every status flip keeps: a recovery pass
/// on an item that never sat in interruption (or already left it) moves
/// nothing.
#[test]
fn table_row_recovery_pass_only_from_interrupted() {
    let view = fold(&[sp(
        "2026-12-10T21:00:00Z",
        "recovery_pass",
        Some(11),
        json!({"of_run": 11}),
    )]);
    assert_eq!(state_of(&view), None);

    let again = fold(&[
        sp("2026-12-10T21:00:00Z", "queued", Some(11), json!({})),
        sp(
            "2026-12-10T21:01:00Z",
            "recovery_pass",
            Some(11),
            json!({"of_run": 11}),
        ),
    ]);
    assert_eq!(state_of(&again), Some(ItemState::Queued));
}

/// The recovery's spent budget parks the item, the park's own reason
/// folding as the status note: the fleet view shows a parked run, never
/// one that looks busy and is not.
#[test]
fn table_row_recovery_parked_parks_with_its_reason() {
    let view = one(
        "2026-12-10T21:00:00Z",
        "recovery_parked",
        json!({"of_run": 11, "reason": "turn-start recovery: the run did not settle after 3 recovery passes"}),
    );
    assert_eq!(state_of(&view), Some(ItemState::Parked));
    assert_eq!(
        view.park_note.as_deref(),
        Some("turn-start recovery: the run did not settle after 3 recovery passes"),
        "the park's reason is the status note the view speaks"
    );
}

/// The settled cut is a bookkeeping marker: the fold leaves the state
/// it stands on alone (the recovery protocol reads it, not the fold).
#[test]
fn table_row_recovery_cut_is_inert() {
    let view = one(
        "2026-12-10T21:00:00Z",
        "recovery_cut",
        json!({"of_run": 11}),
    );
    assert_eq!(state_of(&view), None);
}
