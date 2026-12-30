//! One work item's model pin (issue #4984).

use spiral_core::model_pin::{chain_for, pinned, switch_span, switchable};
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::ItemState;

fn item() -> ItemRef {
    ItemRef {
        owner: "octo".into(),
        repo: "sp".into(),
        issue: 1,
    }
}

fn switch(spans: &[Span], model: &str) -> Span {
    switch_span(&item(), spans, model, "v", "2026-12-30T00:00:00Z")
}

fn chain() -> Vec<String> {
    ["a", "b", "c"].map(String::from).to_vec()
}

#[test]
fn the_pinned_model_heads_the_chain_and_the_rest_stay_fallbacks() {
    let spans = vec![switch(&[], "c")];
    assert_eq!(chain_for(&chain(), &spans), ["c", "a", "b"]);
}

/// Switches in the same second are ordered by their sequence, not by
/// the order a read returns them in.
#[test]
fn the_newest_switch_wins_and_clearing_restores_the_chain() {
    let first = switch(&[], "c");
    let second = switch(std::slice::from_ref(&first), "b");
    let spans = vec![second.clone(), first.clone()];
    assert_eq!(pinned(&spans), Some("b"));

    let cleared = switch(&spans, "");
    let spans = vec![cleared, second, first];
    assert_eq!(pinned(&spans), None);
    assert_eq!(chain_for(&chain(), &spans), chain());
}

#[test]
fn a_model_that_left_the_chain_is_ignored() {
    let spans = vec![switch(&[], "gone")];
    assert_eq!(chain_for(&chain(), &spans), chain());
}

/// Two switches from the same trail compute one id, so the store keeps
/// only one of them.
#[test]
fn concurrent_switches_share_an_id() {
    assert_eq!(switch(&[], "a").id, switch(&[], "b").id);
}

#[test]
fn only_an_idle_or_waiting_item_is_switchable() {
    for state in [ItemState::Queued, ItemState::Failed, ItemState::Parked] {
        assert!(switchable(Some(state)).is_ok(), "{state:?}");
    }
    for state in [
        ItemState::Building,
        ItemState::Verifying,
        ItemState::Merged,
        ItemState::Archived,
    ] {
        assert!(switchable(Some(state)).is_err(), "{state:?}");
    }
    assert!(switchable(None).is_err());
}
