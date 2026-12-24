//! The lock-free eligibility planning vocabulary (issue #198): the
//! state-side window a scheduling decision reads, and the owner stamp.
//! Everything here folds from spans — no store, no lock, no mutation.

use serde_json::json;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::ItemState;
use spiral_core::sync_plan::eligibility;

const ITEM: &str = "masoudghanbarii/spiral#198";

/// One span of the test item with arbitrary attrs.
fn sp(ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().unwrap()),
        Some(9),
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The kinds that set each state (the fold's kind → state table rows the
/// eligibility window reads).
fn window() -> Vec<(&'static str, serde_json::Value, ItemState)> {
    vec![
        ("event_seen", json!({}), ItemState::Seen),
        ("queued", json!({}), ItemState::Queued),
        ("parked", json!({}), ItemState::Parked),
    ]
}

#[test]
fn the_scheduling_window_is_exactly_seen_queued_parked() {
    for (kind, attrs, state) in window() {
        let answer = eligibility(
            &ITEM.parse::<ItemRef>().unwrap(),
            &[sp("2026-12-16T09:00:00Z", kind, attrs)],
        );
        assert_eq!(answer.state, Some(state), "{kind}");
        assert!(answer.eligible, "{kind} must be schedulable");
    }
}

#[test]
fn moments_outside_the_window_are_not_schedulable() {
    for (kind, attrs) in [
        ("run_started", json!({})),                   // Building: in flight
        ("release_published", json!({})),             // Released
        ("action_failed", json!({"status": "fail"})), // a failing action
    ] {
        let answer = eligibility(
            &ITEM.parse::<ItemRef>().unwrap(),
            &[sp("2026-12-16T09:00:00Z", kind, attrs)],
        );
        assert!(!answer.eligible, "{kind} must not be schedulable");
    }
}

#[test]
fn the_owner_stamp_is_the_first_span_that_carries_one() {
    let old = sp(
        "2026-12-16T09:00:00Z",
        "event_seen",
        json!({"owner": "owner@example.com"}),
    );
    let newer = sp(
        "2026-12-16T10:00:00Z",
        "queued",
        json!({"owner": "later@example.com"}),
    );
    // Store order is append order: the intake-time stamp is the first
    // span in the slice that carries a non-empty `owner`.
    let answer = eligibility(
        &ITEM.parse::<ItemRef>().unwrap(),
        &[old.clone(), newer.clone()],
    );
    assert_eq!(answer.owner.as_deref(), Some("owner@example.com"));
    // A later owner-less run does not erase the stamp.
    let answer = eligibility(
        &ITEM.parse::<ItemRef>().unwrap(),
        &[old, sp("2026-12-16T11:00:00Z", "queued", json!({}))],
    );
    assert_eq!(answer.owner.as_deref(), Some("owner@example.com"));
    let _ = newer; // the first slice's newest span is exercised above
}

#[test]
fn an_owner_less_item_reads_none_and_stays_eligible() {
    let answer = eligibility(
        &ITEM.parse::<ItemRef>().unwrap(),
        &[sp("2026-12-16T09:00:00Z", "event_seen", json!({}))],
    );
    assert!(answer.eligible);
    assert_eq!(answer.owner, None);
}
