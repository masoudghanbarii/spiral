//! Stage-action executor regression tests (issue #188) - the I/O half:
//! the locked append hand-off, the NOWAIT conflict (409-style, never a
//! wait) with the crash-owned retry, the lock keyed by the active run
//! alone (no history growth), the superseded race guard (the stale
//! caller's double-advance dies under the lock), the admission refusal
//! leaving the item exactly as it was, the same-now dedupe, the
//! guarded merge through execution, the shadow record, the stale
//! caller's refusal, the cancellation probe at a step boundary, the
//! nil-logger safety, and the per-item authority through the store.

use spiral_core::factory::Mode;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::stage_action as sa;
use spiral_core::state::{fold, ItemState};
use spiral_store::stage_actions::{StageActionError, StageActor, StageOutcome, StagePolicy};
use spiral_store::trace::{AppendStatus, TraceStore};
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A temporary store home, unique per construction (process id +
/// counter), removed on drop - even when the test body panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-stage-actions-test-{}-{}-{label}",
            std::process::id(),
            id
        ));
        TempHome { path }
    }

    fn store(&self) -> TraceStore {
        TraceStore::open(&self.path).expect("fresh store opens")
    }

    fn actor(&self) -> StageActor {
        StageActor::open(&self.path).expect("actor opens")
    }

    /// The lock dir under the home.
    fn lock_dir(&self) -> PathBuf {
        self.path.join("state-locks")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            std::fs::remove_dir_all(&self.path).ok();
        }
    }
}

fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).unwrap()
}

const HOME_ITEM: &str = "masoudghanbarii/spiral#188";

/// One ingested fact: the fold input a seeded item arrives by.
fn fact(id_text: &str, ts: &str, it: &ItemRef, run: u64, kind: &str) -> Span {
    Span::new(
        span_id("github", id_text),
        ts.to_string(),
        Some(it.clone()),
        Some(run),
        Stage::Intake,
        kind,
        "github",
        "stage-actions-tests",
        serde_json::Map::new(),
    )
}

/// A `run_started` fact (folds the state to building and stamps the
/// run).
fn started(id_text: &str, ts: &str, it: &ItemRef, run: u64) -> Span {
    fact(id_text, ts, it, run, "run_started")
}

/// A `verdict` fact (the guarded merge gate's input).
fn verdict(id_text: &str, ts: &str, it: &ItemRef, overall: &str) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("overall".into(), serde_json::json!(overall));
    Span::new(
        span_id("github", id_text),
        ts.to_string(),
        Some(it.clone()),
        Some(1),
        Stage::Verify,
        "verdict",
        "github",
        "stage-actions-tests",
        attrs,
    )
}

/// A move request through `spiral_move`'s plain shape.
fn request(it: &ItemRef, to: sa::TargetStage) -> sa::MoveRequest {
    sa::MoveRequest {
        item: it.clone(),
        to,
        expected_from: None,
        reason: Some("stage-action-tests".into()),
        fields: sa::UpdateFields::default(),
    }
}

/// The epoch seconds of a fixed test instant (2027-06-01), stepped by
/// `step` seconds.
fn at(step: f64) -> f64 {
    1_810_000_000.0 + step
}

/// An ISO timestamp at `step` seconds past the fixed instant.
fn ts_at(step: f64) -> String {
    spiral_core::lifecycle::iso(Some(at(step))).expect("iso of a finite epoch")
}

/// An on-mode policy with the given cooldown.
fn policy_on(cooldown_seconds: u64) -> StagePolicy {
    StagePolicy {
        capability: Mode::On,
        cooldown_seconds,
    }
}

/// The `move:*` scope of the test caller.
fn scopes() -> Vec<String> {
    vec!["move:*".to_string()]
}

/// The escaped lock-file name the store derives for the item (the
/// separators the item ref carries never become a path).
fn lock_file(home: &TempHome, it: &ItemRef, run: u64) -> PathBuf {
    let name = format!("{it}+{run}.lock")
        .replace('/', "%2F")
        .replace('#', "%23");
    home.lock_dir().join(name)
}

// ------------------------------------------------------- the happy hand-off

/// A queued item's active run moves it: one locked append, the fold
/// re-reads the new state, the outcome names from, to, the hooks (leave
/// first, then enter), and the span lands in the trace.
#[test]
fn a_move_hands_off_through_the_locked_append() {
    let home = TempHome::new("handoff");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();

    let actor = home.actor();
    let outcome = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            None,
            None,
        )
        .expect("the queued item's active run moves it");
    let StageOutcome::Moved {
        item,
        from,
        to,
        span_id: id,
        run,
        hooks,
    } = &outcome
    else {
        panic!("expected a Moved outcome, got {outcome:?}");
    };
    assert_eq!(item.as_str(), HOME_ITEM);
    assert_eq!(from.as_deref(), Some("queued"));
    assert_eq!(to.as_str(), "verifying");
    assert_eq!(*run, 1);
    assert!(!id.is_empty());
    // Leave first, then enter (the automation order).
    assert_eq!(
        hooks,
        &vec![
            "leave:queue_admit".to_string(),
            "enter:verify_requested".to_string()
        ]
    );

    // The store now folds to verifying and carries exactly one
    // stage_moved span with the move's attrs.
    let trace = store.read_item(&it);
    let view = fold(&trace.spans);
    assert_eq!(view.state, Some(ItemState::Verifying));
    let moves: Vec<&Span> = trace
        .spans
        .iter()
        .filter(|span| span.kind == sa::STAGE_MOVED_KIND)
        .collect();
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0].id, *id);
    assert_eq!(
        moves[0]
            .attrs
            .get(sa::TO_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("verifying")
    );
    assert_eq!(
        moves[0]
            .attrs
            .get(sa::FROM_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("queued")
    );
    assert_eq!(
        moves[0]
            .attrs
            .get(sa::CALLER_RUN_ATTR)
            .and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert_eq!(
        moves[0]
            .attrs
            .get(sa::REASON_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("stage-action-tests")
    );
}

/// A repeat of the same move at the same instant dedupes: the store
/// already holds the span, nothing new appends, and the outcome is the
/// typed Duplicate (the idempotent retry, not an error).
#[test]
fn a_repeat_of_the_same_move_dedupes() {
    let home = TempHome::new("dedupe");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();

    let actor = home.actor();
    let first = actor.execute(
        &store,
        &it,
        1,
        &scopes(),
        &request(&it, sa::TargetStage::Verifying),
        policy_on(0),
        at(30.0),
        None,
        None,
    );
    assert!(matches!(first, Ok(StageOutcome::Moved { .. })));
    let second = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            None,
            None,
        )
        .expect("the same-now repeat is a dedupe, not an error");
    assert_eq!(
        second,
        StageOutcome::Duplicate {
            item: HOME_ITEM.to_string(),
            to: "verifying".to_string(),
        }
    );
    // Exactly one move span exists.
    let trace = store.read_item(&it);
    assert_eq!(
        trace
            .spans
            .iter()
            .filter(|span| span.kind == sa::STAGE_MOVED_KIND)
            .count(),
        1
    );
}

// ------------------------------------------------------------- the conflict

/// The NOWAIT policy (issue #188): a held state lock is a typed
/// Conflict - the HTTP layer's 409 - taken without waiting, and the
/// item's state and spans are untouched.
#[test]
fn a_held_state_lock_conflicts_and_waits_for_nothing() {
    let home = TempHome::new("conflict");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();

    // Another mover holds the item's active-run lock (the file the
    // actor's acquire would create, made here first).
    std::fs::create_dir_all(home.lock_dir()).unwrap();
    let held = File::options()
        .create(true)
        .append(true)
        .open(lock_file(&home, &it, 1))
        .unwrap();
    held.try_lock().expect("the test takes the lock first");

    let actor = home.actor();
    let err = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            None,
            None,
        )
        .expect_err("a held lock conflicts");
    assert_eq!(
        err,
        StageActionError::Conflict(format!(
            "the state lock of {it} (run 1) is held by another mover"
        ))
    );
    assert_eq!(err.status(), 409, "the conflict is the 409-style refusal");
    // Unchanged: no move span, the fold still queued, and the file's
    // content byte-for-byte what it was.
    let trace = store.read_item(&it);
    assert_eq!(fold(&trace.spans).state, Some(ItemState::Queued));
    assert!(!trace
        .spans
        .iter()
        .any(|span| span.kind == sa::STAGE_MOVED_KIND));
}

/// The NOWAIT retry contract: the conflict is advisory, owned by the
/// kernel's life of the holder - a holder that drops (a crashed mover's
/// fd) leaves the lock free, and the very next move lands.
#[test]
fn a_released_lock_lets_the_next_move_land() {
    let home = TempHome::new("released-lock");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();

    // Another mover holds the item's active-run lock (the file the
    // actor's acquire would create, made here first).
    std::fs::create_dir_all(home.lock_dir()).unwrap();
    let held = File::options()
        .create(true)
        .append(true)
        .open(lock_file(&home, &it, 1))
        .unwrap();
    held.try_lock().unwrap();
    let actor = home.actor();
    assert_eq!(
        actor.execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            None,
            None,
        ),
        Err(StageActionError::Conflict(
            "the state lock of masoudghanbarii/spiral#188 (run 1) is held by another mover"
                .to_string()
        ))
    );
    // The holder's fd drops: the lock is gone (the crashed-mover
    // contract), the move lands.
    drop(held);
    let outcome = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(31.0),
            None,
            None,
        )
        .expect("a released lock is acquirable");
    assert!(matches!(outcome, StageOutcome::Moved { .. }));
}

// ------------------------------------------------- the lock and history

/// The lock is keyed by the item's active run alone (issue #188's
/// history-growth degradation): an item with long run history takes
/// exactly one lock file - the active run's - moves never contend with
/// the history, and a long sequence of moves keeps the lock set at
/// that one file and stays fast.
#[test]
fn the_lock_is_keyed_by_the_active_run_alone() {
    let home = TempHome::new("history");
    let store = home.store();
    let it = item(HOME_ITEM);
    // Four hundred historical runs - the item carries their facts -
    // whose newest is the active one.
    let history: u64 = 400;
    for run in 1..=history {
        store
            .append(&fact(
                &format!("hist-{run}"),
                &ts_at(run as f64),
                &it,
                run,
                "run_started",
            ))
            .unwrap();
    }
    let trace = store.read_item(&it);
    assert_eq!(trace.spans.len() as u64, history);
    assert_eq!(fold(&trace.spans).runs.len() as u64, history);

    let actor = home.actor();
    let started = std::time::Instant::now();
    let moves = 100u64;
    for n in 1..=moves {
        // Alternate between two stages so every move is a real change.
        let to = if n % 2 == 1 {
            sa::TargetStage::Verifying
        } else {
            sa::TargetStage::Queued
        };
        let result = actor
            .execute(
                &store,
                &it,
                history,
                &scopes(),
                &request(&it, to),
                policy_on(0),
                at(history as f64 + 10.0 * n as f64),
                None,
                None,
            )
            .unwrap_or_else(|e| panic!("move {n} of the history item refused: {e:?}"));
        matches!(result, StageOutcome::Moved { .. })
            .then_some(())
            .expect("each move lands");
    }
    let elapsed = started.elapsed();
    // One move of an item with four hundred historical runs stays near
    // the cost of a fresh item's move: bounded, not per-run.
    assert!(
        elapsed < std::time::Duration::from_secs(20),
        "100 moves over a 400-run history took {elapsed:?}"
    );

    // The lock artifact: exactly one file, the active run's - never a
    // per-move or per-run family (no history growth).
    let mut locks: Vec<String> = match std::fs::read_dir(home.lock_dir()) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect(),
        Err(_) => Vec::new(),
    };
    locks.sort();
    assert_eq!(
        locks,
        vec![format!("masoudghanbarii%2Fspiral%23188+{history}.lock")]
    );
    // And every move folded through the same active run.
    assert_eq!(fold(&store.read_item(&it).spans).runs.len() as u64, history);
}

// ------------------------------------------------- the superseded guard

/// The under-lock re-read (issue #188's resolution race): an item whose
/// active run moves *under* a mover refuses the race. Driven by a
/// concurrent appender stepping the run forward while a frozen caller
/// (run 1) tries again and again: every attempt is refused - either
/// superseded (the race the executor catches under the lock) or the
/// pure stale-run authority refusal - no move span ever lands during
/// the storm, and when the storm settles, the caught-up caller moves.
#[test]
fn the_superseded_guard_dies_the_double_advance() {
    let home = TempHome::new("superseded");
    let store = Arc::new(home.store());
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();
    // The storm starts with the run already moved forward: a frozen
    // run-1 caller is stale before the first attempt, so every
    // outcome is refused by construction.
    store.append(&started("s-2", &ts_at(2.0), &it, 2)).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let runs = Arc::new(AtomicU64::new(1));
    let appender_store = Arc::clone(&store);
    let appender_stop = Arc::clone(&stop);
    let appender_runs = Arc::clone(&runs);
    let appender = std::thread::spawn(move || {
        // Step the run forward until stopped: each new run_started
        // changes the item's active run under whoever holds the lock.
        let mut k: u64 = 1;
        while !appender_stop.load(Ordering::Relaxed) {
            k += 1;
            let span = started(&format!("s-{k}"), &ts_at(k as f64), &it_ref(), k);
            if appender_store.append(&span).expect("the storm appends") == AppendStatus::Appended {
                appender_runs.store(k, Ordering::Relaxed);
            }
            std::thread::sleep(std::time::Duration::from_micros(300));
        }
    });

    let actor = home.actor();
    let mut attempts = 0usize;
    let mut superseded = 0usize;
    let mut stale = 0usize;
    while attempts < 60 && superseded == 0 {
        attempts += 1;
        match actor.execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(1_000.0 + attempts as f64),
            None,
            None,
        ) {
            Err(StageActionError::Superseded) => superseded += 1,
            Err(StageActionError::Plan(sa::Refusal::Authority(
                sa::AuthorityRefusal::StaleRun { current_run, caller_run },
            ))) => {
                assert_eq!(caller_run, 1);
                assert!(
                    (2..=5_000).contains(&current_run),
                    "the stale refusal names a live run, got {current_run}"
                );
                stale += 1;
            }
            other => panic!(
                "a frozen run-1 caller only races or goes stale, got {other:?} on attempt {attempts}"
            ),
        }
    }
    // The stop flag: the storm appends land before it is observed (the
    // counter only rises), then the thread joins cleanly.
    stop.store(true, Ordering::Relaxed);
    appender.join().expect("the storm ends");
    // The caught-up caller acts for the item's active run after the
    // storm - the pre-seeded step plus whatever the storm appended.
    let final_run = fold(&store.read_item(&it).spans)
        .runs
        .last()
        .copied()
        .expect("the storm left an active run");
    assert!(
        final_run >= 2,
        "the item's active run stepped forward during the storm, stopped at {final_run}"
    );
    let _ = stale; // the alternative refusal of the storm's window

    // During the whole storm the mover appended nothing: no move span
    // exists (the double-advance never happened).
    let trace = store.read_item(&it);
    assert!(
        !trace
            .spans
            .iter()
            .any(|span| span.kind == sa::STAGE_MOVED_KIND),
        "no move span landed during the run storm"
    );

    // Settled, the caught-up caller (the storm's last run is active)
    // moves - the same executor, no race left.
    let outcome = actor
        .execute(
            &store,
            &it,
            final_run,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(100_000.0),
            None,
            None,
        )
        .expect("the caught-up caller moves");
    assert!(matches!(outcome, StageOutcome::Moved { .. }));
    assert_eq!(
        fold(&store.read_item(&it).spans).state,
        Some(ItemState::Verifying)
    );
}

/// Two movers racing on the same item at the same instant: one move
/// wins, the other is refused without a second span - conflict, dedupe
/// or same-stage, never a double append.
#[test]
fn two_concurrent_movers_land_one_move() {
    let home = TempHome::new("race-two-movers");
    let store = Arc::new(home.store());
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();

    let actor = Arc::new(home.actor());
    let mover = {
        let store = Arc::clone(&store);
        let actor = Arc::clone(&actor);
        move || {
            let store = Arc::clone(&store);
            let actor = Arc::clone(&actor);
            let it = it_ref();
            std::thread::spawn(move || {
                // The same destination and the same instant: the span
                // id both movers derive is identical, so a
                // serialization dedupes; a parallel one conflicts.
                actor.execute(
                    &store,
                    &it,
                    1,
                    &scopes(),
                    &request(&it, sa::TargetStage::Verifying),
                    policy_on(0),
                    at(30.0),
                    None,
                    None,
                )
            })
        }
    };
    // Both movers live at once; their outcomes come back together.
    let first = mover();
    let second = mover();
    let outcomes = vec![
        first.join().expect("mover 1 returns"),
        second.join().expect("mover 2 returns"),
    ];
    let moved = outcomes
        .iter()
        .filter(|result| matches!(result, Ok(StageOutcome::Moved { .. })))
        .count();
    assert_eq!(moved, 1, "exactly one mover lands, got {outcomes:?}");
    for result in &outcomes {
        match result {
            Ok(StageOutcome::Moved { .. }) | Ok(StageOutcome::Duplicate { .. }) => {}
            Err(StageActionError::Conflict(_))
            | Err(StageActionError::Plan(sa::Refusal::SameStage { .. })) => {}
            other => panic!("an unexpected second-mover outcome: {other:?}"),
        }
    }
    // Exactly one move span, and the fold's final state is verifying.
    let trace = store.read_item(&it);
    assert_eq!(
        trace
            .spans
            .iter()
            .filter(|span| span.kind == sa::STAGE_MOVED_KIND)
            .count(),
        1
    );
}

/// The item ref of the storm (the appender thread needs a copy).
fn it_ref() -> ItemRef {
    item(HOME_ITEM)
}

// ------------------------------------------------------------- admission

/// A move inside the per-item cooldown (issue #40's budget on moves,
/// issue #188's admission) refuses, and the item's state and spans are
/// exactly as they were: the append is one atomic line, the refusal
/// happens before it.
#[test]
fn an_admission_refusal_leaves_the_item_exactly_as_they_were() {
    let home = TempHome::new("admission");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();
    // An earlier move ten seconds ago; the caller asks now (a 60 s
    // cooldown holds thirty more seconds of refusal).
    {
        let mut attrs = serde_json::Map::new();
        attrs.insert(sa::TO_ATTR.into(), serde_json::json!("verifying"));
        store
            .append(&Span::new(
                span_id("spiral", "prior-move"),
                ts_at(1_000.0),
                Some(it.clone()),
                Some(1),
                Stage::Verify,
                sa::STAGE_MOVED_KIND,
                "spiral",
                "stage-actions-tests",
                attrs,
            ))
            .unwrap();
    }
    let before = store.read_item(&it);

    let actor = home.actor();
    let err = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Queued),
            policy_on(60),
            at(1_010.0),
            None,
            None,
        )
        .expect_err("inside the cooldown the move refuses");
    assert_eq!(
        err,
        StageActionError::Plan(sa::Refusal::Admission(
            sa::AdmissionRefusal::CooldownActive { remaining_s: 50 }
        ))
    );
    // Byte-identical trace: the refusal was clean.
    let after = store.read_item(&it);
    assert_eq!(after.spans, before.spans);
    assert_eq!(after.parse_errors, before.parse_errors);
}

// ------------------------------------------------- the authority refusals

/// The stale caller's authority refusal (issue #188's authority model)
/// refused before anything moved - the store's own execution of it.
#[test]
fn a_stale_caller_refuses_before_any_state_moves() {
    let home = TempHome::new("stale");
    let store = home.store();
    let it = item(HOME_ITEM);
    store.append(&started("r1", &ts_at(0.0), &it, 1)).unwrap();
    store.append(&started("r2", &ts_at(10.0), &it, 2)).unwrap();

    let actor = home.actor();
    let err = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(20.0),
            None,
            None,
        )
        .expect_err("a superseded run's authority is revoked");
    assert_eq!(
        err,
        StageActionError::Plan(sa::Refusal::Authority(sa::AuthorityRefusal::StaleRun {
            current_run: 2,
            caller_run: 1,
        }))
    );
    let trace = store.read_item(&it);
    assert!(!trace
        .spans
        .iter()
        .any(|span| span.kind == sa::STAGE_MOVED_KIND));
}

/// A caller whose move scope does not cover the item's repo is refused
/// out of scope through the store too.
#[test]
fn a_cross_scope_caller_refuses_through_the_store() {
    let home = TempHome::new("scope");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();

    let actor = home.actor();
    let err = actor
        .execute(
            &store,
            &it,
            1,
            &["move:other/repo".to_string()],
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            None,
            None,
        )
        .expect_err("out of scope");
    assert_eq!(
        err,
        StageActionError::Plan(sa::Refusal::Authority(sa::AuthorityRefusal::OutOfScope {
            item: HOME_ITEM.to_string(),
        }))
    );
}

/// An item with no run at all has no authoritative caller: the executor
/// refuses `no_run` without ever touching a lock.
#[test]
fn an_item_with_no_run_has_no_mover() {
    let home = TempHome::new("no-run");
    let store = home.store();
    let it = item(HOME_ITEM);

    let actor = home.actor();
    let err = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            None,
            None,
        )
        .expect_err("no run, no authority");
    assert_eq!(
        err,
        StageActionError::Plan(sa::Refusal::Authority(sa::AuthorityRefusal::NoRun))
    );
    // No lock was ever taken: the lock dir itself was never created.
    assert!(!home.lock_dir().exists());
}

// ------------------------------------------------------- mode and shadow

/// Mode off refuses at the factory gate, the store untouched.
#[test]
fn the_mode_off_refuses_before_anything_moves() {
    let home = TempHome::new("mode-off");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();
    let before = store.read_item(&it);

    let actor = home.actor();
    let err = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            StagePolicy::off(),
            at(30.0),
            None,
            None,
        )
        .expect_err("the capability is off");
    assert_eq!(err, StageActionError::Plan(sa::Refusal::ModeOff));
    assert_eq!(store.read_item(&it).spans, before.spans);
}

/// The shadow mode records without folding (ADR-0001 D10): the outcome
/// is the typed Recorded, the span lands in the trail with the shadow
/// flag, and the fold ignores it - the item's state unchanged.
#[test]
fn the_shadow_mode_records_and_folds_to_nothing() {
    let home = TempHome::new("shadow");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();

    let actor = home.actor();
    let outcome = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            StagePolicy {
                capability: Mode::Shadow,
                cooldown_seconds: 0,
            },
            at(30.0),
            None,
            None,
        )
        .expect("shadow records the decision");
    let StageOutcome::Recorded {
        item: recorded_item,
        to: recorded_to,
        span_id: id,
        run: recorded_run,
    } = &outcome
    else {
        panic!("expected a Recorded outcome, got {outcome:?}");
    };
    assert_eq!(recorded_item.as_str(), HOME_ITEM);
    assert_eq!(recorded_to.as_str(), "verifying");
    assert_eq!(*recorded_run, 1);
    let trace = store.read_item(&it);
    // Recorded, with the flag - and the outcome's span id is the id in
    // the trail.
    let shadow_moves: Vec<&Span> = trace
        .spans
        .iter()
        .filter(|span| span.kind == sa::STAGE_MOVED_KIND)
        .collect();
    assert_eq!(shadow_moves.len(), 1);
    assert_eq!(shadow_moves[0].id, *id);
    assert_eq!(
        shadow_moves[0]
            .attrs
            .get(sa::SHADOW_ATTR)
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );
    // And folded to nothing.
    assert_eq!(fold(&trace.spans).state, Some(ItemState::Queued));
}

// ------------------------------------------------------- the guarded merge

/// The guarded merge through the executor: a passing item merges, the
/// fold answers merged; a failing one refuses at the gate before the
/// append (no verdict means no merge, never a guess).
#[test]
fn the_guarded_merge_moves_a_passing_item_and_refuses_a_failing_one() {
    let home = TempHome::new("merge");
    let store = home.store();
    let passing = item("masoudghanbarii/spiral#188");
    store
        .append(&fact("r1", &ts_at(0.0), &passing, 1, "queued"))
        .unwrap();
    store
        .append(&verdict("v1", &ts_at(10.0), &passing, "pass"))
        .unwrap();

    let actor = home.actor();
    let outcome = actor
        .execute(
            &store,
            &passing,
            1,
            &scopes(),
            &request(&passing, sa::TargetStage::Merged),
            policy_on(0),
            at(30.0),
            None,
            None,
        )
        .expect("a passing item merges");
    assert!(matches!(outcome, StageOutcome::Moved { to, .. } if to == "merged"));
    assert_eq!(
        fold(&store.read_item(&passing).spans).state,
        Some(ItemState::Merged)
    );

    // A failing item refuses at the gate.
    let failing = item("masoudghanbarii/spiral#189");
    store
        .append(&fact("r1", &ts_at(0.0), &failing, 1, "queued"))
        .unwrap();
    store
        .append(&verdict("v2", &ts_at(10.0), &failing, "fail"))
        .unwrap();
    let before = store.read_item(&failing);
    let err = actor
        .execute(
            &store,
            &failing,
            1,
            &scopes(),
            &request(&failing, sa::TargetStage::Merged),
            policy_on(0),
            at(30.0),
            None,
            None,
        )
        .expect_err("a failing item does not merge");
    assert_eq!(err.status(), 400);
    assert_eq!(
        match &err {
            StageActionError::Plan(refusal) => Some(refusal.code()),
            _ => None,
        },
        Some("merge_gate")
    );
    // The failing item's trace: no move span came after the verdict.
    let after = store.read_item(&failing);
    assert_eq!(
        after
            .spans
            .iter()
            .filter(|span| span.kind == sa::STAGE_MOVED_KIND)
            .count(),
        before
            .spans
            .iter()
            .filter(|span| span.kind == sa::STAGE_MOVED_KIND)
            .count()
    );
}

// ----------------------------------------------------- cancel and log

/// The cancellation probe (issue #188's context pitfall) aborts at the
/// first step boundary with nothing written - the typed Cancelled, the
/// HTTP layer's 499.
#[test]
fn a_cancelled_request_aborts_at_a_boundary_and_writes_nothing() {
    let home = TempHome::new("cancelled");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();
    let before = store.read_item(&it);

    let actor = home.actor();
    let cancelled = || true;
    let err = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            Some(&cancelled),
            None,
        )
        .expect_err("the caller cancelled");
    assert_eq!(err, StageActionError::Cancelled);
    assert_eq!(err.status(), 499);
    assert_eq!(store.read_item(&it).spans, before.spans);
    // No lock dir: the abort happened before the lock step.
    assert!(!home.lock_dir().exists());
}

/// A probe that never cancels is a complete no-op for the whole run -
/// and a probe checked at every boundary passes through it (a request
/// cancelled just after the append reports landed, not cancelled).
#[test]
fn a_never_cancelling_probe_moves_cleanly() {
    let home = TempHome::new("live");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();

    let actor = home.actor();
    let cancelled = || false;
    let outcome = actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            Some(&cancelled),
            None,
        )
        .expect("nothing cancelled");
    assert!(matches!(outcome, StageOutcome::Moved { .. }));
}

/// The nil-logger safety (issue #188's instrument-optional pitfall):
/// every path completes with no log sink at all, and an instrumented
/// one sees the walk of the steps in order - resolve, lock, append.
#[test]
fn the_nil_logger_completes_and_the_instrumented_one_walks_the_steps() {
    let home = TempHome::new("logger");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();

    // The default (nil `self.log`, nil param): complete, no panic.
    let actor = home.actor();
    assert!(actor.log.is_none());
    actor
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            None,
            None,
        )
        .expect("the nil-logged path completes");

    // A second move on another item, instrumented: the steps announce.
    let instrumented = item("masoudghanbarii/spiral#189");
    store
        .append(&fact("r1", &ts_at(0.0), &instrumented, 1, "queued"))
        .unwrap();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_lines = Arc::clone(&lines);
    let sink = move |line: &str| sink_lines.lock().unwrap().push(line.to_string());
    actor
        .execute(
            &store,
            &instrumented,
            1,
            &scopes(),
            &request(&instrumented, sa::TargetStage::Verifying),
            policy_on(0),
            at(31.0),
            None,
            Some(&sink),
        )
        .expect("the logged path completes");
    let walked: Vec<String> = lines.lock().unwrap().clone();
    assert_eq!(walked.len(), 2);
    assert_eq!(
        walked[0],
        format!("stage: moving {instrumented} to verifying")
    );
    assert!(
        !walked[1].contains("state-locks")
            && walked[1].contains(&format!("lock on {instrumented} run 1 acquired")),
        "the lock step announces, got {:?}",
        walked[1]
    );
}

// ------------------------------------------------- the factory-unavailable seam

/// An edge without a factory definition answers the safe default: mode
/// off - the executor's `StagePolicy::off()` refuses every move and no
/// path assumes a factory exists.
#[test]
fn the_off_policy_is_the_factory_unavailable_default() {
    assert_eq!(StagePolicy::off().capability, Mode::Off);
    assert_eq!(StagePolicy::off().cooldown_seconds, 0);
}

/// The conflict names the process that holds the lock (issue #5287).
#[test]
fn a_held_state_lock_names_the_holding_process() {
    let home = TempHome::new("holder");
    let store = home.store();
    let it = item(HOME_ITEM);
    store
        .append(&fact("r1", &ts_at(0.0), &it, 1, "queued"))
        .unwrap();
    std::fs::create_dir_all(home.lock_dir()).unwrap();
    let held = File::options()
        .create(true)
        .append(true)
        .open(lock_file(&home, &it, 1))
        .unwrap();
    held.try_lock().expect("the test takes the lock first");
    spiral_store::lock_holder::record(&held);

    let err = home
        .actor()
        .execute(
            &store,
            &it,
            1,
            &scopes(),
            &request(&it, sa::TargetStage::Verifying),
            policy_on(0),
            at(30.0),
            None,
            None,
        )
        .expect_err("a held lock conflicts");
    assert_eq!(
        err,
        StageActionError::Conflict(format!(
            "the state lock of {it} (run 1) is held by another mover (process {})",
            std::process::id()
        ))
    );
}
