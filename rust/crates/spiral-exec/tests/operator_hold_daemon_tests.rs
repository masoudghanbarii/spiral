//! Daemon/runner fold read path over operator holds (issue #5965):
//! `views_from_store` is the fold read both the reactor (`spiral run`)
//! and the runner's `scheduling_pass` call on every pass. After a
//! restart it merges the durable hold store over the span fold, lists
//! held items with no listed trace, and shows expired-and-swept snoozes
//! re-listed as queued.

use spiral_core::operator_hold::{HoldKind, OperatorHold};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::ItemState;
use spiral_exec::ingest_github::views_from_store;
use spiral_store::operator_hold_store::{set_hold, sweep_snooze_expiry, OperatorHoldStore};
use spiral_store::trace::TraceStore;

#[test]
fn views_from_store_merges_holds_across_restart_and_after_expiry_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = TraceStore::open(home).unwrap();
    let item = ItemRef::parse("o/r#700").unwrap();
    store
        .append(&Span::new(
            span_id("test", "seed-queued-700"),
            "2026-12-21T00:00:00Z".to_string(),
            Some(item.clone()),
            None,
            Stage::Intake,
            "queued",
            "test",
            "fac0",
            Default::default(),
        ))
        .unwrap();

    let set_ms = 1_800_020_000_000u64;
    let exp_ms = set_ms + 10_000;
    set_hold(
        &store,
        OperatorHold::new(&item.to_string(), HoldKind::Snoozed, set_ms, Some(exp_ms)).unwrap(),
        None,
    )
    .unwrap();
    // Also a held item with no trace file on disk at all.
    let orphan = OperatorHold::new("o/r#701", HoldKind::Parked, set_ms, None).unwrap();
    OperatorHoldStore::open(home).unwrap().set(orphan).unwrap();

    // Restart: fresh TraceStore handle, fold read via views_from_store.
    drop(store);
    let reopened = TraceStore::open(home).unwrap();
    let views = views_from_store(&reopened).unwrap();
    assert_eq!(views.len(), 2, "both held items present after restart");
    let v700 = views
        .iter()
        .find(|(i, _)| i == &item)
        .map(|(_, v)| v)
        .expect("held item present");
    assert_eq!(v700.state, Some(ItemState::Parked));
    assert_eq!(v700.hold_kind, Some(HoldKind::Snoozed));
    let v701 = views
        .iter()
        .find(|(i, _)| i.to_string() == "o/r#701")
        .map(|(_, v)| v)
        .expect("traceless held item present");
    assert_eq!(v701.state, Some(ItemState::Parked));

    // Expiry sweep from the hold store, then fold read shows re-listing.
    let outcomes = sweep_snooze_expiry(&reopened, exp_ms).unwrap();
    assert_eq!(outcomes.len(), 1);
    let views_after = views_from_store(&reopened).unwrap();
    let v700_after = views_after
        .iter()
        .find(|(i, _)| i == &item)
        .map(|(_, v)| v)
        .expect("item still listed after expiry");
    assert_eq!(v700_after.state, Some(ItemState::Queued));
    assert_eq!(v700_after.hold_kind, None);
}
