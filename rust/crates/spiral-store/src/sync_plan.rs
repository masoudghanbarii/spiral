//! spiral_store::sync_plan - the lock-free planning half of work-item
//! state reconciliation (issue #198). The factory reconciles its items
//! all the time: the ingest pass reads the daemon's records and plans the
//! spans those records become; the JSON API's per-request read folds the
//! whole store; the scheduling questions of the pipeline board (is this
//! item in a state a run can be scheduled from, and whose item is it?)
//! are answered from folded spans. None of that is a mutation - and this
//! module is the *evidence*: every planning function here takes the
//! store's read-only handle ([`TraceStoreReader`], a type with no write
//! capability at all) and returns data or an attempt-tagged
//! [`SyncPlanError`]. The mutating half - the span appends, the cursor
//! writes, the run-log mirror - lives in `spiral_store::ingest`
//! (`apply_daemon_sync`), imports this module, and is imported by nothing
//! in it: the dependency arrows all point plan-wards.
//!
//! Three pieces live here:
//!
//!   - [`SyncAttemptId`] generation - [`new_sync_attempt_id`] stamps one
//!     pass: the caller's clock (a 48-bit millisecond timestamp) over
//!     80 bits of entropy mixed from the process id, a monotonically
//!     advancing counter and the sub-millisecond nanos, so two passes in
//!     the same millisecond - this process or another - never share an
//!     id. The codec itself is pure vocabulary beside
//!     `spiral_core::sync_plan`.
//!   - [`DaemonSyncPlan`] + [`plan_daemon_sync`] - one ingest pass
//!     *planned*: cursors read through the reader, the daemon's rotated
//!     and live logs and the ledger walked, every record converted by the
//!     pure `spiral_core::ingest_daemon` folds, and the result - the
//!     spans to append and the cursor offsets to write - handed back as
//!     data. No trace file is read for dedup here (the store drops
//!     duplicates at append time, ADR-0001 D4), no lock is taken, and a
//!     writer appending to the store concurrently is simply invisible.
//!     Failures surface as [`SyncPlanError`]s; every variant carries the
//!     pass's attempt id, and an unexpected storage failure's cause is a
//!     log detail (`SyncPlanError::detail`), never user-facing text.
//!   - [`plan_eligibility`] - the fleet's owner-eligibility answer,
//!     lock-free: one bulk read of the trace store through the reader,
//!     the item spans folded by `spiral_core::sync_plan::eligibility`.
//!     The rotation's row lock (`assignment/lock`, the mutation path's
//!     flock) is not touched and need not be held; a dispatcher holding
//!     it changes nothing a planner reads.
//!
//! Pure in the planning sense - file reads only, no locks, no writes, no
//! spawning; the clock appears once, in [`new_sync_attempt_id`], the
//! generation edge itself.

use crate::journal_fault;
use crate::trace::TraceStoreReader;
use serde_json::{json, Map, Value};
use spiral_core::ingest_daemon::{daemon_line_to_span, ledger_run_to_span};
use spiral_core::span::Span;
use spiral_core::sync_plan::{eligibility, ItemEligibility, SyncAttemptId, SyncPlanError};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

// --------------------------------------------------------- cursor paths
// The ingest pass's durable positions live under `cursors/`; the names
// are the plan's vocabulary (the apply half re-exports them for its
// callers).

/// The per-file ingest cursor file under `cursors/` (ADR-0001 F3).
pub const CURSOR_FILE: &str = "daemon.json";

/// Cursor schema (issue #90). v2 maps `notify_only … closed` log lines to
/// `issue_closed` spans - spans the v1 pass could not produce. On a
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

/// Cursor key suffixes: a log's inode and the ledger's fingerprint.
const INODE: &str = ":ino";
const FINGERPRINT: &str = ":fingerprint";

// --------------------------------------------------- the attempt stamp

/// The next pass's attempt id: the millisecond clock over 80 bits of
/// entropy mixed from the process id, a process-lifetime counter (two
/// calls never collide) and the sub-millisecond nanos, hashed - two
/// passes in the same millisecond on this process *or another* never
/// share an id. The one clock edge this module has (issue #198: the pass
/// must be stampable, ADR-0001 D2 keeps the folds themselves clock-free).
pub fn new_sync_attempt_id() -> SyncAttemptId {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let (millis, nanos) = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => (elapsed.as_millis() as u64, elapsed.subsec_nanos() as u64),
        // A clock before the epoch is one number anyway; the entropy
        // half still separates the ids.
        Err(_) => (0, counter),
    };
    let mut first = DefaultHasher::new();
    counter.hash(&mut first);
    std::process::id().hash(&mut first);
    nanos.hash(&mut first);
    let low = first.finish();
    let mut second = DefaultHasher::new();
    low.hash(&mut second);
    counter.hash(&mut second);
    millis.hash(&mut second);
    let high = second.finish();
    let entropy = ((low as u128) | ((high as u128) << 64)) & ((1u128 << 80) - 1);
    SyncAttemptId::from_parts(millis, entropy)
        .expect("the clock and the entropy mask stay in range")
}

/// Any I/O failure a read hits becomes this pass's `internal` verdict:
/// the cause rides the error (the log's spelling), the attempt id rides
/// the error, and [`SyncPlanError::safe_message`] keeps both away from
/// the user-facing surfaces. The io kind rides the [`SyncPlanFailure`]
/// beside it, so the fused callers keep the exact `io::ErrorKind` the
/// pass always propagated (an `InvalidData` cursor stays an
/// `InvalidData`, a `PermissionDenied` stays a `PermissionDenied`).
fn internal_io(attempt: &SyncAttemptId, e: &io::Error) -> SyncPlanFailure {
    SyncPlanFailure::from_io(
        SyncPlanError::Internal {
            attempt: attempt.clone(),
            reason: e.to_string(),
        },
        e,
    )
}

/// An I/O failure at one known step, named for the log line.
fn internal_io_step(attempt: &SyncAttemptId, step: &str, e: &io::Error) -> SyncPlanFailure {
    SyncPlanFailure::from_io(
        SyncPlanError::Internal {
            attempt: attempt.clone(),
            reason: format!("{step}: {e}"),
        },
        e,
    )
}

/// A planned pass that could not plan (issue #198): the attempt-tagged
/// [`SyncPlanError`] - what the taxonomy surfaces read - plus the io
/// surface kind the fused pass edges preserve. `From` for `io::Error`
/// spells the error's detail (complete with the attempt id, so the
/// daemon's log line carries it) under the preserved kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPlanFailure {
    /// The attempt-tagged taxonomy error.
    pub error: SyncPlanError,
    kind: io::ErrorKind,
}

impl SyncPlanFailure {
    /// A failure whose io surface is the given kind.
    pub fn new(error: SyncPlanError, kind: io::ErrorKind) -> SyncPlanFailure {
        SyncPlanFailure { error, kind }
    }

    /// A failure from an I/O read: the kind of the read is preserved.
    pub fn from_io(error: SyncPlanError, e: &io::Error) -> SyncPlanFailure {
        SyncPlanFailure::new(error, e.kind())
    }
}

impl From<SyncPlanFailure> for io::Error {
    fn from(failure: SyncPlanFailure) -> io::Error {
        io::Error::new(failure.kind, failure.error.to_string())
    }
}

// ------------------------------------------------------- the plan type

/// One ingest pass, planned (issue #198): what the apply half will
/// append, what the cursors will become, and the counters the report
/// carries. Constructed by [`plan_daemon_sync`] - reads only - and
/// consumed by `spiral_store::ingest::apply_daemon_sync` - writes only.
/// An unapplied plan costs nothing: no trace file was touched, the
/// cursors are unread, nothing was written.
#[derive(Debug, Clone, PartialEq)]
pub struct DaemonSyncPlan {
    /// The pass's attempt id (issue #198): the plan's stamp and every
    /// error of this pass's, so a failed pass is traceable from any
    /// surface it surfaces on to the log line.
    pub attempt: SyncAttemptId,
    /// Records read: log lines that were records (blank lines are not
    /// records) plus ledger rows.
    pub read: usize,
    /// Records that could not become spans (bad JSON, no kind, no ts) -
    /// plus one per unread whole log file (the fused pass's verdict).
    pub parse_errors: usize,
    /// Corrupted items recorded in the registry (issue #334).
    pub corrupted_items: usize,
    /// The spans the apply half appends, in order. The store drops
    /// duplicates (ADR-0001 D4), so an overlap with live state is safe;
    /// the counts land in the report at apply time.
    pub spans: Vec<Span>,
    /// The cursor offsets the apply half writes (`logs/*`, `state/*`,
    /// `schema`).
    pub offsets: Map<String, Value>,
}

/// Plan one ingest pass (issue #198): the cursors through the reader,
/// the daemon's two JSONL logs and the ledger walked, every record
/// converted by the pure folds - returned as the [`DaemonSyncPlan`] the
/// apply half performs. Reads only: the trace store is touched through
/// [`TraceStoreReader`] (no `append`, no cursor writes, no lock), nothing
/// is created, and a concurrent writer appending to the store is not
/// observable from here - planning must neither fail nor stall on one.
///
/// The pass's failure taxonomy (issue #198): a cursor artifact that
/// cannot be read at all is [`SyncPlanError::Internal`]; the log-side
/// verdicts of unread or malformed records keep the fused pass's
/// counting semantics (unready counts one `parse_errors` line, the pass
/// keeps making progress) and are not errors of the pass at all - the
/// next pass retries them by design.
pub fn plan_daemon_sync(
    reader: &TraceStoreReader,
    daemon_dir: &Path,
    factory_version: &str,
    log_pass_cap: u64,
    environment: Option<&str>,
) -> Result<DaemonSyncPlan, SyncPlanFailure> {
    let attempt = new_sync_attempt_id();

    // Only a missing cursor file is an empty cursor (a fresh store);
    // every other read error is a real failure (issue #220's
    // error-differentiation pitfall), not a silent reset of positions.
    let cursors = reader
        .cursor_map(CURSOR_FILE)
        .map_err(|e| internal_io_step(&attempt, &format!("cursors/{CURSOR_FILE}"), &e))?;
    // Schema bump: a stored schema below CURSOR_SCHEMA re-reads both logs
    // from 0 once (duplicate-safe; see CURSOR_SCHEMA). The apply stamps
    // the new schema so the bump is one-shot.
    let bump = cursors.get("schema").and_then(Value::as_u64).unwrap_or(0) < CURSOR_SCHEMA;
    let cursor_of = |cursors: &Map<String, Value>, rel: &str| {
        cursors.get(rel).and_then(Value::as_u64).unwrap_or(0)
    };

    // -- the two JSONL logs: resume at the byte cursor --------------------
    let mut offsets = Map::new();
    let mut plan = DaemonSyncPlan {
        attempt: attempt.clone(),
        read: 0,
        parse_errors: 0,
        corrupted_items: 0,
        spans: Vec::new(),
        offsets: Map::new(),
    };
    let has_inodes = cursors.contains_key(&format!("{LOG_LIVE}{INODE}"));
    for (rel, mut prior) in [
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
        let ino_key = format!("{rel}{INODE}");
        let path = daemon_dir.join(rel);
        let mut file = match std::fs::File::open(&path) {
            Ok(file) => file,
            // A missing file is zero records. Restart from 0 next time:
            // re-reading is always safe, the store drops the duplicates.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                offsets.insert(rel.to_string(), json!(0));
                continue;
            }
            // Unreadable (mid-rotation, permissions): count one error and
            // keep the old cursor - the next pass retries from where the
            // previous one stopped.
            Err(e) => {
                journal_fault::report(&path, journal_fault::io_reason(&e));
                plan.parse_errors += 1;
                keep(&mut offsets, &cursors, rel);
                continue;
            }
        };
        let meta = match file.metadata() {
            Ok(meta) => meta,
            Err(e) => {
                journal_fault::report(&path, journal_fault::io_reason(&e));
                plan.parse_errors += 1;
                keep(&mut offsets, &cursors, rel);
                continue;
            }
        };
        let len = meta.len();
        // Rotation renames the live log over the rotated one, so the
        // position follows the file, not the name. A file not seen before
        // starts at 0; cursors from before inodes were kept go by name.
        if !bump {
            let seen = |name: &str| {
                cursors
                    .get(&format!("{name}{INODE}"))
                    .and_then(Value::as_u64)
                    == Some(meta.ino())
            };
            if rel == LOG_ROTATED && seen(LOG_LIVE) {
                prior = cursor_of(&cursors, LOG_LIVE);
            } else if cursors.contains_key(&ino_key) && !seen(rel)
                || rel == LOG_ROTATED && !cursors.contains_key(&ino_key) && has_inodes
            {
                prior = 0;
            }
        }
        offsets.insert(ino_key, json!(meta.ino()));
        // A file shorter than its cursor was truncated: start at 0.
        let start = if len < prior { 0 } else { prior };
        // Bound the pass's read (issue #220): at most `log_pass_cap`
        // bytes past the cursor, complete lines only.
        let (window, eof) = match read_log_window(&mut file, start, log_pass_cap) {
            Ok(pair) => pair,
            // A seek or mid-read I/O failure: one counted error, the old
            // cursor stands, the next pass retries the same window whole
            // (the store's dedup makes the overlap safe).
            Err(e) => {
                journal_fault::report(&path, journal_fault::io_reason(&e));
                plan.parse_errors += 1;
                keep(&mut offsets, &cursors, rel);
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
                // its newline - the same boundary the reads always
                // respected.
                parse_prefix = false;
                0
            }
            None => {
                // The cap cut inside one line (issue #220): the
                // oversized segment counts as one lost record and is
                // skipped wholesale - bounded memory, and the cursor
                // still moves, so the pass cannot stall on a
                // pathological log. Any remainder of that line parses as
                // one further error next pass and the following lines
                // recover.
                parse_prefix = false;
                plan.parse_errors += 1;
                window.len()
            }
        };
        if complete > 0 && parse_prefix {
            // Cut at a newline: always a UTF-8 boundary, so the lossy
            // decode only repairs bytes the daemon already wrote broken.
            let segment = String::from_utf8_lossy(&window[..complete]).into_owned();
            for line in segment.split_inclusive('\n') {
                ingest_line(&mut plan, line, factory_version, daemon_dir, environment);
            }
        }
        offsets.insert(rel.to_string(), json!(start + complete as u64));
    }

    // -- the ledger: a rewritten document, read whole when it changed ------
    let ledger_path = daemon_dir.join(LEDGER);
    let seen_key = format!("{LEDGER}{FINGERPRINT}");
    let seen = cursors.get(&seen_key).and_then(Value::as_str);
    match read_changed(&ledger_path, seen.filter(|_| !bump)) {
        // Unchanged since the pass that converted it: nothing to do.
        Ok((fingerprint, None)) => {
            offsets.insert(seen_key, json!(fingerprint));
        }
        Ok((fingerprint, Some(text))) => match serde_json::from_str::<Value>(&text) {
            Ok(doc) => {
                for row in ledger_rows(&doc) {
                    plan.read += 1;
                    if let Some(span) = ledger_run_to_span(row, factory_version, environment) {
                        plan.spans.push(span);
                    }
                }
                offsets.insert(seen_key, json!(fingerprint));
            }
            // No fingerprint kept: a broken ledger is tried again.
            Err(_) => {
                journal_fault::report(&ledger_path, journal_fault::INVALID_JSON);
                plan.parse_errors += 1;
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            journal_fault::report(&ledger_path, journal_fault::io_reason(&e));
            plan.parse_errors += 1;
        }
    }
    offsets.insert(LEDGER.to_string(), json!(0));
    offsets.insert("schema".to_string(), json!(CURSOR_SCHEMA));

    plan.offsets = offsets;
    Ok(plan)
}

/// Carry one log's position and inode over a pass that could not read it.
fn keep(offsets: &mut Map<String, Value>, cursors: &Map<String, Value>, rel: &str) {
    for key in [rel.to_string(), format!("{rel}{INODE}")] {
        if let Some(held) = cursors.get(&key) {
            offsets.insert(key, held.clone());
        }
    }
}

/// The file's fingerprint (size, modification time, inode) and, unless it
/// is still `seen`, its text. Both come from one handle, and the stat comes
/// first, so a write that lands meanwhile shows on the next pass.
fn read_changed(path: &Path, seen: Option<&str>) -> io::Result<(String, Option<String>)> {
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    let fingerprint = format!(
        "{}:{}.{}:{}",
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ino()
    );
    if seen == Some(fingerprint.as_str()) {
        return Ok((fingerprint, None));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok((fingerprint, Some(text)))
}

/// Extract work_item_id from a JSONL line (issue #334). Returns None if
/// the line is malformed or the field is missing.
fn extract_work_item_id_from_line(line: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| {
            v.get("work_item_id")
                .and_then(|id| id.as_str())
                .map(String::from)
        })
}

/// One raw log line into the plan: blank lines are padding (not
/// records), malformed records are counted and skipped (ADR-0001 F3:
/// one bad line never stops the pass).
fn ingest_line(
    plan: &mut DaemonSyncPlan,
    raw_line: &str,
    factory_version: &str,
    daemon_dir: &Path,
    environment: Option<&str>,
) {
    let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    match daemon_line_to_span(line, factory_version, environment) {
        Ok(None) => {}
        Ok(Some(span)) => {
            plan.read += 1;
            plan.spans.push(span);
        }
        Err(e) => {
            plan.read += 1;
            plan.parse_errors += 1;

            // Record corrupted item in registry (issue #334)
            use crate::corrupted;
            let item_id = format!(
                "corrupt-{}",
                hex::encode(line.bytes().take(16).collect::<Vec<_>>())
            );
            let work_item_id =
                extract_work_item_id_from_line(line).unwrap_or_else(|| "unknown".to_string());
            let reason = format!("parse error: {e}");
            let preview = if line.len() > 500 {
                Some(format!("{}...", line.chars().take(500).collect::<String>()))
            } else {
                Some(line.to_string())
            };

            if corrupted::record_corrupted_item(daemon_dir, item_id, work_item_id, reason, preview)
                .is_ok()
            {
                plan.corrupted_items += 1;
            } else {
                // Best effort: log but don't fail the pass
                eprintln!("warning: failed to record corrupted item in registry");
            }
        }
    }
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

/// Read at most `cap` bytes of one log file from byte `start` (a seek to
/// `start` first, so a resumed pass never re-allocates the consumed
/// prefix - issue #220's bounded-read pitfall). Returns the bytes read
/// and whether the end of the file was reached inside the window; a seek
/// or read I/O failure is the caller's count-one-error case.
fn read_log_window(file: &mut std::fs::File, start: u64, cap: u64) -> io::Result<(Vec<u8>, bool)> {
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

// ------------------------------------------------ the eligibility plan

/// The fleet's owner-eligibility answer (issue #198), planned the
/// lock-free way: one bulk read of the trace store through the reader -
/// no append, no cursor access, no row lock - folded item by item by the
/// pure `spiral_core::sync_plan::eligibility`. The rotation's row lock
/// (`assignment/lock`, the mutation path's flock) is not read, taken or
/// waited on here; a dispatcher holding it - even one parked forever -
/// changes nothing this answer depends on. An I/O failure of the read is
/// the pass's [`SyncPlanError::Internal`], its cause a log detail.
pub fn plan_eligibility(
    reader: &TraceStoreReader,
    attempt: SyncAttemptId,
) -> Result<Vec<ItemEligibility>, SyncPlanFailure> {
    let batch = reader
        .read_all_items()
        .map_err(|e| internal_io(&attempt, &e))?;
    let (spans_by_item, _) = batch.into_spans();
    let mut answers: Vec<ItemEligibility> = spans_by_item
        .iter()
        .map(|(item, spans)| eligibility(item, spans))
        .collect();
    answers.sort_by(|a, b| a.item.cmp(&b.item));
    Ok(answers)
}
