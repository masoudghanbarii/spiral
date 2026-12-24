//! `spiral_core::assignment` — the rotation layer's regressions
//! (issue #107). Every known pitfall of the issue gets a dedicated
//! test: empty selections refused with state untouched, no blocking
//! turn-taking (the durable layer's busy test lives beside it in
//! spiral-store), removal revalidated at dispatch, stale snapshots
//! rejected, duplicate deliveries spending no second turn, and taskless
//! runs consuming exactly one shared slot.

use spiral_core::assignment::{AgentMember, AssignmentError, RotationState, SEEN_CAPACITY};

/// A rotation with three connected members, revision 3: the fixture the
/// dispatch tests share.
fn three_members() -> RotationState {
    let mut state = RotationState::empty();
    for (id, credential) in [("a", "cred-a"), ("b", "cred-b"), ("c", "cred-c")] {
        state
            .add_member(AgentMember::connected(id, credential), state.revision())
            .expect("the fixture adds");
    }
    state
}

// ------------------------------------------------------- empty selection

#[test]
fn an_empty_reorder_is_refused_and_alters_nothing() {
    let mut state = three_members();
    let before = state.clone();

    let refusal = state.reorder_members(&[], state.revision()).unwrap_err();

    assert!(matches!(refusal, AssignmentError::EmptySelection));
    assert_eq!(
        refusal.to_string(),
        "empty rotation selection refused: the member list must not be empty"
    );
    assert_eq!(state, before, "a refused empty selection touches nothing");
}

#[test]
fn removing_the_last_member_is_refused_and_alters_nothing() {
    let mut state = three_members();
    for id in ["a", "b"] {
        state
            .remove_member(id, state.revision())
            .expect("the two removals pass");
    }
    let before = state.clone();

    let refusal = state.remove_member("c", state.revision()).unwrap_err();

    assert!(matches!(refusal, AssignmentError::EmptySelection));
    assert_eq!(state, before, "the roster never empties through remove");
}

#[test]
fn a_reorder_that_misses_or_repeats_a_member_is_refused() {
    let mut state = three_members();

    let missing = state
        .reorder_members(&[("b").to_string(), ("c").to_string()], state.revision())
        .unwrap_err();
    let repeating = state
        .reorder_members(
            &["a".to_string(), "a".to_string(), "c".to_string()],
            state.revision(),
        )
        .unwrap_err();
    let outsider = state
        .reorder_members(
            &["a".to_string(), "b".to_string(), "d".to_string()],
            state.revision(),
        )
        .unwrap_err();

    assert!(matches!(&missing, AssignmentError::UnknownMember(message)
        if message.contains("names 2 member(s), the rotation carries 3")));
    assert!(matches!(&repeating, AssignmentError::UnknownMember(message)
        if message.contains("`a` is named twice")));
    assert!(matches!(&outsider, AssignmentError::UnknownMember(name) if name == "d"));
    assert_eq!(state.members().len(), 3, "refused reorders alter nothing");
}

// ----------------------------------------------------- membership validation

#[test]
fn a_member_is_added_only_connected_and_unique() {
    let mut state = RotationState::empty();

    let empty_id = state
        .add_member(AgentMember::connected("", "cred-x"), 0)
        .unwrap_err();
    let empty_credential = state
        .add_member(AgentMember::connected("x", ""), 0)
        .unwrap_err();
    let disconnected = state
        .add_member(
            AgentMember {
                agent_id: "x".into(),
                credential: "cred-x".into(),
                subscription_connected: false,
            },
            0,
        )
        .unwrap_err();
    state
        .add_member(AgentMember::connected("x", "cred-x"), 0)
        .expect("the connected member joins");
    let duplicate = state
        .add_member(AgentMember::connected("x", "cred-x2"), state.revision())
        .unwrap_err();

    assert!(matches!(empty_id, AssignmentError::InvalidMember(id) if id.is_empty()));
    assert!(matches!(empty_credential, AssignmentError::InvalidMember(id) if id == "x"));
    assert!(matches!(disconnected, AssignmentError::NotConnected(agent) if agent == "x"));
    assert!(matches!(duplicate, AssignmentError::DuplicateMember(agent) if agent == "x"));
    assert_eq!(state.revision(), 1, "only the accepted mutation bumps");
}

#[test]
fn a_stale_snapshot_is_refused_before_any_rewrite() {
    let mut state = three_members();
    let before = state.clone();

    // The two-operators race, serialized: both cut their snapshots at
    // revision 3; the first mutation wins, the second is refused.
    state
        .add_member(AgentMember::connected("d", "cred-d"), 3)
        .expect("the first writer wins");
    let stale = state
        .add_member(AgentMember::connected("e", "cred-e"), 3)
        .unwrap_err();

    assert!(matches!(
        &stale,
        AssignmentError::StaleRevision {
            expected: 3,
            actual: 4
        }
    ));
    assert_eq!(
        stale.to_string(),
        "stale rotation snapshot refused: the mutation names revision 3 \
         but the state is at revision 4 — reread and resubmit"
    );
    assert_eq!(state.revision(), 4);
    assert_eq!(state.members().len(), 4);
    assert!(
        !state.members().iter().any(|m| m.agent_id == "e"),
        "the stale snapshot's change never lands"
    );
    let _ = before;
}

// ------------------------------------------------------- round-robin dispatch

#[test]
fn dispatches_walk_the_rotation_in_round_robin_order() {
    let mut state = three_members();

    let first = state.next_task_agent("d1").expect("members exist");
    let second = state.next_task_agent("d2").expect("members exist");
    let third = state.next_task_agent("d3").expect("members exist");
    let fourth = state.next_task_agent("d4").expect("members exist");

    assert_eq!(first.as_ref().map(|a| a.agent_id.as_str()), Some("a"));
    assert_eq!(
        first.as_ref().map(|a| a.credential.as_str()),
        Some("cred-a")
    );
    assert_eq!(second.map(|a| a.agent_id), Some("b".into()));
    assert_eq!(third.map(|a| a.agent_id), Some("c".into()));
    // The sweep wraps: one full cycle, then a again.
    assert_eq!(fourth.map(|a| a.agent_id), Some("a".into()));
    assert_eq!(
        state.pointer, 1,
        "the pointer parks just past the selection"
    );
}

#[test]
fn a_removed_member_never_receives_a_dispatch() {
    let mut state = three_members();
    state.next_task_agent("d1").expect("a is first");

    // The member is removed while a job sits queued (the operator's
    // move); the dispatch revalidates and hands the run to a member
    // that still exists.
    state
        .remove_member("b", state.revision())
        .expect("the removal passes");
    let pinned = state.next_task_agent("d2").expect("members remain");

    assert_eq!(pinned.map(|a| a.agent_id), Some("c".into()));
    assert_eq!(
        state
            .members()
            .iter()
            .map(|m| &*m.agent_id)
            .collect::<Vec<_>>(),
        ["a", "c"]
    );
}

#[test]
fn a_disconnected_member_is_skipped_and_none_eligible_refuses_without_recording() {
    let mut state = three_members();
    state
        .members
        .iter_mut()
        .for_each(|m| m.subscription_connected = false);

    let refusal = state.next_task_agent("d1").unwrap_err();
    assert!(matches!(refusal, AssignmentError::EmptyRotation));
    assert!(
        state.seen.is_empty(),
        "an unassignable delivery is not recorded — a later retry assigns normally"
    );

    // One member reconnects: the same delivery (never recorded) now
    // assigns, and skips the still-disconnected others.
    state.members[1].subscription_connected = true;
    let pinned = state.next_task_agent("d1").expect("one eligible member");
    assert_eq!(pinned.map(|a| a.agent_id), Some("b".into()));
    assert_eq!(state.pointer, 2, "parks past b, on to the wraps");
}

#[test]
fn an_empty_rotor_cannot_dispatch() {
    let mut state = RotationState::empty();

    let refusal = state.next_task_agent("d1").unwrap_err();

    assert!(matches!(refusal, AssignmentError::EmptyRotation));
    assert!(!state.is_configured());
    assert!(state.seen.is_empty());
}

#[test]
fn an_empty_delivery_id_is_refused() {
    let mut state = three_members();

    let refusal = state.next_task_agent("").unwrap_err();

    assert!(matches!(refusal, AssignmentError::InvalidEvent));
    assert!(state.seen.is_empty());
    assert_eq!(state.pointer, 0, "nothing moved");
}

// ------------------------------------------------------- duplicates

#[test]
fn a_redelivered_event_spends_no_second_turn() {
    let mut state = three_members();

    let first = state.next_task_agent("d1").expect("members exist");
    let again = state.next_task_agent("d1").expect("the guard answers");
    let next = state.next_task_agent("d2").expect("members exist");

    assert_eq!(first.map(|a| a.agent_id), Some("a".into()));
    assert_eq!(again, None, "the duplicate guard skips entirely");
    assert_eq!(next.map(|a| a.agent_id), Some("b".into()));
    assert_eq!(
        state.pointer, 2,
        "the duplicate advanced the pointer twice? no: exactly once"
    );
}

#[test]
fn a_duplicate_taskless_delivery_joins_no_reservation_twice() {
    let mut state = three_members();
    state.pointer = 1;

    let warm = state.taskless_agent("t1").expect("members exist");
    let warm_again = state.taskless_agent("t1").expect("the guard answers");

    assert_eq!(warm.map(|a| a.agent_id), Some("b".into()));
    assert_eq!(warm_again, None);
    assert_eq!(
        state.pointer, 1,
        "the reservation never advances the pointer"
    );
}

// ------------------------------------------------------- taskless runs

#[test]
fn a_taskless_run_shares_its_reserved_turn_with_the_first_real_task() {
    let mut state = three_members();

    // The warm-up borrows the next real task's agent — the pointer
    // never moves, the turn stays reserved.
    let warm = state.taskless_agent("warm-up").expect("members exist");
    assert_eq!(warm.map(|a| a.agent_id), Some("a".into()));
    assert_eq!(
        state.pointer, 0,
        "the reservation does not consume the turn"
    );

    // A second warm-up joins the same reservation.
    let warm_two = state.taskless_agent("health-check").expect("members exist");
    assert_eq!(warm_two.map(|a| a.agent_id), Some("a".into()));
    assert_eq!(state.pointer, 0);

    // The first real task rides the reserved turn: same agent, exactly
    // ONE slot consumed for the whole taskless-then-task sequence.
    let real = state.next_task_agent("real-1").expect("members exist");
    assert_eq!(real.map(|a| a.agent_id), Some("a".into()));
    assert_eq!(state.pointer, 1, "exactly one turn for taskless + task");
    assert!(state.reserved.is_none(), "the reservation is spent");

    // The rotation continues from where the shared turn parked it.
    let next = state.next_task_agent("real-2").expect("members exist");
    assert_eq!(next.map(|a| a.agent_id), Some("b".into()));
}

#[test]
fn a_reservation_dies_with_its_agent_and_the_task_falls_back_to_the_scan() {
    let mut state = three_members();

    let warm = state.taskless_agent("warm-up").expect("members exist");
    assert_eq!(warm.map(|a| a.agent_id), Some("a".into()));

    // The reserved member leaves before the real task arrives: the
    // dispatch revalidates, refuses the dead hand-off, and runs the
    // plain round-robin scan instead.
    state
        .remove_member("a", state.revision())
        .expect("the removal passes");
    let real = state.next_task_agent("real-1").expect("members remain");

    assert_eq!(
        real.map(|a| a.agent_id),
        Some("b".into()),
        "never the removed member"
    );
    assert_eq!(
        state.pointer, 1,
        "the one turn lands past the fallback's pick"
    );
    // The sweep continues with the surviving members.
    let next = state.next_task_agent("real-2").expect("members remain");
    assert_eq!(next.map(|a| a.agent_id), Some("c".into()));
}

#[test]
fn a_taskless_run_on_an_empty_rotation_is_refused_and_records_nothing() {
    let mut state = RotationState::empty();

    let refusal = state.taskless_agent("warm-up").unwrap_err();

    assert!(matches!(refusal, AssignmentError::EmptyRotation));
    assert!(state.seen.is_empty());
    assert!(state.reserved.is_none());
}

// ------------------------------------------------------- the seen ring

#[test]
fn the_seen_ring_stays_bounded_and_evicts_the_oldest() {
    let mut state = three_members();
    // One past the capacity: the first delivery is evicted and a
    // redelivery of it is new again (documented posture: the ring is
    // sized far beyond any realistic redelivery window).
    for i in 0..(SEEN_CAPACITY + 1) {
        let delivery = format!("d{i}");
        state.next_task_agent(&delivery).expect("members exist");
    }

    assert_eq!(state.seen.len(), SEEN_CAPACITY);
    assert!(
        !state.seen.contains(&"d0".to_string()),
        "the oldest was evicted"
    );
    assert!(state.seen.contains(&"d1".to_string()));
    // d0 is new again → a turn; d1 is still a duplicate → skipped.
    assert_eq!(
        state.next_task_agent("d1").expect("the guard answers"),
        None
    );
    let pinned = state.next_task_agent("d0").expect("members exist");
    assert_eq!(pinned.map(|a| a.agent_id), Some("c".into()));
}

/// The eviction order is FIFO by first-seen insertion, never LRU: a
/// duplicate delivery is skipped and NOT re-recorded, so re-seeing an
/// old delivery does not refresh its place — the oldest is evicted even
/// if it was just re-seen. (Documented posture, issue #107: the ring is
/// a duplicate guard sized far beyond any realistic redelivery window,
/// not a recency cache.)
#[test]
fn eviction_is_fifo_by_first_seen_not_lru() {
    let mut state = three_members();
    // Fill to exactly the capacity: nothing is evicted yet.
    for i in 0..SEEN_CAPACITY {
        state
            .next_task_agent(&format!("d{i}"))
            .expect("members exist");
    }
    assert_eq!(
        state.seen.len(),
        SEEN_CAPACITY,
        "at capacity, nothing evicted"
    );
    assert!(state.seen.contains(&"d0".to_string()));
    assert!(state.seen.contains(&"d4095".to_string()));

    // Re-see the oldest member of the ring: duplicate → skipped, no
    // re-record, no refresh of its position.
    assert_eq!(
        state.next_task_agent("d0").expect("the guard answers"),
        None,
        "a still-ringed delivery is a duplicate"
    );
    assert_eq!(state.seen.len(), SEEN_CAPACITY, "duplicates take no slot");

    // One more delivery evicts d0 — the FIFO victim — even though d0
    // was just re-seen. (An LRU would have kept d0 and evicted d1.)
    state.next_task_agent("fresh").expect("members exist");
    assert!(
        !state.seen.contains(&"d0".to_string()),
        "first-seen order evicted d0"
    );
    assert!(state.seen.contains(&"d1".to_string()));
    assert!(state.seen.contains(&"fresh".to_string()));
    assert_eq!(state.seen.len(), SEEN_CAPACITY, "the ring stays bounded");

    // Evictions keep running in first-seen order: re-delivering the
    // evicted d0 records it fresh and evicts the next-oldest (d1);
    // d0's eviction never gave it a protected place, and d2 stays
    // ringed as the next in line.
    assert_eq!(
        state
            .next_task_agent("d0")
            .expect("members exist")
            .map(|a| a.agent_id),
        Some("c".into())
    );
    assert!(
        !state.seen.contains(&"d1".to_string()),
        "the eviction moved on to d1"
    );
    assert!(
        state.seen.contains(&"d2".to_string()),
        "d2 is next in line, still ringed"
    );
}

/// A duplicate delivery inside a filling sequence consumes no ring
/// slot: the ring's contents follow the distinct deliveries only, so
/// capacity counts distinct events — mixed duplicates never shrink the
/// effective window.
#[test]
fn duplicates_in_a_filling_sequence_take_no_slot() {
    let mut state = three_members();
    for i in 0..SEEN_CAPACITY / 2 {
        state
            .next_task_agent(&format!("d{i}"))
            .expect("members exist");
        // The same delivery again: skipped every time.
        assert_eq!(
            state
                .next_task_agent(&format!("d{i}"))
                .expect("the guard answers"),
            None
        );
    }
    assert_eq!(
        state.seen.len(),
        SEEN_CAPACITY / 2,
        "only the distinct deliveries are held"
    );
    assert!(
        state.seen.contains(&"d0".to_string()),
        "nothing was evicted early"
    );
}

// ------------------------------------------------------- persistence shape

#[test]
fn the_state_round_trips_through_serde_pointer_and_all() {
    let mut state = three_members();
    state.next_task_agent("d1").expect("members exist");
    state.taskless_agent("warm-up").expect("members exist");

    let body = serde_json::to_string(&state).expect("the state serializes");
    let restored: RotationState = serde_json::from_str(&body).expect("the state restores");

    assert_eq!(
        restored, state,
        "pointer, revision, reservation and ring survive"
    );
}

// ------------------------------------------------------- the turn counter
// (issue #210)

/// Every real dispatch advances the counter exactly once and the pin
/// names the number it rode: duplicates and refusals stay silent and
/// move nothing.
#[test]
fn every_dispatch_names_the_turn_it_rode_and_refusals_consume_none() {
    let mut state = three_members();

    // Three turns: one, two, three, alternating across the pool.
    for (delivery, agent, turn) in [("d1", "a", 1u64), ("d2", "b", 2), ("d3", "c", 3)] {
        let pin = state.next_task_agent(delivery).expect("members remain");
        let pin = pin.expect("a fresh delivery");
        assert_eq!(pin.agent_id, agent);
        assert_eq!(pin.turn, turn, "the pin names its own turn");
    }

    // A duplicate: no turn, no advance.
    let duplicate = state.next_task_agent("d1").expect("members remain");
    assert_eq!(duplicate, None, "the duplicate spends nothing");
    assert_eq!(state.turn, 3, "the counter never moved");

    // The pointer has swept the pool; the fourth fresh delivery wraps
    // to a and names the next number.
    let fourth = state.next_task_agent("d4").expect("members remain");
    let fourth = fourth.expect("a fresh delivery");
    assert_eq!(fourth.agent_id, "a");
    assert_eq!(fourth.turn, 4);
}

/// The taskless reservation names the turn it will become; the first
/// real task's pin carries exactly that number, and the pair spends
/// one turn total.
#[test]
fn the_taskless_reservation_stamps_the_turn_its_task_confirms() {
    let mut state = three_members();

    let warm = state.taskless_agent("warm-up").expect("members exist");
    let warm = warm.expect("a fresh delivery");
    assert_eq!(warm.agent_id, "a");
    assert_eq!(warm.turn, 1, "the reservation previews the next turn");
    assert_eq!(state.turn, 0, "a reservation is never a spent turn");

    let real = state.next_task_agent("real-1").expect("members exist");
    let real = real.expect("a fresh delivery");
    assert_eq!(real.agent_id, "a", "the task rides the reservation");
    assert_eq!(real.turn, 1, "the shared turn: the reservation's number");
    assert_eq!(state.turn, 1, "exactly one turn for the pair");

    // The sweep continues from the shared turn's park.
    let next = state.next_task_agent("real-2").expect("members exist");
    let next = next.expect("a fresh delivery");
    assert_eq!(next.agent_id, "b");
    assert_eq!(next.turn, 2);
}

/// A dead reservation falls back to the plain scan and still takes
/// exactly one numbered turn — never two, never the dead member's.
#[test]
fn a_dead_reservation_falls_back_and_still_takes_one_turn() {
    let mut state = three_members();

    let warm = state.taskless_agent("warm-up").expect("members exist");
    assert_eq!(warm.map(|a| a.turn), Some(1));

    state
        .remove_member("a", state.revision())
        .expect("the removal passes");
    let real = state.next_task_agent("real-1").expect("members remain");
    let real = real.expect("a fresh delivery");
    assert_eq!(
        (real.agent_id, real.turn),
        ("b".to_string(), 1),
        "the fallback scan takes the one reserved turn"
    );
    assert_eq!(state.turn, 1);
}

/// The counter is dispatch-owned, mutation-safe, and serde-defaulted:
/// a pre-#210 rotation document (no `turn` key anywhere) loads with
/// the counter at zero and the next dispatch is numbered one.
#[test]
fn a_pre_210_rotation_document_loads_with_the_counter_at_zero() {
    // The old shape: members, pointer, revision, ring — no `turn`.
    let body = serde_json::json!({
        "members": [
            {"agent_id": "a", "credential": "cred-a", "subscription_connected": true},
            {"agent_id": "b", "credential": "cred-b", "subscription_connected": true}
        ],
        "pointer": 0,
        "revision": 2,
        "seen": []
    })
    .to_string();

    let mut restored: RotationState =
        serde_json::from_str(&body).expect("the legacy document loads");
    assert_eq!(
        restored.turn, 0,
        "the legacy history reads as zero turns taken"
    );

    // The next dispatch numbers itself 1.
    let pin = restored.next_task_agent("d1").expect("members exist");
    assert_eq!(pin.map(|a| (a.agent_id, a.turn)), Some(("a".into(), 1)));

    // And the counter round-trips: a fresh document carries it.
    let body = serde_json::to_string(&restored).expect("the state serializes");
    assert!(
        body.contains("\"turn\":1"),
        "the counter serialises: {body}"
    );
    let round: RotationState = serde_json::from_str(&body).expect("the state restores");
    assert_eq!(round.turn, 1);
}
