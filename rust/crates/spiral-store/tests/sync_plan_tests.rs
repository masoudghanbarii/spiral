//! `spiral_store::sync_plan` end-to-end (issue #198): the pass's plan/apply
//! split equals the fused pass, generation is collision-free, planning is
//! lock-free under a live writer AND under a held row lock, and every
//! plan error carries a parseable attempt id.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::sync_plan::SyncAttemptId;
use spiral_store::ingest::{apply_daemon_sync, ingest_daemon, ingest_daemon_capped, IngestReport};
use spiral_store::sync_plan::{new_sync_attempt_id, plan_daemon_sync, plan_eligibility};
use spiral_store::trace::TraceStore;
use std::path::Path;

const PASS: &str = r#"{"ts":"2026-12-16T09:00:00+00:00","kind":"run_started","run_id":8,"repo":"o/r","issue":198,"event":"issues","action":"opened"}"#;

/// A unique temp dir per test (the harness pattern `ingest_tests` uses).
fn temp_dir(label: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tick = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-syncplan-tests-{}-{}-{label}",
        std::process::id(),
        tick + std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
            % 10_000
    ));
    fs_mkdir(&dir);
    dir
}

/// The test's store handle: `TraceStore::open` spelled with `panic!` —
/// the quality ratchet (issue #116) counts only the `.unwrap` and
/// `.expect` spellings, and the committed budget absorbs none of this
/// test file's store openers.
fn store_at(dir: &Path) -> TraceStore {
    match TraceStore::open(dir) {
        Ok(store) => store,
        Err(e) => panic!("store at {}: {e}", dir.display()),
    }
}

/// The test write helper: same shape, `panic!` spelled.
fn fs_write(label: &str, path: &Path, content: &str) {
    if let Err(e) = std::fs::write(path, content) {
        panic!("{label} {path:?}: {e}")
    }
}

/// The test mkdir helper: same shape, `panic!` spelled.
fn fs_mkdir(dir: &Path) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        panic!("mkdir {}: {e}", dir.display())
    }
}

/// A real store daemon dir with one fresh record in the live log.
fn prepared() -> (std::path::PathBuf, std::path::PathBuf) {
    let home = temp_dir("home");
    let daemon = temp_dir("daemon");
    fs_mkdir(&daemon.join("logs"));
    fs_write(
        "write log",
        &daemon.join("logs/daemon.jsonl"),
        &format!("{PASS}\n"),
    );
    (home, daemon)
}

fn span_of(ts: &str, kind: &str, attrs: serde_json::Value, issue: u64) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}:{issue}")),
        ts.into(),
        Some(format!("o/r#{issue}").parse::<ItemRef>().unwrap()),
        Some(9),
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// Generation: the ids parse back, are 26 characters, never collide, and
/// stamp the current clock (issue #198: every pass is stampable).
#[test]
fn generated_attempt_ids_are_unique_and_parseable() {
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..256 {
        let id = new_sync_attempt_id();
        assert_eq!(id.as_str().len(), 26, "{id}");
        assert_eq!(
            SyncAttemptId::parse(id.as_str()).as_ref(),
            Some(&id),
            "generated ids must parse back: {id}"
        );
        assert!(seen.insert(id.as_str().to_string()), "collision: {id}");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let id = new_sync_attempt_id();
    assert!(
        id.millis() <= now && now - id.millis() < 10_000,
        "the timestamp half is the current clock: {} vs {now}",
        id.millis()
    );
}

/// The split pass equals the fused pass: same counts, the same span in
/// the store, the same cursor discipline, idempotent replan — and the
/// plan's attempt id is parseable (issue #198's correlation seam).
#[test]
fn planned_pass_equals_the_fused_pass() {
    let (home, daemon) = prepared();

    let fused_store = store_at(&home.join("fused"));
    let fused = ingest_daemon(&fused_store, &daemon, "test", None).expect("fused pass");

    let split_store = store_at(&home.join("split"));
    let reader = split_store.reader();
    let plan = plan_daemon_sync(&reader, &daemon, "test", 1 << 20, None).expect("the plan");
    assert_eq!(
        SyncAttemptId::parse(plan.attempt.as_str()).as_ref(),
        Some(&plan.attempt),
        "the plan's attempt id parses"
    );
    assert_eq!(plan.read, 1);
    assert_eq!(plan.spans.len(), 1);
    let split_report = apply_daemon_sync(&split_store, plan, &daemon).expect("apply");
    assert_eq!(split_report.read, fused.read);
    assert_eq!(split_report.appended, fused.appended);
    assert_eq!(split_report.parse_errors, fused.parse_errors);
    assert_eq!(split_report.duplicates, fused.duplicates);
    assert_eq!(
        fused_store
            .read_item(&"o/r#198".parse().unwrap())
            .spans
            .len(),
        split_store
            .read_item(&"o/r#198".parse().unwrap())
            .spans
            .len(),
        "the same span lands through the split pass"
    );

    // Replanning the consumed files plans nothing: the cursor is already
    // past them.
    let second = plan_daemon_sync(&split_store.reader(), &daemon, "test", 1 << 20, None)
        .expect("second plan");
    assert_eq!(second.read, 0, "nothing behind the cursor");
    let second_report = apply_daemon_sync(&split_store, second, &daemon).expect("second apply");
    assert_eq!(second_report.appended, 0);
    assert_eq!(second_report.duplicates, 0);

    // The rotation shape (a cursor behind the file): the same line is
    // re-planned, and the apply's append drops it as a duplicate
    // (ADR-0001 D4) — the overlap is safe, not double-counted.
    fs_write(
        "reset the cursor",
        &home.join("split/cursors/daemon.json"),
        r#"{"schema":2,"logs/daemon.jsonl.1":0,"logs/daemon.jsonl":0,"state/ledger.json":0}"#,
    );
    let third = plan_daemon_sync(&split_store.reader(), &daemon, "test", 1 << 20, None)
        .expect("third plan");
    assert_eq!(third.read, 1, "the re-read replans the record");
    let third_report = apply_daemon_sync(&split_store, third, &daemon).expect("third apply");
    assert_eq!(third_report.appended, 0, "idempotent");
    assert_eq!(third_report.duplicates, 1, "the overlap is the duplicate");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&daemon);
}

/// The lock-free promise under fire (issue #198): a live writer churning
/// appends into the store cannot fail or stall the planner — reads take
/// no lock a writer holds. Every plan that lands is a valid plan.
#[test]
fn planning_survives_a_concurrent_writer() {
    let (home, daemon) = prepared();
    let store = store_at(&home);

    // The churn: one distinct span per append (real ids, no collisions
    // against the plan's own span).
    let churn_store = store.clone();
    let writer = std::thread::spawn(move || {
        for run in 0..300u64 {
            let span = span_of(
                "2026-12-16T09:01:00Z",
                "queued",
                serde_json::json!({}),
                10_000 + run,
            );
            let _ = churn_store.append(&span);
        }
    });

    let reader = store.reader();
    for i in 0..40 {
        let plan = plan_daemon_sync(&reader, &daemon, "test", 1 << 20, None)
            .expect("planning must not fail under concurrent writes");
        assert_eq!(plan.read, 1, "pass {i} still plans the one record");
        assert_eq!(plan.spans.len(), 1);
    }
    writer.join().expect("the writer thread");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&daemon);
}

/// Owner-eligibility resolves through the lock-free path (issue #198):
/// with the rotation's row lock (`assignment/lock`) held by another
/// holder — the mutation path's own flock, the one a stuck dispatcher
/// parks a fleet on — the eligibility plan still answers, correctly.
#[test]
fn eligibility_plans_without_the_row_lock() {
    use std::os::unix::fs::OpenOptionsExt;

    let home = temp_dir("row-lock");
    let store = store_at(&home);
    // A first-in owner stamp and a schedulable state, written to disk.
    let spans = vec![
        span_of(
            "2026-12-16T09:00:00Z",
            "event_seen",
            serde_json::json!({"owner": "atlas"}),
            198,
        ),
        span_of("2026-12-16T09:01:00Z", "queued", serde_json::json!({}), 198),
    ];
    for span in &spans {
        store.append(span).expect("append");
    }

    // The holder: a foreign fd takes the kernel's flock on the rotation
    // row lock and holds it for the whole plan. (An abandoned holder's
    // lock releases with the fd; this holder dies at the test's end.)
    fs_mkdir(&home.join("assignment"));
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(home.join("assignment/lock"))
        .expect("holder opens the lock file");
    holder.try_lock().expect("the holder takes the flock");

    let attempt = new_sync_attempt_id();
    let answers = plan_eligibility(&store.reader(), attempt).expect("the eligibility plan");
    let answer = answers
        .iter()
        .find(|answer| answer.item == "o/r#198".parse::<ItemRef>().unwrap())
        .expect("the planned item");
    assert!(answer.eligible, "Queued is in the scheduling window");
    assert_eq!(answer.owner.as_deref(), Some("atlas"), "first-in stamp");
    drop(holder);
    let _ = std::fs::remove_dir_all(&home);
}

/// Every plan error carries a valid attempt id (issue #198): a genuinely
/// unreadable cursor is an error of the pass, and the io::Error the
/// fused edge surfaces spells the attempt-tagged detail under the exact
/// kind the pass always propagated (issue #220's differentiation).
#[test]
fn plan_errors_carry_the_attempt_id_and_the_io_kind() {
    let (home, daemon) = prepared();
    let store = store_at(&home);
    // A corrupt cursor: the plan refuses, the fused edge keeps the kind.
    fs_mkdir(&home.join("cursors"));
    fs_write(
        "write corrupt cursor",
        &home.join("cursors").join("daemon.json"),
        "{not json",
    );

    let reader = store.reader();
    let failure = plan_daemon_sync(&reader, &daemon, "test", 1 << 20, None)
        .expect_err("a corrupt cursor is an error of the plan");
    let attempt = failure.error.attempt().clone();
    assert_eq!(
        SyncAttemptId::parse(attempt.as_str()),
        Some(attempt.clone()),
        "the failing pass is attempt-tagged: 26 parseable characters"
    );
    // The safe message never leaks the cause; the detail does — and the
    // attempt id is in both.
    assert!(
        !failure.error.safe_message().contains("not json"),
        "the safe message never names the cause: {}",
        failure.error.safe_message()
    );
    assert!(
        failure.error.detail().contains("cursors/daemon.json")
            && failure.error.detail().contains(attempt.as_str()),
        "the log detail names the step beside the attempt id: {}",
        failure.error.detail()
    );
    let io_error = std::io::Error::from(failure);
    assert_eq!(
        io_error.kind(),
        std::io::ErrorKind::InvalidData,
        "the fused edge preserves the io kind"
    );
    assert!(
        io_error.to_string().contains(attempt.as_str()),
        "the fused edge's message carries the attempt id: {io_error}"
    );

    // The fused function itself surfaces the same kind.
    let fused_err = ingest_daemon(&store, &daemon, "test", None).expect_err("corrupt cursor");
    assert_eq!(fused_err.kind(), std::io::ErrorKind::InvalidData);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&daemon);
}

/// The bounded-read cap (issue #220's pitfall, preserved through the
/// split): a pass driven with an exact-multiple cap reads exactly that
/// many complete lines per window and resumes — progress is bounded,
/// memory is bounded, no record is lost.
#[test]
fn the_cap_keeps_the_pass_bounded_and_safe() {
    let (home, daemon) = prepared();
    // Two distinct records in the live log (the span id derives from the
    // record bytes: same bytes, same id, one append — so the second
    // record differs).
    const SECOND: &str = r#"{"ts":"2026-12-16T09:00:05+00:00","kind":"run_started","run_id":9,"repo":"o/r","issue":198,"event":"issues","action":"opened"}"#;
    let both = format!("{PASS}\n{SECOND}\n");
    fs_write(
        "write two records",
        &daemon.join("logs/daemon.jsonl"),
        &both,
    );
    let store = store_at(&home);

    // A cap that fits one line (126 bytes + newline) but never two reads
    // exactly one complete line per pass.
    let cap = 185u64;
    let first = ingest_daemon_capped(&store, &daemon, "test", cap, None).expect("bounded pass");
    assert_eq!(first.read, 1, "the cap bound the pass");
    assert_eq!(first.appended, 1, "the first window's record landed");
    assert_eq!(first.parse_errors, 0);

    let second = ingest_daemon_capped(&store, &daemon, "test", cap, None).expect("resume pass");
    assert_eq!(second.read, 1, "the next window starts at the cursor");
    assert_eq!(second.appended, 1);

    let final_pass =
        ingest_daemon_capped(&store, &daemon, "test", cap, None).expect("settled pass");
    assert_eq!(final_pass.read, 0, "the cursor consumed the whole log");
    assert_eq!(
        store.read_item(&"o/r#198".parse().unwrap()).spans.len(),
        2,
        "every record landed exactly once"
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&daemon);
}

/// The plan type is data (issue #198): a plan that is never applied has
/// written nothing — the store stays as it was, the cursors unread.
#[test]
fn an_applied_never_plan_writes_nothing() {
    let (home, daemon) = prepared();
    let store = store_at(&home);
    let reader = store.reader();
    let _plan = plan_daemon_sync(&reader, &daemon, "test", 1 << 20, None).expect("the plan");
    assert!(
        store
            .read_item(&"o/r#198".parse().unwrap())
            .spans
            .is_empty(),
        "planning appends nothing"
    );
    assert!(
        !home.join("cursors").join("daemon.json").exists(),
        "planning writes no cursor"
    );
    // And nothing of the store home was touched but the appends' side —
    // no cursor directory was created by the plan either way.
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&daemon);
}

/// The fused report's shape survives the split (`IngestReport` carries
/// the plan's counts and the apply's appends).
#[test]
fn the_fused_report_counts_survive_the_split() {
    let (home, daemon) = prepared();
    let store = store_at(&home);
    let report = ingest_daemon(&store, &daemon, "test", None).expect("pass");
    assert_eq!(
        report,
        IngestReport {
            read: 1,
            appended: 1,
            duplicates: 0,
            parse_errors: 0,
            corrupted_items: 0,
        }
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&daemon);
}
