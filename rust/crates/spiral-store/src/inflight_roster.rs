//! spiral_store::inflight_roster - the file side of restart reconciliation
//! (issue #841): the durable dispatch roster journal, per-call kill/liveness
//! metadata, the drained-span journal for pause/backpressure windows, the
//! admission fence, and the bounded startup reconciliation pass.
//!
//! On-disk layout and binding contract are documented on
//! [`spiral_core::inflight_reconcile`]. All files are `0600` under `0700`
//! directories; rewrites use atomic temp-file + rename, appends flush to
//! disk with `sync_data` before the child is spawned.
//!
//! Nothing here ever pairs by task name, path or time window, and nothing
//! ever reads transcript text as a task identity.

use crate::trace::TraceStore;
use serde::{Deserialize, Serialize};
use spiral_core::inflight_reconcile::{
    self as core_rec, assignment_unknown_span, evaluate_entry, non_delivery_span,
    parse_roster_line, restart_stopped_span, resumed_span, Decision, MetaRead, RosterEntry,
    RosterLine, RosterRecord, RosterSettlement, DRAINED_SPANS_REL_PATH, FENCE_REL_PATH,
    MAX_RECORD_BYTES, MAX_TOTAL_READ_BYTES, ROSTER_META_REL_DIR, ROSTER_REL_PATH, ROSTER_SCHEMA,
};
use spiral_core::lifecycle::iso;
use spiral_core::span::{parse_line, span_id, to_line, ItemRef, Span};
use spiral_core::state::{fold, ItemState};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// The roster journal path under `home`.
pub fn roster_path(home: &Path) -> PathBuf {
    home.join(ROSTER_REL_PATH)
}

/// The assignment metadata directory under `home`.
pub fn meta_dir(home: &Path) -> PathBuf {
    home.join(ROSTER_META_REL_DIR)
}

/// Metadata file for one exact `call_id` (hashed filename — no path traversal).
pub fn meta_path(home: &Path, call_id: &str) -> PathBuf {
    let name = span_id("roster-meta", call_id);
    meta_dir(home).join(format!("{name}.json"))
}

/// Durable drained-span journal path under `home`.
pub fn drained_path(home: &Path) -> PathBuf {
    home.join(DRAINED_SPANS_REL_PATH)
}

/// Persisted admission fence path under `home`.
pub fn fence_path(home: &Path) -> PathBuf {
    home.join(FENCE_REL_PATH)
}

/// Ownership id of this Spiral home: roster records stamped with this owner
/// belong to this instance's home; records from another home are foreign.
pub fn owner_id_for_home(home: &Path) -> String {
    let canonical = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    core_rec::owner_id_for_home_key(&canonical.to_string_lossy())
}

fn ensure_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn append_json_line(path: &Path, line: &str) -> io::Result<()> {
    ensure_parent(path)?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_data()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    ensure_parent(path)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Append one dispatch roster record durably before the child spawns.
pub fn append_roster_record(home: &Path, record: &RosterRecord) -> io::Result<()> {
    record
        .validate_binding()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let line = serde_json::to_string(record)?;
    if line.len() > MAX_RECORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "roster record exceeds MAX_RECORD_BYTES",
        ));
    }
    append_json_line(&roster_path(home), &line)
}

/// Write one record's kill/terminal/liveness metadata atomically.
pub fn write_assignment_meta(home: &Path, meta: &core_rec::AssignmentMeta) -> io::Result<()> {
    let line = serde_json::to_string(meta)?;
    if line.len() > MAX_RECORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "assignment meta exceeds MAX_RECORD_BYTES",
        ));
    }
    write_atomic(&meta_path(home, &meta.call_id), line.as_bytes())
}

/// Read a record's on-disk metadata and liveness. A failed read (permission,
/// I/O error, directory in the way, unparseable bytes, oversized file) is
/// `MetaRead::ReadFailed` — NEVER `liveness: 0` — so callers defer.
pub fn read_assignment_meta(home: &Path, call_id: &str) -> MetaRead {
    let path = meta_path(home, call_id);
    match fs::read(&path) {
        Ok(bytes) => {
            if bytes.len() > MAX_RECORD_BYTES || core_rec::is_encrypted_or_undecodable(&bytes) {
                return MetaRead::ReadFailed("metadata_undecodable_or_oversized".into());
            }
            match serde_json::from_slice::<core_rec::AssignmentMeta>(&bytes) {
                Ok(meta) => MetaRead::Found(meta),
                Err(e) => MetaRead::ReadFailed(format!("metadata_parse: {e}")),
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => MetaRead::Missing,
        Err(e) => MetaRead::ReadFailed(format!("metadata_io: {}", e.kind())),
    }
}

/// Append an append-only settlement tombstone to the roster journal.
pub fn append_settlement(home: &Path, settlement: &RosterSettlement) -> io::Result<()> {
    let line = serde_json::to_string(settlement)?;
    append_json_line(&roster_path(home), &line)
}

/// Bounded result of scanning the roster journal.
#[derive(Debug, Clone, Default)]
pub struct RosterScan {
    pub entries: Vec<RosterEntry>,
    pub last_settlements: HashMap<String, RosterSettlement>,
    pub raw_lines_read: usize,
    pub hit_record_bound: bool,
    pub hit_deadline: bool,
}

/// Scan at most `max_records` non-empty roster lines, stopping before any line
/// once `clock_ms()` reaches `deadline_at_ms`. At most `MAX_TOTAL_READ_BYTES`
/// are read from disk, so neither memory nor line count nor time is unbounded.
pub fn scan_roster(
    home: &Path,
    max_records: usize,
    deadline_at_ms: f64,
    clock_ms: &mut dyn FnMut() -> f64,
) -> io::Result<RosterScan> {
    let mut scan = RosterScan::default();
    let file = match fs::File::open(roster_path(home)) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(scan),
        Err(e) => return Err(e),
    };
    let mut buf = Vec::new();
    file.take(MAX_TOTAL_READ_BYTES).read_to_end(&mut buf)?;
    for raw in buf.split(|b| *b == b'\n') {
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        if scan.raw_lines_read >= max_records {
            scan.hit_record_bound = true;
            break;
        }
        if clock_ms() >= deadline_at_ms {
            scan.hit_deadline = true;
            break;
        }
        scan.raw_lines_read += 1;
        match parse_roster_line(raw) {
            RosterLine::Entry(entry) => scan.entries.push(entry),
            RosterLine::Settlement(s) => {
                scan.last_settlements.insert(s.call_id.clone(), s);
            }
        }
    }
    Ok(scan)
}

/// Durably stage a span into the drained-spans journal (used while span
/// ingestion is paused or in backpressure). Replaying it later is idempotent
/// because `TraceStore::append` deduplicates by span id.
pub fn stage_drained_span(home: &Path, span: &Span) -> io::Result<()> {
    append_json_line(&drained_path(home), &to_line(span))
}

/// Apply up to `max_spans` pending drained spans from the durable journal, in
/// file order. Runs after reconciliation so drained updates never interleave
/// with reconciliation spans. Successfully processed lines (appended OR
/// already-present duplicates) and malformed non-span lines are removed; the
/// first line that hit a store I/O error and everything after it stay in the
/// journal in their original order.
pub fn apply_drained_spans(store: &TraceStore, max_spans: usize) -> io::Result<usize> {
    let path = drained_path(store.home());
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let lines: Vec<&[u8]> = bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.iter().all(|b| b.is_ascii_whitespace()))
        .collect();
    let mut applied = 0usize;
    let mut keep_from = 0usize;
    for (idx, raw) in lines.iter().enumerate() {
        if applied >= max_spans {
            break;
        }
        let span = std::str::from_utf8(raw)
            .ok()
            .and_then(|t| parse_line(t).ok());
        match span {
            None => {
                keep_from = idx + 1;
            }
            Some(span) => match store.append(&span) {
                Ok(_) => {
                    applied += 1;
                    keep_from = idx + 1;
                }
                Err(_) => {
                    keep_from = idx;
                    break;
                }
            },
        }
    }
    let remaining: Vec<&[u8]> = lines[keep_from.min(lines.len())..].to_vec();
    if remaining.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    } else {
        let mut content = Vec::new();
        for line in &remaining {
            content.extend_from_slice(line);
            content.push(b'\n');
        }
        write_atomic(&path, &content)?;
    }
    Ok(applied)
}

/// In-memory drain buffer for pause / backpressure windows. Pending spans
/// accumulate in arrival order and are only flushed to the trace store once
/// reconciliation has completed and both pause and backpressure are clear.
#[derive(Debug, Default)]
pub struct SpanDrain {
    paused: bool,
    backpressured: bool,
    pending: VecDeque<Span>,
}

impl SpanDrain {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    pub fn set_backpressure(&mut self, on: bool) {
        self.backpressured = on;
    }

    pub fn is_blocked(&self) -> bool {
        self.paused || self.backpressured
    }

    /// Enqueue a span during a pause or backpressure window. Never drops it.
    pub fn push(&mut self, span: Span) {
        self.pending.push_back(span);
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Flush pending spans in FIFO order, and only after reconciliation is
    /// done. Store-level span-id dedup guarantees exactly-once application.
    pub fn flush_after_reconcile(
        &mut self,
        store: &TraceStore,
        reconciliation_done: bool,
    ) -> io::Result<usize> {
        if !reconciliation_done || self.is_blocked() {
            return Ok(0);
        }
        let mut flushed = 0usize;
        for span in &self.pending {
            if let Err(e) = store.append(span) {
                self.pending.drain(..flushed);
                return Err(e);
            }
            flushed += 1;
        }
        self.pending.clear();
        Ok(flushed)
    }
}

/// Persisted state of the admission fence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FenceFile {
    pub schema: u64,
    pub closed: bool,
    pub admitted: BTreeSet<String>,
    pub updated_ts: String,
}

/// The admission fence around the reconciliation census. While closed for
/// census, only call ids already admitted before the fence closed pass
/// `try_admit`; any other dispatch is refused so its caller can settle it as
/// proven non-delivery.
pub struct AdmissionFence {
    home: PathBuf,
    state: FenceFile,
}

impl AdmissionFence {
    /// Open the fence state. A corrupt fence file on disk fails CLOSED (new
    /// dispatches refused) until a reconciliation pass re-opens it cleanly.
    pub fn open(home: &Path) -> io::Result<Self> {
        let state = match fs::read(fence_path(home)) {
            Ok(bytes) => match serde_json::from_slice::<FenceFile>(&bytes) {
                Ok(s) => s,
                Err(_) => FenceFile {
                    schema: ROSTER_SCHEMA,
                    closed: true,
                    admitted: BTreeSet::new(),
                    updated_ts: String::new(),
                },
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => FenceFile {
                schema: ROSTER_SCHEMA,
                closed: false,
                admitted: BTreeSet::new(),
                updated_ts: String::new(),
            },
            Err(e) => return Err(e),
        };
        Ok(Self {
            home: home.to_path_buf(),
            state,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.state.closed
    }

    pub fn admitted_ids(&self) -> BTreeSet<String> {
        self.state.admitted.clone()
    }

    fn persist(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.state)?;
        write_atomic(&fence_path(&self.home), &bytes)
    }

    /// Close the fence to new dispatches for census, keeping the pre-census
    /// admitted call ids eligible.
    pub fn close_for_census(
        &mut self,
        pre_census: impl IntoIterator<Item = String>,
        ts: &str,
    ) -> io::Result<()> {
        self.state.closed = true;
        for id in pre_census {
            self.state.admitted.insert(id);
        }
        self.state.updated_ts = ts.to_string();
        self.persist()
    }

    /// Attempt admission for `call_id`. When open, admits. When closed, admits
    /// only pre-census admitted call ids and refuses (`Ok(false)`) everything
    /// else — including a run that tried to start mid-census.
    pub fn try_admit(&mut self, call_id: &str, _ts: &str) -> io::Result<bool> {
        if !self.state.closed || self.state.admitted.contains(call_id) {
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Re-open admission once reconciliation (and drained-span application)
    /// has completed.
    pub fn open_after_reconcile(&mut self, ts: &str) -> io::Result<()> {
        self.state.closed = false;
        self.state.admitted.clear();
        self.state.updated_ts = ts.to_string();
        self.persist()
    }
}

/// Settle a dispatch refused after the admission fence closed as proven
/// non-delivery: a deterministic `dispatch_non_delivery` span plus a roster
/// `proven_non_delivery` settlement. Idempotent across retries/restarts, and
/// reconciliation never resurrects it.
pub fn settle_non_delivery(
    store: &TraceStore,
    item: &ItemRef,
    run: u64,
    call_id: &str,
    child_run: &str,
    factory_version: &str,
    now_epoch: f64,
) -> io::Result<Span> {
    let ts = iso(Some(now_epoch)).unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
    let span = non_delivery_span(item, run, call_id, factory_version, &ts);
    store.append(&span)?;
    append_settlement(
        store.home(),
        &RosterSettlement::new(call_id, child_run, "proven_non_delivery", &ts),
    )?;
    Ok(span)
}

/// Summary of one bounded startup reconciliation pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReconcileReport {
    pub scanned_lines: usize,
    pub resurrected: Vec<RosterRecord>,
    pub deferred: usize,
    pub refused_killed: usize,
    pub not_live: usize,
    pub parked_unknown: usize,
    pub already_settled: usize,
    pub drained_applied: usize,
    pub hit_record_bound: bool,
    pub hit_deadline: bool,
}

impl ReconcileReport {
    pub fn resurrected_count(&self) -> usize {
        self.resurrected.len()
    }
}

/// Run startup reconciliation with the default size and deadline bounds and a
/// real monotonic clock. Must be called on daemon start BEFORE the queue
/// accepts new jobs; it closes the admission fence for the census, reconciles
/// roster records, applies pending drained spans in order once, and then
/// re-opens the fence.
pub fn run_reconciliation(
    store: &TraceStore,
    factory_version: &str,
    now_epoch: f64,
) -> io::Result<ReconcileReport> {
    let start = Instant::now();
    let mut clock = move || start.elapsed().as_secs_f64() * 1000.0;
    run_pass(
        store,
        factory_version,
        now_epoch,
        core_rec::DEFAULT_MAX_RECORDS,
        core_rec::DEFAULT_DEADLINE_MS,
        &mut clock,
    )
}

/// Run startup reconciliation with explicit size/deadline bounds and an
/// injected millisecond clock (deterministic deadline tests).
pub fn run_reconciliation_bounded(
    store: &TraceStore,
    factory_version: &str,
    now_epoch: f64,
    max_records: usize,
    deadline_ms: u64,
    clock_ms: &mut dyn FnMut() -> f64,
) -> io::Result<ReconcileReport> {
    run_pass(
        store,
        factory_version,
        now_epoch,
        max_records,
        deadline_ms,
        clock_ms,
    )
}

fn run_pass(
    store: &TraceStore,
    factory_version: &str,
    now_epoch: f64,
    max_records: usize,
    deadline_ms: u64,
    clock: &mut dyn FnMut() -> f64,
) -> io::Result<ReconcileReport> {
    let deadline_at_ms = clock() + deadline_ms as f64;
    let home = store.home().to_path_buf();
    let ts_now = iso(Some(now_epoch)).unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
    let expected_owner = owner_id_for_home(&home);

    // Close the admission fence BEFORE census so a run starting between census
    // and the stop decision cannot slip in unexamined.
    let mut fence = AdmissionFence::open(&home)?;
    let prior_admitted = fence.admitted_ids();
    fence.close_for_census(prior_admitted, &ts_now)?;

    let scan = scan_roster(&home, max_records, deadline_at_ms, &mut *clock)?;
    let mut report = ReconcileReport {
        scanned_lines: scan.raw_lines_read,
        hit_record_bound: scan.hit_record_bound,
        hit_deadline: scan.hit_deadline,
        ..ReconcileReport::default()
    };

    for entry in &scan.entries {
        if clock() >= deadline_at_ms {
            report.hit_deadline = true;
            break;
        }
        let prior = entry
            .call_id()
            .and_then(|cid| scan.last_settlements.get(cid));
        let meta = match entry {
            RosterEntry::Valid(r) => read_assignment_meta(&home, &r.call_id),
            RosterEntry::Unusable { .. } => MetaRead::Missing,
        };
        let decision = evaluate_entry(entry, &expected_owner, &meta, prior);
        let entry_run = match entry {
            RosterEntry::Valid(r) => r.run,
            _ => 0,
        };
        match decision {
            Decision::Resurrect(rec) => {
                let view = fold(&store.read_item(&rec.item).spans);
                let phase = if view.state == Some(ItemState::Verifying) || view.pr.is_some() {
                    "verifying"
                } else {
                    "building"
                };
                let span = resumed_span(&rec, phase, &ts_now);
                store.append(&span)?;
                append_settlement(
                    &home,
                    &RosterSettlement::new(&rec.call_id, &rec.child_run, "resumed", &ts_now),
                )?;
                report.resurrected.push(rec);
            }
            Decision::Defer { .. } => {
                // Leave state untouched: never mark dead, never park on a
                // retryable read failure. The item stays on polling.
                report.deferred += 1;
            }
            Decision::RefusedKilled { item, call_id } => {
                let span =
                    restart_stopped_span(&item, entry_run, &call_id, factory_version, &ts_now);
                store.append(&span)?;
                append_settlement(
                    &home,
                    &RosterSettlement::new(&call_id, "", "killed", &ts_now),
                )?;
                report.refused_killed += 1;
            }
            Decision::NotLive { item, call_id } => {
                // Only mark restart-stopped when this run never recorded a
                // finish: an already-finished run's outcome is left alone.
                let already_finished = store
                    .read_item(&item)
                    .spans
                    .iter()
                    .any(|s| s.kind == "run_finished" && s.run == Some(entry_run));
                if !already_finished {
                    let span =
                        restart_stopped_span(&item, entry_run, &call_id, factory_version, &ts_now);
                    store.append(&span)?;
                }
                append_settlement(
                    &home,
                    &RosterSettlement::new(&call_id, "", "not_live", &ts_now),
                )?;
                report.not_live += 1;
            }
            Decision::ParkUnknown {
                item,
                call_id,
                reason,
            } => {
                if let Some(it) = item {
                    let run = if entry_run > 0 { Some(entry_run) } else { None };
                    let span = assignment_unknown_span(
                        &it,
                        run,
                        call_id.as_deref(),
                        reason,
                        factory_version,
                        &ts_now,
                    );
                    store.append(&span)?;
                }
                if let Some(cid) = call_id.as_deref() {
                    if !cid.is_empty() && cid.len() <= 256 && !cid.contains(char::is_whitespace) {
                        append_settlement(
                            &home,
                            &RosterSettlement::new(cid, "", "parked_unknown", &ts_now),
                        )?;
                    }
                }
                report.parked_unknown += 1;
            }
            Decision::AlreadySettled { .. } => {
                report.already_settled += 1;
            }
        }
    }

    // Pending drained spans are preserved during pause/backpressure and
    // applied in order exactly once AFTER reconciliation has finished.
    report.drained_applied = apply_drained_spans(store, usize::MAX)?;

    fence.open_after_reconcile(&ts_now)?;
    Ok(report)
}
