//! spiral_core::state_ordering - canonical ordering of work-item states
//! for stable UI grouping (issue #1528, SPR-1295).
//!
//! The desktop fleet UI, the JSON API responses from `spiral serve`, and
//! future fleet metrics all need a deterministic ordering of work-item
//! states. Without a canonical rank map, the same state could appear in
//! different columns or sections depending on when its span arrived or
//! when it was last updated, making the layout unstable.
//!
//! This module provides:
//! - A rank function over [`ItemState`] that orders lifecycle states from
//!   intake (Seen) through completion, with failure/park/rollback states
//!   placed in a deliberate position.
//! - A secondary sort key for deterministic tie-breaking (state name, then
//!   work-item id).
//!
//! The ordering is a stable visual contract: the same status always lives
//! in the same column or section, so regressions and anomalies are visible
//! at a glance.

use crate::state::ItemState;

/// The canonical rank of a work-item state (issue #1528, SPR-1295).
///
/// Lower ranks appear first in status columns and group sections. The
/// ordering is:
///
/// 1. **Intake and queue states** (0-1): `Seen`, `Queued`
/// 2. **Planning phase** (2): `Planning`
/// 3. **Active build states** (3-4): `Building`, `Verifying`
/// 4. **Review gate** (5): `ReviewPending`
/// 5. **Human input checkpoint** (6): `AwaitingInput`
/// 6. **Completion states** (7-10): `Merged`, `Released`, `Live`, `Closed`
/// 7. **Side exits** (11-15): `Answered`, `Failed`, `Parked`, `RolledBack`, `Interrupted`, `Partial`, `Archived`
///
/// Failure, park, and rollback states are placed after all completion
/// states because they represent non-standard exits from the normal
/// lifecycle. A work item that is `Failed` is not "further along" than
/// one that is `Closed`-it took a different path.
///
/// This rank is used by:
/// - The desktop fleet UI to order status columns and group sections
/// - The JSON API from `spiral serve` to order status payloads
/// - Future fleet metrics that aggregate by status
///
/// The rank is stable: adding a new state requires updating this function
/// and the regression tests that assert the full ordering.
pub fn state_rank(state: ItemState) -> u8 {
    match state {
        // Intake and queue states
        ItemState::Seen => 0,
        ItemState::Queued => 1,

        // Planning phase
        ItemState::Planning => 2,

        // Active build states
        ItemState::Building => 3,
        ItemState::Verifying => 4,

        // Review gate
        ItemState::ReviewPending => 5,

        // Human input checkpoint
        ItemState::AwaitingInput => 6,

        // Completion states
        ItemState::Merged => 7,
        ItemState::Released => 8,
        ItemState::Live => 9,
        ItemState::Closed => 10,

        // Side exits (non-standard lifecycle paths)
        ItemState::Answered => 11,
        ItemState::Failed => 12,
        ItemState::Parked => 13,
        ItemState::RolledBack => 14,
        ItemState::Interrupted => 15,
        ItemState::Partial => 16,
        ItemState::Archived => 17,

        // Operator run control (issue #4678)
        ItemState::Stopped => 18,
        ItemState::Resuming => 19,
        ItemState::Continued => 20,
        ItemState::Blocked => 21,

        // Cancelled at dispatch before any run started (issue #6191)
        ItemState::Cancelled => 22,

        // Post-settle continuation window open (issue #3075) — active work
        ItemState::Settling => 23,
    }
}

/// The canonical sort key for a work item (issue #1528, SPR-1295).
///
/// This key provides a total order over work items:
/// 1. **Primary**: the state's canonical rank (see [`state_rank`])
/// 2. **Secondary**: the state's snake_case name (alphabetical)
/// 3. **Tertiary**: the immutable work-item id
///
/// This key is used to sort work items in status columns and group
/// sections. The secondary sort by state name ensures that items with
/// the same rank (if any) are ordered deterministically. The tertiary
/// sort by work-item id breaks ties within the same state.
///
/// Example sort keys (rank, state_name, item_id):
/// - `(0, "seen", "owner/repo#123")` - a `Seen` item
/// - `(3, "building", "owner/repo#456")` - a `Building` item
/// - `(14, "rolled_back", "owner/repo#789")` - a `RolledBack` item
pub fn state_sort_key(state: ItemState, item_id: &str) -> (u8, &'static str, &str) {
    let rank = state_rank(state);
    let state_name = state_name(state);
    (rank, state_name, item_id)
}

/// The canonical snake_case name of a work-item state (issue #1528).
///
/// This is the same name used in JSON serialisation (see [`ItemState`]'s
/// `#[serde(rename_all = "snake_case")]` attribute). It is used as the
/// secondary sort key in [`state_sort_key`].
///
/// # Examples
///
/// ```
/// use spiral_core::state::ItemState;
/// use spiral_core::state_ordering::state_name;
///
/// assert_eq!(state_name(ItemState::Seen), "seen");
/// assert_eq!(state_name(ItemState::RolledBack), "rolled_back");
/// ```
pub fn state_name(state: ItemState) -> &'static str {
    match state {
        ItemState::Seen => "seen",
        ItemState::Queued => "queued",
        ItemState::Planning => "planning",
        ItemState::Building => "building",
        ItemState::Verifying => "verifying",
        ItemState::Settling => "settling",
        ItemState::ReviewPending => "review_pending",
        ItemState::AwaitingInput => "awaiting_input",
        ItemState::Merged => "merged",
        ItemState::Released => "released",
        ItemState::Live => "live",
        ItemState::Closed => "closed",
        ItemState::Answered => "answered",
        ItemState::Failed => "failed",
        ItemState::Parked => "parked",
        ItemState::RolledBack => "rolled_back",
        ItemState::Cancelled => "cancelled",
        ItemState::Interrupted => "interrupted",
        ItemState::Partial => "partial",
        ItemState::Archived => "archived",
        ItemState::Stopped => "stopped",
        ItemState::Resuming => "resuming",
        ItemState::Continued => "continued",
        ItemState::Blocked => "blocked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_rank_orders_intake_states_first() {
        assert_eq!(state_rank(ItemState::Seen), 0);
        assert_eq!(state_rank(ItemState::Queued), 1);
    }

    #[test]
    fn state_rank_orders_planning_phase_next() {
        assert_eq!(state_rank(ItemState::Planning), 2);
    }

    #[test]
    fn state_rank_orders_active_build_states_next() {
        assert_eq!(state_rank(ItemState::Building), 3);
        assert_eq!(state_rank(ItemState::Verifying), 4);
    }

    #[test]
    fn state_rank_orders_review_gate_after_build() {
        assert_eq!(state_rank(ItemState::ReviewPending), 5);
    }

    #[test]
    fn state_rank_orders_checkpoint_after_review() {
        assert_eq!(state_rank(ItemState::AwaitingInput), 6);
    }

    #[test]
    fn state_rank_orders_completion_states_after_review() {
        assert_eq!(state_rank(ItemState::Merged), 7);
        assert_eq!(state_rank(ItemState::Released), 8);
        assert_eq!(state_rank(ItemState::Live), 9);
        assert_eq!(state_rank(ItemState::Closed), 10);
    }

    #[test]
    fn state_rank_orders_side_exits_last() {
        assert_eq!(state_rank(ItemState::Answered), 11);
        assert_eq!(state_rank(ItemState::Failed), 12);
        assert_eq!(state_rank(ItemState::Parked), 13);
        assert_eq!(state_rank(ItemState::RolledBack), 14);
        assert_eq!(state_rank(ItemState::Interrupted), 15);
        assert_eq!(state_rank(ItemState::Partial), 16);
        assert_eq!(state_rank(ItemState::Archived), 17);
    }

    #[test]
    fn state_name_matches_serde_snake_case() {
        // Verify that the state_name function matches the snake_case
        // serialisation used by ItemState's serde attribute.
        assert_eq!(state_name(ItemState::Seen), "seen");
        assert_eq!(state_name(ItemState::Queued), "queued");
        assert_eq!(state_name(ItemState::Planning), "planning");
        assert_eq!(state_name(ItemState::Building), "building");
        assert_eq!(state_name(ItemState::Verifying), "verifying");
        assert_eq!(state_name(ItemState::ReviewPending), "review_pending");
        assert_eq!(state_name(ItemState::AwaitingInput), "awaiting_input");
        assert_eq!(state_name(ItemState::Merged), "merged");
        assert_eq!(state_name(ItemState::Released), "released");
        assert_eq!(state_name(ItemState::Live), "live");
        assert_eq!(state_name(ItemState::Closed), "closed");
        assert_eq!(state_name(ItemState::Answered), "answered");
        assert_eq!(state_name(ItemState::Failed), "failed");
        assert_eq!(state_name(ItemState::Parked), "parked");
        assert_eq!(state_name(ItemState::RolledBack), "rolled_back");
        assert_eq!(state_name(ItemState::Interrupted), "interrupted");
        assert_eq!(state_name(ItemState::Partial), "partial");
        assert_eq!(state_name(ItemState::Archived), "archived");
    }

    #[test]
    fn state_sort_key_orders_by_rank_then_name_then_id() {
        let key1 = state_sort_key(ItemState::Seen, "owner/repo#123");
        let key2 = state_sort_key(ItemState::Building, "owner/repo#456");
        let key3 = state_sort_key(ItemState::RolledBack, "owner/repo#789");

        // Seen comes before Building
        assert!(key1 < key2);
        // Building comes before RolledBack
        assert!(key2 < key3);

        // Same rank, different names: alphabetical
        let key4 = state_sort_key(ItemState::Seen, "owner/repo#123");
        let key5 = state_sort_key(ItemState::Seen, "owner/repo#124");
        assert!(key4 < key5); // Different ids, same rank and name
    }

    #[test]
    fn state_sort_key_breaks_ties_by_id() {
        let key1 = state_sort_key(ItemState::Seen, "owner/repo#123");
        let key2 = state_sort_key(ItemState::Seen, "owner/repo#124");

        assert!(key1 < key2); // Same rank, same name, different ids
    }

    #[test]
    fn all_states_have_unique_ranks() {
        let states = [
            ItemState::Seen,
            ItemState::Queued,
            ItemState::Planning,
            ItemState::Building,
            ItemState::Verifying,
            ItemState::ReviewPending,
            ItemState::AwaitingInput,
            ItemState::Merged,
            ItemState::Released,
            ItemState::Live,
            ItemState::Closed,
            ItemState::Answered,
            ItemState::Failed,
            ItemState::Parked,
            ItemState::RolledBack,
            ItemState::Interrupted,
            ItemState::Partial,
            ItemState::Archived,
        ];

        let mut ranks: Vec<u8> = states.iter().map(|&s| state_rank(s)).collect();
        ranks.sort();
        ranks.dedup();

        // All 18 states should have unique ranks
        assert_eq!(ranks.len(), 18);
    }
}
