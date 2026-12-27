//! The agent-backend layer's end-to-end traps (issue #284): the five
//! regression traps the issue names, exercised over real stores and the
//! object-safe seam - sessions survive a lost process (no orphans), a
//! replayed usage report adds zero (no double-count), a redelivered
//! tracker fact lands once (no duplicate items), a swap never touches a
//! foreign session, and the dispatch budget refuses instantly instead
//! of deadlocking.

use spiral_core::factory::{Backend as BackendConfig, Tracker as TrackerConfig};
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::ItemState;
use spiral_exec::agent::{AgentExit, FakeAgentRunner};
use spiral_exec::backend::{
    close_run_session, ensure_session, open_backend, BackendOptions, DispatchGate, DispatchResult,
    SessionStatus, UsageLedger,
};
use spiral_exec::tracker::record_tracker_event;
use spiral_store::trace::{AppendStatus, TraceStore};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path for one test's store (the house pattern).
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-exec-backend-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn item() -> ItemRef {
    ItemRef::from_str("masoudghanbarii/spiral#284").expect("owner/repo#issue")
}

/// A store under a fresh temp home.
fn store(label: &str) -> TraceStore {
    TraceStore::open(temp_dir(label)).expect("temp store opens")
}

/// The factory's `[backend]` table: `name`, a slot cap and a usage
/// ceiling exactly as the operator might write them.
fn backend_config(name: &str, cap: u64, ceiling: Option<u64>) -> BackendConfig {
    BackendConfig {
        name: Some(name.to_string()),
        max_parallel_sessions: cap,
        max_item_tokens: ceiling,
    }
}

/// The attempt one dispatch runs: the same material the runner loop
/// sends (`effort`/`advisor` resolved at dispatch time, issue #213).
fn attempt(item: &ItemRef, run: u64) -> spiral_exec::backend::Attempt {
    spiral_exec::backend::Attempt {
        item: item.clone(),
        run,
        repo_dir: "/tmp/fake-checkout".into(),
        worktree: "wt-284".into(),
        model: "alpha".into(),
        prompt: "Ship #284.".into(),
        timeout_s: 60,
        effort: Some("high".into()),
        advisor: Some("probe".into()),
    }
}

/// One dispatch that is expected to run to an exit.
fn ran(result: DispatchResult) -> AgentExit {
    match result {
        DispatchResult::Ran(Ok(exit)) => exit,
        other => panic!("the dispatch did not run: {other:?}"),
    }
}

/// How many spans of one kind the item's trail carries.
fn kind_count(store: &TraceStore, item: &ItemRef, kind: &str) -> usize {
    store
        .read_item(item)
        .spans
        .iter()
        .filter(|span| span.kind == kind)
        .count()
}

/// The one `session` attr the trail's session spans carry.
fn span_session(span: &Span) -> String {
    span.attrs
        .get("session")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------------- shapes

/// The unwired shape (`None` options) is the plain single backend: its
/// name is `single`, it keeps no session, and a dispatch is exactly the
/// one `run_build` call - same model, prompt, timeout and tuning - the
/// pre-#284 loop made, no spans on the trail.
#[test]
fn the_plain_shape_wraps_the_single_agent_path_unchanged() {
    let st = store("plain");
    let agent = FakeAgentRunner::default();
    let backend = open_backend(&agent, &st, "v", None);
    assert_eq!(backend.name(), spiral_core::backend::BACKEND_SINGLE);

    // A session on the plain shape is none: nothing opens, nothing
    // closes, nothing persists.
    assert!(ensure_session(backend.as_ref(), &item(), 1, "2026-01-01T00:00:00Z").is_none());
    close_run_session(
        backend.as_ref(),
        &item(),
        None,
        "success",
        "2026-01-02T00:00:01Z",
    );

    ran(backend.dispatch_attempt(&attempt(&item(), 1)));
    let calls = agent.builder_calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.model, "alpha");
    assert_eq!(call.prompt, "Ship #284.");
    assert_eq!(call.timeout_s, 60);
    assert_eq!(call.effort.as_deref(), Some("high"));
    assert_eq!(call.advisor.as_deref(), Some("probe"));
    assert_eq!(call.worktree, "wt-284");
    // The plain shape records no session span at all.
    assert_eq!(kind_count(&st, &item(), "session_started"), 0);
    assert_eq!(backend.usage_report(&item()).total_tokens, 0);
}

/// A dispatch-level gate on the single shape (the factory names only a
/// cap on `single`): the same wrapped call, behind the same instant
/// refusal - the budget is the dispatch's, not the resumable backend's.
#[test]
fn the_single_shape_honors_a_dispatch_gate() {
    let st = store("plain-gate");
    let agent = FakeAgentRunner::default();
    let options = BackendOptions::from_factory(&backend_config("single", 1, None)).expect("wires");
    let backend = open_backend(&agent, &st, "v", Some(&options));

    ran(backend.dispatch_attempt(&attempt(&item(), 1)));
    assert_eq!(agent.builder_calls().len(), 1);
    // The cap is back to 0 (the run finished); a refusal without a gate
    // release would leave every later dispatch stuck.
    let second = spiral_exec::backend::Attempt {
        item: ItemRef::from_str("masoudghanbarii/spiral#285").expect("parses"),
        run: 2,
        ..attempt(&item(), 2)
    };
    ran(backend.dispatch_attempt(&second));
    assert_eq!(agent.builder_calls().len(), 2);
}

// ---------------------------------------------------- the orphaned trap

/// The orphaned-session trap: the identity rides the same append that
/// records the span, so a process that dies mid-run leaves the spans'
/// truth - the next process resumes the open session instead of minting
/// a second one (never an orphan consuming budget without record).
#[test]
fn a_crashed_run_leaves_a_session_the_next_run_resumes() {
    let st = store("orphan");
    let agent = FakeAgentRunner::default();
    let options =
        BackendOptions::from_factory(&backend_config("resumable", 0, None)).expect("wires");
    let backend = open_backend(&agent, &st, "v", Some(&options));

    // The first process opens the session and dies before any close.
    let first =
        ensure_session(backend.as_ref(), &item(), 1, "2026-01-01T00:00:00Z").expect("opens");
    assert_eq!(first.id, "bses-0");
    assert_eq!(kind_count(&st, &item(), "session_started"), 1);
    assert_eq!(
        backend.session_status(&item(), &first.id),
        SessionStatus::Running
    );

    // The next process: a fresh backend (no in-memory pointer) finds
    // the spans' open session and resumes it - the same id, one start.
    let next = open_backend(&agent, &st, "v", Some(&options));
    let resumed =
        ensure_session(next.as_ref(), &item(), 2, "2026-01-02T00:00:01Z").expect("resumes");
    assert_eq!(resumed.id, "bses-0");
    assert_eq!(kind_count(&st, &item(), "session_started"), 1);
    assert_eq!(kind_count(&st, &item(), "session_resumed"), 1);
    assert_eq!(
        st.read_item(&item())
            .spans
            .iter()
            .find(|span| span.kind == "session_resumed")
            .map(span_session)
            .as_deref(),
        Some("bses-0")
    );

    // The success run's own close ends it; there was never an orphan.
    close_run_session(
        next.as_ref(),
        &item(),
        Some(&resumed),
        "success",
        "2026-01-03T00:00:02Z",
    );
    assert_eq!(kind_count(&st, &item(), "session_ended"), 1);
    assert_eq!(
        backend.session_status(&item(), &first.id),
        SessionStatus::Ended
    );
}

/// The atomic root's other half: a failed or unknown ending leaves the
/// session open - the failed run does not strand the next one, and a
/// restart of that same backend picks its own open session first.
#[test]
fn a_failed_run_leaves_the_session_open_for_the_next_run() {
    let st = store("failed-open");
    let agent = FakeAgentRunner::default();
    let options =
        BackendOptions::from_factory(&backend_config("resumable", 0, None)).expect("wires");
    let backend = open_backend(&agent, &st, "v", Some(&options));
    let session =
        ensure_session(backend.as_ref(), &item(), 1, "2026-01-01T00:00:00Z").expect("opens");

    // The run failed (or was interrupted): no close happens.
    close_run_session(
        backend.as_ref(),
        &item(),
        Some(&session),
        "failed",
        "2026-01-02T00:00:01Z",
    );
    assert_eq!(kind_count(&st, &item(), "session_ended"), 0);
    assert_eq!(
        backend.session_status(&item(), &session.id),
        SessionStatus::Running
    );
    // The same backend keeps its pointer: the next run inside this
    // process resumes it silently (no second start span).
    let again =
        ensure_session(backend.as_ref(), &item(), 2, "2026-01-03T00:00:02Z").expect("stays");
    assert_eq!(again.id, session.id);
    assert_eq!(kind_count(&st, &item(), "session_started"), 1);
    assert_eq!(kind_count(&st, &item(), "session_resumed"), 0);
}

// ------------------------------------------------- the double-count trap

/// The double-count trap: a resumed session re-reports cumulative
/// totals - the ledger adds only the delta over the last seen figure,
/// so three resumes over totals 100/250/400 accumulate 400, never 750,
/// and a replayed report adds zero.
#[test]
fn a_replayed_cumulative_report_adds_only_the_delta() {
    let st = store("tokens");
    let agent = FakeAgentRunner::default();
    let options =
        BackendOptions::from_factory(&backend_config("resumable", 0, None)).expect("wires");
    let backend = open_backend(&agent, &st, "v", Some(&options));
    let session =
        ensure_session(backend.as_ref(), &item(), 1, "2026-01-01T00:00:00Z").expect("opens");

    // Every report the agent sends is cumulative ("the total so far").
    assert_eq!(
        backend.record_usage(&item(), &session.id, 100, "2026-01-02T00:00:01Z"),
        100,
        "the first report adds it all"
    );
    assert_eq!(
        backend.record_usage(&item(), &session.id, 250, "2026-01-03T00:00:02Z"),
        150,
        "the second adds only the growth"
    );
    assert_eq!(
        backend.record_usage(&item(), &session.id, 250, "2026-01-04T00:00:03Z"),
        0,
        "a replayed report adds nothing"
    );
    assert_eq!(
        backend.record_usage(&item(), &session.id, 400, "2026-01-05T00:00:04Z"),
        150,
        "the third resume adds its delta only"
    );
    let report = backend.usage_report(&item());
    assert_eq!(report.total_tokens, 400, "400, not 750 and not 900");
    assert_eq!(report.sessions, vec![(session.id.clone(), 400)]);

    // The durable truth: the spans replay into a fresh ledger to the
    // same figure - the restart never re-counts.
    let ledger = UsageLedger::new();
    ledger.rebuild(&st.read_item(&item()).spans);
    assert_eq!(
        ledger.report(&item()).total_tokens,
        400,
        "the span replay is exact"
    );
    // And a restarted backend's own view agrees with both.
    let restarted =
        BackendOptions::from_factory(&backend_config("resumable", 0, None)).expect("wires");
    let next = open_backend(&agent, &st, "v", Some(&restarted));
    assert_eq!(next.usage_report(&item()).total_tokens, 400);
    assert_eq!(kind_count(&st, &item(), "session_usage"), 3);
}

// ------------------------------------------ the budget / deadlock traps

/// The deadlock trap, concurrent: dispatch slots and usage reports
/// hammered from several threads on the **shared** handles. The gate
/// and the ledger are separate mutexes, never nested - every call
/// completes, every item's arithmetic stays exact under racing
/// reports, and every acquire matched its release.
#[test]
fn the_shared_budget_makes_progress_under_concurrency() {
    let agent = FakeAgentRunner::default();
    let options = Arc::new(
        BackendOptions::from_factory(&backend_config("resumable", 4, None)).expect("wires"),
    );

    // Each thread owns one item and one session; every thread races
    // acquire/release and record/peek on the same two locks.
    let mut handles = Vec::new();
    for thread in 0..4u64 {
        let options = options.clone();
        handles.push(std::thread::spawn(move || {
            let item = ItemRef::from_str(&format!("masoudghanbarii/spiral#{}", 300 + thread))
                .expect("parses");
            let session = format!("bses-t{thread}");
            let mut takes = 0u64;
            for n in 1..=50u64 {
                if options.gate.try_acquire().is_some() {
                    takes += 1;
                    // The slot is given back before any ledger word -
                    // the dispatch's own non-nesting shape.
                    options.gate.release();
                }
                assert_eq!(options.ledger.record(&item, &session, n * 10), 10);
                assert_eq!(options.ledger.peek_delta(&session, n * 10), 0);
            }
            (item, takes)
        }));
    }
    let mut total_takes = 0u64;
    for handle in handles {
        let (item, takes) = handle.join().expect("every thread finishes");
        total_takes += takes;
        // The arithmetic under racing reports: 50 deltas of 10.
        assert_eq!(options.ledger.report(&item).total_tokens, 500);
    }
    assert!(total_takes > 0, "the gate let dispatches through");
    // Every acquire matched its release: the 4 slots are all free.
    for _ in 0..4 {
        assert!(options.gate.try_acquire().is_some(), "the gate is empty");
    }
    assert!(options.gate.try_acquire().is_none());
    // The runner itself never ran - these were handle-level races.
    assert_eq!(agent.builder_calls().len(), 0);
}

/// The budget's refusal: a dispatch on an item whose recorded usage
/// already meets the ceiling is refused **instantly**, the slot is
/// released again, and the next dispatch runs clean - park, not
/// deadlock.
#[test]
fn a_met_ceiling_refuses_the_dispatch_and_gives_the_slot_back() {
    let st = store("ceiling");
    let agent = FakeAgentRunner::default();
    let options =
        BackendOptions::from_factory(&backend_config("resumable", 2, Some(100))).expect("wires");
    let backend = open_backend(&agent, &st, "v", Some(&options));
    let session =
        ensure_session(backend.as_ref(), &item(), 1, "2026-01-01T00:00:00Z").expect("opens");

    // The usage lands exactly at the ceiling.
    backend.record_usage(&item(), &session.id, 100, "2026-01-02T00:00:01Z");
    let refused = backend.dispatch_attempt(&attempt(&item(), 2));
    assert_eq!(
        refused,
        DispatchResult::BudgetRefused {
            reason: "the item's token usage (100) met the \
                     backend.max_item_tokens ceiling (100)"
                .to_string(),
        }
    );
    // The refusal leaked no slot and left no lock: the ledger answers
    // at once (nothing holds it), and a fresh item's dispatch runs.
    assert_eq!(
        backend.record_usage(&item(), &session.id, 120, "2026-01-03T00:00:02Z"),
        20,
        "the ledger is alive right after the refusal"
    );
    let fresh = ItemRef::from_str("masoudghanbarii/spiral#285").expect("parses");
    let after = backend.dispatch_attempt(&attempt(&fresh, 3));
    assert!(
        matches!(after, DispatchResult::Ran(_)),
        "the refusal released its slot"
    );
    ran(after);
    assert_eq!(agent.builder_calls().len(), 1);
}

/// The slot cap's word: with the one slot held (an in-flight dispatch
/// elsewhere), the next attempt is refused at once - never a wait (the
/// deadlock trap's fuel) - and the cap recovers when the in-flight run
/// gives its slot back.
#[test]
fn the_slot_cap_refuses_instantly_and_recovers() {
    let st = store("slots");
    let agent = FakeAgentRunner::default();
    let options =
        BackendOptions::from_factory(&backend_config("resumable", 1, None)).expect("wires");
    let backend = open_backend(&agent, &st, "v", Some(&options));
    let fresh = ItemRef::from_str("masoudghanbarii/spiral#286").expect("parses");

    // A dispatch elsewhere holds the one slot (in production the gate
    // is held across the invocation; the fake's dispatch is instant).
    options
        .gate
        .try_acquire()
        .expect("the first takes the slot");
    assert_eq!(
        backend.dispatch_attempt(&attempt(&fresh, 1)),
        DispatchResult::BudgetRefused {
            reason: "the backend.max_parallel_sessions cap is met".to_string(),
        }
    );
    // The in-flight run finished and released: new work runs.
    options.gate.release();
    ran(backend.dispatch_attempt(&attempt(&fresh, 2)));
    assert_eq!(agent.builder_calls().len(), 1);
}

// -------------------------------------------------------- the swap trap

/// The backend-swap trap: a still-open session of another backend stays
/// **recorded** (its spans untouched) - the new backend never resumes
/// it, it opens its own; and ending a session twice is idempotent (one
/// span, one status).
#[test]
fn a_backend_swap_never_touches_a_foreign_session() {
    let st = store("swap");
    let agent = FakeAgentRunner::default();

    // The open session belongs to `single` (swapped away mid-run).
    st.append(&spiral_core::backend::session_started_span(
        &item(),
        1,
        "sos-0",
        "single",
        "2026-01-01T00:00:00Z",
        "v",
    ))
    .expect("the foreign start lands");

    // The new backend does not adopt it.
    let options =
        BackendOptions::from_factory(&backend_config("resumable", 0, None)).expect("wires");
    let backend = open_backend(&agent, &st, "v", Some(&options));
    assert_eq!(
        backend.session_status(&item(), "sos-0"),
        SessionStatus::Running,
        "the spans still name the foreign session open"
    );
    let own = ensure_session(backend.as_ref(), &item(), 2, "2026-01-02T00:00:01Z")
        .expect("opens its own");
    assert_eq!(own.id, "bses-1", "the ordinal continues the span count");
    assert_eq!(own.backend, "resumable", "it is this backend's own");
    // No adopt: two starts on the trail, the foreign one untouched.
    assert_eq!(kind_count(&st, &item(), "session_started"), 2);
    assert_eq!(kind_count(&st, &item(), "session_resumed"), 0);

    // Ending the foreign session is a deliberate close, and ending it
    // twice (a crash after the first close) deduplicates to one end.
    backend
        .cancel_session(&item(), "sos-0", "2026-01-03T00:00:02Z")
        .expect("ends");
    backend
        .cancel_session(&item(), "sos-0", "2026-01-04T00:00:03Z")
        .expect("is idempotent");
    assert_eq!(kind_count(&st, &item(), "session_ended"), 1);
    assert_eq!(
        backend.session_status(&item(), "sos-0"),
        SessionStatus::Ended
    );
}

/// An unknown session id is `Unknown`, never a pretend status.
#[test]
fn an_unknown_session_reads_unknown() {
    let st = store("unknown");
    let agent = FakeAgentRunner::default();
    let options =
        BackendOptions::from_factory(&backend_config("resumable", 0, None)).expect("wires");
    let backend = open_backend(&agent, &st, "v", Some(&options));
    assert_eq!(
        backend.session_status(&item(), "bses-9"),
        SessionStatus::Unknown
    );
}

// -------------------------------------------- the duplicate tracker trap

/// The duplicate tracker event (issue #284): the same external fact
/// delivered twice lands once - the second delivery is the store's
/// `Duplicate` word, the item's trail carries exactly one record, and
/// the fold's state moved once, not twice.
#[test]
fn a_redelivered_tracker_event_lands_once() {
    let st = store("tracker-dup");
    let mut states = BTreeMap::new();
    states.insert("In Review".to_string(), "verifying".to_string());
    states.insert("Done".to_string(), "merged".to_string());
    let config = TrackerConfig {
        system: Some("linear".to_string()),
        states,
    };
    let item = item();

    let first = record_tracker_event(
        &st,
        &config,
        "web",
        &item,
        "LIN-9",
        "In Review",
        "2026-01-02T00:00:01Z",
    )
    .expect("the first lands");
    assert_eq!(first.status, AppendStatus::Appended);
    // The factory's map rides the span (the fold's one-gate move).
    assert_eq!(first.internal_state, Some(ItemState::Verifying));
    assert_eq!(first.span.kind, "tracker_event");

    let replay = record_tracker_event(
        &st,
        &config,
        "web",
        &item,
        "LIN-9",
        "In Review",
        "2026-01-01T00:00:01Z",
    );
    assert!(
        matches!(replay, Ok(outcome) if outcome.status == AppendStatus::Duplicate),
        "the second delivery is the duplicate word"
    );
    assert_eq!(kind_count(&st, &item, "tracker_event"), 1);

    // An unmapped external state is not an error: the record lands,
    // honestly inert - no `internal_state` for the fold to answer to.
    let unmapped = record_tracker_event(
        &st,
        &config,
        "web",
        &item,
        "LIN-9",
        "Awaiting Legal",
        "2026-01-01T00:00:09Z",
    )
    .expect("the fact lands");
    assert_eq!(unmapped.status, AppendStatus::Appended);
    assert_eq!(unmapped.internal_state, None);
    assert_eq!(kind_count(&st, &item, "tracker_event"), 2);
}

/// The gate itself (mutex #1, the short-lock rule): a cap of 0 gates
/// nothing; a met cap refuses at once; the release recovers the slot.
#[test]
fn the_gate_try_acquire_never_waits() {
    let open = DispatchGate::new(0);
    assert!(open.try_acquire().is_some(), "cap 0 gates nothing");
    let capped = DispatchGate::new(1);
    assert!(capped.try_acquire().is_some());
    assert!(
        capped.try_acquire().is_none(),
        "the cap met, refused at once"
    );
    capped.release();
    assert!(capped.try_acquire().is_some(), "the release recovered it");
}
