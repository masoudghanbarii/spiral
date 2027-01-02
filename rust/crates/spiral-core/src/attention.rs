//! spiral_core::attention - the attention and unread model (issue #1514).
//!
//! When a work item enters `failed`, `parked` or `rolled-back` state, that
//! event is "attention-worthy". The desktop app tracks unread attention
//! events per-item so the tray dot and taskbar badge can show when something
//! needs the operator.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2). The UI reads this store; the tray/badge layer consumes
//! its unread count.

use crate::span::ItemRef;
use crate::state::{ItemState, ItemView};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One attention-worthy event: a work item entered a state that needs a
/// human.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionEvent {
    /// The work item that triggered this event.
    pub item: ItemRef,
    /// The state the item entered.
    pub state: ItemState,
    /// Unix seconds when the event was detected.
    pub ts: u64,
}

/// Whether an item is attention-worthy.
#[must_use]
pub fn is_attention_worthy(state: ItemState) -> bool {
    matches!(
        state,
        ItemState::Failed | ItemState::Parked | ItemState::RolledBack
    )
}

/// The attention store: tracks unread attention events per work item.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttentionStore {
    /// Unread attention events by item, most-recent-first within each item.
    unread: HashMap<ItemRef, Vec<AttentionEvent>>,
    /// Total unread count across all items.
    #[serde(default)]
    total_unread: usize,
}

impl AttentionStore {
    /// An empty store with no unread events.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Total unread attention events across all items.
    #[must_use]
    pub fn total_unread(&self) -> usize {
        self.total_unread
    }

    /// Whether any item has unread attention events.
    #[must_use]
    pub fn has_unread(&self) -> bool {
        self.total_unread > 0
    }

    /// Record a new attention event for the given item and state. The
    /// caller passes the timestamp; this is pure and does not read the
    /// clock.
    pub fn record(&mut self, item: ItemRef, state: ItemState, ts: u64) {
        // Only record if the state is attention-worthy (defensive; the
        // caller should already have checked, but we enforce the contract
        // here).
        if !is_attention_worthy(state) {
            return;
        }

        let event = AttentionEvent {
            item: item.clone(),
            state,
            ts,
        };

        self.unread.entry(item).or_default().insert(0, event);
        self.total_unread += 1;
    }

    /// Mark all attention events for the given item as read (acknowledged).
    /// Returns the number of events cleared.
    pub fn mark_read(&mut self, item: &ItemRef) -> usize {
        if let Some(events) = self.unread.remove(item) {
            let cleared = events.len();
            self.total_unread -= cleared;
            cleared
        } else {
            0
        }
    }

    /// Mark all attention events as read for every item currently in
    /// `views`. This is the "user viewed the fleet" action: it clears
    /// attention state for items that are present in the current view.
    pub fn mark_read_all(&mut self, views: &[ItemView]) -> usize {
        let mut cleared = 0;
        for view in views {
            if let Some(item) = &view.item {
                cleared += self.mark_read(item);
            }
        }
        cleared
    }

    /// Get the unread events for one item, most-recent-first.
    #[must_use]
    pub fn unread_for(&self, item: &ItemRef) -> &[AttentionEvent] {
        self.unread.get(item).map_or(&[], |v| v.as_slice())
    }

    /// Whether a specific item has unread attention events.
    #[must_use]
    pub fn has_unread_for(&self, item: &ItemRef) -> bool {
        self.unread.get(item).is_some_and(|v| !v.is_empty())
    }

    /// Clear all unread state (for testing or reset).
    pub fn clear(&mut self) {
        self.unread.clear();
        self.total_unread = 0;
    }
}

/// Derive attention-worthy events from a set of item views. This is the
/// bridge from the trace fold to the attention store: the UI calls this
/// after loading items, and records any new attention-worthy states.
///
/// Returns the events that are attention-worthy. The caller decides whether
/// to record them (e.g., only new events, or all current ones).
#[must_use]
pub fn attention_events_from_views(views: &[ItemView]) -> Vec<AttentionEvent> {
    views
        .iter()
        .filter_map(|view| {
            view.state.and_then(|state| {
                if is_attention_worthy(state) {
                    view.item.clone().map(|item| AttentionEvent {
                        item,
                        state,
                        ts: 0, // Caller fills in the real timestamp
                    })
                } else {
                    None
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;

    fn item_ref() -> ItemRef {
        ItemRef {
            owner: "test".into(),
            repo: "repo".into(),
            issue: 42,
        }
    }

    #[test]
    fn is_attention_worthy_matches_expected_states() {
        assert!(is_attention_worthy(ItemState::Failed));
        assert!(is_attention_worthy(ItemState::Parked));
        assert!(is_attention_worthy(ItemState::RolledBack));
        assert!(!is_attention_worthy(ItemState::Seen));
        assert!(!is_attention_worthy(ItemState::Merged));
        assert!(!is_attention_worthy(ItemState::Released));
    }

    #[test]
    fn store_starts_empty() {
        let store = AttentionStore::new();
        assert_eq!(store.total_unread(), 0);
        assert!(!store.has_unread());
    }

    #[test]
    fn record_increments_unread() {
        let mut store = AttentionStore::new();
        let item = item_ref();
        store.record(item.clone(), ItemState::Failed, 100);
        assert_eq!(store.total_unread(), 1);
        assert!(store.has_unread());
        assert!(store.has_unread_for(&item));
    }

    #[test]
    fn record_multiple_increments_total() {
        let mut store = AttentionStore::new();
        let item1 = item_ref();
        let item2 = ItemRef {
            owner: "test".into(),
            repo: "repo".into(),
            issue: 43,
        };
        store.record(item1.clone(), ItemState::Failed, 100);
        store.record(item2.clone(), ItemState::Parked, 200);
        assert_eq!(store.total_unread(), 2);
    }

    #[test]
    fn mark_read_clears_item_unread() {
        let mut store = AttentionStore::new();
        let item = item_ref();
        store.record(item.clone(), ItemState::Failed, 100);
        store.record(item.clone(), ItemState::Parked, 200);
        assert_eq!(store.total_unread(), 2);

        let cleared = store.mark_read(&item);
        assert_eq!(cleared, 2);
        assert_eq!(store.total_unread(), 0);
        assert!(!store.has_unread_for(&item));
    }

    #[test]
    fn mark_read_all_clears_all() {
        let mut store = AttentionStore::new();
        let item1 = item_ref();
        let item2 = ItemRef {
            owner: "test".into(),
            repo: "repo".into(),
            issue: 43,
        };
        store.record(item1.clone(), ItemState::Failed, 100);
        store.record(item2.clone(), ItemState::Parked, 200);
        assert_eq!(store.total_unread(), 2);

        let views = vec![
            ItemView {
                item: Some(item1),
                state: Some(ItemState::Failed),
                ..Default::default()
            },
            ItemView {
                item: Some(item2),
                state: Some(ItemState::Parked),
                ..Default::default()
            },
        ];

        let cleared = store.mark_read_all(&views);
        assert_eq!(cleared, 2);
        assert_eq!(store.total_unread(), 0);
    }

    #[test]
    fn record_ignores_non_attention_states() {
        let mut store = AttentionStore::new();
        let item = item_ref();
        store.record(item.clone(), ItemState::Seen, 100);
        store.record(item.clone(), ItemState::Merged, 101);
        assert_eq!(store.total_unread(), 0);
    }
}
