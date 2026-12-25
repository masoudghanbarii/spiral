//! spiral_store::ingest — file-side ingest of daemon records into the
//! trace store (ADR-0001 F3, issue #13). One pass reads
//!
//! ```text
//! <daemon_dir>/logs/daemon.jsonl.1   rotated log, oldest side first
//! <daemon_dir>/logs/daemon.jsonl     the live log
//! <daemon_dir>/state/ledger.json     run history (one JSON document)
//! ```
//!
//! and appends every converted span through [`TraceStore::append`], which
//! drops duplicates — so a whole-file re-read is safe and the pass is
//! idempotent (ADR-0001 D4). A missing file counts as zero records and is
//! not an error.
//!
//! Issue #198 splits the pass in two. The **planning** half — the record
//! reads and conversions, the cursor positions, the exact list of spans
//! the pass will append — moved to [`crate::sync_plan`]
//! ([`crate::sync_plan::plan_daemon_sync`]), where it runs against the
//! store's read-only handle and can neither fail on, nor stall behind, a
//! concurrent writer. This module is the **apply** half: the span
//! appends, the atomic cursor rewrite, the run-log mirror — every write
//! the pass makes, in functions that take a real [`TraceStore`]. The
//! public entry points are unchanged; each pass is now plan, then apply,
//! and a pass that plans but never applies has written nothing.
//!
//! Cursors: `cursors/daemon.json` holds one byte offset per file. The
//! JSONL logs are append-only, so the offset is a resume position; when a
//! file is shorter than its cursor (rotation), reading restarts at
//! offset 0 — any overlap is dropped by the store as duplicates. The
//! ledger is a rewritten JSON document, not an append-only log, so byte
//! offsets cannot resume into it: every pass re-reads the whole document
//! (its cursor stays 0, the "restart" position) and relies on the
//! duplicate drop for the rows it has seen before.
//!
//! The per-run log files (`logs/runs/`, ADR-0001 A4) are also the
//! daemon's — but the app reads them through the store, not the daemon
//! (issue #82: reads outside its own area are what trip macOS's privacy
//! prompts). Every pass therefore mirrors them with [`sync_run_logs`]: a
//! best-effort copy that can never fail the pass.
//!
//! Hardening (issue #220) is unchanged: each log read is bounded (see
//! [`LOG_PASS_CAP`]), the cursor file is written atomically (temporary
//! file, fsync, rename — a crash mid-write leaves the previous cursors
//! whole), and only a *missing* cursor file reads as an empty cursor —
//! any other read error is a real failure of the plan, never a silent
//! reset of the positions (issue #220's error-differentiation pitfall).

use crate::run_logs::RUNS;
use crate::sync_plan::{plan_daemon_sync, DaemonSyncPlan};
use crate::trace::{AppendStatus, TraceStore};
use serde_json::{Map, Value};
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub use crate::sync_plan::{CURSOR_FILE, CURSOR_SCHEMA, LOG_PASS_CAP};

/// The outcome of one ingest pass, in record counts (ADR-0001 F3). An
/// all-zero report is a healthy pass over nothing (no daemon directory /
/// no files yet).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestReport {
    /// Records read: log lines that were records (blank lines are not
    /// records) plus ledger rows.
    pub read: usize,
    /// Spans appended to the store.
    pub appended: usize,
    /// Spans the store dropped because an equal id was already there.
    pub duplicates: usize,
    /// Records that could not become spans (bad JSON, no kind, no ts).
    pub parse_errors: usize,
    /// Corrupted items recorded in the registry (issue #334).
    pub corrupted_items: usize,
}

/// Run one ingest pass. `daemon_dir` may be missing altogether — the
/// pass then sees zero records and yields an all-zero report.
pub fn ingest_daemon(
    store: &TraceStore,
    daemon_dir: &Path,
    factory_version: &str,
    environment: Option<&str>,
) -> io::Result<IngestReport> {
    ingest_daemon_capped(
        store,
        daemon_dir,
        factory_version,
        LOG_PASS_CAP,
        environment,
    )
}

/// One ingest pass with an explicit per-file byte cap on the JSONL log
/// reads (issue #220): [`ingest_daemon`] runs this with
/// [`LOG_PASS_CAP`]; tests drive a small cap to prove the bound.
///
/// Issue #198's shape: the pass **plans** against the store's lock-free
/// read-only handle and then **applies** the plan's writes. A plan error
/// — a cursor artifact that genuinely cannot be read — is the pass's
/// error; the io::Error the fused callers see spells the attempt-tagged
/// detail, so the daemon's log line and every error surface carry the
/// same attempt id. An apply error aborts before any cursor write: the
/// next pass re-reads the whole window and the store's duplicate drop
/// makes the overlap safe.
pub fn ingest_daemon_capped(
    store: &TraceStore,
    daemon_dir: &Path,
    factory_version: &str,
    log_pass_cap: u64,
    environment: Option<&str>,
) -> io::Result<IngestReport> {
    let reader = store.reader();
    match plan_daemon_sync(
        &reader,
        daemon_dir,
        factory_version,
        log_pass_cap,
        environment,
    ) {
        Ok(plan) => apply_daemon_sync(store, plan, daemon_dir),
        // The error's detail (never the safe message) is the log
        // spelling: the attempt id rides along, so a failed pass is
        // traceable from the caller's log line back — under the exact
        // io kind the pass has always propagated (a PermissionDenied
        // cursor stays PermissionDenied, an InvalidData stays InvalidData).
        Err(e) => Err(io::Error::from(e)),
    }
}

/// Perform one planned ingest pass (issue #198): the plan's spans append
/// through [`TraceStore::append`] (the store drops duplicates, ADR-0001
/// D4), the plan's cursor offsets land atomically, the run-log mirror and
/// the stage-context index finish the pass. Writes only — and the
/// reports' `read`/`parse_errors` come from the plan; the append counts
/// accrue here, where they happen.
pub fn apply_daemon_sync(
    store: &TraceStore,
    plan: DaemonSyncPlan,
    daemon_dir: &Path,
) -> io::Result<IngestReport> {
    let mut report = IngestReport {
        read: plan.read,
        parse_errors: plan.parse_errors,
        corrupted_items: plan.corrupted_items,
        ..IngestReport::default()
    };
    for span in &plan.spans {
        match store.append(span)? {
            AppendStatus::Appended => report.appended += 1,
            AppendStatus::Duplicate => report.duplicates += 1,
            // A fenced (issue #2030) superseded execution's span is
            // neither appended nor a duplicate: the ownership ledger
            // refused it. The ingest passes are span mirrors of a live
            // run's trail, so the count names it honestly.
            AppendStatus::Superseded => report.duplicates += 1,
        }
    }
    write_cursors(&cursor_path(store), &plan.offsets)?;

    // The run logs' mirror (issue #82): the app tails the store's copy,
    // never the daemon's own directory.
    sync_run_logs(store, daemon_dir);

    // The stage-context index (issue #103) is refreshed when the
    // migration's up path created it — a down-migrated store stays down.
    if crate::stage_index::present(store.home()) {
        let _ = crate::stage_index::migrate_up(store);
    }

    Ok(report)
}

/// Mirror the daemon's per-run logs into the store home (issue #82):
/// every file under `<daemon_dir>/logs/runs/` whose modification time is
/// newer than its mirror's (a missing mirror is always older) is copied
/// to `<home>/logs/runs/`, created `0700` when it does not exist yet.
/// Best-effort and silent: an unreadable daemon run or a failed copy is
/// skipped (the next pass retries it); the pass's verdict — the trace
/// spans — is unaffected, so the return is only how many copies were
/// written. A missing daemon directory copies nothing at all.
pub fn sync_run_logs(store: &TraceStore, daemon_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(daemon_dir.join(RUNS)) else {
        return 0;
    };
    let dest_dir = store.home().join(RUNS);
    let mut copied = 0usize;
    // The snapshot stamp (issue #117): after this pass's copy decision,
    // how far each mirrored log has landed — the one store-side truth
    // the dashboard and the desktop app read for the finished-run gate.
    // Only a missing stamp file reads as empty (a fresh store); any
    // other read error keeps the previous stamps untouched and skips
    // this pass's stamping (issue #220's error-differentiation pitfall):
    // writing from a blank map would silently reset the known stamps.
    let mut stamps = match crate::trace::load_cursors(&run_log_stamp_path(store)) {
        Ok(stamps) => stamps,
        Err(_) => return copied,
    };
    for entry in entries.flatten() {
        let Ok(source) = entry.metadata() else {
            continue;
        };
        if !source.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let dest = dest_dir.join(entry.file_name());
        if let Ok(held) = fs::metadata(&dest) {
            // Unwritten since the last copy: skip. A clock either side
            // cannot tell (an unreadable time): rewrite — the copies are
            // small and the app-side reader tail-reads whole lines anyway.
            if let (Ok(held_time), Ok(source_time)) = (held.modified(), source.modified()) {
                if held_time >= source_time {
                    stamps.insert(
                        name.clone(),
                        serde_json::json!({
                            "bytes": held.len(),
                            "source_bytes": source.len(),
                        }),
                    );
                    continue;
                }
            }
        }
        if mkdir_0700(&dest_dir).is_err() {
            return copied;
        }
        if fs::copy(entry.path(), &dest).is_ok() {
            copied += 1;
        }
        let held_len = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        stamps.insert(
            name,
            serde_json::json!({
                "bytes": held_len,
                "source_bytes": source.len(),
            }),
        );
    }
    // Stamp best-effort and silent, like the copies: a failed write is
    // retried next pass (the readers answer `unknown` — pending — and
    // finished runs stay gated meanwhile).
    if write_cursors(&run_log_stamp_path(store), &stamps).is_err() {
        // The cursors directory may not exist yet on a fresh store.
        let _ = fs::create_dir_all(store.home().join("cursors"));
        let _ = write_cursors(&run_log_stamp_path(store), &stamps);
    }
    copied
}

/// The snapshot stamp file (issue #117), under the store's cursors: the
/// landed bytes of every mirrored run log against its source's.
fn run_log_stamp_path(store: &TraceStore) -> PathBuf {
    store.home().join("cursors").join("run_logs.json")
}

/// Create `dir` (and its parents) as `0700` (ADR-0001 D12), leaving an
/// already-existing one's mode to its owner.
fn mkdir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

fn cursor_path(store: &TraceStore) -> PathBuf {
    store.home().join("cursors").join(CURSOR_FILE)
}

/// Write the cursor map back, owner-only (ADR-0001 D12: files 0600) and
/// atomically (issue #220's atomic-write pitfall): the bytes land in a
/// uniquely named `0600` temporary sibling, are flushed and fsynced, then
/// rename over the target — a crash mid-write leaves the previous
/// cursors whole, and no reader ever sees a truncated document.
fn write_cursors(path: &Path, offsets: &Map<String, Value>) -> io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    let doc = serde_json::to_string(&Value::Object(offsets.clone()))
        .expect("cursor serialisation is infallible");
    // Unique per call: two concurrent writers (`spiral ingest` while the
    // daemon's pass runs) must never collide on one temp name.
    static TEMP: AtomicU64 = AtomicU64::new(0);
    let mut raw = path.as_os_str().to_os_string();
    raw.push(format!(
        ".tmp{}-{}",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = PathBuf::from(raw);
    let result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(doc.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A v1 cursor (no schema, stale offsets) must not block the bump on
    /// issue #90: one pass re-reads the log from 0, appends both the plain
    /// and the `issue_closed` span, and the second pass is all duplicates.
    #[test]
    fn schema_bump_re_reads_and_appends_issue_closed() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let home = std::env::temp_dir().join(format!("spiral-ingest-{}", stamp));
        let daemon_dir = std::env::temp_dir().join(format!("spiral-daemon-{}", stamp));
        let logs = daemon_dir.join("logs");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&logs).expect("logs");
        let line = "{\"ts\":\"2026-12-12T21:06:24+00:00\",\"kind\":\"notify_only\",\
                    \"repo\":\"o/r\",\"issue\":50,\"action\":\"closed\"}\n";
        std::fs::write(logs.join("daemon.jsonl"), line).expect("log");

        let store = TraceStore::open(PathBuf::from(&home).join("store")).expect("store");
        // Simulate the pre-#90 world: schema absent, live file consumed.
        std::fs::create_dir_all(home.join("cursors")).expect("cursors");
        let len = logs.join("daemon.jsonl").metadata().unwrap().len();
        std::fs::write(
            home.join("cursors").join(CURSOR_FILE),
            format!("{{\"schema\":1,\"logs/daemon.jsonl\":{}}}", len),
        )
        .expect("cursor");

        let first = ingest_daemon(&store, &daemon_dir, "test", None).expect("first pass");
        assert_eq!(first.read, 1, "bump must re-read from 0");
        assert_eq!(first.appended, 1, "the issue_closed span appends");
        assert_eq!(first.parse_errors, 0);

        let second = ingest_daemon(&store, &daemon_dir, "test", None).expect("second pass");
        assert_eq!(second.read, 0, "cursor consumed after the bump pass");
        assert_eq!(second.appended, 0, "idempotent");

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&daemon_dir);
    }
}
