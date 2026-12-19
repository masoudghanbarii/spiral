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
//! not an error. The conversion itself is pure and lives in
//! `spiral_core::ingest_daemon`; this module only does file I/O, cursors
//! and counting (ADR-0001 D2).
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
//! prompts). Every pass therefore mirrors them with
//! [`sync_run_logs`]: a best-effort copy that can never fail the pass.

use crate::corrupted::{self, CorruptedItem};
use crate::run_logs::RUNS;
use crate::trace::{AppendStatus, TraceStore};
use serde_json::{json, Map, Value};
use spiral_core::ingest_daemon::{daemon_line_to_span, ledger_run_to_span};
use spiral_core::span::Span;
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// The per-file ingest cursor file under `cursors/` (ADR-0001 F3).
pub const CURSOR_FILE: &str = "daemon.json";

/// Cursor schema (issue #90). v2 maps `notify_only … closed` log lines to
/// `issue_closed` spans — spans the v1 pass could not produce. On a
/// schema mismatch the offsets reset to 0 and the logs are re-read once:
/// re-reading is duplicate-safe (span ids derive from the record bytes,
/// and the v2 id for a closed line differs from the v1 id), so the bump
/// costs one pass of `duplicates` and heals the store retroactively.
pub const CURSOR_SCHEMA: u64 = 2;

/// Relative daemon-dir paths, in read order (rotated file first).
const LOG_ROTATED: &str = "logs/daemon.jsonl.1";
const LOG_LIVE: &str = "logs/daemon.jsonl";
const LEDGER: &str = "state/ledger.json";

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
) -> io::Result<IngestReport> {
    let mut report = IngestReport::default();
    let cursors = load_cursors(&cursor_path(store));
    // Schema bump: a stored schema below CURSOR_SCHEMA re-reads both logs
    // from 0 once (duplicate-safe; see CURSOR_SCHEMA). Writes stamp the
    // new schema so the bump is one-shot.
    let bump = cursor_of(&cursors, "schema") < CURSOR_SCHEMA;

    // -- the two JSONL logs: resume at the byte cursor --------------------
    let mut offsets = Map::new();
    for (rel, prior) in [
        (
            LOG_ROTATED,
            if bump {
                0
            } else {
                cursor_of(&cursors, LOG_ROTATED)
            },
        ),
        (
            LOG_LIVE,
            if bump {
                0
            } else {
                cursor_of(&cursors, LOG_LIVE)
            },
        ),
    ] {
        let path = daemon_dir.join(rel);
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            // A missing file is zero records. Restart from 0 next time:
            // re-reading is always safe, the store drops the duplicates.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                offsets.insert(rel.to_string(), json!(0));
                continue;
            }
            // Unreadable (mid-rotation, permissions): count one error and
            // keep the old cursor — the next pass retries from where the
            // previous one stopped.
            Err(_) => {
                report.parse_errors += 1;
                offsets.insert(rel.to_string(), json!(prior));
                continue;
            }
        };
        // Rotation: a file shorter than its cursor (re)starts reading at 0.
        let start = if (content.len() as u64) < prior {
            0
        } else {
            prior
        };
        // Guard the resume boundary (must be a char boundary after a
        // '\n'); a bogus cursor falls back to the whole file, which the
        // store's dedup makes safe.
        let tail = content.get(start as usize..).unwrap_or(&content);
        let mut consumed = 0usize;
        for line in tail.split_inclusive('\n') {
            if !line.ends_with('\n') {
                // The last line is still being written; it is read on a
                // later pass once it has its newline.
                break;
            }
            consumed += line.len();
            ingest_line(&mut report, store, line, factory_version, daemon_dir)?;
        }
        offsets.insert(rel.to_string(), json!(start + consumed as u64));
    }

    // -- the ledger: a rewritten document, re-read whole every pass -------
    let ledger_path = daemon_dir.join(LEDGER);
    let doc: Value = match fs::read_to_string(&ledger_path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            offsets.insert(LEDGER.to_string(), json!(0));
            Value::Null
        }
        Err(_) => {
            report.parse_errors += 1;
            offsets.insert(LEDGER.to_string(), json!(0));
            Value::Null
        }
        Ok(text) => match serde_json::from_str(&text) {
            Ok(doc) => doc,
            Err(_) => {
                report.parse_errors += 1;
                offsets.insert(LEDGER.to_string(), json!(0));
                Value::Null
            }
        },
    };
    for row in ledger_rows(&doc) {
        report.read += 1;
        if let Some(span) = ledger_run_to_span(row, factory_version) {
            append_span(&mut report, store, &span)?;
        }
    }
    offsets.insert(LEDGER.to_string(), json!(0));
    offsets.insert("schema".to_string(), json!(CURSOR_SCHEMA));

    write_cursors(&cursor_path(store), &offsets)?;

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
    let mut stamps = load_cursors(&run_log_stamp_path(store));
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
fn run_log_stamp_path(store: &TraceStore) -> std::path::PathBuf {
    store.home().join("cursors").join("run_logs.json")
}

/// Create `dir` (and its parents) as `0700` (ADR-0001 D12), leaving an
/// already-existing one's mode to its owner.
fn mkdir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Which array holds the run rows: a bare array document, or an object's
/// `runs` key; anything else (a deliveries-only legacy ledger) has none.
fn ledger_rows(doc: &Value) -> Vec<&Value> {
    match doc {
        Value::Array(rows) => rows.iter().collect(),
        doc => doc
            .get("runs")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().collect())
            .unwrap_or_default(),
    }
}

/// One raw log line into the report: blank lines are padding (not
/// records), malformed records are counted and skipped (ADR-0001 F3:
/// one bad line never stops the pass). Corrupted records are also recorded
/// in the corrupted-items registry (issue #334).
fn ingest_line(
    report: &mut IngestReport,
    store: &TraceStore,
    raw_line: &str,
    factory_version: &str,
    daemon_dir: &Path,
) -> io::Result<()> {
    let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    match daemon_line_to_span(line, factory_version) {
        Ok(None) => {}
        Ok(Some(span)) => {
            report.read += 1;
            append_span(report, store, &span)?;
        }
        Err(e) => {
            report.read += 1;
            report.parse_errors += 1;
            
            // Record corrupted item in registry (issue #334)
            let item_id = format!("corrupt-{}", hex::encode(&line.bytes().take(16).collect::<Vec<_>>()));
            let work_item_id = extract_work_item_id_from_line(line).unwrap_or_else(|| "unknown".to_string());
            let reason = format!("parse error: {e}");
            let preview = if line.len() > 500 {
                Some(format!("{}...", &line.chars().take(500).collect::<String>()))
            } else {
                Some(line.to_string())
            };
            
            if let Err(_) = corrupted::record_corrupted_item(
                daemon_dir,
                item_id,
                work_item_id,
                reason,
                preview,
            ) {
                // Best effort: log but don't fail the pass
                eprintln!("warning: failed to record corrupted item in registry");
            }
            report.corrupted_items += 1;
        }
    }
    Ok(())
}

/// Attempt to extract a work-item ID from a malformed line (best effort).
fn extract_work_item_id_from_line(line: &str) -> Option<String> {
    // Try to parse as JSON and look for common work-item fields
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
        if let Some(obj) = value.as_object() {
            // Look for common work-item ID fields
            for field in &["item", "work_item", "workItem", "id", "issue"] {
                if let Some(val) = obj.get(field) {
                    if let Some(s) = val.as_str() {
                        return Some(s.to_string());
                    }
                }
            }
        }
    }
    None
}

fn append_span(report: &mut IngestReport, store: &TraceStore, span: &Span) -> io::Result<()> {
    match store.append(span)? {
        AppendStatus::Appended => report.appended += 1,
        AppendStatus::Duplicate => report.duplicates += 1,
    }
    Ok(())
}

fn cursor_path(store: &TraceStore) -> std::path::PathBuf {
    store.home().join("cursors").join(CURSOR_FILE)
}

/// The stored offset for `rel`, or 0.
fn cursor_of(cursors: &Map<String, Value>, rel: &str) -> u64 {
    cursors.get(rel).and_then(Value::as_u64).unwrap_or(0)
}

/// The cursor file as a map, or an empty map when it is missing or
/// malformed — a broken cursor never blocks ingest (ADR-0001 D4: readers
/// never fail on one file they could still use).
fn load_cursors(path: &Path) -> Map<String, Value> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return Map::new(),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => value.as_object().cloned().unwrap_or_default(),
        Err(_) => Map::new(),
    }
}

/// Write the cursor map back, owner-only (ADR-0001 D12: files 0600).
fn write_cursors(path: &Path, offsets: &Map<String, Value>) -> io::Result<()> {
    use std::io::Write;
    let doc = serde_json::to_string(&Value::Object(offsets.clone()))
        .expect("cursor serialisation is infallible");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(doc.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    /// A v1 cursor (no schema, stale offsets) must not block the bump on
    /// issue #90: one pass re-reads the log from 0, appends both the plain
    /// and the `issue_closed` span, and the second pass is all duplicates.
    #[test]
    fn schema_bump_re_reads_and_appends_issue_closed() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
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

        let first = ingest_daemon(&store, &daemon_dir, "test").expect("first pass");
        assert_eq!(first.read, 1, "bump must re-read from 0");
        assert_eq!(first.appended, 1, "the issue_closed span appends");
        assert_eq!(first.parse_errors, 0);

        let second = ingest_daemon(&store, &daemon_dir, "test").expect("second pass");
        assert_eq!(second.read, 0, "cursor consumed after the bump pass");
        assert_eq!(second.appended, 0, "idempotent");
    }
}
