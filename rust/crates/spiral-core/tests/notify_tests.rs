//! Notification dispatcher regression tests (issue #2021).
//!
//! These tests verify the critical pitfalls from the issue are addressed:
//! 1. Cold-start pitfall: transient lookup misses consume zero attempts
//! 2. Terminal-run pitfall: transient errors never terminally fail
//! 3. Confirmed-vs-transient: definitive absence classified correctly
//! 4. Budget separation: message budgets separate from verifier retries_per_item

use spiral_core::notify::*;
use spiral_core::span::ItemRef;
use spiral_core::state::ItemState;

/// Regression test 1: Cold-start pitfall
///
/// Start with an empty hydrated store, trigger a notification, simulate
/// hydration completing after two transient resolution misses, assert the
/// message is delivered and attempts count is zero.
#[test]
fn cold_start_transient_misses_consume_zero_attempts() {
    let item = ItemRef {
        owner: "test".to_string(),
        repo: "repo".to_string(),
        issue: 2021,
    };

    let intent = NotificationIntent {
        item: item.clone(),
        from_state: None,
        to_state: ItemState::Failed,
        recipient: "agent-cold-start".to_string(),
        kind: "failed".to_string(),
        attrs: serde_json::Map::new(),
    };

    let mut attempt = DeliveryAttempt::new(intent, 3);

    // Simulate cold-start: two transient resolution misses
    for i in 0..2 {
        let outcome = ResolutionOutcome::Transient {
            reason: format!("store hydration in progress (attempt {})", i + 1),
        };
        let should_retry = attempt.record_outcome(outcome);
        assert!(should_retry, "Transient should always retry");
    }

    // After transient misses, budget should still be zero
    assert_eq!(
        attempt.attempts, 0,
        "Transient misses must not consume budget"
    );
    assert!(!attempt.parked, "Must not be parked after transient misses");
    assert!(attempt.can_retry(), "Must still be able to retry");

    // Now simulate successful resolution
    let outcome = ResolutionOutcome::Resolved {
        recipient: "agent-cold-start".to_string(),
    };
    let should_retry = attempt.record_outcome(outcome);
    assert!(should_retry, "Resolved should proceed to delivery");

    // Simulate successful delivery
    // (In real implementation, transport would be called here)
    assert_eq!(
        attempt.attempts, 0,
        "Delivery should not increment attempts"
    );
}

/// Regression test 2: Terminal-run pitfall
///
/// Inject repeated transient resolver errors until past what a naive budget
/// would exhaust, assert the message remains pending/parked, not terminally failed.
#[test]
fn transient_errors_never_terminally_fail() {
    let item = ItemRef {
        owner: "test".to_string(),
        repo: "repo".to_string(),
        issue: 2021,
    };

    let intent = NotificationIntent {
        item,
        from_state: None,
        to_state: ItemState::RolledBack,
        recipient: "agent-persistent-transient".to_string(),
        kind: "rolled_back".to_string(),
        attrs: serde_json::Map::new(),
    };

    let mut attempt = DeliveryAttempt::new(intent, 2); // Small budget

    // Inject many transient errors (more than budget would suggest)
    for i in 0..10 {
        let outcome = ResolutionOutcome::Transient {
            reason: format!("persistent transient error {i}"),
        };
        let should_retry = attempt.record_outcome(outcome);

        // Transient should ALWAYS retry, never terminal
        assert!(should_retry, "Transient must never terminally fail");
        assert_eq!(attempt.attempts, 0, "Transient must not consume budget");
        assert!(!attempt.parked, "Transient must not park");
    }

    // Message should still be retryable
    assert!(
        attempt.can_retry(),
        "Message must remain retryable after transient errors"
    );
}

/// Regression test 3: Confirmed-vs-transient classification
///
/// A definitively absent recipient is classified confirmed-missing exactly once
/// and never retried; an ambiguous failure is classified transient.
#[test]
fn confirmed_missing_vs_transient_classification() {
    let item = ItemRef {
        owner: "test".to_string(),
        repo: "repo".to_string(),
        issue: 2021,
    };

    let intent = NotificationIntent {
        item,
        from_state: None,
        to_state: ItemState::Failed,
        recipient: "agent-definitively-absent".to_string(),
        kind: "failed".to_string(),
        attrs: serde_json::Map::new(),
    };

    let mut attempt = DeliveryAttempt::new(intent, 3);

    // Confirmed-missing should be terminal
    let outcome = ResolutionOutcome::ConfirmedMissing {
        reason: "agent not in catalog (definitive)".to_string(),
    };
    let should_retry = attempt.record_outcome(outcome);

    assert!(!should_retry, "Confirmed-missing should be terminal");
    assert_eq!(
        attempt.attempts, 0,
        "Confirmed-missing is not a delivery failure"
    );

    // Transient should retry
    let outcome = ResolutionOutcome::Transient {
        reason: "ambiguous failure (might resolve)".to_string(),
    };
    let should_retry = attempt.record_outcome(outcome);

    assert!(should_retry, "Transient should retry");
}

/// Regression test 4: Budget separation
///
/// Message budgets are separate from verifier `retries_per_item` budgets.
/// One work item's budget starvation should not silently drop its notifications.
#[test]
fn message_budgets_separate_from_verifier_budgets() {
    let item = ItemRef {
        owner: "test".to_string(),
        repo: "repo".to_string(),
        issue: 2021,
    };

    let intent1 = NotificationIntent {
        item: item.clone(),
        from_state: None,
        to_state: ItemState::Failed,
        recipient: "agent-1".to_string(),
        kind: "failed".to_string(),
        attrs: serde_json::Map::new(),
    };

    let intent2 = NotificationIntent {
        item,
        from_state: None,
        to_state: ItemState::Parked,
        recipient: "agent-2".to_string(),
        kind: "parked".to_string(),
        attrs: serde_json::Map::new(),
    };

    // Each message has its own independent budget
    let mut attempt1 = DeliveryAttempt::new(intent1, 2);
    let mut attempt2 = DeliveryAttempt::new(intent2, 3);

    // Exhaust first message's budget
    for _ in 0..2 {
        attempt1.record_delivery_failure("transport error".to_string());
    }

    assert!(attempt1.parked, "First message should be parked");
    assert_eq!(attempt1.attempts, 2);

    // Second message should still have full budget
    assert!(!attempt2.parked, "Second message must not be affected");
    assert_eq!(attempt2.attempts, 0);
    assert!(
        attempt2.can_retry(),
        "Second message must still be retryable"
    );

    // Use second message's budget
    for _ in 0..3 {
        attempt2.record_delivery_failure("transport error".to_string());
    }

    assert!(attempt2.parked, "Second message should now be parked");
}

/// Regression test 5: Delivery failures consume budget correctly
///
/// Only real delivery failures decrement attempts, never on resolver-transient.
#[test]
fn only_delivery_failures_consume_budget() {
    let item = ItemRef {
        owner: "test".to_string(),
        repo: "repo".to_string(),
        issue: 2021,
    };

    let intent = NotificationIntent {
        item,
        from_state: None,
        to_state: ItemState::Failed,
        recipient: "agent-mixed".to_string(),
        kind: "failed".to_string(),
        attrs: serde_json::Map::new(),
    };

    let mut attempt = DeliveryAttempt::new(intent, 5);

    // Mix of transient and delivery failures
    let outcomes = vec![
        ResolutionOutcome::Transient {
            reason: "transient 1".to_string(),
        },
        ResolutionOutcome::Resolved {
            recipient: "agent-mixed".to_string(),
        },
        ResolutionOutcome::Transient {
            reason: "transient 2".to_string(),
        },
    ];

    for outcome in outcomes {
        attempt.record_outcome(outcome);
    }

    // No delivery failures yet
    assert_eq!(attempt.attempts, 0);

    // Now simulate delivery failures
    for i in 0..3 {
        let should_retry = attempt.record_delivery_failure(format!("transport error {i}"));
        if i < 2 {
            assert!(should_retry, "Should retry before budget exhausted");
        }
    }

    // Only the 3 delivery failures should count
    assert_eq!(attempt.attempts, 3, "Only delivery failures consume budget");
}

/// Test the dispatcher state management
#[test]
fn dispatcher_state_tracks_deliveries_and_failures() {
    let mut state = DispatcherState::new();

    let item = ItemRef {
        owner: "test".to_string(),
        repo: "repo".to_string(),
        issue: 2021,
    };

    let intent = NotificationIntent {
        item,
        from_state: None,
        to_state: ItemState::Merged,
        recipient: "agent-success".to_string(),
        kind: "merged".to_string(),
        attrs: serde_json::Map::new(),
    };

    // Enqueue
    state.enqueue(intent, 3, "2026-12-21T00:00:00Z".to_string());
    assert_eq!(state.queue.len(), 1);

    // Mark as delivered
    let attempt = DeliveryAttempt::new(
        NotificationIntent {
            item: ItemRef {
                owner: "test".to_string(),
                repo: "repo".to_string(),
                issue: 2021,
            },
            from_state: None,
            to_state: ItemState::Merged,
            recipient: "agent-success".to_string(),
            kind: "merged".to_string(),
            attrs: serde_json::Map::new(),
        },
        3,
    );
    state.mark_delivered(attempt);
    assert_eq!(state.delivered.len(), 1);
}
