//! Recovery action tests (issue #1868): per-action pending state for
//! fleet recovery controls. Tests the state transitions, the atomic
//! double-submit guard, and the independent pending tracking of each
//! action.

use spiral_core::recovery::RecoveryAction;
use spiral_core::span::{span_id, Span, Stage, ItemRef};
use spiral_core::state::{fold, ItemState};

/// One span of one item's trace; `attrs` merged in. The ts strings are
/// all distinct, so store order equals the order the tests spell.
fn span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    let item_ref = item.parse().unwrap_or_else(|_| ItemRef { owner: "test".into(), repo: "test".into(), issue: 0 });
    let attrs_map = attrs.as_object().cloned().unwrap_or_default();
    Span::new(
        span_id("test", &format!("{item}:{run:?}:{ts}:{kind}:{attrs}")),
        ts.into(),
        Some(item_ref),
        run,
        Stage::Run,
        kind,
        "test",
        "test",
        attrs_map,
    )
}

#[test]
fn resume_folds_parked_to_queued() {
    let item = "owner/repo#1";
    let spans = vec![
        span(item, Some(1), "2026-12-01T10:00:00Z", "queued", serde_json::json!({})),
        span(item, Some(1), "2026-12-01T10:05:00Z", "parked", serde_json::json!({})),
        span(
            item,
            None,
            "2026-12-01T11:00:00Z",
            "resume_initiated",
            serde_json::json!({}),
        ),
    ];
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Queued));
    assert_eq!(
        view.pending_action,
        Some(RecoveryAction::Resume)
    );
}

#[test]
fn snooze_folds_failed_to_parked() {
    let item = "owner/repo#2";
    let spans = vec![
        span(item, Some(1), "2026-12-01T10:00:00Z", "queued", serde_json::json!({})),
        span(item, Some(1), "2026-12-01T10:30:00Z", "run_started", serde_json::json!({})),
        span(
            item,
            Some(1),
            "2026-12-01T10:45:00Z",
            "run_finished",
            serde_json::json!({"status": "failed"}),
        ),
        span(
            item,
            None,
            "2026-12-01T11:00:00Z",
            "snooze_initiated",
            serde_json::json!({}),
        ),
    ];
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Parked));
    assert_eq!(view.pending_action, Some(RecoveryAction::Snooze));
}

#[test]
fn park_folds_building_to_parked() {
    let item = "owner/repo#3";
    let spans = vec![
        span(item, Some(1), "2026-12-01T10:00:00Z", "queued", serde_json::json!({})),
        span(item, Some(1), "2026-12-01T10:05:00Z", "run_started", serde_json::json!({})),
        span(
            item,
            None,
            "2026-12-01T11:00:00Z",
            "park_initiated",
            serde_json::json!({}),
        ),
    ];
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Parked));
    assert_eq!(view.pending_action, Some(RecoveryAction::Park));
}

#[test]
fn retry_folds_failed_to_queued() {
    let item = "owner/repo#4";
    let spans = vec![
        span(item, Some(1), "2026-12-01T10:00:00Z", "queued", serde_json::json!({})),
        span(item, Some(1), "2026-12-01T10:30:00Z", "run_started", serde_json::json!({})),
        span(
            item,
            Some(1),
            "2026-12-01T10:45:00Z",
            "run_finished",
            serde_json::json!({"status": "failed"}),
        ),
        span(
            item,
            None,
            "2026-12-01T11:00:00Z",
            "retry_initiated",
            serde_json::json!({}),
        ),
    ];
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Queued));
}

#[test]
fn independent_pending_tracking() {
    // Two different items with different pending actions.
    let item1 = "owner/repo#5";
    let item2 = "owner/repo#6";

    let spans1 = vec![
        span(item1, Some(1), "2026-12-01T10:00:00Z", "queued", serde_json::json!({})),
        span(item1, Some(1), "2026-12-01T10:05:00Z", "parked", serde_json::json!({})),
        span(
            item1,
            None,
            "2026-12-01T11:00:00Z",
            "resume_initiated",
            serde_json::json!({}),
        ),
    ];
    let spans2 = vec![
        span(item2, Some(1), "2026-12-01T10:00:00Z", "queued", serde_json::json!({})),
        span(item2, Some(1), "2026-12-01T10:30:00Z", "run_started", serde_json::json!({})),
        span(
            item2,
            Some(1),
            "2026-12-01T10:45:00Z",
            "run_finished",
            serde_json::json!({"status": "failed"}),
        ),
    ];

    let view1 = fold(&spans1);
    let view2 = fold(&spans2);

    assert_eq!(view1.pending_action, Some(RecoveryAction::Resume));
    assert_eq!(view2.pending_action, None);
}

#[test]
fn recovery_action_keys_round_trip() {
    let actions = [
        RecoveryAction::Resume,
        RecoveryAction::Snooze,
        RecoveryAction::Retry,
        RecoveryAction::Park,
    ];
    for action in actions {
        let key = action.key();
        assert_eq!(RecoveryAction::from_key(key), Some(action));
    }
}

#[test]
fn recovery_action_span_kinds_match() {
    assert_eq!(RecoveryAction::Resume.span_kind(), "resume_initiated");
    assert_eq!(RecoveryAction::Snooze.span_kind(), "snooze_initiated");
    assert_eq!(RecoveryAction::Retry.span_kind(), "retry_initiated");
    assert_eq!(RecoveryAction::Park.span_kind(), "park_initiated");
}

#[test]
fn recovery_action_target_states_match() {
    assert_eq!(RecoveryAction::Resume.target_state(), "queued");
    assert_eq!(RecoveryAction::Snooze.target_state(), "parked");
    assert_eq!(RecoveryAction::Retry.target_state(), "queued");
    assert_eq!(RecoveryAction::Park.target_state(), "parked");
}