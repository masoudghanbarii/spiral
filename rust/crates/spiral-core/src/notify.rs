//! spiral_core::notify — the notification dispatcher (issue #2021).
//!
//! A dispatcher that subscribes to work-item state transitions and emits
//! delivery events into the trace store. The dispatcher resolves recipients
//! through a single shared resolver that classifies errors into three kinds:
//! confirmed-missing, transient, and delivered.
//!
//! Retry accounting:
//!   - Confirmed-missing may optionally terminate delivery
//!   - Transient errors retry after backoff without decrementing budget
//!   - Only real delivery failures consume attempts
//!   - Budget exhausted parks rather than vanishes
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::ItemRef;
use crate::state::{ItemState, ItemView};
use serde::{Deserialize, Serialize};

/// The outcome of recipient resolution at the resolver boundary.
///
/// This taxonomy is critical: cold-start lookup misses (agent not yet hydrated
/// from store, stale cache after restart) must not be counted as delivery
/// failures against a finite retry budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionOutcome {
    /// Recipient definitively does not exist. May optionally terminate delivery.
    ConfirmedMissing {
        /// Why the recipient is missing (e.g., "agent not in catalog").
        reason: String,
    },
    /// Lookup or transport failure that may resolve later. Retried after backoff
    /// without decrementing per-message retry budget.
    Transient {
        /// What failed (e.g., "store hydration in progress", "cache miss").
        reason: String,
    },
    /// Recipient resolved successfully; delivery should proceed.
    Resolved {
        /// The resolved recipient identifier.
        recipient: String,
    },
}

/// A notification intent: a state transition that should trigger delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationIntent {
    /// The work item this notification is about.
    pub item: ItemRef,
    /// The state transition (from → to).
    pub from_state: Option<ItemState>,
    pub to_state: ItemState,
    /// The recipient (agent identifier or direct address).
    pub recipient: String,
    /// Notification kind (e.g., "merged", "failed", "parked", "rolled_back").
    pub kind: String,
    /// Arbitrary attributes to include in the notification.
    pub attrs: serde_json::Map<String, serde_json::Value>,
}

/// The delivery attempt ledger for a notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeliveryAttempt {
    /// The notification being delivered.
    pub intent: NotificationIntent,
    /// Resolution outcome of the last attempt.
    pub last_outcome: ResolutionOutcome,
    /// Number of delivery-class failures (real transport failures).
    /// Transient resolver errors do NOT increment this.
    pub attempts: u32,
    /// Budget for delivery-class failures (separate from verifier retries_per_item).
    pub budget: u32,
    /// Whether this message is parked (budget exhausted on genuine failures).
    pub parked: bool,
    /// Last error message, if any.
    pub last_error: Option<String>,
}

impl DeliveryAttempt {
    /// Create a new delivery attempt with zero attempts used.
    pub fn new(intent: NotificationIntent, budget: u32) -> Self {
        Self {
            intent,
            last_outcome: ResolutionOutcome::Transient {
                reason: "not yet attempted".to_string(),
            },
            attempts: 0,
            budget,
            parked: false,
            last_error: None,
        }
    }

    /// Record a resolution outcome and update attempt accounting.
    ///
    /// Returns true if the attempt should be retried, false if terminal.
    pub fn record_outcome(&mut self, outcome: ResolutionOutcome) -> bool {
        match outcome {
            ResolutionOutcome::ConfirmedMissing { .. } => {
                // Confirmed-missing may terminate delivery.
                // For now, treat as terminal (no retry).
                self.last_error = Some("recipient confirmed missing".to_string());
                self.last_outcome = outcome;
                false
            }
            ResolutionOutcome::Transient { ref reason } => {
                // Transient errors retry after backoff WITHOUT decrementing budget.
                self.last_error = Some(format!("transient: {reason}"));
                self.last_outcome = outcome;
                true // Always retry transient
            }
            ResolutionOutcome::Resolved { .. } => {
                // Resolved means delivery should proceed.
                // The caller (dispatcher) will handle the actual delivery
                // and call record_delivery_failure() if it fails.
                self.last_error = None;
                self.last_outcome = outcome;
                true // Signal to proceed with delivery
            }
        }
    }

    /// Record a delivery-class failure (real transport failure).
    ///
    /// Only this decrements the budget. Resolver-transient never does.
    pub fn record_delivery_failure(&mut self, error: String) -> bool {
        self.attempts += 1;
        self.last_error = Some(error);

        if self.attempts >= self.budget {
            self.parked = true;
            false // Terminal: parked
        } else {
            true // Retry
        }
    }

    /// Check if this message can still be attempted.
    pub fn can_retry(&self) -> bool {
        !self.parked && (self.attempts < self.budget || self.last_outcome_is_transient())
    }

    fn last_outcome_is_transient(&self) -> bool {
        matches!(self.last_outcome, ResolutionOutcome::Transient { .. })
    }
}

/// The dispatch queue entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DispatchQueueEntry {
    /// The delivery attempt ledger.
    pub attempt: DeliveryAttempt,
    /// Timestamp when this entry was enqueued (for backoff calculation).
    pub enqueued_at: String,
    /// Backoff delay in seconds before next retry.
    pub backoff_secs: u64,
}

impl DispatchQueueEntry {
    pub fn new(attempt: DeliveryAttempt, enqueued_at: String, backoff_secs: u64) -> Self {
        Self {
            attempt,
            enqueued_at,
            backoff_secs,
        }
    }
}

/// The notification dispatcher's state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DispatcherState {
    /// The dispatch queue: pending notifications.
    pub queue: Vec<DispatchQueueEntry>,
    /// Completed deliveries (for audit).
    pub delivered: Vec<DeliveryAttempt>,
    /// Permanently failed deliveries (confirmed-missing or budget exhausted).
    pub failed: Vec<DeliveryAttempt>,
}

impl DispatcherState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue a new notification intent.
    pub fn enqueue(&mut self, intent: NotificationIntent, budget: u32, enqueued_at: String) {
        let attempt = DeliveryAttempt::new(intent, budget);
        let entry = DispatchQueueEntry::new(attempt, enqueued_at, 0);
        self.queue.push(entry);
    }

    /// Process one entry from the queue.
    ///
    /// Returns the updated entry (to be re-enqueued if retrying) or None if
    /// terminal.
    pub fn process_next(
        &mut self,
        resolver: &dyn Fn(&str) -> ResolutionOutcome,
    ) -> Option<DispatchQueueEntry> {
        if self.queue.is_empty() {
            return None;
        }

        let mut entry = self.queue.remove(0);

        // Resolve recipient
        let outcome = resolver(&entry.attempt.intent.recipient);
        let should_retry = entry.attempt.record_outcome(outcome.clone());

        if !should_retry {
            // Terminal: move to failed
            self.failed.push(entry.attempt);
            return None;
        }

        // Check if resolved (ready for delivery)
        if matches!(outcome, ResolutionOutcome::Resolved { .. }) {
            // In a real implementation, this would call the transport.
            // For now, we simulate success.
            self.delivered.push(entry.attempt);
            return None;
        }

        // Transient: re-enqueue with backoff
        // (Backoff calculation would be based on attempt count and entry.enqueued_at)
        self.queue.push(entry);
        None
    }

    /// Mark an entry as delivered (called by transport after successful delivery).
    pub fn mark_delivered(&mut self, attempt: DeliveryAttempt) {
        self.delivered.push(attempt);
    }

    /// Mark an entry as failed (called by transport after delivery failure).
    pub fn mark_failed(&mut self, mut attempt: DeliveryAttempt, error: String) {
        let should_retry = attempt.record_delivery_failure(error);
        if should_retry {
            // Re-enqueue for retry
            let entry = DispatchQueueEntry::new(attempt, String::new(), 0);
            self.queue.push(entry);
        } else {
            self.failed.push(attempt);
        }
    }

    /// Get all parked messages (budget exhausted).
    pub fn parked_messages(&self) -> Vec<&DeliveryAttempt> {
        self.failed.iter().filter(|a| a.parked).collect()
    }
}

/// Emit notification intents from state transitions.
///
/// This is the bridge between the state fold and the dispatcher.
/// Given an ItemView with state transitions, emit the notification intents
/// that should be delivered.
pub fn emit_intents_from_transition(view: &ItemView) -> Vec<NotificationIntent> {
    let mut intents = Vec::new();

    // Only emit for items that have a reference and a state
    let item = match &view.item {
        Some(item) => item.clone(),
        None => return intents,
    };

    let state = match view.state {
        Some(state) => state,
        None => return intents,
    };

    // Map state transitions to notification kinds
    let kind = match state {
        ItemState::Merged => "merged",
        ItemState::Failed => "failed",
        ItemState::Parked => "parked",
        ItemState::RolledBack => "rolled_back",
        ItemState::Released => "released",
        _ => return intents, // Only terminal/state-change states trigger notifications
    };

    // Create intent with empty recipient (to be resolved by dispatcher)
    let intent = NotificationIntent {
        item,
        from_state: None, // Could be enhanced to track previous state
        to_state: state,
        recipient: String::new(), // Resolved by dispatcher
        kind: kind.to_string(),
        attrs: serde_json::Map::new(),
    };

    intents.push(intent);
    intents
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_errors_do_not_consume_budget() {
        let intent = NotificationIntent {
            item: ItemRef {
                owner: "test".to_string(),
                repo: "repo".to_string(),
                issue: 123,
            },
            from_state: None,
            to_state: ItemState::Failed,
            recipient: "agent-1".to_string(),
            kind: "failed".to_string(),
            attrs: serde_json::Map::new(),
        };

        let mut attempt = DeliveryAttempt::new(intent, 3);

        // Simulate transient resolver errors
        for _ in 0..5 {
            let outcome = ResolutionOutcome::Transient {
                reason: "store hydration in progress".to_string(),
            };
            attempt.record_outcome(outcome);
        }

        // Budget should still be 0 attempts used
        assert_eq!(attempt.attempts, 0);
        assert!(!attempt.parked);
        assert!(attempt.can_retry());
    }

    #[test]
    fn delivery_failures_consume_budget() {
        let intent = NotificationIntent {
            item: ItemRef {
                owner: "test".to_string(),
                repo: "repo".to_string(),
                issue: 123,
            },
            from_state: None,
            to_state: ItemState::Failed,
            recipient: "agent-1".to_string(),
            kind: "failed".to_string(),
            attrs: serde_json::Map::new(),
        };

        let mut attempt = DeliveryAttempt::new(intent, 3);

        // Simulate delivery failures
        for i in 0..3 {
            let should_retry = attempt.record_delivery_failure(format!("transport error {i}"));
            if i < 2 {
                assert!(should_retry);
            }
        }

        // Budget should be exhausted
        assert_eq!(attempt.attempts, 3);
        assert!(attempt.parked);
        assert!(!attempt.can_retry());
    }

    #[test]
    fn confirmed_missing_is_terminal() {
        let intent = NotificationIntent {
            item: ItemRef {
                owner: "test".to_string(),
                repo: "repo".to_string(),
                issue: 123,
            },
            from_state: None,
            to_state: ItemState::Failed,
            recipient: "agent-1".to_string(),
            kind: "failed".to_string(),
            attrs: serde_json::Map::new(),
        };

        let mut attempt = DeliveryAttempt::new(intent, 3);

        let outcome = ResolutionOutcome::ConfirmedMissing {
            reason: "agent not in catalog".to_string(),
        };
        let should_retry = attempt.record_outcome(outcome);

        assert!(!should_retry);
        assert_eq!(attempt.attempts, 0); // Not a delivery failure
    }
}
