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
//!
//! Hardening (issue #220): each log read is bounded — a pass reads at
//! most [`LOG_PASS_CAP`] bytes past its cursor and consumes complete
//! lines only, so a runaway daemon log can never exhaust the pass's
//! memory (a single line bigger than the cap is skipped as one lost
//! record, and the pass keeps making progress); the cursor file is
//! written atomically (temporary file, fsync, rename — a crash
//! mid-write leaves the previous cursors whole); and only a *missing*
//! cursor file reads as an empty cursor — any other read error is
//! propagated instead of silently resetting the positions.

use crate::run_logs::RUNS;
use crate::trace::{AppendStatus, TraceStore};
use serde_json::{json, Map, Value};
use spiral_core::ingest_daemon::{daemon_line_to_span, ledger_run_to_span};
use spiral_core::span::Span;
use std::fs;
use std::io::{self, Read};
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

/// The most bytes one pass reads past its cursor from one daemon JSONL
/// file (issue #220's bounded-read pitfall): the live log grows forever
/// and the agents' output rides inside it, so a read-to-end from a stale
/// cursor could allocate unboundedly. A pass consumes complete lines up
/// to this cap; the rest waits for the next pass (the store's duplicate
/// drop makes any harmless overlap safe).
pub const LOG_PASS_CAP: u64 = 32 * 1024 * 1024;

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
}

/// Run one ingest pass. `daemon_dir` may be missing altogether — the
/// pass then sees zero records and yields an all-zero report.
pub fn ingest_daemon(
    store: &TraceStore,
    daemon_dir: &Path,
    factory_version: &str,
) -> io::Result<IngestReport> {
    ingest_daemon_capped(store, daemon_dir, factory_version, LOG_PASS_CAP)
}

/// One ingest pass with an explicit per-file byte cap on the JSONL log
/// reads (issue #220): [`ingest_daemon`] runs this with
/// [`LOG_PASS_CAP`]; tests drive a small cap to prove the bound.
pub fn ingest_daemon_capped(
    store: &TraceStore,
    daemon_dir: &Path,
    factory_version: &str,
    log_pass_cap: u64,
) -> io::Result<IngestReport> {
    let mut report = IngestReport::default();
    // Only a missing cursor file is an empty cursor (a fresh store);
    // every other read error is surfaced instead of resetting the
    // positions (issue #220's error-differentiation pitfall).
    let cursors = load_cursors(&cursor_path(store))?;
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
        let mut file = match fs::File::open(&path) {
            Ok(file) => file,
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
        let len = match file.metadata() {
            Ok(len) => len.len(),
            Err(_) => {
                report.parse_errors += 1;
                offsets.insert(rel.to_string(), json!(prior));
                continue;
            }
        };
        let start = if len < prior { 0 } else { prior };
        // Bound the pass's read (issue #220): at most `log_pass_cap`
        // bytes past the cursor, complete lines only.
        let (window, eof) = match read_log_window(&mut file, start, log_pass_cap) {
            Ok(pair) => pair,
            // A seek or mid-read I/O failure: one counted error, the old
            // cursor stands, the next pass retries the same window whole
            // (the store's dedup makes the overlap safe).
            Err(_) => {
                report.parse_errors += 1;
                offsets.insert(rel.to_string(), json!(prior));
                continue;
            }
        };
        // Where the window's complete lines end, and whether that prefix
        // carries lines to parse at all.
        let mut parse_prefix = true;
        let complete = match window.iter().rposition(|&byte| byte == b'\n') {
            Some(last) => last + 1,
            None if eof => {
                // The window ends with one open, partial line: it is
                // left for a later pass once the writer closes it with
                // its newline — the same boundary the reads always
                // respected.
                parse_prefix = false;
                0
            }
            None => {
                // The cap cut inside one line (issue #220): the
                // oversized segment counts as one lost record and is
                // skipped wholesale — bounded memory, and the cursor
                // still moves, so the pass cannot stall on a
                // pathological log. Any remainder of that line parses as
                // one further error next pass and the following lines
                // recover.
                parse_prefix = false;
                report.parse_errors += 1;
                window.len()
            }
        };
        if complete > 0 && parse_prefix {
            // Cut at a newline: always a UTF-8 boundary, so the lossy
            // decode only repairs bytes the daemon already wrote broken.
            let segment = String::from_utf8_lossy(&window[..complete]).into_owned();
            for line in segment.split_inclusive('\n') {
                ingest_line(&mut report, store, line, factory_version)?;
            }
        }
        offsets.insert(rel.to_string(), json!(start + complete as u64));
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
    // Only a missing stamp file reads as empty (a fresh store); any
    // other read error keeps the previous stamps untouched and skips
    // this pass's stamping (issue #220's error-differentiation pitfall):
    // writing from a blank map would silently reset the known stamps.
    let mut stamps = match load_cursors(&run_log_stamp_path(store)) {
        Ok(stamps) => stamps,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Map::new(),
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
/// one bad line never stops the pass).
fn ingest_line(
    report: &mut IngestReport,
    store: &TraceStore,
    raw_line: &str,
    factory_version: &str,
) -> io::Result<()> {
    let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    match daemon_line_to_span(line, factory_version) {
        Ok(None) => {}
        Ok(Some(span)) => {
            report.read += 1;
            append_span(report, store, &span)?;
        }
        Err(_) => {
            report.read += 1;
            report.parse_errors += 1;
        }
    }
    Ok(())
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

/// Read at most `cap` bytes of one log file from byte `start` (a seek to
/// `start` first, so a resumed pass never re-allocates the consumed
/// prefix — issue #220's bounded-read pitfall). Returns the bytes read
/// and whether the end of the file was reached inside the window; a seek
/// or read I/O failure is the caller's count-one-error case.
fn read_log_window(file: &mut fs::File, start: u64, cap: u64) -> io::Result<(Vec<u8>, bool)> {
    use std::io::Seek;
    if start > 0 {
        let landed = file.seek(io::SeekFrom::Start(start))?;
        if landed != start {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("seek landed at {} of {}", landed, start),
            ));
        }
    }
    let mut window: Vec<u8> = Vec::with_capacity(cap.min(64 * 1024) as usize);
    let mut chunk = [0u8; 8192];
    let mut eof = false;
    while (window.len() as u64) < cap {
        let want = ((cap - window.len() as u64) as usize).min(chunk.len());
        match file.read(&mut chunk[..want]) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => window.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok((window, eof))
}

/// The cursor map from `path`, differentiating the read outcomes
/// (issue #220's error-differentiation pitfall): a missing file is an
/// empty cursor — the one reset condition; any other I/O error
/// (permission denied, a failing device) is propagated so the caller
/// never mistakes a genuine fault for a fresh store; and a malformed
/// document is an `InvalidData` error, never a silent blanking.
fn load_cursors(path: &Path) -> io::Result<Map<String, Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => Ok(value.as_object().cloned().unwrap_or_default()),
        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string())),
    }
}

/// Write the cursor map back, owner-only (ADR-0001 D12: files 0600) and
/// atomically (issue #220's atomic-write pitfall): the bytes land in a
/// uniquely named `0600` temporary sibling, are flushed and fsynced, then
/// rename over the target — a crash mid-write leaves the previous
/// cursors whole, and no reader ever sees a truncated document.
fn write_cursors(path: &Path, offsets: &Map<String, Value>) -> io::Result<()> {
    use std::io::Write;
    use std::path::PathBuf;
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
