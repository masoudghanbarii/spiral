//! spiral_core::subagent acceptance tests (issue #4682): the pure
//! layer's contracts, fakes only - no I/O, no clock (ADR-0001 D2).
//!
//! The five regressions the issue's handoff names:
//!
//! 1. **No inbox resolution under the permit.** A finisher resolves
//!    while its permit is free; resolving under its own permit is an
//!    invariant error that scans nothing; a concurrent flow's permit
//!    never blocks a resolution.
//! 2. **One resolution, many finishers.** Simultaneous finishers are
//!    served the same published view by one scan.
//! 3. **Frames keep flowing under a hold.** The update handler
//!    delivers frames while a gated action holds the permit.
//! 4. **The active lookup stays bounded.** A long-lived parent does
//!    not grow its active lookup with finished children.
//! 5. **Exactly-once claims.** Concurrent finishers claim every entry
//!    once - never twice, never skipped for all time.
//!
//! Plus the rest of the contract: identity round-trips, the update
//! handler's scan-free routing, permit serialization, the claim's
//! finality, terminal compaction, and the fold's subagent states.

use spiral_core::serde_json::{json, Map as JsonMap, Value as Json};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state;
use spiral_core::subagent::UpdateEffect;
use spiral_core::subagent::{
    claimed_entry_of_span, fold_subagent_span, inbox_entry_claimed_span, lifecycle_of_span,
    subagent_book, subagent_finished_span, subagent_spawned_span, subagent_state_span, GatedAction,
    InboxEntry, ProcessOutcome, ResolvedEntry, ResolvedView, ScanContext, SubagentError,
    SubagentFrame, SubagentId, SubagentState, SubagentSupervisor, SUBAGENT_MAX_ARCHIVE,
};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

const RUN: u64 = 42;
const TS: &str = "2026-12-27T10:00:00Z";
const VERSION: &str = "1.0.0";
const ITEM: &str = "masoudghanbarii/spiral#4682";

/// Unwrap, once for the whole file: the tests' one panicking helper.
fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("the test flow refused unexpectedly: {error:?}"),
    }
}

/// Join a worker thread, once for the whole file.
fn joined<T>(handle: std::thread::JoinHandle<T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(_) => panic!("a test thread panicked"),
    }
}

/// The item every lifecycle span carries.
fn item() -> ItemRef {
    match ItemRef::parse(ITEM) {
        Ok(item) => item,
        Err(_) => panic!("the fixture item parses"),
    }
}

/// A subagent identity of this parent run.
fn child(n: u64) -> SubagentId {
    SubagentId::new(RUN, n)
}

/// A fresh unclaimed entry.
fn entry(id: &str, kind: &str) -> InboxEntry {
    InboxEntry::new(id.to_string(), kind.to_string(), json!({"id": id}), TS)
}

/// A supervisor with every named child spawned.
fn supervisor_with(children: &[u64]) -> SubagentSupervisor {
    let sup = SubagentSupervisor::new(RUN);
    for n in children {
        sup.spawn(child(*n));
    }
    sup
}

// ---------------------------------------------------------- the identity

#[test]
fn the_identity_round_trips_through_its_spelling() {
    let id = SubagentId::new(7, 3);
    assert_eq!(id.attr(), "7.3");
    assert_eq!(SubagentId::parse("7.3"), Some(id));
    assert_eq!(SubagentId::parse("7"), None);
    assert_eq!(SubagentId::parse("a.b"), None);
    assert_eq!(SubagentId::parse("-1.2"), None);
    // The identities order by parent, then child: the fold's table order.
    assert!(SubagentId::new(7, 1) < SubagentId::new(7, 2));
    assert!(SubagentId::new(7, 9) < SubagentId::new(8, 1));
}

#[test]
fn the_states_carry_their_snake_case_names() {
    for state in [
        SubagentState::Spawned,
        SubagentState::Working,
        SubagentState::Finishing,
        SubagentState::Succeeded,
        SubagentState::Failed,
        SubagentState::Cancelled,
    ] {
        assert_eq!(SubagentState::parse_name(state.as_name()), Some(state));
    }
    assert_eq!(SubagentState::parse_name("archived"), None);
    assert!(SubagentState::Succeeded.is_terminal());
    assert!(SubagentState::Failed.is_terminal());
    assert!(SubagentState::Cancelled.is_terminal());
    assert!(!SubagentState::Finishing.is_terminal());
    assert!(!SubagentState::Working.is_terminal());
}

#[test]
fn the_supervisor_is_tied_to_its_parent_run() {
    let sup = SubagentSupervisor::new(RUN);
    assert_eq!(sup.run(), RUN);
    assert_eq!(sup.permit_seat(), None, "no permit held at birth");
}

// ------------------------------------------------- spawn, frames, dedup

#[test]
fn the_update_handler_routes_frames_without_ever_scanning_or_touching_the_permit() {
    let sup = supervisor_with(&[1, 2]);
    for i in 0..5u64 {
        let effect = ok(sup.handle_update(SubagentFrame::Delivered {
            to: child(1),
            entry: entry(&format!("f{i}"), "approval_reply"),
        }));
        assert!(
            matches!(effect, UpdateEffect::Delivered { to, .. } if to == child(1)),
            "the delivery landed"
        );
    }
    let stats = sup.stats();
    assert_eq!(stats.delivered_total, 5, "the frames landed in the inbox");
    assert_eq!(stats.scans_total, 0, "the handler never resolves");
    assert_eq!(
        sup.permit_seat(),
        None,
        "the handler never waits on the permit"
    );
    let moved = ok(sup.handle_update(SubagentFrame::StatusChanged {
        child: child(2),
        state: SubagentState::Working,
    }));
    assert!(
        matches!(moved, UpdateEffect::StateChanged { .. }),
        "the state move applied"
    );
}

#[test]
fn a_redelivered_entry_id_is_deduped_never_appended_twice() {
    let sup = supervisor_with(&[1]);
    let first = ok(sup.deliver(child(1), entry("a", "approval_reply")));
    assert!(
        matches!(first, UpdateEffect::Delivered { .. }),
        "the first landed"
    );
    let second = ok(sup.deliver(child(2), entry("a", "approval_reply")));
    assert!(
        matches!(second, UpdateEffect::Deduped { .. }),
        "the id is unique across the whole supervisor"
    );
    let stats = sup.stats();
    assert_eq!(stats.delivered_total, 1, "the duplicate appended nothing");
    assert_eq!(stats.deduped_total, 1, "the duplicate was reported back");
}

#[test]
fn deliveries_to_unknown_children_are_refused_and_counted() {
    let sup = SubagentSupervisor::new(RUN);
    let effect = ok(sup.deliver(child(9), entry("a", "approval_reply")));
    assert!(
        matches!(effect, UpdateEffect::RefusedDelivery { .. }),
        "no such child"
    );
    let moved = sup.set_state(child(9), SubagentState::Working);
    assert_eq!(moved, Err(SubagentError::UnknownChild(child(9))));
    assert_eq!(sup.stats().refused_total, 1);
}

// ------------------------------------------------- pitfall one

#[test]
fn no_inbox_resolution_runs_while_the_finishers_own_permit_is_held() {
    // The scan hook observes the seat: a correct scan sees it free.
    let sup = SubagentSupervisor::with_hook(
        RUN,
        Arc::new(|context: ScanContext, snapshot| {
            assert!(context.permit.is_none(), "the seat was free at scan time");
            snapshot
        }),
    );
    sup.spawn(child(1));
    let landed = ok(sup.deliver(child(1), entry("a", "approval_reply")));
    assert!(matches!(landed, UpdateEffect::Delivered { .. }));
    let view = ok(sup.resolve(child(1)));
    assert_eq!(view.generation, 1, "the first scan published generation 1");

    // The opposite order is refused outright, and the refusal scans
    // nothing.
    let action = GatedAction::ApplyApprovalReply { entry: "a".into() };
    let guard = ok(sup.acquire_permit(child(1), action.clone()));
    assert_eq!(sup.permit_seat().map(|(holder, _)| holder), Some(child(1)));
    let refused = sup.resolve(child(1));
    assert!(
        matches!(refused, Err(SubagentError::Invariant(_))),
        "resolution under the caller's own permit is an invariant error"
    );
    let stats = sup.stats();
    assert_eq!(
        stats.scans_total, 1,
        "the refused resolution scanned nothing"
    );
    assert_eq!(stats.views_served_total, 1, "and served nothing");
    drop(guard);
    // After the release the flow resolves again - one more scan, the
    // hold having armed the structures with the claims.
    assert!(matches!(
        ok(sup.deliver(child(1), entry("a2", "approval_reply"))),
        UpdateEffect::Delivered { .. }
    ));
    let again = ok(sup.resolve(child(1)));
    assert_eq!(again.generation, 2, "the post-release resolution scanned");
    assert_eq!(sup.stats().scans_total, 2);
}

#[test]
fn a_concurrent_flows_permit_never_blocks_other_resolutions() {
    let sup = SubagentSupervisor::with_hook(
        RUN,
        Arc::new(|context: ScanContext, snapshot| {
            // The only seat in this test is child 1's; a scan run by
            // child 2 must not be refused for it - it merely observes
            // it and goes.
            if let Some((holder, _)) = &context.permit {
                assert_eq!(*holder, SubagentId::new(RUN, 1), "the seat is child 1's");
            }
            snapshot
        }),
    );
    sup.spawn(child(1));
    sup.spawn(child(2));
    assert!(matches!(
        ok(sup.deliver(child(2), entry("b", "approval_reply"))),
        UpdateEffect::Delivered { .. }
    ));
    let guard = ok(sup.acquire_permit(
        child(1),
        GatedAction::ApplyApprovalReply { entry: "a".into() },
    ));
    let view = ok(sup.resolve(child(2)));
    assert!(
        !view.entries.is_empty(),
        "the scan served child 2 while child 1 held"
    );
    drop(guard);
}

// ------------------------------------------------- pitfall two

#[test]
fn one_shared_resolution_serves_every_simultaneous_finisher() {
    const FINISHERS: u64 = 4;
    let started = Arc::new(AtomicUsize::new(0));
    let hook_starts = Arc::clone(&started);
    let scanned = Arc::new(AtomicU64::new(0));
    let hook_scans = Arc::clone(&scanned);
    // The barrier hook: it holds the one scan until every finisher has
    // arrived, so a rescan-happy lookup would betray itself in the
    // scan count.
    let sup = Arc::new(SubagentSupervisor::with_hook(
        RUN,
        Arc::new(move |_context: ScanContext, snapshot| {
            while hook_starts.load(Ordering::SeqCst) < FINISHERS as usize {
                std::hint::spin_loop();
            }
            hook_scans.fetch_add(1, Ordering::SeqCst);
            snapshot
        }),
    ));
    for n in 1..=FINISHERS {
        sup.spawn(child(n));
        assert!(matches!(
            ok(sup.deliver(child(n), entry(&format!("e{n}"), "approval_reply"))),
            UpdateEffect::Delivered { .. }
        ));
    }
    let mut handles = Vec::new();
    for n in 1..=FINISHERS {
        let sup = Arc::clone(&sup);
        let starts = Arc::clone(&started);
        handles.push(std::thread::spawn(move || {
            starts.fetch_add(1, Ordering::SeqCst);
            ok(sup.resolve(child(n)))
        }));
    }
    let published: Vec<ResolvedView> = handles.into_iter().map(joined).collect();
    let generation = published[0].generation;
    let gens: Vec<u64> = published.iter().map(|view| view.generation).collect();
    assert!(
        published.iter().all(|view| view.generation == generation),
        "every finisher saw the same published view (gens: {gens:?})"
    );
    assert_eq!(
        scanned.load(Ordering::SeqCst),
        1,
        "one scan served them all"
    );
    let stats = sup.stats();
    assert_eq!(stats.scans_total, 1, "the lookup ran one scan");
    assert_eq!(
        stats.views_served_total, FINISHERS,
        "every finisher was served"
    );
    assert_eq!(
        stats.active_lookup_len, stats.active_children,
        "the lookup keys every live child"
    );
    // The published view names every delivered entry exactly once.
    let mut ids: Vec<&str> = published[0]
        .entries
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        ["e1", "e2", "e3", "e4"],
        "the view carried every entry"
    );
}

// ------------------------------------------------- pitfall three

#[test]
fn later_frames_keep_landing_while_a_gated_action_holds_the_permit() {
    const FRAMES: usize = 16;
    let landed = Arc::new(AtomicUsize::new(0));
    let sup = Arc::new(supervisor_with(&[1, 2]));
    // One entry for child 1's view: its single claim runs the slow
    // gated action, which holds the permit until every frame landed.
    assert!(matches!(
        ok(sup.deliver(child(1), entry("hold", "approval_reply"))),
        UpdateEffect::Delivered { .. }
    ));
    let sup_finisher = Arc::clone(&sup);
    let finisher_landed = Arc::clone(&landed);
    let finisher = std::thread::spawn(move || {
        ok(sup_finisher.finish_flow(
            child(1),
            GatedAction::ApplyApprovalReply {
                entry: "hold".into(),
            },
            SubagentState::Succeeded,
            |_claimed: &ResolvedEntry| {
                // The gated action in flight: hold until every frame
                // the update handler delivered has landed.
                while finisher_landed.load(Ordering::SeqCst) < FRAMES {
                    std::hint::spin_loop();
                }
            },
        ))
    });
    let sup_updater = Arc::clone(&sup);
    let updater_landed = Arc::clone(&landed);
    let updater = std::thread::spawn(move || {
        // Deliver only once the permit is genuinely held: from the
        // first frame to the last, the seat never empties - the frame
        // path never waits on it.
        while sup_updater.permit_seat().is_none() {
            std::hint::spin_loop();
        }
        for i in 0..FRAMES {
            assert!(
                sup_updater.permit_seat().is_some(),
                "the permit is held mid-action"
            );
            let effect = ok(sup_updater.handle_update(SubagentFrame::Delivered {
                to: child(2),
                entry: entry(&format!("f{i}"), "approval_reply"),
            }));
            assert!(
                matches!(effect, UpdateEffect::Delivered { .. }),
                "the frame landed while the permit was held"
            );
            updater_landed.fetch_add(1, Ordering::SeqCst);
        }
    });
    let outcome = joined(finisher);
    joined(updater);
    assert_eq!(outcome.claimed.len(), 1, "the flow claimed its one entry");
    let stats = sup.stats();
    assert_eq!(
        stats.delivered_total,
        1 + FRAMES as u64,
        "every frame landed under the hold"
    );
    assert_eq!(stats.refused_total, 0, "no frame was refused");
    assert_eq!(sup.permit_seat(), None, "the seat is free again");
}

// ------------------------------------------------- pitfall four

#[test]
fn a_long_lived_parents_active_lookup_never_grows_with_finished_children() {
    let sup = supervisor_with(&[0]);
    // Child 0 stays live the whole time; 200 children come and go,
    // each with one unclaimed entry of its own.
    assert!(matches!(
        ok(sup.deliver(child(0), entry("always", "approval_reply"))),
        UpdateEffect::Delivered { .. }
    ));
    for i in 1..=200u64 {
        sup.spawn(child(i));
        assert!(matches!(
            ok(sup.deliver(child(i), entry(&format!("r{i}"), "approval_reply"))),
            UpdateEffect::Delivered { .. }
        ));
        ok(sup.set_state(child(i), SubagentState::Succeeded));
    }
    let view = ok(sup.resolve(child(0)));
    assert_eq!(
        view.entries.len(),
        1,
        "only the perpetual child's entry is active"
    );
    let stats = sup.stats();
    assert_eq!(stats.active_children, 1, "only the perpetual child is live");
    assert_eq!(
        stats.active_lookup_len, 1,
        "the active lookup stayed at one"
    );
    assert_eq!(
        stats.archived_total, 200,
        "every finished child was archived"
    );
    assert_eq!(
        stats.archived_unclaimed_total, 200,
        "each finished child's unclaimed residual was counted out"
    );
    assert!(
        stats.archived_len <= SUBAGENT_MAX_ARCHIVE,
        "the retained archive is capped"
    );
    assert!(sup.archived().len() <= SUBAGENT_MAX_ARCHIVE);
    assert!(
        sup.archived()
            .iter()
            .all(|record| record.state.is_terminal()),
        "every archive record is terminal"
    );
}

#[test]
fn a_compacted_child_is_unknown_and_deliveries_refuse() {
    let sup = supervisor_with(&[5]);
    assert!(
        ok(sup.set_state(child(5), SubagentState::Cancelled)).2,
        "compaction ran"
    );
    assert!(matches!(
        sup.resolve(child(5)),
        Err(SubagentError::UnknownChild(_))
    ));
    let effect = ok(sup.handle_update(SubagentFrame::Delivered {
        to: child(5),
        entry: entry("late", "approval_reply"),
    }));
    assert!(
        matches!(effect, UpdateEffect::RefusedDelivery { .. }),
        "the late frame is refused, never parked in a phantom inbox"
    );
    let archived = sup.archived();
    assert_eq!(archived.len(), 1, "one record retained");
    assert_eq!(archived[0].child, child(5));
    assert_eq!(archived[0].state, SubagentState::Cancelled);
    assert_eq!(archived[0].unclaimed, 0, "the child held no entries");
}

// ------------------------------------------------- pitfall five

#[test]
fn a_claimed_entry_leaves_the_active_view_and_no_pass_picks_it_up() {
    let sup = supervisor_with(&[1, 2]);
    assert!(matches!(
        ok(sup.deliver(child(1), entry("a", "approval_reply"))),
        UpdateEffect::Delivered { .. }
    ));
    let first = ok(sup.resolve(child(1)));
    let guard_a = ok(sup.acquire_permit(
        child(1),
        GatedAction::ApplyApprovalReply { entry: "a".into() },
    ));
    let outcome_a = ok(sup.process_resolved(&guard_a, child(1), &first));
    assert_eq!(outcome_a.claimed.len(), 1, "the first finisher claimed it");
    drop(guard_a);
    // The second finisher re-resolves (a fresh scan keeps only
    // unclaimed entries) and claims nothing for the claimed one - the
    // fresh view does not even name it.
    assert!(matches!(
        ok(sup.deliver(child(2), entry("b", "approval_reply"))),
        UpdateEffect::Delivered { .. }
    ));
    let second = ok(sup.resolve(child(2)));
    assert!(
        second.entries.iter().all(|entry| entry.id != "a"),
        "the claimed entry left the active view"
    );
    let guard_b = ok(sup.acquire_permit(
        child(2),
        GatedAction::ApplyApprovalReply { entry: "b".into() },
    ));
    let outcome_b = ok(sup.process_resolved(&guard_b, child(2), &second));
    assert_eq!(
        outcome_b.claimed.len(),
        1,
        "the fresh unclaimed entry is claimable"
    );
    drop(guard_b);
    assert_eq!(sup.stats().claims_won_total, 2, "each entry was won once");
    assert_eq!(
        sup.stats().claims_missed_total,
        0,
        "nothing was double-claimed"
    );
}

#[test]
fn processing_demands_the_right_holder_and_a_live_seat() {
    let sup = supervisor_with(&[1, 2]);
    assert!(matches!(
        ok(sup.deliver(child(1), entry("a", "approval_reply"))),
        UpdateEffect::Delivered { .. }
    ));
    let view = ok(sup.resolve(child(1)));
    // A guard for child 2 cannot process child 1's view: the holder
    // must be the claimer. (The no-guard-at-all path is unspellable -
    // `process_resolved` takes the `PermitGuard` by reference, and a
    // dropped guard's seat is empty.)
    let guard_two = ok(sup.acquire_permit(
        child(2),
        GatedAction::ApplyApprovalReply { entry: "a".into() },
    ));
    let attempt = sup.process_resolved(&guard_two, child(1), &view);
    assert!(
        matches!(attempt, Err(SubagentError::PermitNotHeld)),
        "the holder mismatch is refused"
    );
    drop(guard_two);
    // The release empties the seat - a stale guard copy cannot exist
    // (the guard is not Send, and `process_resolved` re-checks it).
    let guard_one = ok(sup.acquire_permit(
        child(1),
        GatedAction::ApplyApprovalReply { entry: "a".into() },
    ));
    let outcome = ok(sup.process_resolved(&guard_one, child(1), &view));
    assert_eq!(outcome.claimed.len(), 1, "the right holder claims");
    drop(guard_one);
}

#[test]
fn concurrent_finishers_claim_every_entry_exactly_once() {
    const FINISHERS: u64 = 6;
    const ENTRIES_PER_CHILD: u64 = 3;
    let sup = Arc::new(supervisor_with(&[1, 2, 3, 4, 5, 6, 7, 8]));
    for n in 1..=8u64 {
        for k in 0..ENTRIES_PER_CHILD {
            assert!(matches!(
                ok(sup.deliver(child(n), entry(&format!("e{n}.{k}"), "approval_reply"))),
                UpdateEffect::Delivered { .. }
            ));
        }
    }
    let shared: Arc<ResolvedView> = Arc::new(ok(sup.resolve(child(1))));
    let mut handles = Vec::new();
    for n in 1..=FINISHERS {
        let sup = Arc::clone(&sup);
        let view = Arc::clone(&shared);
        handles.push(std::thread::spawn(move || {
            let guard = ok(sup.acquire_permit(
                child(n),
                GatedAction::ApplyApprovalReply {
                    entry: String::new(),
                },
            ));
            let outcome = ok(sup.process_resolved(&guard, child(n), &view));
            drop(guard);
            outcome
        }));
    }
    let outcomes: Vec<ProcessOutcome> = handles.into_iter().map(joined).collect();
    let won: usize = outcomes.iter().map(|outcome| outcome.claimed.len()).sum();
    let skipped: usize = outcomes.iter().map(|outcome| outcome.skipped).sum();
    assert_eq!(
        won,
        (8 * ENTRIES_PER_CHILD) as usize,
        "every entry was won exactly once"
    );
    assert_eq!(
        skipped,
        (FINISHERS * 8 * ENTRIES_PER_CHILD - 8 * ENTRIES_PER_CHILD) as usize,
        "every other attempt was skipped, never lost"
    );
    let stats = sup.stats();
    assert_eq!(stats.claims_won_total, won as u64);
    assert_eq!(stats.claims_missed_total, skipped as u64);
    assert_eq!(stats.scans_total, 1, "the shared view was resolved once");
}

// ------------------------------------------------- the permit itself

#[test]
fn the_permit_serializes_and_try_reports_the_holder() {
    let sup = supervisor_with(&[1, 2]);
    let guard_a = ok(sup.acquire_permit(
        child(1),
        GatedAction::ApplyApprovalReply { entry: "x".into() },
    ));
    let busy = sup.try_acquire_permit(
        child(2),
        GatedAction::ApplyApprovalReply { entry: "y".into() },
    );
    assert!(
        matches!(busy, Err(SubagentError::PermitBusy { holder }) if holder == child(1)),
        "try_acquire names the holder, never waits"
    );
    assert_eq!(sup.stats().permit_holds_total, 1);
    drop(guard_a);
    assert_eq!(sup.permit_seat(), None, "the drop released the seat");
    let guard_b = ok(sup.try_acquire_permit(
        child(2),
        GatedAction::ApplyApprovalReply { entry: "y".into() },
    ));
    assert_eq!(sup.permit_seat().map(|(holder, _)| holder), Some(child(2)));
    drop(guard_b);
    assert_eq!(sup.stats().permit_holds_total, 2);
    // The seat serializes two holders' holds: the second acquire waits
    // for the first's release.
    let sup_two = Arc::new(supervisor_with(&[3, 4]));
    let first = ok(sup_two.acquire_permit(
        child(3),
        GatedAction::ApplyApprovalReply { entry: "x".into() },
    ));
    let serialized = {
        let sup_holder = Arc::clone(&sup_two);
        std::thread::spawn(move || {
            // Blocks on the condvar (never on a clock); the holder is
            // child 4 the moment it owns the seat.
            let guard = ok(sup_holder.acquire_permit(
                child(4),
                GatedAction::ApplyApprovalReply { entry: "y".into() },
            ));
            assert_eq!(
                sup_holder.permit_seat().map(|(holder, _)| holder),
                Some(child(4))
            );
            drop(guard);
        })
    };
    assert_eq!(
        sup_two.permit_seat().map(|(holder, _)| holder),
        Some(child(3))
    );
    drop(first);
    joined(serialized);
    assert_eq!(sup_two.permit_seat(), None);
    assert_eq!(sup_two.stats().permit_holds_total, 2);
}

// ------------------------------------------------- finish flow

#[test]
fn the_finish_flow_marks_finishing_claims_and_compacts_in_order() {
    let sup = supervisor_with(&[3]);
    assert!(matches!(
        ok(sup.deliver(child(3), entry("w1", "approval_reply"))),
        UpdateEffect::Delivered { .. }
    ));
    assert!(matches!(
        ok(sup.deliver(child(3), entry("w2", "result"))),
        UpdateEffect::Delivered { .. }
    ));
    let finish: spiral_core::subagent::FinishOutcome = ok(sup.finish_flow(
        child(3),
        GatedAction::ApplyApprovalReply { entry: "w1".into() },
        SubagentState::Succeeded,
        |_claimed| {},
    ));
    assert_eq!(finish.generation, 1);
    assert_eq!(
        finish.claimed.len(),
        2,
        "the view's unclaimed entries were claimed (both kinds)"
    );
    let stats = sup.stats();
    assert_eq!(
        stats.active_children, 0,
        "the child terminal-ed and compacted"
    );
    assert_eq!(stats.active_lookup_len, 0, "its lookup left with it");
    assert_eq!(stats.archived_total, 1);
    assert_eq!(
        stats.archived_unclaimed_total, 0,
        "every entry was claimed, none archived"
    );
    assert_eq!(stats.claims_won_total, 2);
    // The finish flow refuses a non-terminal end.
    let err = sup.finish_flow(
        child(3),
        GatedAction::ApplyApprovalReply { entry: "w1".into() },
        SubagentState::Working,
        |_claimed| {},
    );
    assert!(matches!(err, Err(SubagentError::Invariant(_))));
    // The flow on an unknown child is a refusal, not a panic.
    let err = sup.finish_flow(
        child(3),
        GatedAction::ApplyApprovalReply { entry: "w1".into() },
        SubagentState::Succeeded,
        |_claimed| {},
    );
    assert!(matches!(err, Err(SubagentError::UnknownChild(_))));
}

// ------------------------------------------------- the fold

#[test]
fn the_fold_reads_subagent_states_alongside_the_work_item_states() {
    let item = item();
    let mut book = subagent_book();
    // The records the runner would append, in span order.
    let spans = vec![
        subagent_spawned_span(SubagentId::new(RUN, 1), &item, VERSION, TS),
        subagent_spawned_span(
            SubagentId::new(RUN, 2),
            &item,
            VERSION,
            "2026-12-27T10:00:01Z",
        ),
        subagent_state_span(
            SubagentId::new(RUN, 2),
            SubagentState::Working,
            &item,
            VERSION,
            "2026-12-27T10:00:02Z",
        ),
        subagent_finished_span(
            SubagentId::new(RUN, 2),
            SubagentState::Succeeded,
            &item,
            VERSION,
            "2026-12-27T10:00:03Z",
        ),
        subagent_finished_span(
            SubagentId::new(RUN, 1),
            SubagentState::Failed,
            &item,
            VERSION,
            "2026-12-27T10:00:04Z",
        ),
        // A claim record is activity, never a state move.
        inbox_entry_claimed_span(SubagentId::new(RUN, 1), "a1", &item, VERSION, TS),
        // A foreign-source pose is inert: the fold reads spiral's own.
        foreign_subagent_span(),
    ];
    for span in &spans {
        fold_subagent_span(&mut book, span);
    }
    let states: Vec<SubagentState> = book.values().map(|view| view.state).collect();
    assert_eq!(
        states,
        vec![SubagentState::Failed, SubagentState::Succeeded],
        "the newest record per child wins, in identity order"
    );
    assert_eq!(
        book[&SubagentId::new(RUN, 1)].last_ts.as_deref(),
        Some("2026-12-27T10:00:04Z")
    );
    assert_eq!(
        book[&SubagentId::new(RUN, 2)].last_ts.as_deref(),
        Some("2026-12-27T10:00:03Z")
    );
    // The readers refuse what is not theirs.
    assert!(claimed_entry_of_span(&spans[5]).is_some());
    assert!(claimed_entry_of_span(&spans[0]).is_none());
    assert!(lifecycle_of_span(&spans[3]).is_some());
    assert!(
        lifecycle_of_span(&spans[6]).is_none(),
        "a foreign pose reads none"
    );
    assert!(
        lifecycle_of_span(&spans[5]).is_none(),
        "a claim record moves no state"
    );
}

#[test]
fn the_state_fold_keeps_subagent_states_alongside_item_states() {
    let item = item();
    let spans = vec![
        subagent_spawned_span(SubagentId::new(RUN, 7), &item, VERSION, TS),
        subagent_finished_span(
            SubagentId::new(RUN, 7),
            SubagentState::Succeeded,
            &item,
            VERSION,
            "2026-12-27T10:00:05Z",
        ),
    ];
    let view = state::fold(&spans);
    assert_eq!(
        view.state, None,
        "a subagent record never moves the item's state"
    );
    assert_eq!(view.subagents.len(), 1, "the children folded alongside");
    let subagent = &view.subagents[0];
    assert_eq!(subagent.id, format!("{RUN}.7"));
    assert_eq!(subagent.parent, RUN);
    assert_eq!(subagent.child, 7);
    assert_eq!(subagent.state, SubagentState::Succeeded);
    assert_eq!(subagent.last_ts.as_deref(), Some("2026-12-27T10:00:05Z"));
    // An item with no subagent records serialises without the field.
    let bare = state::fold(&[]);
    assert!(bare.subagents.is_empty(), "a pre-#4682 view stays empty");
}

/// A span that poses as a subagent record but carries a foreign
/// source - the fold's own inertness guard.
fn foreign_subagent_span() -> Span {
    let mut attrs = JsonMap::new();
    attrs.insert("subagent".into(), Json::String("1.1".into()));
    Span::new(
        span_id("qa", "fake:1.1"),
        TS.to_string(),
        Some(item()),
        Some(RUN),
        Stage::Run,
        "subagent_spawned".to_string(),
        "qa",
        VERSION,
        attrs,
    )
}

/// F1 (review of this ship, issue #4682): a compaction can land while
/// a scan's hook runs - between the scan's snapshot of the child and
/// its publish. Publishing the compacted child's view back would leak
/// it into the active lookup forever (nothing prunes it again), so the
/// pitfall-4 bound (`active_lookup_len` equals `active_children`)
/// breaks. The hook here parks across one terminal move; the publish
/// must keep only the live child's view.
#[test]
fn a_child_compacted_mid_scan_never_leaks_into_the_active_lookup() {
    let started = Arc::new(AtomicUsize::new(0));
    let hook_starts = Arc::clone(&started);
    let release = Arc::new(AtomicBool::new(false));
    let hook_release = Arc::clone(&release);
    let sup = Arc::new(SubagentSupervisor::with_hook(
        RUN,
        Arc::new(move |_context: ScanContext, snapshot| {
            hook_starts.fetch_add(1, Ordering::SeqCst);
            while !hook_release.load(Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            snapshot
        }),
    ));
    sup.spawn(child(1));
    sup.spawn(child(2));
    ok(sup.deliver(child(1), entry("e1", "approval_reply")));
    ok(sup.deliver(child(2), entry("e2", "approval_reply")));

    // The scanner parks in the hook mid-scan.
    let scanner = {
        let sup = Arc::clone(&sup);
        std::thread::spawn(move || ok(sup.resolve(child(1))))
    };
    while started.load(Ordering::SeqCst) == 0 {
        std::hint::spin_loop();
    }
    // The compaction lands under the park: child 2 goes terminal, its
    // record and its view leave the active structures by design.
    ok(sup.set_state(child(2), SubagentState::Succeeded));
    release.store(true, Ordering::SeqCst);
    let _published = joined(scanner);

    // The publish kept the live child and dropped the compacted one:
    // the bound holds, nothing leaks.
    let stats = sup.stats();
    assert_eq!(
        stats.active_children, 1,
        "only child 1 stays alive; child 2 compacted"
    );
    assert_eq!(
        stats.active_lookup_len, stats.active_children,
        "the active lookup must equal the live children (pitfall 4)"
    );
    assert_eq!(
        stats.active_lookup_len, 1,
        "the compacted child's view must not sit in the lookup"
    );
    assert_eq!(stats.archived_len, 1, "child 2 sits in the archive");
    // The compaction armed `dirty`, so the finisher's flow may rescan
    // to serve its own fresh view; the parked scan itself is one.
    assert!(
        stats.scans_total >= 1,
        "the flow resolved through the scan path"
    );
}
