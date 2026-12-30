//! Acceptance tests for the run scorecard (issue #17, ADR-0001 F7/D8):
//! one test per field of the spec table, the outcome rows
//! (`shipped`/`parked`/`answered`/`failed`/`in_flight`), the time-window
//! attribution of runless spans, and the RFC 3339 → epoch helper. The
//! purity of `scorecards` needs no test here - `tests/purity.rs` scans
//! the whole crate.

use serde_json::{json, Value};
use spiral_core::scorecard::{rfc3339_utc_to_epoch, scorecards, Outcome};
use spiral_core::span::{span_id, ItemRef, Span, Stage};

const ITEM: &str = "masoudghanbarii/spiral#17";

/// One span of the test item, with a run number and arbitrary attrs.
fn sp(ts: &str, kind: &str, run: Option<u64>, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().unwrap()),
        run,
        Stage::Run,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// One runless span (the GitHub-derived facts carry no run number,
/// ADR-0001 F6) - attributed to a run by its time window.
fn fact(ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("github", &format!("{ts}:{kind}")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().unwrap()),
        None,
        Stage::Verify,
        kind,
        "github",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// A successful one-span run, the base most outcome tests extend.
fn answered_run(run: u64) -> Vec<Span> {
    vec![
        sp("2026-12-10T09:00:00Z", "run_started", Some(run), json!({})),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(run),
            json!({"status": "success"}),
        ),
    ]
}

/// The normal chain: start, the agent's exit, the runner's finish.
fn answered_run_with_exit(run: u64) -> Vec<Span> {
    let mut spans = answered_run(run);
    // Inserted after the start: `scorecards` is order-independent.
    spans.push(sp(
        "2026-12-10T09:45:00Z",
        "agent_exit",
        Some(run),
        json!({"exit_code": 0, "duration_s": 2700.0}),
    ));
    spans
}

/// A run the empty-run gate failed at the wire (issue #177): the agent
/// left, its worktree read empty, the runner recorded the finish as
/// `failed` - no `empty_run` span here yet (the caller appends it).
fn failed_empty_run(run: u64) -> Vec<Span> {
    vec![
        sp("2026-12-10T09:00:00Z", "run_started", Some(run), json!({})),
        sp(
            "2026-12-10T09:45:00Z",
            "agent_exit",
            Some(run),
            json!({"exit_code": 0, "duration_s": 2700.0}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(run),
            json!({"status": "failed"}),
        ),
    ]
}

/// A runless-fact span inside run 5's window (GitHub-derived facts
/// carry no run number).
fn fit_ts(ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    fact(ts, kind, attrs)
}

// ------------------------------------------------------------ the table

/// `item` and `run` are the scorecard's identity.
#[test]
fn identity_item_and_run() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp("2026-12-10T10:00:00Z", "run_finished", Some(5), json!({})),
    ]);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].item, Some(ITEM.parse::<ItemRef>().unwrap()));
    assert_eq!(cards[0].run, 5);
}

/// `factory` is the `factory` value of the `run_started` span.
#[test]
fn factory_is_the_run_started_span_factory() {
    let mut started = sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({}));
    started.factory = "abc123def456".into();
    let mut other = sp("2026-12-10T12:00:00Z", "run_started", Some(6), json!({}));
    other.factory = "777000777000".into();
    let cards = scorecards(&[started.clone(), other.clone()]);
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].factory, "abc123def456");
    assert_eq!(cards[1].factory, "777000777000");
    assert_ne!(cards[0].factory, other.factory, "per-run, not per-trace");
}

// ------------------------------------------------- source_identity (#106)

/// A run's scorecard carries the item's intake `source_identity` - the
/// first-carried one of the item's spans (issue #106) - so the metrics
/// layer can group finished runs under the stable identity without
/// re-reading the spans.
#[test]
fn scorecard_carries_the_first_carried_source_identity() {
    let mut attributed = sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({}));
    attributed.source_identity = Some("github-bot-42".into());
    let mut later = sp("2026-12-10T09:30:00Z", "ci_completed", Some(5), json!({}));
    later.source_identity = Some("github-user-7".into());
    let cards = scorecards(&[attributed.clone(), later.clone()]);
    assert_eq!(
        cards[0].source_identity.as_deref(),
        Some("github-bot-42"),
        "the first-carried identity, not the last"
    );
    // A store whose first-carried spelling is the only one: the card
    // carries that one.
    let mut only_later = sp("2026-12-10T09:00:00Z", "run_started", Some(6), json!({}));
    only_later.source_identity = Some("github-user-7".into());
    assert_eq!(
        scorecards(&[only_later])[0].source_identity.as_deref(),
        Some("github-user-7")
    );
}

/// A pre-#106 item's card leaves `source_identity` unset: the card
/// serialises exactly as before (the API omits the key), and `by_source`
/// routes it under `unknown`.
#[test]
fn scorecard_of_unattributed_spans_has_no_source_identity() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp("2026-12-10T10:00:00Z", "run_finished", Some(5), json!({})),
    ]);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].source_identity, None);
}

// ------------------------------------------------- action failures (#151)

/// The criterion-7 regression (issue #151): a run whose discrete actions
/// include a `failed` action is never reported as fully successful. The
/// card counts the failures and a successful finish without a pull
/// request scores `Failed` - the green-run-with-failures mask, the
/// scorecard's mirror of the item fold's mask.
#[test]
fn a_failed_action_counts_on_the_card_and_masks_the_answered_outcome() {
    let mut spans = answered_run(5);
    // Two actions, one good and one failed: the run is not clean.
    spans.push(sp(
        "2026-12-10T09:20:00Z",
        "action_failed",
        Some(5),
        json!({
            "action": "file_edit",
            "target": "rust/crates/spiral-core/src/state.rs",
            "status": "succeeded",
        }),
    ));
    spans.push(sp(
        "2026-12-10T09:30:00Z",
        "action_failed",
        Some(5),
        json!({
            "action": "command",
            "target": "cargo test -p spiral-core",
            "status": "failed",
            "reason": "exit 101",
        }),
    ));
    let card = &scorecards(&spans)[0];
    assert_eq!(card.action_failures, 1);
    assert_eq!(card.action_ambiguous, 0);
    assert_eq!(card.outcome, Outcome::Failed, "not fully successful");
}

/// An ambiguous action (an empty change list, say) also keeps the run
/// from scoring `Answered`: surfaced on the card, never a silent
/// success (issue #151).
#[test]
fn an_ambiguous_action_counts_on_the_card_and_masks_the_answered_outcome() {
    let mut spans = answered_run(6);
    spans.push(sp(
        "2026-12-10T09:30:00Z",
        "action_failed",
        Some(6),
        json!({
            "action": "file_edit",
            "target": "README.md",
            "status": "ambiguous",
        }),
    ));
    let card = &scorecards(&spans)[0];
    assert_eq!(card.action_failures, 0);
    assert_eq!(card.action_ambiguous, 1);
    assert_eq!(card.outcome, Outcome::Failed, "not fully successful");
}

/// A run whose actions all carry the explicit `succeeded` status stays
/// `Answered`: the mask is the failure mask, not an action-count mask.
#[test]
fn succeeded_actions_do_not_mask_the_answered_outcome() {
    let mut spans = answered_run(7);
    spans.push(sp(
        "2026-12-10T09:20:00Z",
        "action_failed",
        Some(7),
        json!({
            "action": "tool_call",
            "target": "verifier:pr-90",
            "status": "succeeded",
        }),
    ));
    let card = &scorecards(&spans)[0];
    assert_eq!(card.action_failures, 0);
    assert_eq!(card.action_ambiguous, 0);
    assert_eq!(card.outcome, Outcome::Answered);
}

/// A `Shipped` run keeps its repo fact (the merge is real) - the mask
/// corrects only the agent-reported success (issue #151), and the card
/// still carries the in-run failure count.
#[test]
fn the_action_mask_corrects_only_the_agent_reported_success() {
    let mut spans = answered_run(5);
    spans.push(sp(
        "2026-12-10T09:30:00Z",
        "pr_opened",
        Some(5),
        json!({"pr": 90}),
    ));
    spans.push(fact("2026-12-10T10:30:00Z", "pr_merged", json!({})));
    spans.push(sp(
        "2026-12-10T10:20:00Z",
        "action_failed",
        Some(5),
        json!({
            "action": "file_edit",
            "target": "docs/capabilities.md",
            "status": "failed",
            "reason": "patch does not apply",
        }),
    ));
    let card = &scorecards(&spans)[0];
    assert_eq!(card.action_failures, 1);
    assert_eq!(card.outcome, Outcome::Shipped);
}

/// A runless `action_failed` span inside the run's time window lands on
/// the run's card (the ADR-0001 F6 window attribution).
#[test]
fn a_runless_failed_action_inside_the_window_counts_on_the_run() {
    let mut spans = answered_run(5);
    spans.push(fact(
        "2026-12-10T09:40:00Z",
        "action_failed",
        json!({
            "action": "tool_call",
            "target": "linter",
            "status": "failed",
        }),
    ));
    let card = &scorecards(&spans)[0];
    assert_eq!(card.action_failures, 1);
    assert_eq!(card.outcome, Outcome::Failed);
}

/// A runless `action_failed` span before the run's window belongs to no
/// card (the same rule every runless span obeys - the window opens at
/// `run_started` and, with no later run, never closes).
#[test]
fn a_runless_failed_action_outside_the_window_counts_on_no_run() {
    let mut spans = answered_run(5);
    spans.push(fact(
        "2026-12-10T08:30:00Z",
        "action_failed",
        json!({
            "action": "tool_call",
            "target": "linter",
            "status": "failed",
        }),
    ));
    assert_eq!(scorecards(&spans)[0].action_failures, 0);
}

/// A pre-#151 card (no action spans) carries zero counters: additive
/// fields, the shape of the old lines plus two zeros.
#[test]
fn cards_without_action_spans_carry_zero_counters() {
    assert_eq!(scorecards(&answered_run(5))[0].action_failures, 0);
    assert_eq!(scorecards(&answered_run(5))[0].action_ambiguous, 0);
}

/// `model` is `attrs.model` of the last `run_started` or `model_retry`
/// span of the run.
#[test]
fn model_is_the_last_run_started_or_model_retry_model() {
    let cards = scorecards(&[
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(5),
            json!({"model": "ollama-cloud/glm"}),
        ),
        sp(
            "2026-12-10T09:30:00Z",
            "run_started",
            Some(5),
            json!({"model": "llamacpp/qwen"}),
        ),
        sp("2026-12-10T10:00:00Z", "run_finished", Some(5), json!({})),
    ]);
    assert_eq!(cards[0].model.as_deref(), Some("llamacpp/qwen"));

    let retry = scorecards(&[
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(5),
            json!({"model": "ollama-cloud/glm"}),
        ),
        sp(
            "2026-12-10T09:10:00Z",
            "model_retry",
            Some(5),
            json!({"model": "llamacpp/qwen"}),
        ),
        sp("2026-12-10T10:00:00Z", "run_finished", Some(5), json!({})),
    ]);
    assert_eq!(retry[0].model.as_deref(), Some("llamacpp/qwen"));
}

/// A run without `model` attrs anywhere scores `model: None`.
#[test]
fn model_is_none_without_a_model_attr() {
    let cards = scorecards(&answered_run(5));
    assert_eq!(cards[0].model, None);
}

/// `fallbacks` counts the `model_retry` spans.
#[test]
fn fallbacks_counts_model_retry_spans() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp("2026-12-10T09:10:00Z", "model_retry", Some(5), json!({})),
        sp("2026-12-10T09:20:00Z", "model_retry", Some(5), json!({})),
        sp("2026-12-10T10:00:00Z", "run_finished", Some(5), json!({})),
    ]);
    assert_eq!(cards[0].fallbacks, 2);
    assert_eq!(scorecards(&answered_run(5))[0].fallbacks, 0);
}

/// `ci_runs` counts the `ci_completed` spans.
#[test]
fn ci_runs_counts_ci_completed_spans() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        fact(
            "2026-12-10T09:40:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
        sp("2026-12-10T10:00:00Z", "run_finished", Some(5), json!({})),
    ]);
    assert_eq!(cards[0].ci_runs, 2);
    assert_eq!(scorecards(&answered_run(5))[0].ci_runs, 0);
}

/// `ci_red` counts the failed `ci_completed` spans only.
#[test]
fn ci_red_counts_failed_conclusions() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        fact(
            "2026-12-10T09:40:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        fact(
            "2026-12-10T09:50:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
    ]);
    assert_eq!(cards[0].ci_red, 2);
    assert_eq!(scorecards(&answered_run(5))[0].ci_red, 0);
}

/// `first_pass_ci` is true when the first `ci_completed` succeeded, and
/// `null` when the run has none.
#[test]
fn first_pass_ci_true_then_false_then_null() {
    let green_first = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
    ]);
    assert_eq!(green_first[0].first_pass_ci, Some(true));

    let red_first = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        fact(
            "2026-12-10T09:40:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
    ]);
    assert_eq!(red_first[0].first_pass_ci, Some(false));

    assert_eq!(scorecards(&answered_run(5))[0].first_pass_ci, None);
}

/// `verdicts_failed` counts `verdict` spans with `overall == "fail"`.
#[test]
fn verdicts_failed_counts_fail_verdicts() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp(
            "2026-12-10T09:10:00Z",
            "verdict",
            Some(5),
            json!({"overall": "fail"}),
        ),
        sp(
            "2026-12-10T09:20:00Z",
            "verdict",
            Some(5),
            json!({"overall": "fail"}),
        ),
        sp(
            "2026-12-10T09:30:00Z",
            "verdict",
            Some(5),
            json!({"overall": "pass"}),
        ),
    ]);
    assert_eq!(cards[0].verdicts_failed, 2);
    assert_eq!(scorecards(&answered_run(5))[0].verdicts_failed, 0);
}

/// `duration_s` is run_started → run_finished in seconds; `null` while
/// the run is in flight (the acceptance pair).
#[test]
fn duration_s_is_start_to_finish_and_null_in_flight() {
    let finished = scorecards(&answered_run(5));
    assert_eq!(finished[0].duration_s, Some(3600.0));
    assert_eq!(finished[0].outcome, Outcome::Answered);

    let flying = scorecards(&[sp(
        "2026-12-10T09:00:00Z",
        "run_started",
        Some(5),
        json!({}),
    )]);
    assert_eq!(flying[0].duration_s, None);
    assert_eq!(flying[0].outcome, Outcome::InFlight);
}

/// `time_to_green_s` is run_started → the first successful
/// `ci_completed`; `null` when the run never went green.
#[test]
fn time_to_green_s_is_the_first_success_or_null() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        fact(
            "2026-12-10T09:45:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
        fact(
            "2026-12-10T09:50:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
    ]);
    assert_eq!(cards[0].time_to_green_s, Some(2700.0), "first success wins");

    let never = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
    ]);
    assert_eq!(never[0].time_to_green_s, None);
}

/// `finished_ts` is the `run_finished` ts, or `null` in flight.
#[test]
fn finished_ts_is_the_run_finished_ts_or_null() {
    let finished = scorecards(&answered_run(5));
    assert_eq!(finished[0].finished_ts, Some("2026-12-10T10:00:00Z".into()));
    let flying = scorecards(&[sp(
        "2026-12-10T09:00:00Z",
        "run_started",
        Some(5),
        json!({}),
    )]);
    assert_eq!(flying[0].finished_ts, None);
}

// ------------------------------------------------------- the outcomes

/// A run with `run_started` and no `run_finished`: outcome `in_flight`,
/// `duration_s` null - the acceptance pair, asserted once more here.
#[test]
fn in_flight_run_has_no_duration() {
    let cards = scorecards(&[sp(
        "2026-12-10T09:00:00Z",
        "run_started",
        Some(5),
        json!({}),
    )]);
    assert_eq!(cards[0].outcome, Outcome::InFlight);
    assert_eq!(cards[0].duration_s, None);
}

/// The acceptance shape: two `ci_completed` spans, failure then success -
/// `ci_runs` 2, `ci_red` 1, `first_pass_ci` false.
#[test]
fn failure_then_success_scores_two_runs_one_red_no_first_pass() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        fact(
            "2026-12-10T09:40:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
    ]);
    assert_eq!(cards[0].ci_runs, 2);
    assert_eq!(cards[0].ci_red, 1);
    assert_eq!(cards[0].first_pass_ci, Some(false));
}

/// `shipped`: a finished run with a `pr_merged` span in it.
#[test]
fn outcome_shipped_on_pr_merged() {
    let mut spans = answered_run(5);
    spans.push(fact("2026-12-10T10:30:00Z", "pr_merged", json!({})));
    let cards = scorecards(&spans);
    assert_eq!(cards[0].outcome, Outcome::Shipped);
}

/// `parked`: a finished run with a `parked` span.
#[test]
fn outcome_parked_on_park_span() {
    let mut spans = answered_run(5);
    spans.push(sp(
        "2026-12-10T09:45:00Z",
        "parked",
        Some(5),
        serde_json::json!({}),
    ));
    let cards = scorecards(&spans);
    assert_eq!(cards[0].outcome, Outcome::Parked);
}

/// `answered`: the run succeeded (finished `success`) with no pull
/// request.
#[test]
fn outcome_answered_on_success_without_a_pr() {
    let cards = scorecards(&answered_run(5));
    assert_eq!(cards[0].outcome, Outcome::Answered);
}

/// `failed`: a finished run in every other case - a failed finish, a
/// success with an opened-but-merged-nowhere PR, or a finish with no
/// usable status.
#[test]
fn outcome_failed_in_every_other_case() {
    let failed_finish = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(5),
            json!({"status": "failed"}),
        ),
    ]);
    assert_eq!(failed_finish[0].outcome, Outcome::Failed);

    let mut success_with_pr = answered_run(5);
    success_with_pr.push(fact("2026-12-10T09:50:00Z", "pr_opened", json!({"pr": 9})));
    assert_eq!(scorecards(&success_with_pr)[0].outcome, Outcome::Failed);

    let finish_without_status = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp("2026-12-10T10:00:00Z", "run_finished", Some(5), json!({})),
    ]);
    assert_eq!(finish_without_status[0].outcome, Outcome::Failed);
}

/// A `pr_merged` run without a `run_finished` is still in flight - the
/// finish gates every other outcome.
#[test]
fn in_flight_wins_over_a_merge() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact("2026-12-10T09:30:00Z", "pr_merged", json!({})),
    ]);
    assert_eq!(cards[0].outcome, Outcome::InFlight);
}

// --------------------------------- the lifecycle resilience classes

/// `interrupted` (issue #257): an `agent_exit` span with no following
/// `run_finished` - the agent left, the finish was never recorded (the
/// run's process died with the daemon, the stale-restart population) -
/// and the outcome is the stop the trace proves on its own, never a
/// live in-flight and never a failure.
#[test]
fn outcome_interrupted_when_the_agent_left_without_a_finish() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp(
            "2026-12-10T09:40:00Z",
            "agent_exit",
            Some(5),
            json!({"exit_code": 137, "duration_s": 2400.0}),
        ),
    ]);
    assert_eq!(cards[0].outcome, Outcome::Interrupted);
    assert!(!cards[0].outcome.is_failure());
    assert_eq!(cards[0].finished_ts, None);
}

/// A live in-flight run stays `in_flight`: no `agent_exit` has arrived
/// yet, only the start (and whatever mid-run facts).
#[test]
fn a_run_without_an_agent_exit_is_still_in_flight() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp(
            "2026-12-10T09:30:00Z",
            "run_elapsed_warning",
            Some(5),
            json!({"minutes": 3}),
        ),
    ]);
    assert_eq!(cards[0].outcome, Outcome::InFlight);
}

/// `agent_exit` followed by `run_finished` is the normal chain - the
/// interrupted class is only for the agent left with no finish.
#[test]
fn an_agent_exit_with_a_finish_is_not_interrupted() {
    let cards = scorecards(&answered_run_with_exit(5));
    assert_eq!(cards[0].outcome, Outcome::Answered);
}

/// `no_change_needed` (issue #257): the empty-run gate's own span has
/// been the run's only negative fact - a recorded finish (the wire's
/// `failed`, issue #177), no pull request, no red CI, no failed
/// verdict, no failed or ambiguous action. The measured no-op is a
/// stop the classifier never calls a failure. The item-side flip the
/// gate performed (issue #177) is untouched: that fold reads the span
/// itself, not the outcome.
#[test]
fn outcome_no_change_needed_on_the_measured_empty_run() {
    let mut spans = failed_empty_run(5);
    spans.push(fit_ts(
        "2026-12-10T09:50:00Z",
        "empty_run",
        json!({"reason": "empty-run"}),
    ));
    let cards = scorecards(&spans);
    assert_eq!(cards[0].outcome, Outcome::NoChangeNeeded);
    assert!(!cards[0].outcome.is_failure());
}

/// The empty-run span alone does not soften a run that failed for its
/// own reasons too: a red CI turn alongside the measured empty
/// worktree is a real failure, not a no-change stop.
#[test]
fn an_empty_run_with_red_ci_still_fails() {
    let mut spans = failed_empty_run(5);
    spans.push(fit_ts(
        "2026-12-10T09:50:00Z",
        "empty_run",
        json!({"reason": "empty-run"}),
    ));
    spans.push(fact(
        "2026-12-10T09:55:00Z",
        "ci_completed",
        json!({"conclusion": "failure"}),
    ));
    let cards = scorecards(&spans);
    assert_eq!(cards[0].outcome, Outcome::Failed);
    assert!(cards[0].outcome.is_failure());
}

/// A failed action beside the measured empty worktree is a real
/// failure too - the empty-run span is no excuse.
#[test]
fn an_empty_run_with_a_failed_action_still_fails() {
    let mut spans = failed_empty_run(5);
    spans.push(fit_ts(
        "2026-12-10T09:50:00Z",
        "empty_run",
        json!({"reason": "empty-run"}),
    ));
    spans.push(fit_ts(
        "2026-12-10T09:52:00Z",
        "action_failed",
        json!({"action": "commit", "status": "failed"}),
    ));
    let cards = scorecards(&spans);
    assert_eq!(cards[0].outcome, Outcome::Failed);
    assert!(cards[0].outcome.is_failure());
}

/// One `agent_exit` without a finish in a *later* run of the item does
/// not disturb an earlier finished run: the class is per run.
#[test]
fn an_interrupted_run_of_one_run_number_leaves_the_others() {
    let mut spans = answered_run_with_exit(1);
    spans.push(sp(
        "2026-12-10T12:00:00Z",
        "run_started",
        Some(2),
        json!({}),
    ));
    spans.push(sp(
        "2026-12-10T12:30:00Z",
        "agent_exit",
        Some(2),
        json!({"exit_code": 15}),
    ));
    let cards = scorecards(&spans);
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].outcome, Outcome::Answered);
    assert_eq!(cards[1].outcome, Outcome::Interrupted);
}

// ----------------------------------------------------- run windows

/// Spans without a run number are attributed to the run whose time
/// window contains them (the acceptance item).
#[test]
fn runless_spans_attend_the_window_they_fall_in() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(1), json!({})),
        sp("2026-12-10T10:00:00Z", "run_finished", Some(1), json!({})),
        // Run 2 opens at 12:00, so everything up to here is run 1's.
        sp("2026-12-10T12:00:00Z", "run_started", Some(2), json!({})),
        sp("2026-12-10T13:00:00Z", "run_finished", Some(2), json!({})),
        // Runless facts inside the windows:
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        fact("2026-12-10T09:45:00Z", "pr_merged", json!({})),
        fact(
            "2026-12-10T12:30:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
        fact("2026-12-10T12:59:00Z", "parked", json!({})),
    ]);
    assert_eq!(cards.len(), 2);
    // Run 1: the red CI and the merge fell in its window → shipped, 1 red.
    assert_eq!(cards[0].run, 1);
    assert_eq!(cards[0].outcome, Outcome::Shipped);
    assert_eq!(cards[0].ci_runs, 1);
    assert_eq!(cards[0].ci_red, 1);
    // Run 2: the green CI and the park fell in its window → parked.
    assert_eq!(cards[1].run, 2);
    assert_eq!(cards[1].outcome, Outcome::Parked);
    assert_eq!(cards[1].ci_runs, 1);
    assert_eq!(cards[1].ci_red, 0);
    assert_eq!(cards[1].first_pass_ci, Some(true));
}

/// Runless spans before the first `run_started` belong to no run.
#[test]
fn runless_spans_before_the_first_start_belong_to_no_run() {
    let cards = scorecards(&[
        fact(
            "2026-12-10T08:00:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        sp("2026-12-10T09:00:00Z", "run_started", Some(1), json!({})),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(1),
            json!({"status": "success"}),
        ),
    ]);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].ci_runs, 0);
    assert_eq!(cards[0].outcome, Outcome::Answered);
}

/// The window ends with the trace: after the last run's
/// `run_started`, runless spans are still that run's.
#[test]
fn the_last_run_window_reaches_the_end_of_the_trace() {
    let spans = [
        sp("2026-12-10T09:00:00Z", "run_started", Some(1), json!({})),
        sp("2026-12-10T10:00:00Z", "run_finished", Some(1), json!({})),
        fact("2026-12-10T10:00:05Z", "pr_merged", json!({})),
        fact("2026-12-11T09:00:00Z", "issue_closed", json!({})),
    ];
    let cards = scorecards(&spans);
    assert_eq!(cards[0].outcome, Outcome::Shipped);
}

/// One scorecard per run number that has a `run_started` span; spans of
/// a scored run keep their run number across the window boundary, and a
/// run without a `run_started` span is not scored.
#[test]
fn one_scorecard_per_run_number_with_a_run_started() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(1), json!({})),
        sp("2026-12-10T09:30:00Z", "run_finished", Some(1), json!({})),
        // Run 2 has spans but no run_started: not scored.
        sp("2026-12-10T10:00:00Z", "run_finished", Some(2), json!({})),
        // Run 3 opens before run 1's window ends - runs are ordered by
        // their own starts, and run 3's spans stay its own.
        sp("2026-12-10T09:10:00Z", "run_started", Some(3), json!({})),
        sp("2026-12-10T09:15:00Z", "run_finished", Some(3), json!({})),
        sp(
            "2026-12-10T09:16:00Z",
            "verdict",
            Some(3),
            json!({"overall": "fail"}),
        ),
    ]);
    assert_eq!(cards.len(), 2);
    assert_eq!(
        cards.iter().map(|c| c.run).collect::<Vec<_>>(),
        vec![1, 3],
        "run_started order, not run-number order"
    );
    let run3 = &cards[1];
    assert_eq!(run3.verdicts_failed, 1, "runs do not bleed into each other");
    assert_eq!(run3.duration_s, Some(300.0));
    // Run 1's finish lies outside its own window (run 3 opened at
    // 09:10), yet the run-numbered span is still run 1's.
    assert_eq!(cards[0].duration_s, Some(1800.0));
}

/// Scorecards takes the spans in any order - the same set folded twice
/// in different orders gives the same scorecards.
#[test]
fn scorecards_is_order_independent() {
    let spans = vec![
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(5),
            json!({"model": "m1"}),
        ),
        sp(
            "2026-12-10T09:10:00Z",
            "model_retry",
            Some(5),
            json!({"model": "m2"}),
        ),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        fact(
            "2026-12-10T09:40:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(5),
            json!({"status": "success"}),
        ),
        fact("2026-12-10T10:30:00Z", "pr_merged", json!({})),
    ];
    let mut reversed = spans.clone();
    reversed.reverse();
    assert_eq!(scorecards(&spans), scorecards(&reversed));
}

/// A recorded `scorecard` span (kind `scorecard`, attrs = card, id from
/// `span_id`) does not change a re-computation.
#[test]
fn a_recorded_scorecard_span_does_not_change_the_fold() {
    let mut spans = answered_run(5);
    spans.push(fact("2026-12-10T10:30:00Z", "pr_merged", json!({})));
    let first = scorecards(&spans);
    // The span `spiral score` appends: kind `scorecard`, attrs = card.
    let mut card_span = sp(
        "2026-12-10T10:30:00Z",
        "scorecard",
        Some(5),
        serde_json::to_value(&first[0]).unwrap(),
    );
    card_span.stage = Stage::Improve;
    card_span.source = "spiral".into();
    card_span.id = span_id("spiral", "scorecard:x:5:ts");
    let mut again = spans.clone();
    again.push(card_span);
    let second = scorecards(&again);
    assert_eq!(first, second);
}

/// The serialisation: snake_case outcome, all fields present, in spec
/// order (the shape of the CLI lines and the API entries).
#[test]
fn scorecard_serialises_snake_case_with_every_field() {
    // In flight: a started run, two CI facts (failure, then success).
    let flying = vec![
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:40:00Z",
            "ci_completed",
            json!({"conclusion": "success"}),
        ),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
    ];
    let value: Value = serde_json::to_value(&scorecards(&flying)[0]).unwrap();
    assert_eq!(value["outcome"], json!("in_flight"));
    assert_eq!(value["first_pass_ci"], json!(false));
    // The classification (issue #217): folded beside the outcome, the
    // in-flight card's answers spelled out.
    assert_eq!(
        value["classification"],
        json!({"is_failure": false, "is_terminal": false, "category": "in_progress"})
    );
    for key in [
        "item",
        "run",
        "factory",
        "model",
        "fallbacks",
        "ci_runs",
        "ci_red",
        "first_pass_ci",
        "verdicts_failed",
        "action_failures",
        "action_ambiguous",
        "duration_s",
        "time_to_green_s",
        "outcome",
        "classification",
        "finished_ts",
    ] {
        assert!(value.get(key).is_some(), "missing key {key}");
    }
    let shipped = scorecards(&{
        let mut spans = answered_run(5);
        spans.push(fact("2026-12-10T10:30:00Z", "pr_merged", json!({})));
        spans
    });
    assert_eq!(
        serde_json::to_value(&shipped[0]).unwrap()["outcome"],
        json!("shipped")
    );
}

/// An empty trace scores to nothing.
#[test]
fn an_empty_trace_has_no_scorecards() {
    assert!(scorecards(&[]).is_empty());
}

// ------------------------------- the runner-spelled stop statuses (#217)

/// The runner's own `interrupted` spelling (issue #217): the finish's
/// status names the stop - a limit kill or a signal kill - and the
/// outcome is the same non-failure stop the trace-proven class (issue
/// #257) answers. The legacy `timeout` spelling reads the same.
#[test]
fn the_runners_interrupted_status_scores_interrupted() {
    for status in ["interrupted", "timeout"] {
        let cards = scorecards(&[
            sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
            sp(
                "2026-12-10T10:00:00Z",
                "run_finished",
                Some(5),
                json!({"status": status}),
            ),
        ]);
        assert_eq!(cards[0].outcome, Outcome::Interrupted, "{status}");
        assert!(!cards[0].classification.is_failure, "{status}");
        assert_eq!(cards[0].finished_ts, Some("2026-12-10T10:00:00Z".into()));
    }
}

/// The kill outranks everything else in the window (a killed run's red
/// CI or failed actions say nothing about the finish the harness
/// wrote): `interrupted` is never masked into `Failed`.
#[test]
fn an_interrupted_status_is_never_masked_by_negative_facts() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(5),
            json!({"status": "interrupted"}),
        ),
    ]);
    assert_eq!(cards[0].outcome, Outcome::Interrupted);
}

/// The runner's `split` spelling (issue #217): the agent marked the
/// work a deliberate split - a terminal non-failure stop the
/// classifier never calls a failure.
#[test]
fn the_runners_split_status_scores_split() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(5),
            json!({"status": "split"}),
        ),
    ]);
    assert_eq!(cards[0].outcome, Outcome::Split);
    assert!(!cards[0].outcome.is_failure());
    assert!(cards[0].classification.is_terminal);
    assert_eq!(
        cards[0].classification.category,
        spiral_core::scorecard::OutcomeCategory::NonFailureStop
    );
}

/// The split mark is masked by the run's own negative facts: red CI on
/// a marked run is a real failure - the agent's word never hides one.
#[test]
fn a_split_status_with_negative_facts_is_masked_failed() {
    for mask in [
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        fact(
            "2026-12-10T09:30:00Z",
            "verdict",
            json!({"overall": "fail"}),
        ),
    ] {
        let mut spans = vec![sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(5),
            json!({}),
        )];
        spans.push(mask);
        spans.push(sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(5),
            json!({"status": "split"}),
        ));
        let cards = scorecards(&spans);
        assert_eq!(cards[0].outcome, Outcome::Failed);
        assert!(cards[0].classification.is_failure);
    }
}

/// The runner's `no_change_needed` spelling (issue #217): the agent's
/// mark agreeing with the measured no-op scores the same stop the
/// empty-run gate's own span (issue #257) answers.
#[test]
fn the_runners_no_change_needed_status_scores_no_change_needed() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(5),
            json!({"status": "no_change_needed"}),
        ),
    ]);
    assert_eq!(cards[0].outcome, Outcome::NoChangeNeeded);
    assert!(!cards[0].outcome.is_failure());
}

/// And the no-change-needed mark is masked by negative facts, exactly
/// like the split mark.
#[test]
fn a_no_change_needed_status_with_negative_facts_is_masked_failed() {
    let cards = scorecards(&[
        sp("2026-12-10T09:00:00Z", "run_started", Some(5), json!({})),
        fact(
            "2026-12-10T09:30:00Z",
            "ci_completed",
            json!({"conclusion": "failure"}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(5),
            json!({"status": "no_change_needed"}),
        ),
    ]);
    assert_eq!(cards[0].outcome, Outcome::Failed);
}

/// The classifier's whole table (issue #217): one row per outcome, the
/// four categories, `is_failure` true exactly for `failed`.
#[test]
fn classify_outcome_answers_the_whole_outcome_table() {
    use spiral_core::scorecard::{classify_outcome, Outcome, OutcomeCategory};
    let rows = [
        (Outcome::InFlight, false, false, OutcomeCategory::InProgress),
        (Outcome::Shipped, false, true, OutcomeCategory::Success),
        (Outcome::Answered, false, true, OutcomeCategory::Success),
        (
            Outcome::Parked,
            false,
            true,
            OutcomeCategory::NonFailureStop,
        ),
        (
            Outcome::PermissionDenied,
            false,
            true,
            OutcomeCategory::NonFailureStop,
        ),
        (
            Outcome::Interrupted,
            false,
            true,
            OutcomeCategory::NonFailureStop,
        ),
        (Outcome::Split, false, true, OutcomeCategory::NonFailureStop),
        (
            Outcome::NoChangeNeeded,
            false,
            true,
            OutcomeCategory::NonFailureStop,
        ),
        (Outcome::Failed, true, true, OutcomeCategory::Failure),
    ];
    for (outcome, is_failure, is_terminal, category) in rows {
        let classification = classify_outcome(outcome);
        assert_eq!(classification.is_failure, is_failure, "{outcome:?}");
        assert_eq!(classification.is_terminal, is_terminal, "{outcome:?}");
        assert_eq!(classification.category, category, "{outcome:?}");
    }
}

// --------------------------------------------------- the epoch helper

/// `rfc3339_utc_to_epoch`: the epoch itself, a known date, fractional
/// seconds, the `+00:00` spelling, and `None` for the rest.
#[test]
fn rfc3339_utc_to_epoch_converts_the_schema_timestamps() {
    assert_eq!(rfc3339_utc_to_epoch("1970-01-01T00:00:00Z"), Some(0.0));
    let noon = rfc3339_utc_to_epoch("2026-12-10T09:00:00Z");
    assert_eq!(noon, Some(1_796_893_200.0));
    assert_eq!(
        rfc3339_utc_to_epoch("2026-12-10T09:00:00.25Z"),
        Some(1_796_893_200.25)
    );
    assert_eq!(
        rfc3339_utc_to_epoch("2026-12-10T09:00:00+00:00"),
        rfc3339_utc_to_epoch("2026-12-10T09:00:00Z")
    );
    // Round-trip with lifecycle::iso (whole seconds).
    let epoch = rfc3339_utc_to_epoch("2026-12-10T09:00:00Z").unwrap();
    assert_eq!(
        spiral_core::lifecycle::iso(Some(epoch)).as_deref(),
        Some("2026-12-10T09:00:00+00:00")
    );
    // Leap second: tolerated, sixty seconds past the minute boundary.
    assert_eq!(
        rfc3339_utc_to_epoch("2026-12-10T09:01:60Z"),
        rfc3339_utc_to_epoch("2026-12-10T09:02:00Z")
    );
    assert_eq!(rfc3339_utc_to_epoch("not-a-timestamp"), None);
    assert_eq!(rfc3339_utc_to_epoch("2026-13-40T99:99:99Z"), None);
}

/// Durations across a month boundary and a leap year stay exact - the
/// civil-date conversion the helper hides.
#[test]
fn epoch_durations_survive_month_boundaries() {
    let spans = vec![
        sp("2026-11-30T23:00:00Z", "run_started", Some(5), json!({})),
        sp(
            "2026-12-01T01:00:00Z",
            "run_finished",
            Some(5),
            json!({"status": "success"}),
        ),
    ];
    assert_eq!(scorecards(&spans)[0].duration_s, Some(7200.0));
    let leap = vec![
        sp("2024-02-28T23:00:00Z", "run_started", Some(6), json!({})),
        sp(
            "2024-02-29T01:00:00Z",
            "run_finished",
            Some(6),
            json!({"status": "success"}),
        ),
    ];
    assert_eq!(scorecards(&leap)[0].duration_s, Some(7200.0));
}

// ------------------------------------------------- issue_url (#121)

/// A run's scorecard carries the external issue URL the run started
/// from - read off its own `run_started` span's `attrs.issue_url`
/// (issue #121), kept apart from the scorecard's internal identity
/// (`item`, `run`).
#[test]
fn scorecard_carries_the_run_started_issue_url() {
    let started = sp(
        "2026-12-10T09:00:00Z",
        "run_started",
        Some(9),
        json!({"issue_url": "https://github.com/octo/spiral/issues/17"}),
    );
    let finished = sp(
        "2026-12-10T09:30:00Z",
        "run_finished",
        Some(9),
        json!({"status": "success"}),
    );
    let cards = scorecards(&[started, finished]);
    assert_eq!(
        cards[0].issue_url.as_deref(),
        Some("https://github.com/octo/spiral/issues/17"),
        "the URL the run's own span carried"
    );
    // The scorecard's own identity stays internal: item and run, not
    // the URL's issue number.
    assert_eq!(cards[0].run, 9);
}

/// The URL comes only from the `run_started` span: a run whose
/// `run_started` carries none leaves `issue_url` unset - never an empty
/// string, never a placeholder, never derived from the run number.
#[test]
fn scorecard_leaves_the_url_unset_when_the_run_carries_none() {
    for attrs in [
        json!({}),
        json!({"issue_url": ""}),
        json!({"issue_url": "   "}),
    ] {
        let started = sp("2026-12-10T09:00:00Z", "run_started", Some(9), attrs);
        let cards = scorecards(&[started]);
        assert_eq!(cards[0].issue_url, None, "absent, not inferred from run 9");
        // And the serialisation omits the key, as with `source_identity`.
        let as_json = serde_json::to_value(&cards[0]).unwrap();
        assert!(
            as_json.get("issue_url").is_none(),
            "the key stays off the card: {}",
            as_json
        );
    }
}

/// The pinned rotation member and its turn (issue #210): read off the
/// run's own `run_started` span - both fields independently, `None`
/// on an unpinned run.
#[test]
fn the_scorecard_names_the_pinned_member_and_turn() {
    let pinned = vec![
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(9),
            json!({"agent": "agent-a", "turn": 3, "model": "ollama-cloud/m"}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(9),
            json!({"status": "success"}),
        ),
    ];
    let cards = scorecards(&pinned);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].agent.as_deref(), Some("agent-a"));
    assert_eq!(cards[0].turn, Some(3));

    // The unpinned run (the pre-#210 posture and the duplicate's): the
    // fields simply stay None.
    let cards = scorecards(&answered_run(11));
    assert_eq!(cards.len(), 1);
    assert!(cards[0].agent.is_none());
    assert!(cards[0].turn.is_none());
}

// ------------------------------------------------- the model snapshot (issue #190)

/// The requested and executed models stay apart (issue #190): the
/// first `run_started`'s `attrs.model` is the requested chain entry
/// and the last `run_finished`'s `attrs.model` is the model that
/// actually produced - so a fallback promotion (executed differing
/// from requested) reads as exactly that, never silently conflated.
#[test]
fn the_scorecard_keeps_the_requested_and_executed_models_apart() {
    let promoted = vec![
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(21),
            json!({"model": "ollama-cloud/first", "models": ["ollama-cloud/first"]}),
        ),
        sp(
            "2026-12-10T09:30:00Z",
            "model_retry",
            Some(21),
            json!({"model": "ollama-cloud/first", "attempt": 0}),
        ),
        sp(
            "2026-12-10T09:45:00Z",
            "agent_exit",
            Some(21),
            json!({"exit_code": 0, "duration_s": 2700.0}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(21),
            json!({"status": "success", "model": "ollama-cloud/second"}),
        ),
    ];
    let cards = scorecards(&promoted);
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0].model_requested.as_deref(),
        Some("ollama-cloud/first"),
        "what the dispatch resolved"
    );
    assert_eq!(
        cards[0].model_executed.as_deref(),
        Some("ollama-cloud/second"),
        "what actually produced"
    );
    assert!(
        cards[0].reached_sdk,
        "the finish recorded a producing model"
    );
}

/// The requested model is pinned at the run's first `run_started`
/// (issue #190): a later start of the same run never rewrites the
/// snapshot - the trace's first spelling wins, so a mid-flight
/// config change rewrites nothing the fold reads.
#[test]
fn the_requested_model_is_pinned_at_the_first_start() {
    let restarted = vec![
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(22),
            json!({"model": "ollama-cloud/first"}),
        ),
        sp(
            "2026-12-10T09:10:00Z",
            "run_started",
            Some(22),
            json!({"model": "ollama-cloud/changed-mid-flight"}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(22),
            json!({"status": "success"}),
        ),
    ];
    let cards = scorecards(&restarted);
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0].model_requested.as_deref(),
        Some("ollama-cloud/first"),
        "the dispatch-time resolution, pinned once"
    );
}

/// A run halted before the SDK produced is filterable (issue #190):
/// the executed model stays absent and `reached_sdk` reads `false` -
/// the explicit absence marker separating a pre-SDK halt from a
/// completed run. The agent's own exit is the positive evidence of
/// SDK execution even when the finish recorded no producing model.
#[test]
fn a_run_halted_before_the_sdk_reads_reached_sdk_false() {
    // A start and a failed finish, no agent exit and no producing
    // model: the halt happened before the SDK ran.
    let halted = vec![
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(23),
            json!({"model": "ollama-cloud/first"}),
        ),
        sp(
            "2026-12-10T09:05:00Z",
            "run_finished",
            Some(23),
            json!({"status": "failed", "model": null}),
        ),
    ];
    let card = &scorecards(&halted)[0];
    assert_eq!(
        card.model_requested.as_deref(),
        Some("ollama-cloud/first"),
        "the run did resolve a model to request"
    );
    assert!(
        card.model_executed.is_none(),
        "nothing produced, the marker reads"
    );
    assert!(!card.reached_sdk);

    // The agent ran and left - the SDK was reached, whatever the
    // finish's null model said after.
    let exited = vec![
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(24),
            json!({"model": "ollama-cloud/first"}),
        ),
        sp(
            "2026-12-10T09:45:00Z",
            "agent_exit",
            Some(24),
            json!({"exit_code": 0, "duration_s": 2700.0}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(24),
            json!({"status": "failed", "model": null}),
        ),
    ];
    let card = &scorecards(&exited)[0];
    assert!(card.model_executed.is_none());
    assert!(card.reached_sdk, "the agent's own exit is the evidence");
}

/// The schema evolution is additive (issue #190): a card line the
/// pre-#190 binary wrote - no model fields at all - deserializes with
/// the fields defaulted (absent Options, `reached_sdk` false), and
/// the absent Options skip serialization (the old readers see the
/// same keys it always wrote, changed by nothing).
#[test]
fn older_cards_deserialize_with_the_model_fields_defaulted() {
    let folded = &scorecards(&answered_run(25))[0];
    let line = serde_json::to_value(folded).unwrap();
    assert!(
        line.get("model_requested").is_none(),
        "absent models skip, never serialize null"
    );
    assert!(line.get("model_executed").is_none());
    assert_eq!(line["reached_sdk"], serde_json::json!(false));

    // The pre-#190 line: the same JSON with `reached_sdk` deleted -
    // the old binary never wrote it - parses to the defaulted card
    // (from a line of bytes, as the reader sees it).
    let legacy = line
        .as_object()
        .unwrap()
        .iter()
        .filter(|(k, _)| k.as_str() != "reached_sdk")
        .map(|(k, v)| format!("{}:{}", serde_json::to_string(k).unwrap(), v))
        .collect::<Vec<_>>()
        .join(",");
    let recovered: spiral_core::scorecard::Scorecard =
        serde_json::from_str(&format!("{{{legacy}}}")).expect("the old line parses");
    assert_eq!(recovered.model_requested, None);
    assert_eq!(recovered.model_executed, None);
    assert!(!recovered.reached_sdk);
}

/// Re-folding a trace is byte-for-byte stable (issue #190): the folds
/// read the spans' recorded attrs, never live config - so recomputing
/// the records after any change of the workspace default, the chain
/// or the model catalog produces the same bytes. (The fold is pure
/// over its input; the spelling of a card is a function of the trace
/// alone.)
#[test]
fn re_folding_a_trace_is_byte_for_byte_stable() {
    let trace = vec![
        sp(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(26),
            json!({"model": "ollama-cloud/first", "models": ["ollama-cloud/first"]}),
        ),
        sp(
            "2026-12-10T09:45:00Z",
            "agent_exit",
            Some(26),
            json!({"exit_code": 0, "duration_s": 2700.0}),
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(26),
            json!({"status": "success", "model": "ollama-cloud/second"}),
        ),
    ];
    let first = serde_json::to_string(&scorecards(&trace)[0]).unwrap();
    // The "config changed" pass: the identical trace folded again -
    // with no config input at all, nothing recomputes.
    let second = serde_json::to_string(&scorecards(&trace)[0]).unwrap();
    assert_eq!(first, second, "byte-for-byte identical");
}

// --- The context-usage meter (issue #295) --------------------------------

use spiral_core::context_usage::{
    context_compacted_span, context_usage_span, snapshot_of_span, ContextCompacted,
    ContextUsageRole, ContextUsageSnapshot,
};

/// One context-usage observation of the test item: a run-stamped
/// `context_usage` span through the builder the writers use.
fn usage(ts: &str, run: u64, bucket: &str, tokens: u64, role: ContextUsageRole) -> Span {
    context_usage_span(
        &ITEM.parse::<ItemRef>().unwrap(),
        run,
        &ContextUsageSnapshot::new(bucket, tokens, ts, role),
        "3fa9c1e2b7d0",
    )
}

/// One compaction event of the test item: a run-stamped
/// `context_compacted` span through the builder the writers use.
fn compacted(ts: &str, run: u64, bucket: &str, before: u64, after: u64) -> Span {
    context_compacted_span(
        &ITEM.parse::<ItemRef>().unwrap(),
        run,
        &ContextCompacted {
            bucket_key: bucket.into(),
            role: ContextUsageRole::Agent,
            before_tokens: before,
            after_tokens: after,
            dropped_tokens: before - after,
        },
        ts,
        "3fa9c1e2b7d0",
    )
}

/// The profile-switch regression (issue #295, the hardcoded-default
/// pitfall): the run starts on the default bucket (8000, older), then
/// a profile switch introduces a UUID-suffixed bucket (3000, newer).
/// The meter reports the new bucket's reading - never the frozen
/// default.
#[test]
fn context_fill_follows_the_profile_switch_bucket() {
    // The spans arrive in arbitrary order; the fold settles on ts.
    let runs = answered_run(30);
    let mut trace = runs;
    trace.insert(
        1,
        usage(
            "2026-12-10T09:20:00Z",
            30,
            "default",
            8000,
            ContextUsageRole::Agent,
        ),
    );
    trace.insert(
        2,
        usage(
            "2026-12-10T09:30:00Z",
            30,
            "profile-9f3a2b1c-4d5e-4f60-8a70-112233445566",
            3000,
            ContextUsageRole::Agent,
        ),
    );
    trace.reverse();
    let card = &scorecards(&trace)[0];
    assert_eq!(
        card.final_context_fill,
        Some(3000),
        "the newer profile bucket wins, not the stale default"
    );
    assert_eq!(card.peak_context_fill, Some(8000));
    assert_eq!(card.compaction_count, 0);
}

/// The pinned-meter regression (issue #295, the max-across-all-buckets
/// pitfall): agent 10000, condenser 2000, post-compaction agent 3000 -
/// the fill reports 3000, never the 10000 the plain maximum would pin
/// at; the compaction the drop carried is the recorded event's, and
/// the peak stays the honest high-water.
#[test]
fn context_fill_reads_post_compaction_not_the_pinned_max() {
    let mut trace = vec![
        sp("2026-12-10T09:00:00Z", "run_started", Some(31), json!({})),
        usage(
            "2026-12-10T09:10:00Z",
            31,
            "default",
            10000,
            ContextUsageRole::Agent,
        ),
        usage(
            "2026-12-10T09:10:30Z",
            31,
            "condenser",
            2000,
            ContextUsageRole::Condenser,
        ),
        usage(
            "2026-12-10T09:11:00Z",
            31,
            "default",
            3000,
            ContextUsageRole::Agent,
        ),
        compacted("2026-12-10T09:11:00Z", 31, "default", 10000, 3000),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(31),
            json!({"status": "success"}),
        ),
    ];
    trace.reverse(); // arrival order never matters: the fold settles on ts
    let card = &scorecards(&trace)[0];
    assert_eq!(
        card.final_context_fill,
        Some(3000),
        "the post-compaction agent reading wins"
    );
    assert_eq!(
        card.peak_context_fill,
        Some(10000),
        "the peak is the pre-compaction high-water"
    );
    assert_eq!(card.compaction_count, 1, "the recorded event is the count");
}

/// The compaction-detector fixture (issue #295): the bucket goes from
/// 12000 to 4000, the writer records the emitted event, and two
/// separate drops make the card's count 2.
#[test]
fn compaction_count_reads_the_recorded_events() {
    let trace = vec![
        sp("2026-12-10T09:00:00Z", "run_started", Some(32), json!({})),
        usage(
            "2026-12-10T09:10:00Z",
            32,
            "default",
            12000,
            ContextUsageRole::Agent,
        ),
        compacted("2026-12-10T09:11:00Z", 32, "default", 12000, 4000),
        compacted("2026-12-10T09:20:00Z", 32, "default", 9000, 2000),
        usage(
            "2026-12-10T09:12:00Z",
            32,
            "default",
            4000,
            ContextUsageRole::Agent,
        ),
        usage(
            "2026-12-10T09:19:00Z",
            32,
            "default",
            9000,
            ContextUsageRole::Agent,
        ),
        usage(
            "2026-12-10T09:21:00Z",
            32,
            "default",
            2000,
            ContextUsageRole::Agent,
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(32),
            json!({"status": "success"}),
        ),
    ];
    let card = &scorecards(&trace)[0];
    assert_eq!(card.compaction_count, 2, "two recorded compaction events");
    assert_eq!(card.final_context_fill, Some(2000));
    assert_eq!(card.peak_context_fill, Some(12000));
}

/// The no-non-condenser-bucket fallback (issue #295): with only
/// condenser-role entries, the selection falls back to the maximum
/// across all entries - 5000, the reading the run's only bucket
/// reached.
#[test]
fn context_fill_falls_back_to_max_with_no_agent_role() {
    let trace = vec![
        sp("2026-12-10T09:00:00Z", "run_started", Some(33), json!({})),
        usage(
            "2026-12-10T09:10:00Z",
            33,
            "condenser",
            2000,
            ContextUsageRole::Condenser,
        ),
        usage(
            "2026-12-10T09:20:00Z",
            33,
            "condenser",
            5000,
            ContextUsageRole::Condenser,
        ),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(33),
            json!({"status": "success"}),
        ),
    ];
    let card = &scorecards(&trace)[0];
    assert_eq!(
        card.final_context_fill,
        Some(5000),
        "the maximum, the condenser-only fallback"
    );
    assert_eq!(card.peak_context_fill, Some(5000));
}

/// A run the meter never recorded for reads both fills `null` and the
/// count 0 - the pre-#295 shape, and an old recorded card without the
/// fields still deserializes (never a refusal).
#[test]
fn context_fields_absent_without_the_meter_and_old_cards_round_trip() {
    let trace = vec![
        sp("2026-12-10T09:00:00Z", "run_started", Some(34), json!({})),
        sp(
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(34),
            json!({"status": "success"}),
        ),
    ];
    let card = &scorecards(&trace)[0];
    assert_eq!(card.peak_context_fill, None);
    assert_eq!(card.final_context_fill, None);
    assert_eq!(card.compaction_count, 0);
    let legacy = r#""run":1,"factory":"f","fallbacks":0,"ci_runs":0,"ci_red":0,"first_pass_ci":null,"verdicts_failed":0,"duration_s":null,"time_to_green_s":null,"outcome":"in_flight","finished_ts":null,"escaped":false"#;
    let old: spiral_core::scorecard::Scorecard =
        serde_json::from_str(&format!("{{{legacy}}}")).unwrap();
    assert_eq!(old.peak_context_fill, None);
    assert_eq!(old.final_context_fill, None);
    assert_eq!(old.compaction_count, 0);
}

/// A misreported observation touches nothing: a `context_usage` span
/// missing its role (or its count or bucket) never becomes a reading,
/// never a silent agent default - the meter is fed only by what its
/// writers actually stamped.
#[test]
fn malformed_usage_observations_never_become_readings() {
    assert_eq!(
        snapshot_of_span(&sp(
            "2026-12-10T09:10:00Z",
            "context_usage",
            Some(35),
            json!({"bucket_key": "default", "token_count": 9000}),
        )),
        None,
        "no role: not an observation"
    );
    assert_eq!(
        snapshot_of_span(&sp(
            "2026-12-10T09:10:00Z",
            "context_usage",
            Some(35),
            json!({"bucket_key": "default", "role": "agent"}),
        )),
        None,
        "no count: not an observation"
    );
    assert_eq!(
        snapshot_of_span(&sp(
            "2026-12-10T09:10:00Z",
            "context_usage",
            Some(35),
            json!({"token_count": 9000, "role": "agent"}),
        )),
        None,
        "no bucket: not an observation"
    );
    assert_eq!(
        snapshot_of_span(&sp(
            "2026-12-10T09:10:00Z",
            "context_usage",
            Some(35),
            json!({"bucket_key": "default", "token_count": 9000, "role": "ghost"}),
        )),
        None,
        "an unknown role is not a readable one"
    );
    // And a well-formed one reads back whole.
    let read = snapshot_of_span(&usage(
        "2026-12-10T09:10:00Z",
        35,
        "default",
        9000,
        ContextUsageRole::Agent,
    ))
    .expect("reads");
    assert_eq!(read.bucket_key, "default");
    assert_eq!(read.token_count, 9000);
    assert_eq!(read.role, ContextUsageRole::Agent);
    assert_eq!(read.timestamp, "2026-12-10T09:10:00Z");
}

// ------------------------------------------------- result delivery (1966)

/// A `parent_wake_folded` span of the test item, the run's fold event.
fn fold_span(ts: &str, run: u64, result_count: usize, covered_bytes: u64) -> Span {
    sp(
        ts,
        "parent_wake_folded",
        Some(run),
        json!({
            "parent_run": run,
            "result_count": result_count,
            "covered_bytes": covered_bytes,
            "failed_closed": false,
        }),
    )
}

/// A `result_digest_delivered` span of the test item.
fn digest_span(ts: &str, run: u64, entries: usize, covered_bytes: u64) -> Span {
    sp(
        ts,
        "result_digest_delivered",
        Some(run),
        json!({
            "parent_run": run,
            "result_count": entries,
            "covered_bytes": covered_bytes,
        }),
    )
}

/// The delivered payload bytes (issue #1966): the run's fold spans'
/// own recorded `covered_bytes`, summed - what the parent did not have
/// to carry verbatim through its folds.
#[test]
fn delivered_payload_bytes_sum_the_run_folds_recorded_figures() {
    let mut trace = answered_run(41);
    trace.insert(2, fold_span("2026-12-10T09:20:00Z", 41, 3, 1200));
    trace.insert(3, fold_span("2026-12-10T09:40:00Z", 41, 5, 800));
    let card = &scorecards(&trace)[0];
    assert_eq!(card.wake_fold_count, 2, "two recorded folds");
    assert_eq!(card.delivered_payload_bytes, 2000);
    assert_eq!(card.digest_count, 0, "no digest span recorded");
}

/// The batched digest count (issue #1966): the run's emitted
/// `result_digest_delivered` spans.
#[test]
fn digest_count_reads_the_recorded_digests() {
    let mut trace = answered_run(42);
    trace.insert(2, digest_span("2026-12-10T09:20:00Z", 42, 4, 1500));
    let card = &scorecards(&trace)[0];
    assert_eq!(card.digest_count, 1);
    assert_eq!(card.wake_fold_count, 0);
    assert_eq!(card.delivered_payload_bytes, 0);
}

/// A fold span whose attrs name no readable byte figure counts the
/// fold but adds nothing to the bytes - the readers never invent a
/// figure from a malformed attr.
#[test]
fn malformed_fold_attrs_count_but_never_invent_bytes() {
    let mut trace = answered_run(43);
    trace.push(fold_span("2026-12-10T09:20:00Z", 43, 2, 500));
    trace.push(sp(
        "2026-12-10T09:30:00Z",
        "parent_wake_folded",
        Some(43),
        json!({"parent_run": 43, "covered_bytes": "many"}),
    ));
    let card = &scorecards(&trace)[0];
    assert_eq!(card.wake_fold_count, 2);
    assert_eq!(card.delivered_payload_bytes, 500);
}

/// A run the fold never recorded for reads zero - the pre-#1966 shape,
/// and an old recorded card without the fields still deserializes.
#[test]
fn result_delivery_fields_absent_by_default_and_old_cards_round_trip() {
    let trace = answered_run(44);
    let card = &scorecards(&trace)[0];
    assert_eq!(card.delivered_payload_bytes, 0);
    assert_eq!(card.wake_fold_count, 0);
    assert_eq!(card.digest_count, 0);
    let legacy = r#""run":1,"factory":"f","fallbacks":0,"ci_runs":0,"ci_red":0,"first_pass_ci":null,"verdicts_failed":0,"duration_s":null,"time_to_green_s":null,"outcome":"in_flight","finished_ts":null,"escaped":false"#;
    let old: spiral_core::scorecard::Scorecard =
        serde_json::from_str(&format!("{{{legacy}}}")).unwrap();
    assert_eq!(old.delivered_payload_bytes, 0);
    assert_eq!(old.wake_fold_count, 0);
    assert_eq!(old.digest_count, 0);
}

// ── per-user principal attribution (issue #1818) ───────────────────────────

/// Two runs by two different principals; scorecards carry the correct
/// principal for each run.
#[test]
fn scorecard_principal_attribution() {
    let spans = vec![
        sp_with_principal(
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(1),
            json!({}),
            Some("alice"),
        ),
        sp_with_principal(
            "2026-12-10T09:30:00Z",
            "run_finished",
            Some(1),
            json!({"status": "success"}),
            Some("alice"),
        ),
        sp_with_principal(
            "2026-12-10T10:00:00Z",
            "run_started",
            Some(2),
            json!({}),
            Some("bob"),
        ),
        sp_with_principal(
            "2026-12-10T10:30:00Z",
            "run_finished",
            Some(2),
            json!({"status": "success"}),
            Some("bob"),
        ),
    ];

    let cards = scorecards(&spans);
    assert_eq!(cards.len(), 2);

    let alice_card = cards.iter().find(|c| c.run == 1).expect("alice run");
    let bob_card = cards.iter().find(|c| c.run == 2).expect("bob run");

    assert_eq!(alice_card.principal.as_deref(), Some("alice"));
    assert_eq!(bob_card.principal.as_deref(), Some("bob"));
}

/// A run without a principal field produces a scorecard with
/// `principal: None`.
#[test]
fn scorecard_no_principal() {
    let spans = vec![
        sp("2026-12-10T09:00:00Z", "run_started", Some(1), json!({})),
        sp(
            "2026-12-10T09:30:00Z",
            "run_finished",
            Some(1),
            json!({"status": "success"}),
        ),
    ];

    let cards = scorecards(&spans);
    assert_eq!(cards.len(), 1);
    assert!(cards[0].principal.is_none());
}

/// Helper: a span with an explicit principal.
fn sp_with_principal(
    ts: &str,
    kind: &str,
    run: Option<u64>,
    attrs: serde_json::Value,
    principal: Option<&str>,
) -> Span {
    let mut span = sp(ts, kind, run, attrs);
    span.principal = principal.map(str::to_string);
    span
}

#[test]
fn throughput_comes_from_the_runs_own_model_turns() {
    let turn = json!({"input": 5, "cached_input": 7, "output": 60, "reasoning": 9,
        "start_ms": 1_000, "end_ms": 3_000});
    let mut spans = vec![
        sp("2026-12-01T09:00:00Z", "run_started", Some(1), json!({})),
        sp(
            "2026-12-01T09:01:00Z",
            "model_turns",
            Some(1),
            json!({"turns": [turn.clone()]}),
        ),
        // A run that reported none, as one of local commands only does.
        sp("2026-12-01T10:00:00Z", "run_started", Some(2), json!({})),
    ];
    let cards = scorecards(&spans);
    let first = cards[0].throughput.expect("run 1 reported a turn");
    assert_eq!(first.usage.output, 60);
    assert_eq!(first.tokens_per_second, Some(34.5));
    assert_eq!(cards[1].throughput, None);
    let json = serde_json::to_value(&cards[0]).expect("serialises");
    assert_eq!(json["throughput"]["tokens_per_second"], 34.5);

    // The merged run is run 1; the rollback comes later, names no run
    // and falls in run 2's window.
    spans.extend([
        fact("2026-12-01T09:30:00Z", "pr_merged", json!({})),
        sp(
            "2026-12-01T10:01:00Z",
            "model_turns",
            Some(2),
            json!({"turns": [turn]}),
        ),
        fact("2026-12-01T11:00:00Z", "rolled_back", json!({})),
    ]);
    let cards = scorecards(&spans);
    let undone = cards[0].throughput.expect("counts stay");
    assert_eq!(undone.usage.output, 60);
    assert_eq!(undone.tokens_per_second, None);
    let after = cards[1].throughput.expect("run 2 reported a turn");
    assert_eq!(after.tokens_per_second, Some(34.5));
}
