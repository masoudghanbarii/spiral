//! Retry tests (issue #115) — the pure checks behind the dashboard's
//! retry button and the `POST /api/runs/{item}/retry` endpoint:
//!
//!   - [`plan`]: a failed run may restart — an item that is not failed,
//!     a run still in flight, or a failed run whose root `run_started`
//!     span is gone refuses, with the code the API spells;
//!   - the `retry_initiated` fold: a failed item re-queues, every other
//!     state is untouched;
//!   - [`status`]: the button's state machine — allowed while failed and
//!     nothing is in flight, pending from the accepted retry until the
//!     new attempt links, and retryable again the moment the new
//!     attempt fails (the state restoration the issue asks for).

use spiral_core::retry::{plan, status, Rejection, RETRY_KIND};
use spiral_core::span::{span_id, Span, Stage};
use spiral_core::state::{fold, ItemState};

/// One span of one item's trace; `attrs` merged in. The ts strings are
/// all distinct, so store order equals the order the tests spell.
fn span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("test", &format!("{item}:{run:?}:{ts}:{kind}:{attrs}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        Stage::Run,
        kind,
        "test",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The spans of one failed run (a ts prefix like `"2026-12-10T21"`):
/// queued → run_started → run_finished with a `status` that is not
/// success (the fold reads `failed` out of it). The finish lands at
/// `:40`, always last in store order for its own run.
fn failed_run(item: &str, run: u64, at: &str) -> Vec<Span> {
    vec![
        span(
            item,
            Some(run),
            &format!("{at}:00:00Z"),
            "queued",
            serde_json::json!({}),
        ),
        span(
            item,
            Some(run),
            &format!("{at}:30:00Z"),
            "run_started",
            serde_json::json!({}),
        ),
        span(
            item,
            Some(run),
            &format!("{at}:40:00Z"),
            "run_finished",
            serde_json::json!({"status": "failed"}),
        ),
    ]
}

// ---------------------------------------------------------------- plan

/// A failed, terminated run with its root on file: the retry may start,
/// and it restarts the latest failure (the failed run's finish ts rides
/// the plan for the span's trail).
#[test]
fn test_plan_accepts_the_latest_failed_run() {
    let item = "masoudghanbarii/spiral#115";
    let mut spans = failed_run(item, 51, "2026-12-10T21");
    spans.extend(failed_run(item, 52, "2026-12-11T21"));
    let plan = plan(&spans).expect("a failed run may restart");
    // The latest failure, not the first.
    assert_eq!(plan.of_run, 52);
    assert_eq!(plan.failed_ts.as_deref(), Some("2026-12-11T21:40:00Z"));
}

/// Pitfall: a retry colliding with an in-flight attempt. A run the
/// trace opened and never finished refuses the retry with the conflict
/// code — even though an earlier run failed cleanly.
#[test]
fn test_plan_refuses_a_run_in_flight() {
    let item = "masoudghanbarii/spiral#115";
    let mut spans = failed_run(item, 51, "2026-12-10T21");
    spans.push(span(
        item,
        Some(53),
        "2026-12-12T21:00:00Z",
        "queued",
        serde_json::json!({}),
    ));
    spans.push(span(
        item,
        Some(53),
        "2026-12-12T21:01:00Z",
        "run_started",
        serde_json::json!({}),
    ));
    assert_eq!(
        plan(&spans),
        Err(Rejection::AttemptInFlight { run: 53 }),
        "the newest unfinished run names the collision"
    );
}

/// Retries restart failed runs, nothing else: no state (an item whose
/// trace has no run) and a non-failed state both refuse with
/// `not_failed`.
#[test]
fn test_plan_refuses_an_item_that_is_not_failed() {
    let item = "masoudghanbarii/spiral#115";
    // No state at all.
    let seen = vec![span(
        item,
        None,
        "2026-12-10T21:00:00Z",
        "event_seen",
        serde_json::json!({}),
    )];
    assert!(
        matches!(plan(&seen), Err(Rejection::NotFailed { .. })),
        "an item with no state is not restartable"
    );
    // A clean success: the run finished, the item moved out of failed.
    let mut succeeded = vec![span(
        item,
        Some(7),
        "2026-12-10T21:00:00Z",
        "run_started",
        serde_json::json!({}),
    )];
    succeeded.push(span(
        item,
        Some(7),
        "2026-12-10T21:10:00Z",
        "run_finished",
        serde_json::json!({"status": "success"}),
    ));
    assert!(matches!(plan(&succeeded), Err(Rejection::NotFailed { .. })));
}

/// The issue #217 stops are not failures: a `split` run folds `Partial`
/// and an `interrupted` run folds `Interrupted` — neither restarts, and
/// the refusal names the state the item actually sits in.
#[test]
fn test_plan_refuses_the_non_failure_stops_by_their_state() {
    let item = "masoudghanbarii/spiral#217";
    for (finish_status, state_word) in [
        ("split", "partial"),
        ("timeout", "interrupted"),
        ("interrupted", "interrupted"),
        ("no_change_needed", "closed"),
    ] {
        let mut spans = vec![span(
            item,
            Some(9),
            "2026-12-10T21:00:00Z",
            "run_started",
            serde_json::json!({}),
        )];
        spans.push(span(
            item,
            Some(9),
            "2026-12-10T21:10:00Z",
            "run_finished",
            serde_json::json!({"status": finish_status}),
        ));
        let err = plan(&spans).expect_err("a stop never retries");
        assert!(
            matches!(err, Rejection::NotFailed { .. }),
            "{finish_status}: the stop is not a failure"
        );
        let Rejection::NotFailed { state } = err else {
            unreachable!()
        };
        assert_eq!(
            state.as_deref(),
            Some(state_word),
            "{finish_status}: the refusal spells the folded state"
        );
        // And the button agrees.
        assert_eq!(status(&spans).reason, "not_failed");
    }
}

/// Pitfall: the root event missing. The failed run's `run_started`
/// span must still be on file — a restart issued without its source
/// event fails silently. An empty trace has no root event at all, and a
/// failure whose start was pruned (the fold still spells `failed` off a
/// fail verdict and the failed finish) is refused too; both answer the
/// API's `root_event_missing` (422).
#[test]
fn test_plan_refuses_when_the_root_event_is_missing() {
    let item = "masoudghanbarii/spiral#115";
    // No trace at all.
    assert!(matches!(plan(&[]), Err(Rejection::RootMissing { .. })));
    // A failed run whose start was pruned: the failure stands (verdict
    // fail → building → failed finish), but its root event is gone.
    let unrooted = vec![
        span(
            item,
            Some(51),
            "2026-12-10T21:30:00Z",
            "verdict",
            serde_json::json!({"overall": "fail"}),
        ),
        span(
            item,
            Some(51),
            "2026-12-10T21:40:00Z",
            "run_finished",
            serde_json::json!({"status": "failed"}),
        ),
    ];
    assert_eq!(
        plan(&unrooted),
        Err(Rejection::RootMissing {
            reason: "run 51's run_started span is not in the trace — the source event of the failed attempt is gone".to_string(),
        })
    );
    // But the whole failed run gone with a trace that still spells
    // failed another way stays refused as not_failed, not root_missing.
    let headless = vec![span(
        item,
        Some(51),
        "2026-12-10T21:40:00Z",
        "run_finished",
        serde_json::json!({"status": "failed"}),
    )];
    assert!(matches!(plan(&headless), Err(Rejection::NotFailed { .. })));
}

// ---------------------------------------------------------------- fold

/// The appended retry span re-queues a failed item — and leaves every
/// other state alone (a queued/successful item does not move).
#[test]
fn test_fold_retry_initiated_requeues_only_failed_items() {
    let item = "masoudghanbarii/spiral#115";
    let retry_span = span(
        item,
        None,
        "2026-12-12T21:00:00Z",
        RETRY_KIND,
        serde_json::json!({"of_run": 51}),
    );
    // A failed item re-queues.
    let mut spans = failed_run(item, 51, "2026-12-10T21:00:00Z");
    spans.push(retry_span.clone());
    assert_eq!(fold(&spans).state, Some(ItemState::Queued));
    // A merely-seen item does not move (open vocabulary: other states
    // are untouched by the kind).
    let seen = vec![
        span(
            item,
            None,
            "2026-12-10T21:00:00Z",
            "event_seen",
            serde_json::json!({}),
        ),
        retry_span,
    ];
    assert_eq!(fold(&seen).state, Some(ItemState::Seen));
}

// -------------------------------------------------------------- status

/// The button's honest lifecycle: enabled on the failed run, pending
/// from the accepted retry until the new attempt links, disabled while
/// that attempt runs, and retryable again the moment it — failing —
/// terminates.
#[test]
fn test_status_tracks_the_retry_lifecycle() {
    let item = "masoudghanbarii/spiral#115";
    // Enabled on the failed run: allowed, no pending, the failed run named.
    let mut spans = failed_run(item, 51, "2026-12-10T21");
    let s = status(&spans);
    assert!(s.allowed);
    assert!(!s.pending);
    assert_eq!(s.of_run, Some(51));
    assert_eq!(s.attempt_run, None);
    // The accepted re-queue: retrying again would be a double submit —
    // pending until a later run links (the re-queue is not picked up yet).
    spans.push(span(
        item,
        None,
        "2026-12-12T21:00:00Z",
        RETRY_KIND,
        serde_json::json!({"of_run": 51}),
    ));
    let s = status(&spans);
    assert!(!s.allowed);
    assert!(s.pending, "the queued attempt has not linked yet");
    assert_eq!(s.attempt_run, None);
    // The new attempt links (a later run_started): no longer pending,
    // but disabled — a run is in flight and a retry would collide.
    spans.push(span(
        item,
        Some(52),
        "2026-12-12T21:10:00Z",
        "run_started",
        serde_json::json!({}),
    ));
    let s = status(&spans);
    assert!(!s.allowed);
    assert_eq!(s.reason, "attempt_in_flight");
    assert!(!s.pending, "the attempt linked");
    assert_eq!(s.attempt_run, Some(52));
    // The attempt terminates with a failure: retryable again — the
    // failed state is restored, now pointing at the newest failure.
    spans.push(span(
        item,
        Some(52),
        "2026-12-12T21:20:00Z",
        "run_finished",
        serde_json::json!({"status": "failed"}),
    ));
    let s = status(&spans);
    assert!(s.allowed, "a failed attempt restores the retryable state");
    assert!(!s.pending);
    assert_eq!(s.of_run, Some(52));
}

/// A retry rejected at the source stays out of the status: the reason is
/// the check's code, spelled as the API response's `error`.
#[test]
fn test_status_names_the_refusal_reason() {
    let item = "masoudghanbarii/spiral#115";
    // Not failed.
    let seen = vec![span(
        item,
        None,
        "2026-12-10T21:00:00Z",
        "event_seen",
        serde_json::json!({}),
    )];
    assert_eq!(status(&seen).reason, "not_failed");
    // Root missing (a failure standing without its start span).
    let unrooted = vec![
        span(
            item,
            Some(51),
            "2026-12-10T21:30:00Z",
            "verdict",
            serde_json::json!({"overall": "fail"}),
        ),
        span(
            item,
            Some(51),
            "2026-12-10T21:40:00Z",
            "run_finished",
            serde_json::json!({"status": "failed"}),
        ),
    ];
    assert_eq!(status(&unrooted).reason, "root_event_missing");
    assert!(!status(&unrooted).allowed);
    // With the root on file the same failure is retryable.
    assert_eq!(status(&failed_run(item, 51, "2026-12-10T21")).reason, "");
}
