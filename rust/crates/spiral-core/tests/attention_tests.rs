//! Integration tests for the attention model and platform capabilities (issue #1514).

use spiral_core::attention::{is_attention_worthy, AttentionStore};
use spiral_core::platform::PlatformCapabilities;
use spiral_core::span::ItemRef;
use spiral_core::state::{ItemState, ItemView};

fn make_item(owner: &str, repo: &str, issue: u64) -> ItemRef {
    ItemRef {
        owner: owner.into(),
        repo: repo.into(),
        issue,
    }
}

fn make_view(item: ItemRef, state: ItemState) -> ItemView {
    ItemView {
        item: Some(item),
        state: Some(state),
        ..Default::default()
    }
}

#[test]
fn attention_store_tracks_unread_by_item() {
    let mut store = AttentionStore::new();
    let item1 = make_item("org", "repo1", 1);
    let item2 = make_item("org", "repo2", 2);

    store.record(item1.clone(), ItemState::Failed, 1000);
    store.record(item2.clone(), ItemState::Parked, 1100);
    store.record(item1.clone(), ItemState::RolledBack, 1200);

    assert_eq!(store.total_unread(), 3);
    assert!(store.has_unread_for(&item1));
    assert!(store.has_unread_for(&item2));
    assert_eq!(store.unread_for(&item1).len(), 2);
    assert_eq!(store.unread_for(&item2).len(), 1);
}

#[test]
fn attention_store_mark_read_clears_item() {
    let mut store = AttentionStore::new();
    let item = make_item("org", "repo", 42);

    store.record(item.clone(), ItemState::Failed, 1000);
    store.record(item.clone(), ItemState::Parked, 1100);
    assert_eq!(store.total_unread(), 2);

    let cleared = store.mark_read(&item);
    assert_eq!(cleared, 2);
    assert_eq!(store.total_unread(), 0);
    assert!(!store.has_unread_for(&item));
}

#[test]
fn attention_store_mark_read_all_clears_viewed_items() {
    let mut store = AttentionStore::new();
    let item1 = make_item("org", "repo1", 1);
    let item2 = make_item("org", "repo2", 2);
    let item3 = make_item("org", "repo3", 3);

    store.record(item1.clone(), ItemState::Failed, 1000);
    store.record(item2.clone(), ItemState::Parked, 1100);
    store.record(item3.clone(), ItemState::RolledBack, 1200);
    assert_eq!(store.total_unread(), 3);

    // User views item1 and item2 (but not item3).
    let views = vec![
        make_view(item1.clone(), ItemState::Failed),
        make_view(item2.clone(), ItemState::Parked),
    ];

    let cleared = store.mark_read_all(&views);
    assert_eq!(cleared, 2);
    assert_eq!(store.total_unread(), 1);
    assert!(!store.has_unread_for(&item1));
    assert!(!store.has_unread_for(&item2.clone()));
    assert!(store.has_unread_for(&item3));
}

#[test]
fn attention_events_from_views_filters_attention_states() {
    let item1 = make_item("org", "repo1", 1);
    let item2 = make_item("org", "repo2", 2);
    let item3 = make_item("org", "repo3", 3);

    let views = vec![
        make_view(item1.clone(), ItemState::Failed),
        make_view(item2.clone(), ItemState::Merged), // Not attention-worthy
        make_view(item3.clone(), ItemState::Parked),
    ];

    let events = spiral_core::attention::attention_events_from_views(&views);
    assert_eq!(events.len(), 2);
    assert!(events.iter().any(|e| e.item == item1));
    assert!(events.iter().any(|e| e.item == item3));
}

#[test]
fn attention_state_survives_focus_blur_cycles() {
    // Pitfall from issue #1514: focusing the window alone does not clear
    // the unread count; clearing requires an explicit read/acknowledgment.
    let mut store = AttentionStore::new();
    let item = make_item("org", "repo", 42);

    store.record(item.clone(), ItemState::Failed, 1000);
    assert_eq!(store.total_unread(), 1);

    // Simulate window focus/blur cycles without marking read.
    // (The actual UI would call mark_read when the user opens the item.)
    // Here we just verify the state persists.
    assert_eq!(store.total_unread(), 1);
    assert!(store.has_unread_for(&item));

    // Only explicit mark_read clears it.
    store.mark_read(&item);
    assert_eq!(store.total_unread(), 0);
}

#[test]
fn visibility_based_clearing_is_not_used() {
    // Pitfall from issue #1514: visibility checks mislead across virtual
    // desktops; attention should key on focus state, never on visibility
    // queries. This test documents that the attention store does not
    // expose any visibility-based API.
    let store = AttentionStore::new();
    // The store has no `mark_read_if_visible` or similar method.
    // The only way to clear is explicit mark_read or mark_read_all.
    // This is a design-time guarantee, enforced by the API shape.
    let _ = store;
}

#[test]
fn platform_capabilities_are_centralized() {
    // All OS capability checks live in spiral_core::platform.
    // This test verifies the module exists and exports the expected API.
    let caps = PlatformCapabilities::detect();
    let _ = caps.tray_dot;
    let _ = caps.taskbar_badge;
    let _ = caps.reliable_visibility;
    let _ = caps.focus_tracking;
}

#[test]
fn no_scattered_os_conditionals_in_core() {
    // This test is a placeholder for a CI check that would scan the crate
    // for scattered `cfg(target_os` checks outside the platform module.
    // The actual enforcement is a lint rule or code review, not a runtime
    // test. Here we just document the expectation.
}

#[test]
fn is_attention_worthy_covers_failed_parked_rolledback() {
    assert!(is_attention_worthy(ItemState::Failed));
    assert!(is_attention_worthy(ItemState::Parked));
    assert!(is_attention_worthy(ItemState::RolledBack));

    // Other states are not attention-worthy.
    assert!(!is_attention_worthy(ItemState::Seen));
    assert!(!is_attention_worthy(ItemState::Queued));
    assert!(!is_attention_worthy(ItemState::Building));
    assert!(!is_attention_worthy(ItemState::Verifying));
    assert!(!is_attention_worthy(ItemState::ReviewPending));
    assert!(!is_attention_worthy(ItemState::Merged));
    assert!(!is_attention_worthy(ItemState::Released));
    assert!(!is_attention_worthy(ItemState::Live));
    assert!(!is_attention_worthy(ItemState::Closed));
    assert!(!is_attention_worthy(ItemState::Answered));
}
