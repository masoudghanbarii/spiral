//! The `sync/` artifact's contract tests (issue #182): the migration
//! round-trip, the batched enqueue's one-committed-write burst (pitfall
//! c), the rollback that leaves the attempt state exactly as before
//! (pitfall e), the fencing at the store level (pitfall a), the
//! binding-first lock order at runtime (pitfall b), and the coordination
//! lock's serialization (pitfall j).

use spiral_core::sync::{SourceRowInput, SyncBinding, SyncSource};
use spiral_store::sync::{ReconcileState, SyncStore, SyncStoreError};
use spiral_store::trace::TraceStore;
use std::path::Path;
use std::time::Duration;

fn temp_dir(label: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "spiral-sync-store-{}-{}-{label}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    // A reused pid (long-lived self-hosted runner) names an earlier run's
    // leftovers: every test starts from nothing.
    match std::fs::remove_dir_all(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("clearing {path:?}: {e}"),
        _ => path,
    }
}

fn row(delivery: &str) -> SourceRowInput {
    SourceRowInput::new(delivery, "push", spiral_core::sync::InboxEventKind::Push)
        .with_action(None)
        .with_facts(
            Some(delivery.to_string()),
            Some(format!(r#"{{"n":"{delivery}"}}"#)),
        )
}

#[test]
fn the_migration_round_trips_and_leaves_nothing_behind() {
    let home = temp_dir("migrate");
    std::fs::create_dir_all(&home).expect("home");
    let sync = SyncStore::open(&home);
    assert!(!sync.present(), "absent before up");
    // Up twice: idempotent.
    sync.migrate_up().expect("up");
    sync.migrate_up().expect("up again");
    assert!(sync.present());
    // The schema carries the lock-order annotation.
    let schema = std::fs::read_to_string(home.join("sync/schema.json")).expect("schema");
    assert!(
        schema.contains("binding-then-source"),
        "the order is discoverable"
    );
    // Down: the artifact gone whole; down again reports false.
    assert!(sync.migrate_down().expect("down"));
    assert!(!sync.present());
    assert!(!sync.migrate_down().expect("down again"));
    // The other artifacts keep working beside it.
    sync.migrate_up().expect("up");
    let trace = TraceStore::open(&home).expect("trace");
    let item: spiral_core::span::ItemRef = "octo/app#1".parse().expect("item");
    assert!(trace.read_item(&item).spans.is_empty(), "ingest unaffected");
}

#[test]
fn a_burst_enqueues_in_one_batched_flush() {
    let home = temp_dir("burst");
    std::fs::create_dir_all(&home).expect("home");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");

    // One call, 25 rows: every row lands with a contiguous position in
    // the ONE record commit - one file, one write.
    let rows: Vec<SourceRowInput> = (0..25).map(|i| row(&format!("d{i}"))).collect();
    let enqueued = sync
        .enqueue_batch("octo/app", &rows, 100.0, Some("cred-7"))
        .expect("the batched flush");
    assert_eq!(enqueued.len(), 25, "the whole burst rode one flush");
    assert_eq!(enqueued.first().expect("").seq, 0);
    assert_eq!(enqueued.last().expect("").seq, 24);
    // The record reads back whole: schema, generation, rows, credential
    // binding auto-provisioned (the both-locks order's write).
    let record = sync.source("octo/app").expect("record");
    assert_eq!(record.schema, spiral_core::sync::SYNC_SCHEMA);
    assert_eq!(record.next_seq, 25);
    assert_eq!(
        record.cursor, 0,
        "enqueue never advances the consumption cursor"
    );
    assert!(
        sync.binding("octo/app").is_some(),
        "first receipt provisioned"
    );
    assert_eq!(
        record.rows[3].head.as_deref(),
        Some("d3"),
        "the row facts stamped"
    );
    assert_eq!(record.rows[3].body.as_deref(), Some(r#"{"n":"d3"}"#));
    // A repeat delivery is not a second event; a second burst appends
    // after the high-water mark.
    let repeat = sync
        .enqueue_batch("octo/app", &[row("d0")], 101.0, None)
        .expect("repeat");
    assert!(repeat.is_empty(), "the host's retry is not a new event");
    let burst2 = sync
        .enqueue_batch("octo/app", &[row("d25")], 102.0, None)
        .expect("second burst");
    assert_eq!(burst2.len(), 1);
    assert_eq!(burst2[0].seq, 25, "positions continue");
}

#[test]
fn a_failed_commit_leaves_attempt_state_exactly_as_before() {
    let home = temp_dir("rollback");
    std::fs::create_dir_all(&home).expect("home");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    sync.enqueue_batch("octo/app", &[row("d1"), row("d2")], 1.0, None)
        .expect("seeded");
    let before = sync.source("octo/app").expect("record");

    // The failure injection: the record commit's temp path is a
    // directory, so the atomic write's open fails (EISDIR) and the
    // mutation lands nothing. The store's ONE committed write makes a
    // half-written state impossible: what never lands leaves the
    // record exactly as before - rows, seqs, cursor, generation, claim.
    {
        let blocker = home.join("sync/sources/octo__app.json.tmp");
        std::fs::create_dir_all(&blocker).expect("the blocker");
        std::fs::write(blocker.join("x"), b"blocked").expect("the blocker's leaf");

        let err = sync
            .enqueue_batch("octo/app", &[row("d3")], 2.0, None)
            .expect_err("the commit refused");
        match err {
            SyncStoreError::Io(_) => {}
            other => panic!("unexpected error class: {other:?}"),
        }
        // The attempt's begin is the same one committed write: it is
        // refused on the failed write - no claim was taken.
        let fence = sync
            .begin_attempt("octo/app", "worker-1", 3.0)
            .expect_err("the commit refused");
        match fence {
            SyncStoreError::Io(_) => {}
            other => panic!("unexpected error class: {other:?}"),
        }
        // No half-written attempt rows or advanced cursors: read back.
        let during = sync.source("octo/app").expect("the record reads whole");
        assert_eq!(during.version, before.version);
        assert_eq!(during.next_seq, before.next_seq);
        assert_eq!(during.cursor, before.cursor);
        assert_eq!(during.claim, before.claim);
        assert_eq!(during.generation, before.generation);

        // Lift the blocker; the next write lands (the failed mutations
        // re-enter cleanly).
        std::fs::remove_dir_all(&blocker).expect("lift the blocker");
        let _ = sync
            .enqueue_batch("octo/app", &[row("d3")], 4.0, None)
            .expect("lands");
        let after = sync.source("octo/app").expect("record");
        assert_eq!(after.depth(), before.depth() + 1, "exactly one new row");
    }
    let _ = Path::new("");
}

#[test]
fn the_fencing_refuses_a_stale_completion_with_nothing_written() {
    let home = temp_dir("fencing");
    std::fs::create_dir_all(&home).expect("home");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    sync.enqueue_batch("octo/app", &[row("d1"), row("d2")], 1.0, None)
        .expect("rows");
    // worker-1 begins; the claim expires; worker-2 takes over (a newer
    // generation); worker-1's completion with the stale fence is
    // refused and NOTHING is written.
    let fence1 = sync
        .begin_attempt("octo/app", "worker-1", 0.0)
        .expect("armed");
    let record1 = sync.source("octo/app").expect("record");
    let expiry = record1.claim.as_ref().expect("claimed").expires_at;
    let fence2 = sync
        .begin_attempt("octo/app", "worker-2", expiry + 1.0)
        .expect("takeover");
    let before = sync.source("octo/app").expect("record");
    let stale = sync.complete_attempt("octo/app", &[0, 1], &fence1, expiry + 2.0);
    match stale {
        Err(SyncStoreError::Stale) => {}
        other => panic!("a stale fence must refuse: {other:?}"),
    }
    // The record untouched: the newer claim stands, the cursor did not
    // advance, no rows left the inbox.
    let after = sync.source("octo/app").expect("record");
    assert_eq!(after.generation, fence2.generation);
    assert_eq!(after.version, before.version);
    assert_eq!(after.rows.len(), 2);
    assert_eq!(after.cursor, before.cursor);
    // The newer worker's own completion consumes and advances in one
    // commit.
    let record = sync
        .complete_attempt("octo/app", &[0, 1], &fence2, expiry + 3.0)
        .expect("fresh");
    assert_eq!(record.cursor, 1, "the cursor rides the highest consumed");
    assert_eq!(record.rows.len(), 0);
    assert!(record.claim.is_none(), "the claim dropped");
}

#[test]
fn the_both_locks_path_takes_the_binding_lock_first() {
    let home = temp_dir("lock-order");
    std::fs::create_dir_all(&home).expect("home");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    // An external thread holds the BINDING lock; the both-locks path
    // answers Busy without ever having taken a source lock first (the
    // ordering is real: the path's first acquire is the binding's).
    {
        let binding = sync.acquire_binding_lock().expect("holder");
        let err = sync
            .with_both_locks("octo/app", || Ok::<_, SyncStoreError>(0))
            .expect_err("the binding lock is held");
        match err {
            SyncStoreError::Busy(message) => {
                assert!(
                    message.contains("lock"),
                    "the reason names the lock: {message}"
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
        drop(binding);
    }
    // The free path takes both in the annotated order.
    let took = sync
        .with_both_locks("octo/app", || Ok::<_, SyncStoreError>(7))
        .expect("took");
    assert_eq!(took, 7);
    assert!(
        !sync.source_lock_path("octo/app").exists(),
        "the locks released"
    );
}

#[test]
fn the_coordination_lock_serializes_the_passes() {
    let home = temp_dir("reconcile-lock");
    std::fs::create_dir_all(&home).expect("home");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    // Replica one holds the reconciliation lock.
    let held = sync.acquire_reconcile_lock().expect("replica one");
    // Replica two answers busy - the same row range never double-works.
    let second = sync.acquire_reconcile_lock();
    assert!(second.is_err(), "the second replica waits");
    drop(held);
    assert!(
        sync.acquire_reconcile_lock().is_ok(),
        "the released lock frees"
    );
    let _ = Path::new("");
    let _ = Duration::from_secs(1);
}

#[test]
fn the_reconcile_state_round_trips() {
    let home = temp_dir("state");
    std::fs::create_dir_all(&home).expect("home");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    assert_eq!(
        sync.reconcile_state("octo/app"),
        None,
        "none before the first pass"
    );
    sync.save_reconcile_state(
        "octo/app",
        &ReconcileState {
            position: 7,
            backoff_s: 120.0,
            last_pass_s: Some(1000.0),
        },
    )
    .expect("saved");
    let state = sync.reconcile_state("octo/app").expect("state");
    assert_eq!(state.position, 7);
    assert!((state.backoff_s - 120.0).abs() < f64::EPSILON);
    assert_eq!(state.last_pass_s, Some(1000.0));
    // The zero record's shape (the record never touched: version 0,
    // generation 0).
    assert_eq!(SyncSource::zero().generation, 0);
    let binding = SyncBinding::new("octo/app", "k1", 5.0);
    sync.put_binding(&binding).expect("saved");
    assert_eq!(sync.binding("octo/app").expect("binding").credential, "k1");
    assert!(sync.remove_binding("octo/app").expect("removed"));
    assert!(sync.binding("octo/app").is_none(), "removed");
    assert!(!sync.remove_binding("octo/app").expect("removed again"));
}

#[test]
fn coalescing_commits_through_the_record() {
    let home = temp_dir("coalesce");
    std::fs::create_dir_all(&home).expect("home");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    let rows: Vec<SourceRowInput> = (0..5).map(|i| row(&format!("p{i}"))).collect();
    sync.enqueue_batch("octo/app", &rows, 1.0, None)
        .expect("rows");
    let record_before = sync.source("octo/app").expect("record");
    let debug: Vec<(String, Option<String>)> = record_before
        .rows
        .iter()
        .map(|r| (r.kind_debug(), r.head.clone()))
        .collect();
    let dropped = sync.coalesce("octo/app").expect("coalesced");
    assert_eq!(
        dropped, 4,
        "the burst collapses to the newest head, rows {debug:?}"
    );
    let record = sync.source("octo/app").expect("record");
    assert_eq!(record.rows.len(), 1);
    assert_eq!(record.rows[0].seq, 4, "the newest head survives");
    // A second coalescing drops nothing.
    assert_eq!(sync.coalesce("octo/app").expect("again"), 0);
}
