//! Per-action pending state for fleet recovery controls (issue #1868):
//! the desktop UI and JSON API track which specific action is in-flight
//! for each work item, so the invoked button shows its label while all
//! buttons stay disabled during the save. This prevents the shared-boolean
//! pitfall where all buttons show the same spinner and label bleed occurs.
//!
//! The action enum defines the four recovery actions: resume, snooze,
//! retry, park. Each action has a distinct state transition that folds
//! through the existing state model. The server-side guard uses an atomic
//! compare-and-set per action key, rejecting concurrent duplicates with
//! a 409 conflict.

use serde::{Deserialize, Serialize};

/// The recovery action enum: the four fleet controls that can be invoked
/// on a work item, each with its own pending state and state transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    /// Resume a parked item back to queued.
    Resume,
    /// Snooze (park) a failed item — the item stays parked but acknowledges
    /// the failure.
    Snooze,
    /// Retry a failed run — re-queues the item for a fresh attempt.
    Retry,
    /// Park a live item — manually stop it and park it for later review.
    Park,
}

impl RecoveryAction {
    /// The action's canonical string key for guard namespacing and JSON.
    pub fn key(&self) -> &'static str {
        match self {
            RecoveryAction::Resume => "resume",
            RecoveryAction::Snooze => "snooze",
            RecoveryAction::Retry => "retry",
            RecoveryAction::Park => "park",
        }
    }

    /// The span kind this action appends when accepted.
    pub fn span_kind(&self) -> &'static str {
        match self {
            RecoveryAction::Resume => "resume_initiated",
            RecoveryAction::Snooze => "snooze_initiated",
            RecoveryAction::Retry => "retry_initiated",
            RecoveryAction::Park => "park_initiated",
        }
    }

    /// The expected folded state after the action's span lands:
    /// resume → Queued, snooze/park → Parked, retry → Queued.
    pub fn target_state(&self) -> &'static str {
        match self {
            RecoveryAction::Resume => "queued",
            RecoveryAction::Snooze => "parked",
            RecoveryAction::Retry => "queued",
            RecoveryAction::Park => "parked",
        }
    }

    /// The error code for a pending conflict on this action.
    pub fn pending_error_code(&self) -> &'static str {
        match self {
            RecoveryAction::Resume => "resume_already_pending",
            RecoveryAction::Snooze => "snooze_already_pending",
            RecoveryAction::Retry => "retry_already_pending",
            RecoveryAction::Park => "park_already_pending",
        }
    }

    /// The error message for a pending conflict on this action.
    pub fn pending_error_message(&self) -> &'static str {
        match self {
            RecoveryAction::Resume => {
                "a resume of this work item was already accepted — wait for its re-queue to be picked up"
            }
            RecoveryAction::Snooze => {
                "a snooze of this work item was already accepted — wait for it to settle"
            }
            RecoveryAction::Retry => {
                "a retry of this work item was already accepted — wait for its re-queue to be picked up"
            }
            RecoveryAction::Park => {
                "a park of this work item was already accepted — wait for it to settle"
            }
        }
    }

    /// The action from its string key; `None` for an unknown key.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "resume" => Some(Self::Resume),
            "snooze" => Some(Self::Snooze),
            "retry" => Some(Self::Retry),
            "park" => Some(Self::Park),
            _ => None,
        }
    }
}

/// The pending action state for one work item: which action (if any) is
/// currently in-flight. `None` means no action is pending; `Some(action)`
/// means the action's span was accepted and we're waiting for the fold
/// to reflect the state transition.
pub type PendingAction = Option<RecoveryAction>;

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(RecoveryAction::from_key("unknown"), None);
    }

    #[test]
    fn recovery_action_span_kinds() {
        assert_eq!(RecoveryAction::Resume.span_kind(), "resume_initiated");
        assert_eq!(RecoveryAction::Snooze.span_kind(), "snooze_initiated");
        assert_eq!(RecoveryAction::Retry.span_kind(), "retry_initiated");
        assert_eq!(RecoveryAction::Park.span_kind(), "park_initiated");
    }

    #[test]
    fn recovery_action_target_states() {
        assert_eq!(RecoveryAction::Resume.target_state(), "queued");
        assert_eq!(RecoveryAction::Snooze.target_state(), "parked");
        assert_eq!(RecoveryAction::Retry.target_state(), "queued");
        assert_eq!(RecoveryAction::Park.target_state(), "parked");
    }

    #[test]
    fn recovery_action_error_codes() {
        assert_eq!(
            RecoveryAction::Resume.pending_error_code(),
            "resume_already_pending"
        );
        assert_eq!(
            RecoveryAction::Snooze.pending_error_code(),
            "snooze_already_pending"
        );
        assert_eq!(
            RecoveryAction::Retry.pending_error_code(),
            "retry_already_pending"
        );
        assert_eq!(RecoveryAction::Park.pending_error_code(), "park_already_pending");
    }
}