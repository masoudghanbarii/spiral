//! spiral_store::trace - the append-only JSONL trace store (ADR-0001 D4,
//! issue #12, F2). The factory's memory: one file per work item plus a
//! daily file for spans that belong to no item, everything append-only,
//! with reader-side tolerance for malformed lines.
//!
//! File layout under the store home (`$SPIRAL_HOME`; on macOS the default
//! is `~/Library/Application Support/spiral`, elsewhere `~/.spiral`):
//!
//! ```text
//! traces/<owner>__<repo>/<issue>.jsonl   every span for one work item
//! traces/_fleet/<yyyy-mm-dd>.jsonl       spans belonging to no item
//! cursors/<source>.json                  per-source ingest positions
//! ```
//!
//! Directories are created `0700`, files `0600` (ADR-0001 D12): traces
//! contain repository content and stay owner-only. Appends write one line
//! per span; a span whose id is already in the target file is not written
//! again, so ingest is idempotent (ADR-0001 D4). A full scan of a file is
//! cheap at this volume (ADR-0001 D4), which is what dedup and reads do.
//! Concurrent appends of one process are serialized by a per-store mutex
//! (issue #220's log-write race pitfall): the dedup scan and the write
//! happen under the lock, so two threads never interleave partial lines
//! and never both miss the same span id.

use crate::run_ownership::{OwnershipMap as OwnershipLedger, ITEMS_FILE, OWNERSHIP_DIR};
use crate::trace_health::{
    classify_store, delete_store_path, file_stamp, quarantine_store, reset_store_path,
    scan_store_with_ids, QUARANTINE_DIR,
};
pub use crate::trace_health::{
    QuarantineError, QuarantineReport, ResetStoreReport, StoreHealth, StoreWriteRefusal,
    TraceWriteError,
};
use spiral_core::span::{parse_line, to_line, ItemRef, Span};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

/// Directory names under the store home (ADR-0001 D4).
pub(crate) const TRACES: &str = "traces";
/// Directory name for per-source ingest positions (ADR-0001 D4).
pub(crate) const CURSORS: &str = "cursors";
/// The subdirectory of `traces/` holding spans that belong to no work item.
pub(crate) const FLEET: &str = "_fleet";

/// The store's home (ADR-0001 D4, issue #82): `$SPIRAL_HOME` when set
/// (and non-empty), otherwise the platform's app-support folder - on macOS
/// `~/Library/Application Support/spiral`, a folder a plain app reads and
/// writes without tripping a privacy prompt (TCC guards the home folder's
/// ordinary subfolders, not its app-support one) - and anywhere else
/// `~/.spiral`. In dev mode the default is a `-dev` sibling (issue #5254).
pub fn spiral_home() -> PathBuf {
    if let Ok(home) = env::var("SPIRAL_HOME") {
        if !home.is_empty() {
            return expand_tilde(&home, env::var("HOME").ok().as_deref());
        }
    }
    crate::state_root::default_root(crate::state_root::mode(), env::var("HOME").ok().as_deref())
}

/// A configured path with its leading `~` (bare, `~/` or `~\\`) replaced by
/// `home` (issue #5223): no shell expands a quoted tilde, and a literal one
/// would make a folder named `~` under the working directory. Every other
/// path, and any path when `home` is unknown, is returned as written.
pub fn expand_tilde(raw: &str, home: Option<&str>) -> PathBuf {
    let rest = match raw.strip_prefix('~') {
        Some("") => Some(""),
        Some(tail) => tail.strip_prefix(['/', '\\']),
        None => None,
    };
    match (rest, home) {
        (Some(rest), Some(home)) if !home.is_empty() => {
            // `~//x` must stay under `home`: joining `/x` would replace it.
            PathBuf::from(home).join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(raw),
    }
}

/// Refuse a `~` in `SPIRAL_HOME` that there is no `HOME` to expand with,
/// before anything is written under a folder named `~`.
pub fn check_home(configured: Option<&str>, home: Option<&str>) -> Result<(), String> {
    match configured {
        Some(raw)
            if expand_tilde(raw, Some("/")) != Path::new(raw) && home.is_none_or(str::is_empty) =>
        {
            Err("SPIRAL_HOME starts with `~` but HOME is not set; use a full path".to_string())
        }
        _ => Ok(()),
    }
}

/// The outcome of an append. A `Duplicate` is a success: the span was
/// already in the store, nothing was written, and the caller carries on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendStatus {
    /// The span line was appended.
    Appended,
    /// The target file already holds a span with this id; not written.
    Duplicate,
    /// The span's `ownership_epoch` is not the work item's current one
    /// (issue #2030): a superseded execution's span, never written.
    Superseded,
}

/// Everything about one work item (or one fleet day) read back from the
/// store. Malformed lines are skipped and counted in `parse_errors`, and
/// the valid spans stay, sorted by `ts`, then `id` (ADR-0001 D4).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ItemTrace {
    pub spans: Vec<Span>,
    pub parse_errors: usize,
    /// Why the file could not be read (path and cause, issue #5002).
    /// `None` for a file that was read or was never written: empty
    /// `spans` with a fault says nothing about what was recorded.
    pub fault: Option<String>,
}

/// The append-only JSONL trace store rooted at a home directory.
#[derive(Debug, Clone)]
pub struct TraceStore {
    home: PathBuf,
    /// Serializes dedup-scan + append per store instance (issue #220).
    /// An `Arc` so clones of one store - one home - share the lock.
    append_lock: Arc<Mutex<()>>,
    /// Verified-stamp cache of validated scans for append (issue #6073):
    /// a hit requires the exact `(size, mtime)` stamp taken under
    /// `append_lock`, so any external write invalidates it.
    scan_cache: Arc<Mutex<std::collections::HashMap<PathBuf, ScanCacheEntry>>>,
}

/// Bound on cached per-file append scans per store handle.
const APPEND_SCAN_CACHE_CAP: usize = 256;

#[derive(Debug)]
struct ScanCacheEntry {
    size: u64,
    mtime: std::time::SystemTime,
    health: StoreHealth,
    ids: std::collections::HashSet<String>,
}

impl TraceStore {
    /// The per-store append mutex, shared with the maintenance pass's
    /// chunk rewrites (issue #4680): an ingest append waits at most one
    /// chunk's flush, never the pass's analysis. Crate-private - the
    /// chunk's flush, never the pass's analysis. Crate-private - the
    /// store's own maintenance module takes it, nothing outside the
    /// crate ever may.
    pub(crate) fn append_lock_handle(&self) -> &Arc<Mutex<()>> {
        &self.append_lock
    }

    /// Open (or create) a store under `home`: creates `home`, `traces/`
    /// and `cursors/` with mode `0700` as needed (ADR-0001 D4). The home
    /// itself is included, so a fresh `$SPIRAL_HOME` is private from the
    /// first byte; an already-correct directory is left untouched, and an
    /// existing lax one is tightened back to `0700` (ADR-0001 D12).
    pub fn open(home: impl Into<PathBuf>) -> io::Result<TraceStore> {
        let home = home.into();
        for dir in [&home, &home.join(TRACES), &home.join(CURSORS)] {
            if let Err(e) = fs::create_dir(dir) {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("could not create {}: {e}", dir.display()),
                    ));
                }
            }
            enforce_dir_mode(dir, 0o700)?;
        }
        Ok(TraceStore {
            home,
            append_lock: Arc::new(Mutex::new(())),
            scan_cache: Arc::new(Mutex::new(std::collections::HashMap::new())),
        })
    }

    /// The store home, under which `traces/` and `cursors/` live.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The lock-free read-only handle on this store (issue #198): the
    /// same home, no `append`, no cursor writes. The planning half of a
    /// reconciliation pass receives only this, so the type system holds
    /// the read-only promise instead of a convention.
    pub fn reader(&self) -> TraceStoreReader {
        TraceStoreReader::open(&self.home)
    }

    /// The file holding one item's spans:
    /// `traces/<owner>__<repo>/<issue>.jsonl`.
    fn item_path(&self, item: &ItemRef) -> PathBuf {
        self.home
            .join(TRACES)
            .join(format!("{}__{}", item.owner, item.repo))
            .join(format!("{}.jsonl", item.issue))
    }

    /// The one item's trace file, made public for the API's
    /// trace-download route (issue #124) - same file [`Self::read_item`]
    /// reads, exposed as a path so a route can stream the bytes as
    /// they sit, without re-serializing the spans.
    pub fn item_file_path(&self, item: &ItemRef) -> PathBuf {
        self.item_path(item)
    }

    /// The file holding one fleet day's spans:
    /// `traces/_fleet/<yyyy-mm-dd>.jsonl`.
    fn fleet_path(&self, date: &str) -> PathBuf {
        self.home
            .join(TRACES)
            .join(FLEET)
            .join(format!("{date}.jsonl"))
    }

    /// Which file a span belongs to: per item for spans with an item, per
    /// `ts` date for spans without one (ADR-0001 D4).
    fn target_of(&self, span: &Span) -> io::Result<PathBuf> {
        match &span.item {
            Some(item) => Ok(self.item_path(item)),
            None => Ok(self.fleet_path(date_of(&span.ts)?)),
        }
    }

    /// Append one span to its target file. The span line is written once;
    /// a span whose id is already present in the target file is returned
    /// as [`AppendStatus::Duplicate`] and nothing is written. The file is
    /// created with mode `0600` on first append, its directory with
    /// `0700` (ADR-0001 D12).
    /// The per-store append mutex (issue #220) is held for the dedup scan
    /// and the write - never for validation, path resolution or line
    /// formatting, which all run before it - so two threads appending the
    /// same span or racing two `Appended` writes cannot interleave partial
    /// lines in the JSONL file.
    pub fn append(&self, span: &Span) -> Result<AppendStatus, TraceWriteError> {
        // The ownership fence (issue #2030): a span whose producer
        // stamped its execution's ownership epoch (`attrs.ownership_epoch`)
        // is admitted only while that epoch is the work item's current
        // one - a superseded execution's spans are never persisted, and
        // the append never blocks or writes on the fence's read (the
        // ledger lives beside the store; an unreadable or absent
        // ledger admits the span, exactly the store's graceful
        // fallback). Unstamped spans (the ingest's GitHub-derived
        // dialects, the daemon's ledger mirrors) are unaffected.
        if !self.epoch_current(span)? {
            return Ok(AppendStatus::Superseded);
        }
        // Issue #304: every span producer passes through this one write,
        // so the free-form fields are redacted here, before validation
        // and dedup - nothing the store writes can carry a
        // secret-shaped token. The span's `id` was committed by its
        // producer (it hashes source + raw) and the redaction leaves it
        // byte-identical, so dedup and the ingest's idempotence are
        // untouched; redacting an already-redacted span is a no-op.
        let span = &spiral_core::redact::redact_span(span);
        // Issue #1641: scrub this span's live filled values before the JSONL
        // append, using only the values registered for `span.run` so another
        // run's secrets never rewrite an unrelated run's spans. Spans with
        // no run id carry only pattern-redacted content (plus any live-value
        // scrubbing done by their producer and the `serve` read boundary).
        let live_scrubbed;
        let span = match span
            .run
            .and_then(spiral_core::filled_values::live_run_scrubber_if_live)
        {
            Some(scrubber) => {
                live_scrubbed = scrubber.scrub_span(span);
                &live_scrubbed
            }
            None => span,
        };
        // Nothing malformed may reach a file: a later read would count the
        // line as an error, so reject it here instead.
        span.validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let path = self.target_of(span)?;
        if let Some(parent) = path.parent() {
            if let Err(e) = fs::create_dir(parent) {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("could not create {}: {e}", parent.display()),
                    )
                    .into());
                }
            }
            enforce_dir_mode(parent, 0o700)?;
        }
        // The line is formatted before the lock: serialization covers the
        // filesystem calls only (issue #220).
        let mut line = to_line(span);
        line.push('\n');
        let bytes = line.into_bytes();

        // One writer at a time per store: the dedup scan and the append
        // are one step, so a duplicated span is seen (dropped) by exactly
        // one caller and the file's lines stay whole.
        let _guard = self.append_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Issue #6073: classify store health before any open for write.
        // Unreadable or corrupt stores (including zero-byte and oversized
        // files) refuse the write with a typed error and keep their bytes
        // untouched; only `absent` or `readable` stores may be written.
        let stamp = file_stamp(&path);
        let cached = stamp.as_ref().and_then(|(size, mtime)| {
            let cache = self.scan_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.get(&path).and_then(|entry| {
                if entry.size == *size && entry.mtime == *mtime {
                    Some((entry.health.clone(), entry.ids.contains(&span.id)))
                } else {
                    None
                }
            })
        });
        let (health, duplicate) = match cached {
            Some(hit) => hit,
            None => {
                let (health, ids) = scan_store_with_ids(&path);
                let duplicate = health.is_writable() && ids.contains(&span.id);
                let stamp_after = file_stamp(&path);
                if let (Some((s0, t0)), Some((s1, t1))) = (&stamp, &stamp_after) {
                    if s0 == s1 && t0 == t1 {
                        let mut cache = self.scan_cache.lock().unwrap_or_else(|e| e.into_inner());
                        if cache.len() >= APPEND_SCAN_CACHE_CAP {
                            cache.clear();
                        }
                        cache.insert(
                            path.clone(),
                            ScanCacheEntry {
                                size: *s1,
                                mtime: *t1,
                                health: health.clone(),
                                ids,
                            },
                        );
                    }
                }
                (health, duplicate)
            }
        };
        if health.is_blocked() {
            let reason = health
                .reason()
                .unwrap_or("store failed validation")
                .to_string();
            return Err(TraceWriteError::Refused(StoreWriteRefusal {
                path: path.clone(),
                health,
                reason,
            }));
        }
        if duplicate {
            return Ok(AppendStatus::Duplicate);
        }
        // `mode` applies only when the file is created here (ADR-0001 D12).
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| {
                io::Error::new(e.kind(), format!("could not open {}: {e}", path.display()))
            })?;
        file.write_all(&bytes)?;
        // Extend the verified scan entry for our own append under the lock.
        if let Some((size, mtime)) = file_stamp(&path) {
            let mut cache = self.scan_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.get_mut(&path) {
                let matches_prev = stamp
                    .as_ref()
                    .is_some_and(|(s0, t0)| entry.size == *s0 && entry.mtime == *t0);
                if matches_prev {
                    entry.size = size;
                    entry.mtime = mtime;
                    entry.ids.insert(span.id.clone());
                    if let StoreHealth::Readable {
                        size_bytes,
                        span_count,
                    } = &mut entry.health
                    {
                        *size_bytes = size;
                        *span_count += 1;
                    }
                }
            }
        }
        Ok(AppendStatus::Appended)
    }

    /// The health classification of one work item's store file on disk
    /// (issue #6073), computed without creating or modifying anything.
    pub fn item_health(&self, item: &ItemRef) -> StoreHealth {
        classify_store(&self.item_path(item))
    }

    /// Copy a work item's store bytes into `<home>/quarantine/` and leave
    /// the active store in place, byte-identical. Quarantine success or
    /// failure is reported independently of any write refusal.
    pub fn quarantine_item(&self, item: &ItemRef) -> Result<QuarantineReport, QuarantineError> {
        quarantine_store(&self.item_path(item), &self.home.join(QUARANTINE_DIR))
    }

    /// Delete one work item's store file with an explicit result: `Ok(true)`
    /// only when removed and confirmed gone, `Ok(false)` when already absent,
    /// `Err` whenever the delete cannot proceed (never a silent success).
    pub fn delete_item(&self, item: &ItemRef) -> io::Result<bool> {
        delete_store_path(&self.item_path(item))
    }

    /// Reset one work item's store back to `Absent` after an explicit
    /// operator decision. Verifies removal before returning `Ok`; a failed
    /// reset always returns `Err`. Quarantine first to preserve evidence.
    pub fn reset_item(&self, item: &ItemRef) -> io::Result<ResetStoreReport> {
        reset_store_path(&self.item_path(item))
    }

    /// Issue #1641: capture gate at the trace-store boundary. Screenshots
    /// and screencast frames carry pixels, which text scrubbing cannot
    /// clean; while the run holds filled values in `registry` (or a frame
    /// cannot be produced and screened) this refuses to write `frame_path`,
    /// appends a neutral `capture_refused` span (through `append`, so it is
    /// itself redacted), and returns `Ok(false)`. When clear it writes the
    /// frame bytes (owner-only, `0600`) and returns `Ok(true)`.
    pub fn store_capture_frame<F>(
        &self,
        registry: &spiral_core::filled_values::FilledValuesRegistry,
        run_id: u64,
        frame_path: &Path,
        ts: &str,
        factory: &str,
        produce: F,
    ) -> io::Result<bool>
    where
        F: FnOnce() -> Result<Vec<u8>, String>,
    {
        use spiral_core::filled_values::CaptureOutcome;
        match registry.capture_or_refuse(run_id, ts, factory, produce) {
            CaptureOutcome::Refused(span) => {
                self.append(&span)?;
                Ok(false)
            }
            CaptureOutcome::Frame(bytes) => {
                if let Some(parent) = frame_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut file = fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(frame_path)?;
                file.write_all(&bytes)?;
                Ok(true)
            }
        }
    }

    /// The ownership fence's admission check (issue #2030): `Ok(true)`
    /// admits the span. A span without the epoch stamp always passes; a
    /// stamped span passes when its epoch is the item's current one. A
    /// missing or unreadable ledger is a graceful fallback: admit.
    fn epoch_current(&self, span: &Span) -> io::Result<bool> {
        let Some(stamped) = span
            .attrs
            .get(spiral_core::run_ownership::EPOCH_ATTR)
            .and_then(serde_json::Value::as_u64)
        else {
            return Ok(true);
        };
        let Some(item) = &span.item else {
            // No item, no work item to fence against: admit.
            return Ok(true);
        };
        let ledger = self.home.join(OWNERSHIP_DIR);
        let path = ledger.join(ITEMS_FILE);
        let Ok(text) = fs::read_to_string(&path) else {
            return Ok(true);
        };
        let Ok(map) = serde_json::from_str::<OwnershipLedger>(&text) else {
            return Ok(true);
        };
        match map
            .items
            .get(&item.to_string())
            .and_then(|entry| entry.record.as_ref())
        {
            Some(ownership) => Ok(ownership.epoch == stamped),
            None => Ok(true),
        }
    }

    /// Everything about one work item. An item never seen returns an empty
    /// trace, so readers never fail on absence (ADR-0001 D4); malformed
    /// lines are skipped and counted.
    pub fn read_item(&self, item: &ItemRef) -> ItemTrace {
        read_file(&self.item_path(item))
    }

    /// The batch query layer's all-items fetch (issue #179): every work
    /// item's trace in one bulk pass - one store query replacing the
    /// `list_items` + per-item `read_item` loop the fleet listings ran,
    /// results in the reader's canonical order with the same per-file
    /// read semantics. Directory-listing errors propagate exactly like
    /// `list_items`' did; file reads stay tolerant (absent and unreadable
    /// files are empty traces). See [`crate::trace_batch`].
    pub fn read_all_items(&self) -> io::Result<crate::trace_batch::BatchTraces> {
        crate::trace_batch::read_all(&self.home)
    }

    /// The batch query layer's explicit-identifier fetch (issue #179):
    /// the given items deduplicated (first occurrence wins) and chunked
    /// at [`crate::trace_batch::DEFAULT_CHUNK`], each chunk one bulk
    /// fetch merged transparently into one map - absent items reading as
    /// empty traces exactly like [`Self::read_item`]. An empty identifier
    /// set issues zero queries. See [`crate::trace_batch`].
    pub fn read_items(&self, items: &[ItemRef]) -> crate::trace_batch::BatchTraces {
        crate::trace_batch::read_named(&self.home, items, crate::trace_batch::DEFAULT_CHUNK)
    }

    /// Everything for one fleet day, in `read_item`'s shape. A day never
    /// seen (or a `date` that is not `yyyy-mm-dd`) returns an empty trace.
    pub fn read_fleet(&self, date: &str) -> ItemTrace {
        match date_of(date) {
            Ok(date) => read_file(&self.fleet_path(date)),
            Err(_) => ItemTrace::default(),
        }
    }

    /// The item's trace, strict (issue #212): an item never written is
    /// an empty trace (the same `NotFound` tolerance the tolerant
    /// [`Self::read_item`], whose semantics must not change for the
    /// fold), but any other read failure - a corrupted permission, a
    /// vanished directory mid-walk - is propagated, never silently
    /// folded to an empty item. The CI feedback loop's per-PR reads and
    /// the CLI's `--check` edge go through this one: a decision that
    /// requeues fix rounds must not be able to read an empty trace out
    /// of a failing store and mistake it for "no failure recorded".
    pub fn read_item_strict(&self, item: &ItemRef) -> io::Result<ItemTrace> {
        read_file_strict(&self.item_path(item))
    }

    /// One fleet day, strict (issue #212): a day never read yet is an
    /// empty trace; any other read failure propagates. Odd `date`
    /// spellings stay the tolerant reader's empty answer - the caller's
    /// contract, unchanged.
    pub fn read_fleet_strict(&self, date: &str) -> io::Result<ItemTrace> {
        let date = date_of(date)?;
        read_file_strict(&self.fleet_path(date))
    }

    /// Every fleet span the store holds - the item-less spans (issue
    /// #34's watch: probes, deploy runs, the item-less action spans),
    /// day by day, each day's spans in the usual order (`ts`, then
    /// `id`). A `_fleet` directory that cannot be listed is an empty
    /// list: item-less evidence the pass decides from, never a store
    /// contract the reader fails on (ADR-0001 D4). The file names are
    /// dates, so the sort orders the days.
    pub fn fleet_spans(&self) -> Vec<Span> {
        let mut files: Vec<PathBuf> = match fs::read_dir(self.home.join(TRACES).join(FLEET)) {
            Ok(entries) => entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
                .collect(),
            Err(_) => return Vec::new(),
        };
        files.sort();
        let mut spans = Vec::new();
        for file in files {
            spans.extend(read_file(&file).spans);
        }
        spans
    }

    /// [`Self::fleet_spans`], strict (issue #5240): a `_fleet` directory
    /// or day file that exists and cannot be read is an error, so a
    /// verdict is never drawn from a gap.
    pub fn fleet_spans_strict(&self) -> io::Result<Vec<Span>> {
        let entries = match fs::read_dir(self.home.join(TRACES).join(FLEET)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut files = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "jsonl") {
                files.push(path);
            }
        }
        files.sort();
        let mut spans = Vec::new();
        for file in files {
            spans.extend(read_file_strict(&file)?.spans);
        }
        Ok(spans)
    }

    /// Every fleet day the store holds, as the `yyyy-mm-dd` stem of its
    /// `traces/_fleet/` file, sorted. Odd entries are skipped, never
    /// fatal; readers use it to walk the item-less spans day by day
    /// with [`Self::read_fleet`].
    pub fn fleet_dates(&self) -> Vec<String> {
        let mut dates = Vec::new();
        let Ok(entries) = fs::read_dir(self.home.join(TRACES).join(FLEET)) else {
            return dates;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(date) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if date_of(date).is_ok() {
                dates.push(date.to_string());
            }
        }
        dates.sort();
        dates
    }

    /// Every work item that has a trace file, sorted owner, repo, issue.
    /// Unreadable or odd entries are skipped, never fatal.
    pub fn list_items(&self) -> io::Result<Vec<ItemRef>> {
        list_items_under(&self.home.join(TRACES))
    }
}

// -------------------------------------------------- the lock-free reader

/// The lock-free, read-only handle on the trace store (issue #198): the
/// type the planning half receives, so it structurally *cannot* mutate -
/// the reader carries no `append`, no cursor writes, no directory
/// creation, and no lock a writer ever takes. Reads go straight to the
/// trace files the way every reader always has; absent files read as
/// empty, and an absent store home reads as an empty store (nothing is
/// created on the way). A live writer concurrently appending to the same
/// store neither fails nor stalls a reader: appends take the per-store
/// append mutex [^lock] and nothing else, and reads take nothing at all -
/// a fresh line landing beside a reader's scan is either seen (already
/// parsable) or missed (the next pass reads it), never a torn read, and
/// [ADR-0001 D4]'s duplicate drop makes either outcome safe.
///
/// Issue #198's structural separation: the planner's functions accept
/// only this type; the mutating half ([`TraceStore::append`], the cursor
/// writes) stays with the apply functions that take a real
/// [`TraceStore`]. The planning module imports no function that writes
/// to the store.
///
/// [^lock]: the in-process mutex the dedup scan and the append share -
/// itself not a filesystem lock, and invisible to this reader.
#[derive(Debug, Clone)]
pub struct TraceStoreReader {
    home: PathBuf,
}

impl TraceStoreReader {
    /// A reader over `home`. Nothing is created, touched or locked; a
    /// home (or `traces/`) that does not exist reads as an empty store.
    pub fn open(home: impl Into<PathBuf>) -> TraceStoreReader {
        TraceStoreReader { home: home.into() }
    }

    /// The store home, under which `traces/` and `cursors/` live.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The one item's trace file, as the item-download route reads it
    /// (issue #124): `traces/<owner>__<repo>/<issue>.jsonl`.
    pub fn item_file_path(&self, item: &ItemRef) -> PathBuf {
        self.home
            .join(TRACES)
            .join(format!("{}__{}", item.owner, item.repo))
            .join(format!("{}.jsonl", item.issue))
    }

    /// The health classification of one work item's store file (issue
    /// #6073), computed without creating or modifying anything.
    pub fn item_health(&self, item: &ItemRef) -> StoreHealth {
        classify_store(&self.item_file_path(item))
    }

    /// Everything about one work item. An item never seen returns an empty
    /// trace, so readers never fail on absence (ADR-0001 D4); malformed
    /// lines are skipped and counted.
    pub fn read_item(&self, item: &ItemRef) -> ItemTrace {
        read_file(&self.item_file_path(item))
    }

    /// The strict read: the same spans, but a malformed line is an error
    /// instead of a counted skip.
    pub fn read_item_strict(&self, item: &ItemRef) -> io::Result<ItemTrace> {
        read_file_strict(&self.item_file_path(item))
    }

    /// Every work item that has a trace file, sorted owner, repo, issue.
    /// Unreadable or odd entries are skipped, never fatal.
    pub fn list_items(&self) -> io::Result<Vec<ItemRef>> {
        list_items_under(&self.home.join(TRACES))
    }

    /// The all-items bulk fetch (issue #179), through the reader: one
    /// query, one read per trace file. An absent `traces/` is an empty
    /// fetch, not an error - the never-created store reads empty.
    pub fn read_all_items(&self) -> io::Result<crate::trace_batch::BatchTraces> {
        match fs::read_dir(self.home.join(TRACES)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(crate::trace_batch::BatchTraces {
                traces: Default::default(),
                stats: crate::trace_batch::BatchStats {
                    store_ops: 1,
                    files_read: 0,
                },
            }),
            _ => crate::trace_batch::read_all(&self.home),
        }
    }

    /// The named-identifier bulk fetch, through the reader.
    pub fn read_items(&self, items: &[ItemRef]) -> crate::trace_batch::BatchTraces {
        crate::trace_batch::read_named(&self.home, items, crate::trace_batch::DEFAULT_CHUNK)
    }

    /// One fleet day's spans, or an empty trace when the day was never
    /// written. Malformed lines are skipped and counted.
    pub fn read_fleet(&self, date: &str) -> ItemTrace {
        read_file(
            &self
                .home
                .join(TRACES)
                .join(FLEET)
                .join(format!("{date}.jsonl")),
        )
    }

    /// The strict read of one fleet day.
    pub fn read_fleet_strict(&self, date: &str) -> io::Result<ItemTrace> {
        read_file_strict(
            &self
                .home
                .join(TRACES)
                .join(FLEET)
                .join(format!("{date}.jsonl")),
        )
    }

    /// Every span of every fleet day, oldest day first.
    pub fn fleet_spans(&self) -> Vec<Span> {
        let mut files: Vec<PathBuf> = match fs::read_dir(self.home.join(TRACES).join(FLEET)) {
            Ok(entries) => entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
                .collect(),
            Err(_) => return Vec::new(),
        };
        files.sort();
        let mut spans = Vec::new();
        for file in files {
            spans.extend(read_file(&file).spans);
        }
        spans
    }

    /// Every fleet day the store holds, as the `yyyy-mm-dd` stem of its
    /// `traces/_fleet/` file, sorted. Odd entries are skipped, never
    /// fatal.
    pub fn fleet_dates(&self) -> Vec<String> {
        let mut dates = Vec::new();
        let Ok(entries) = fs::read_dir(self.home.join(TRACES).join(FLEET)) else {
            return dates;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(date) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if date_of(date).is_ok() {
                dates.push(date.to_string());
            }
        }
        dates.sort();
        dates
    }

    /// One named cursor file under `cursors/` (e.g. `daemon.json`), read
    /// with the ingest pass's differentiated outcomes: a missing file is
    /// an empty map, a malformed one is `InvalidData`, anything else
    /// propagates. Read-only - the reader never writes a cursor back.
    pub fn cursor_map(&self, name: &str) -> io::Result<Map<String, Value>> {
        load_cursors(&self.home.join(CURSORS).join(name))
    }
}

/// Every work item that has a trace file under `traces/`, sorted owner,
/// repo, issue. Unreadable or odd entries are skipped, never fatal. The
/// one listing both store halves share - [`TraceStore::list_items`] and
/// [`TraceStoreReader::list_items`] read the same walk verbatim, and the
/// batch layer's all-items query keeps its own shaped twin.
pub(crate) fn list_items_under(traces_dir: &Path) -> io::Result<Vec<ItemRef>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(traces_dir)?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == FLEET || !entry.path().is_dir() {
            continue;
        }
        // `owner__repo`: GitHub owners (users and orgs) never contain
        // underscores, so the first separator is the boundary; repos
        // may contain `__` and stay intact.
        let Some((owner, repo)) = name.split_once("__") else {
            continue;
        };
        for file in fs::read_dir(entry.path())?.flatten() {
            let file_name = file.file_name();
            let file_name = file_name.to_string_lossy();
            let Some(issue) = file_name.strip_suffix(".jsonl") else {
                continue;
            };
            if let Ok(issue) = issue.parse::<u64>() {
                items.push(ItemRef {
                    owner: owner.into(),
                    repo: repo.into(),
                    issue,
                });
            }
        }
    }
    items.sort();
    Ok(items)
}

/// The `yyyy-mm-dd` date prefix of a timestamp, which is where fleet files
/// take their name from (the date in `ts`).
fn date_of(ts: &str) -> Result<&str, io::Error> {
    let bytes = ts.as_bytes();
    let valid = bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && [&bytes[..4], &bytes[5..7], &bytes[8..10]]
            .into_iter()
            .all(|part| part.iter().all(|b| b.is_ascii_digit()));
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("ts {ts:?} has no yyyy-mm-dd date"),
        ));
    }
    Ok(&ts[..10])
}

/// Read every line of one trace file into spans, an empty trace when the
/// file does not exist, or a `fault` when it exists and cannot be read. Shared with the batch query layer (issue
/// #179), which must keep the exact reader semantics.
pub(crate) fn read_file(path: &Path) -> ItemTrace {
    let mut trace = ItemTrace::default();
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        // A never-written file is an empty item. Any other failure is
        // recorded on this item alone, so the fold still settles the rest
        // (ADR-0001 D4).
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                trace.fault = Some(format!("{}: {e}", path.display()));
            }
            return trace;
        }
    };
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        match parse_line(line) {
            Ok(span) => trace.spans.push(span),
            Err(_) => trace.parse_errors += 1,
        }
    }
    // By `ts`, then `id` (F2). `ts_key` is chronological rather than
    // lexicographic, so fractional seconds order correctly.
    trace
        .spans
        .sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    trace
}

/// The strict reader (issue #212): one trace file into spans, the same
/// line semantics as [`read_file`] (blank lines skipped, odd lines
/// counted), the error contract changed where it matters - a missing
/// file is an empty trace (the never-written item), any other read
/// failure is propagated to the caller instead of reading as an empty
/// item. Shared with the tolerant reader's shape so both readers
/// cannot drift apart.
pub(crate) fn read_file_strict(path: &Path) -> io::Result<ItemTrace> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        // A never-written file is an empty trace; a real failure (a
        // permission, a vanished directory mid-walk, an I/O error) is
        // the caller's to see - the strict decision paths must not be
        // able to mistake a failing store for an empty one
        // (ADR-0001 D4's appends-and-listing contract, read side).
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ItemTrace::default()),
        Err(e) => return Err(e),
    };
    let mut trace = ItemTrace::default();
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        match parse_line(line) {
            Ok(span) => trace.spans.push(span),
            Err(_) => trace.parse_errors += 1,
        }
    }
    // By `ts`, then `id` (F2) - the same order the tolerant reader
    // keeps.
    trace
        .spans
        .sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    Ok(trace)
}

/// Keep a directory owner-only (ADR-0001 D12). Creation already happens
/// with the right mode; this tightens a directory that exists from before,
/// so a store stays private after the fact too.
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// One named cursor map from its `cursors/` file, differentiating the
/// read outcomes (issue #220's error-differentiation pitfall): a missing
/// file is an empty cursor - the one reset condition; any other I/O
/// error (permission denied, a failing device) is propagated so the
/// caller never mistakes a genuine fault for a fresh store; and a
/// malformed document is an `InvalidData` error, never a silent
/// blanking. The read half of the cursor file (the write half - atomic
/// temporary-file rewrite - stays with `ingest`, an apply-side
/// convenience): issue #198's reader is cursors read-only.
pub(crate) fn load_cursors(path: &Path) -> io::Result<Map<String, Value>> {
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

#[cfg(test)]
mod tests {
    #[test]
    fn a_leading_tilde_expands_and_nothing_else_does() {
        let at = |raw| super::expand_tilde(raw, Some("/u/a"));
        assert_eq!(at("~"), std::path::Path::new("/u/a"));
        assert_eq!(at("~/s"), std::path::Path::new("/u/a/s"));
        assert_eq!(at("~\\s"), std::path::Path::new("/u/a/s"));
        assert_eq!(at("~//s"), std::path::Path::new("/u/a/s"));
        for raw in ["~b/s", "rel/~", "rel", "/abs/~/s", "$HOME/s"] {
            assert_eq!(at(raw), std::path::Path::new(raw));
        }
        assert_eq!(
            super::expand_tilde("~/s", None),
            std::path::Path::new("~/s")
        );
    }

    #[test]
    fn a_tilde_without_a_home_is_refused() {
        assert!(super::check_home(Some("~/s"), None).is_err());
        assert!(super::check_home(Some("~"), Some("")).is_err());
        assert!(super::check_home(Some("~/s"), Some("/u/a")).is_ok());
        assert!(super::check_home(Some("/s"), None).is_ok());
        assert!(super::check_home(None, None).is_ok());
    }

    #[test]
    fn only_a_missing_file_reads_as_an_empty_item_without_a_fault() {
        let dir = std::env::temp_dir();
        let missing = super::read_file(&dir.join("spiral-no-such-trace.jsonl"));
        assert_eq!(missing, super::ItemTrace::default());
        // Reading a directory fails with something other than NotFound.
        let unreadable = super::read_file(&dir);
        assert!(unreadable.spans.is_empty());
        assert!(unreadable
            .fault
            .is_some_and(|fault| fault.starts_with(&dir.display().to_string())));
    }

    use super::*;
    use serde_json::Value;
    use spiral_core::redact::REDACTED;
    use spiral_core::span::{span_id, Stage};

    /// Issue #304: the write path is the store's redaction point - a
    /// span whose free-form fields carry a secret-shaped token reaches
    /// the file as the placeholder (`[REDACTED]`), while its id and
    /// identity fields stay byte-identical, so dedup and validation are
    /// untouched.
    /// Issue #4735: trace ingestion / store boundary scrubs assignment-style
    /// secrets through the shared guard while preserving keys and ordinary
    /// diagnostic text (and the span's identity).
    #[test]
    fn an_appended_span_scrubs_assignment_secrets_and_keeps_prose() {
        let dir = std::env::temp_dir().join(format!(
            "spiral-trace-assignment-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|span| span.subsec_nanos())
                .unwrap_or(0),
        ));
        let store = TraceStore::open(&dir).unwrap_or_else(|e| panic!("store opens: {e}"));
        let item =
            ItemRef::parse("octo/widget#4735").unwrap_or_else(|e| panic!("item parses: {e}"));
        let mut attrs = serde_json::Map::new();
        attrs.insert(
            "error".into(),
            Value::String(
                "upstream refused token=Abcd1234Efgh56 note: ordinary diagnostic detail".into(),
            ),
        );
        attrs.insert(
            "title".into(),
            Value::String("Secret token rotation runbook".into()),
        );
        let span = Span::new(
            span_id("spiral", "assignment-fixture-4735"),
            "2027-01-02T10:00:00Z".to_string(),
            Some(item.clone()),
            Some(4735),
            Stage::Run,
            "run_failed".to_string(),
            "spiral".to_string(),
            "1e2f3a4b5c6d".to_string(),
            attrs,
        );
        store
            .append(&span)
            .unwrap_or_else(|e| panic!("span appends: {e}"));

        let raw = std::fs::read_to_string(store.item_file_path(&item))
            .unwrap_or_else(|e| panic!("trace file: {e}"));
        assert!(!raw.contains("Abcd1234Efgh56"), "file leaked secret: {raw}");
        assert!(raw.contains("token=<redacted:14>"), "length marker: {raw}");
        assert!(
            raw.contains("upstream refused ") && raw.contains(" note: ordinary diagnostic detail"),
            "surrounding text preserved: {raw}"
        );
        assert!(
            raw.contains("Secret token rotation runbook"),
            "prose title untouched: {raw}"
        );
        let read = store.read_item(&item);
        assert_eq!(read.spans.len(), 1);
        assert_eq!(read.spans[0].id, span.id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_appended_span_stores_redacted() {
        let dir = std::env::temp_dir().join(format!(
            "spiral-trace-redact-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|span| span.subsec_nanos())
                .unwrap_or(0),
        ));
        let store = match TraceStore::open(&dir) {
            Ok(store) => store,
            Err(e) => panic!("the store opens: {e}"),
        };
        let item = match ItemRef::parse("octo/widget#304") {
            Ok(item) => item,
            Err(e) => panic!("the item parses: {e}"),
        };
        let mut attrs = serde_json::Map::new();
        attrs.insert(
            String::from("error"),
            Value::String(String::from(
                "401 for key sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6",
            )),
        );
        let span = Span {
            source_label: Some(String::from("ghp_AbCd3f5G7h9Jk1Lm3No5Pq7Rs9Tv1Wx")),
            ..Span::new(
                span_id("spiral", "fixture"),
                String::from("2026-12-18T10:11:12Z"),
                Some(item.clone()),
                Some(7),
                Stage::Run,
                String::from("run_failed"),
                String::from("spiral"),
                String::from("1e2f3a4b5c6d"),
                attrs,
            )
        };
        if let Err(e) = store.append(&span) {
            panic!("the span appends: {e}");
        }
        let read = store.read_item(&item);
        let Some(stored) = read.spans.first() else {
            panic!("the appended span reads back");
        };
        let label = stored.source_label.clone().unwrap_or_default();
        assert!(label.contains(REDACTED) && !label.contains("AbCd3f5"));
        let error_text = stored.attrs["error"].as_str().unwrap_or("");
        assert!(error_text.contains(REDACTED) && !error_text.contains("Q1w2E3r4T5y6"));
        assert_eq!(stored.id, span.id, "the id is untouched by redaction");
        assert!(stored.validate().is_ok(), "the stored span still validates");
        let _ = fs::remove_dir_all(&dir);
    }
}
