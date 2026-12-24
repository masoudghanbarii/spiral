//! `spiral_store::assignment_store` — the durable rotation's
//! regressions (issue #107): the state survives a restart, the row lock
//! is non-blocking (a held flock answers `Busy`, retryable, never a
//! deadlock; a crash releases it for free), a stale revision is a
//! conflict — never a lost update, the persistent duplicate guard keeps
//! a redelivered event from spending a second turn across restarts, and
//! turns are shared the taskless way.

use spiral_core::assignment::{AgentMember, AssignmentError};
use spiral_store::assignment_store::{AssignmentStore, AssignmentStoreError};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A fresh temp home, created here and so never one an earlier process
/// left behind: a name built from the pid comes back when the pid does.
fn temp_home(label: &str) -> PathBuf {
    tempfile::Builder::new()
        .prefix(&format!("spiral-assignment-{label}-"))
        .tempdir()
        .expect("the temp home is created")
        .keep()
}

/// Seed the roster directly: two connected members, revision 2.
fn seed_two(store: &AssignmentStore) {
    let state = store.state().expect("the empty store reads");
    store
        .mutate(state.revision(), |state| {
            state.add_member(AgentMember::connected("a", "cred-a"), state.revision)
        })
        .expect("the first member joins");
    store
        .mutate(1, |state| {
            state.add_member(AgentMember::connected("b", "cred-b"), state.revision)
        })
        .expect("the second member joins");
}

// ------------------------------------------------------- persistence

#[test]
fn the_rotation_survives_a_restart_pointer_and_all() {
    let home = temp_home("restart");
    {
        let store = AssignmentStore::open(&home).expect("the store opens");
        seed_two(&store);
        let first = store.next_task_agent("d1").expect("the turn is taken");
        assert!(matches!(&first, Some(a) if a.agent_id == "a"));
    } // The daemon dies here — only the file is left.

    // The restarted daemon reopens the store and continues the sweep
    // exactly where the pointer parked.
    let store = AssignmentStore::open(&home).expect("the reopened store reads");
    let state = store.state().expect("the state reads back");
    assert_eq!(state.revision(), 2);
    assert_eq!(state.pointer, 1);
    assert_eq!(state.members().len(), 2);

    let next = store.next_task_agent("d2").expect("the turn is taken");
    assert!(
        matches!(&next, Some(a) if a.agent_id == "b"),
        "no reset to the roster's head"
    );
    // And the persisted duplicate guard still knows d1.
    let duplicate = store.next_task_agent("d1").expect("the guard answers");
    assert_eq!(
        duplicate, None,
        "a redelivered event after a restart spends no turn"
    );
}

#[test]
fn an_uninitialized_store_is_an_empty_rotation() {
    let home = temp_home("fresh");

    let store = AssignmentStore::open(&home).expect("the store opens");
    let state = store.state().expect("the state reads");

    assert!(!state.is_configured());
    assert_eq!(state.revision(), 0);
    assert!(
        !home.join("assignment/rotation.json").exists(),
        "a read of a fresh store writes nothing"
    );
}

#[test]
fn an_unknown_schema_is_never_reinterpreted() {
    let home = temp_home("schema");
    let store = AssignmentStore::open(&home).expect("the store opens");
    seed_two(&store);
    // A future build's document lands in the file: this build fails
    // closed — the roster, the pointer and the ring are never reset.
    std::fs::write(
        home.join("assignment/rotation.json"),
        r#"{"schema":99,"state":{}}"#,
    )
    .expect("the foreign document lands");

    let refusal = store.state().unwrap_err();
    assert!(matches!(refusal, AssignmentStoreError::Schema(99)));
    let dispatch = store.next_task_agent("d1").unwrap_err();
    assert!(matches!(dispatch, AssignmentStoreError::Schema(99)));
}

// ------------------------------------------------------- the row lock

#[test]
fn a_fresh_holder_is_busy_and_retryable_never_blocking() {
    let home = temp_home("busy");
    let store = AssignmentStore::open(&home).expect("the store opens");
    seed_two(&store);

    // Another writer holds the flock right now (the holder's fd, as
    // the kernel sees it): the dispatch query answers at once with the
    // retryable refusal (skip-locked), and the caller decides whether
    // to retry.
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false) // the lock file's content and length never matter
        .open(home.join("assignment/lock"))
        .expect("the holder opens the lock file");
    holder.try_lock().expect("the holder takes the flock");

    let dispatch = store.next_task_agent("d1").unwrap_err();
    assert!(
        matches!(dispatch, AssignmentStoreError::Busy(_)),
        "got {dispatch:?} — never a blocking wait"
    );
    assert!(dispatch.is_retryable());
    let mutation = store
        .mutate(2, |state| state.remove_member("a", state.revision))
        .unwrap_err();
    assert!(matches!(mutation, AssignmentStoreError::Busy(_)));

    // The holder releases (its fd closes): the same query simply
    // succeeds — no lease to wait out, nothing to reclaim.
    drop(holder);
    let pinned = store.next_task_agent("d1").expect("the turn is taken");
    assert!(matches!(&pinned, Some(a) if a.agent_id == "a"));
    assert!(store
        .state()
        .expect("the state reads")
        .seen
        .contains(&"d1".to_string()));
}

#[test]
fn a_crashed_writer_leaves_nothing_to_reclaim() {
    let home = temp_home("crash");
    let store = AssignmentStore::open(&home).expect("the store opens");
    seed_two(&store);

    // What a crash leaves behind: the lock FILE (never unlinked — its
    // existence carries nothing) and possibly a staging file from a
    // write that died between stage and rename. The kernel already
    // released the crashed writer's flock, so the next acquirer
    // simply takes the lock.
    std::fs::write(home.join("assignment/lock"), b"").expect("the lock file lands");
    std::fs::write(home.join("assignment/.rotation.json.tmp-7-777"), b"{bad")
        .expect("the staging leftover lands");

    let pinned = store
        .next_task_agent("d1")
        .expect("the abandoned artifacts block nothing");
    assert!(matches!(&pinned, Some(a) if a.agent_id == "a"));
    // The fresh write renamed over the old document: the state reads
    // back whole, and the foreign staging file is not part of it.
    let state = store.state().expect("the state reads");
    assert_eq!(state.revision(), 2);
    assert_eq!(state.pointer, 1);
}

// ------------------------------------------------------- conflicts

#[test]
fn two_mutations_from_one_base_version_reject_the_second() {
    let home = temp_home("cas");
    let store = AssignmentStore::open(&home).expect("the store opens");
    seed_two(&store); // revision 2

    // Both operators cut their snapshots at revision 2.
    let base = store.state().expect("the state reads").revision();
    assert_eq!(base, 2);
    let outcome_one = store.mutate(base, |state| state.remove_member("a", state.revision));
    let outcome_two = store.mutate(base, |state| {
        state.reorder_members(&["b".to_string()], state.revision)
    });

    outcome_one.expect("the first writer wins");
    let conflict = outcome_two.unwrap_err();
    assert!(matches!(
        conflict,
        AssignmentStoreError::Conflict {
            expected: 2,
            actual: 3
        }
    ));
    assert!(
        !conflict.is_retryable(),
        "a conflict is a reread-then-resubmit, not a retry"
    );
    // The loser's change never silently landed: the state is exactly
    // the winner's.
    let state = store.state().expect("the state reads");
    assert_eq!(state.revision(), 3);
    assert_eq!(state.members().len(), 1);
    // The refusals bubble up as validation errors too, exit-2 class.
    let refused = store
        .mutate(3, |state| state.reorder_members(&[], state.revision))
        .unwrap_err();
    assert!(matches!(
        refused,
        AssignmentStoreError::Assignment(spiral_core::assignment::AssignmentError::EmptySelection)
    ));
}

#[test]
fn a_refused_pure_mutation_persists_nothing() {
    let home = temp_home("refused");
    let store = AssignmentStore::open(&home).expect("the store opens");
    seed_two(&store);

    // The closure refuses (duplicate member): the store must not
    // rewrite the document — the state on disk is exactly what was
    // there before.
    let refused = store.mutate(2, |state| {
        state.add_member(AgentMember::connected("a", "cred-a2"), state.revision)
    });
    assert!(matches!(
        refused,
        Err(AssignmentStoreError::Assignment(
            spiral_core::assignment::AssignmentError::DuplicateMember(_)
        ))
    ));
    let state = store.state().expect("the state reads");
    assert_eq!(state.revision(), 2);
    assert_eq!(state.pointer, 0);
}

// ------------------------------------------------------- taskless shares

#[test]
fn a_taskless_run_reserves_and_the_next_task_consumes_one_turn() {
    let home = temp_home("taskless");
    {
        let store = AssignmentStore::open(&home).expect("the store opens");
        seed_two(&store);

        let warm = store
            .taskless_agent("warm-up")
            .expect("the reservation is made");
        assert!(matches!(&warm, Some(a) if a.agent_id == "a"));
        let state = store.state().expect("the state reads");
        assert_eq!(
            state.pointer, 0,
            "the reservation never advances the pointer"
        );

        let real = store.next_task_agent("real-1").expect("the turn is taken");
        assert!(
            matches!(&real, Some(a) if a.agent_id == "a"),
            "the task rides the shared turn"
        );
        let state = store.state().expect("the state reads");
        assert_eq!(state.pointer, 1, "exactly one turn for taskless + task");
        assert!(state.reserved.is_none());
    }
    // A warm-up followed by a real task through a restart costs the
    // same one turn.
    let store = AssignmentStore::open(&home).expect("the store reopens");
    let warm = store
        .taskless_agent("health-check")
        .expect("the reservation is made");
    assert!(matches!(&warm, Some(a) if a.agent_id == "b"));
    let real = store.next_task_agent("real-2").expect("the turn is taken");
    assert!(matches!(&real, Some(a) if a.agent_id == "b"));
    assert_eq!(
        store.state().expect("the state reads").pointer,
        0,
        "the sweep wrapped past b once"
    );
}

// ------------------------------------------------------- concurrency

#[test]
fn concurrent_dispatches_never_lose_a_turn() {
    let home = temp_home("concurrent");
    {
        let store = AssignmentStore::open(&home).expect("the store opens");
        seed_two(&store);
    }
    // Ten dispatchers race the same store. The row lock serializes the
    // turn-taking: every dispatch either answers with an agent (a turn
    // consumed) or Busy (retryable — the skip-locked posture) — and the
    // pointer's total advance matches the turns actually taken. Busy
    // only says another dispatcher is mid-turn, so the spin is bounded
    // by time, not by probes: a loaded machine can deschedule the lock
    // holder for longer than hundreds of probes take. The deadline is
    // there to fail a lock that is never released, not to time a turn.
    let deadline = Instant::now() + Duration::from_secs(30);
    let handles: Vec<_> = (0..10)
        .map(|i| {
            let home = home.clone();
            std::thread::spawn(move || {
                let store = AssignmentStore::open(&home).expect("the store opens");
                let delivery = format!("d{i}");
                loop {
                    match store.next_task_agent(&delivery) {
                        Ok(Some(assignment)) => return assignment.agent_id,
                        Ok(None) => return "skipped-duplicate".to_string(),
                        Err(e) if e.is_retryable() => {
                            assert!(
                                Instant::now() < deadline,
                                "dispatch {i} stayed busy: the row lock is never released"
                            );
                            // The bounded spin never hogs the core a
                            // turn-taker needs to release the lock:
                            // a patient dispatcher yields between
                            // probes (an oversubscribed CI runner is
                            // exactly where a yieldless spin starves).
                            std::thread::yield_now();
                        }
                        Err(e) => panic!("dispatch {i} failed: {e}"),
                    }
                }
            })
        })
        .collect();
    let assigned: Vec<String> = handles
        .into_iter()
        .map(|handle| handle.join().expect("no panic"))
        .collect();

    let a_count = assigned.iter().filter(|id| id.as_str() == "a").count();
    let b_count = assigned.iter().filter(|id| id.as_str() == "b").count();
    assert_eq!(
        assigned.len(),
        a_count + b_count,
        "every dispatcher got a turn under the lock"
    );
    assert_eq!(a_count, 5, "round-robin stays fair under concurrency");
    assert_eq!(b_count, 5);
    let state = AssignmentStore::open(&home)
        .expect("the store opens")
        .state()
        .expect("the state reads");
    assert_eq!(
        state.pointer, 0,
        "five full pairs parked the sweep where it started"
    );
    assert_eq!(state.seen.len(), 10, "every delivery recorded exactly once");
}

/// The configured-ness signal (issue #210): the document's existence
/// alone — absent until the first rewrite, present through every
/// reload, whatever the roster. The runner's dispatch query reads it
/// to tell a legacy-unconfigured rotation (dispatch unpinned) from a
/// configured one whose refusals park loudly.
#[test]
fn the_document_exists_once_written_and_never_before() {
    let home = temp_home("has-document");
    {
        let store = AssignmentStore::open(&home).expect("the store opens");
        assert!(
            !store.has_document(),
            "an uninitialized store is the unconfigured rotation"
        );
        // A refused dispatch (the empty pool's EmptyRotation) persists
        // nothing — the refusal is not a write, which keeps the store
        // unconfigured until a real mutation or advance lands.
        let refused = store.next_task_agent("d1");
        assert!(
            matches!(
                refused,
                Err(AssignmentStoreError::Assignment(
                    AssignmentError::EmptyRotation
                ))
            ),
            "the empty pool refuses cleanly"
        );
        assert!(
            !store.has_document(),
            "a refused dispatch never writes the document"
        );
    }
    // The accepted mutation lands the document: configured from now on.
    let store = AssignmentStore::open(&home).expect("the store reopens");
    assert!(!store.has_document(), "nothing wrote until a mutation did");
    seed_two(&store);
    assert!(
        store.has_document(),
        "the configured member pool's signal is on"
    );
    // The signal survives a restart, whatever further dispatches do.
    let store = AssignmentStore::open(&home).expect("the store reopens");
    assert!(store.has_document(), "the document survives a restart");
    let _ = store.next_task_agent("d2").expect("the turn is taken");
    assert!(store.has_document());
}
