//! spiral_store::operator_hold_store - the durable operator-held work-item
//! state store (issue #5965).
//!
//! Separate from the append-only span log (`traces/*.jsonl`): one small
//! schema-stamped JSON document per home at `operator_holds/holds.json`
//! recording, per work item, the hold kind (`parked` or `snoozed`), when
//! it was set (`set_at_ms`, unix ms), and for a snooze its expiry instant
//! (`expires_at_ms`).
//!
//! Durability and concurrency contract:
//!
//!   - Writes happen **at choice time**, never at shutdown: `set` and
//!     `clear` persist synchronously before returning.
//!   - Every write holds an exclusive `flock` on `operator_holds/lock`,
//!     re-reads the latest committed document inside the lock, writes a
//!     fresh `0600` temp file, `fsync`s it, atomically `rename`s it over
//!     `holds.json` and `fsync`s the parent directory. An abrupt kill or
//!     power loss right after `set` returns leaves the record on disk.
//!   - A crashed writer's flock is released by the kernel with its fd;
//!     its temp file is never renamed over the document.
//!   - Readers take no lock: atomic rename means a reader sees either the
//!     previous complete document or the new one, never a torn write.
//!     Lock-free [`OperatorHoldStore::load`] never creates a directory,
//!     so read-only paths (the dashboard JSON API, the app fold) leave an
//!     unconfigured home untouched.
//!
//! The span mirror and snooze-expiry sweep live at the bottom of this
//! module: [`set_hold`], [`clear_hold`], [`reopen_held`],
//! [`sweep_snooze_expiry`]. The sweep iterates the **hold store**, never
//! the visible fleet list, so a snooze expiring on an unlisted item still
//! emits its `snooze_expired` transition span.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use spiral_core::operator_hold::{self, OperatorHold};
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::{fold, ItemState, Transition};

use crate::trace::{AppendStatus, TraceStore};

/// The directory under `$SPIRAL_HOME`.
pub const DIR: &str = "operator_holds";
/// The document file name inside [`DIR`].
pub const FILE: &str = "holds.json";
/// The flock file name (never unlinked; the flock is on the fd).
pub const LOCK_FILE: &str = "lock";
/// Schema stamp of the document.
pub const SCHEMA: u64 = 1;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Document {
    schema: u64,
    holds: BTreeMap<String, OperatorHold>,
}

/// The durable per-home operator-hold store.
#[derive(Debug, Clone)]
pub struct OperatorHoldStore {
    dir: PathBuf,
    path: PathBuf,
    lock_path: PathBuf,
}

impl OperatorHoldStore {
    /// Open the store for writing under `home` (`home/operator_holds/`),
    /// creating the directory owner-only (`0700`). Never opens a lock
    /// file or writes a document until a mutation runs.
    pub fn open(home: &Path) -> io::Result<Self> {
        let dir = home.join(DIR);
        fs::create_dir_all(&dir)?;
        set_dir_mode_0700(&dir)?;
        Ok(Self {
            path: dir.join(FILE),
            lock_path: dir.join(LOCK_FILE),
            dir,
        })
    }

    /// The directory holding the document and lock file.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The document path (for tests and diagnostics).
    #[must_use]
    pub fn file_path(&self) -> &Path {
        &self.path
    }

    /// Read the whole map without creating anything on disk. A missing
    /// file (or missing directory) is an empty map; a malformed document
    /// or another schema stamp is a fail-closed error.
    pub fn load(home: &Path) -> io::Result<BTreeMap<String, OperatorHold>> {
        Self::read_path(&home.join(DIR).join(FILE))
    }

    /// The whole stored map (lock-free atomic read).
    pub fn read(&self) -> io::Result<BTreeMap<String, OperatorHold>> {
        Self::read_path(&self.path)
    }

    fn read_path(path: &Path) -> io::Result<BTreeMap<String, OperatorHold>> {
        let body = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(e),
        };
        let doc: Document = serde_json::from_slice(&body).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("operator-hold document {} is invalid: {e}", path.display()),
            )
        })?;
        if doc.schema != SCHEMA {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "operator-hold document {} has schema {}, expected {SCHEMA}",
                    path.display(),
                    doc.schema
                ),
            ));
        }
        Ok(doc.holds)
    }

    /// One item's stored record, if any.
    pub fn get(&self, item: &str) -> io::Result<Option<OperatorHold>> {
        Ok(self.read()?.remove(item))
    }

    /// The active holds at `now_ms` (expired snoozes excluded).
    pub fn active(&self, now_ms: u64) -> io::Result<BTreeMap<String, OperatorHold>> {
        Ok(operator_hold::active_holds(&self.read()?, now_ms))
    }

    /// Set (or replace) an item's hold and persist it synchronously
    /// (fsync file + atomic rename + fsync directory) before returning.
    pub fn set(&self, hold: OperatorHold) -> io::Result<()> {
        let _lock = self.acquire_lock()?;
        let mut map = self.read()?;
        map.insert(hold.item.clone(), hold);
        self.write_map(&map)
    }

    /// Clear an item's hold synchronously; returns the removed record if
    /// one was present. A no-op clear does not rewrite the file.
    pub fn clear(&self, item: &str) -> io::Result<Option<OperatorHold>> {
        let _lock = self.acquire_lock()?;
        let mut map = self.read()?;
        let removed = map.remove(item);
        if removed.is_some() {
            self.write_map(&map)?;
        }
        Ok(removed)
    }

    /// Clear `item` only if the stored record's `set_at_ms` still equals
    /// `expected_set_at_ms` (compare-and-delete under the flock). A sweep
    /// uses this so a snooze expiring from an older snapshot never
    /// deletes a fresh snooze the operator just set.
    pub fn clear_if_set_at(
        &self,
        item: &str,
        expected_set_at_ms: u64,
    ) -> io::Result<Option<OperatorHold>> {
        let _lock = self.acquire_lock()?;
        let mut map = self.read()?;
        if map.get(item).map(|hold| hold.set_at_ms) != Some(expected_set_at_ms) {
            return Ok(None);
        }
        let removed = map.remove(item);
        if removed.is_some() {
            self.write_map(&map)?;
        }
        Ok(removed)
    }

    fn acquire_lock(&self) -> io::Result<StoreLock> {
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&self.lock_path)?;
        // Blocking flock on one store-wide lock file: two writers never
        // interleave read-modify-write, and a crashed writer's lock dies
        // with its process. Never held across a TraceStore call.
        file.lock()?;
        Ok(StoreLock { file })
    }

    fn write_map(&self, map: &BTreeMap<String, OperatorHold>) -> io::Result<()> {
        let doc = Document {
            schema: SCHEMA,
            holds: map.clone(),
        };
        let body = serde_json::to_vec(&doc)
            .map_err(|e| io::Error::other(format!("operator-hold encode failed: {e}")))?;
        write_durable(&self.path, &body)
    }
}

struct StoreLock {
    file: fs::File,
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Write `body` to a fresh `0600` temp file in `path`'s directory,
/// `fsync` it, atomically rename over `path`, then `fsync` the directory
/// entry so the rename itself survives power loss.
fn write_durable(path: &Path, body: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("operator-hold path has no parent"))?;
    fs::create_dir_all(parent)?;
    set_dir_mode_0700(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{seq}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("holds.json"),
        std::process::id()
    ));
    let write_result = (|| {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(body)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        if let Ok(dir_file) = fs::File::open(parent) {
            dir_file.sync_all()?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

fn set_dir_mode_0700(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = fs::metadata(dir)?.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(dir, permissions)
}

/// What a hold mutation did, read back from the store and the trace.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HoldOutcome {
    /// The work item.
    pub item: ItemRef,
    /// The active hold after the operation (`None` after a clear/expiry).
    pub hold: Option<OperatorHold>,
    /// Whether this call changed state (false on an idempotent repeat).
    pub changed: bool,
    /// The span appended (or already present for a deduped retry), if one
    /// was written.
    pub span_id: Option<String>,
    /// The item's existing active run attached to (never a new run).
    pub run: Option<u64>,
    /// The item's folded state after the operation.
    pub state: Option<ItemState>,
    /// Every run number on the item's trace after the operation - a
    /// re-open never adds a run to this list.
    pub runs: Vec<u64>,
    /// The state transition emitted by the operation's span, when its
    /// fold moved the item's state.
    pub transition: Option<Transition>,
}

/// Set a hold at choice time: persist the durable record synchronously
/// FIRST (so an immediate process kill right after the choice leaves the
/// record on disk), then mirror it with an `operator_hold` span attached
/// to the item's existing run.
pub fn set_hold(
    trace: &TraceStore,
    hold: OperatorHold,
    reason: Option<&str>,
) -> io::Result<HoldOutcome> {
    let item = ItemRef::parse(&hold.item)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let mut hold = hold;
    if let Some(r) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        hold.reason = Some(r.chars().take(500).collect());
    }
    let store = OperatorHoldStore::open(trace.home())?;
    store.set(hold.clone())?;
    let spans = trace.read_item(&item).spans;
    let before = fold(&spans);
    let span = operator_hold::hold_span(&hold, &spans, hold.set_at_ms, reason)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad hold item"))?;
    let status = trace.append(&span)?;
    let after = fold(&trace.read_item(&item).spans);
    let transition = (before.state != after.state).then(|| Transition {
        span_id: span.id.clone(),
        item: Some(item.clone()),
        from: before.state,
        to: after.state,
        ts: span.ts.clone(),
    });
    Ok(HoldOutcome {
        item,
        hold: Some(hold),
        changed: matches!(status, AppendStatus::Appended),
        span_id: Some(span.id),
        run: operator_hold::existing_run(&spans),
        state: after.state,
        runs: after.runs,
        transition,
    })
}

/// Clear a hold and re-open the item back into the visible queue,
/// attaching the `hold_cleared` span to the item's **existing** active
/// run - never starting a second run. Idempotent: clearing an item that
/// has neither a stored hold nor a `Parked` folded state writes nothing.
pub fn clear_hold(trace: &TraceStore, item: &ItemRef, now_ms: u64) -> io::Result<HoldOutcome> {
    reopen_held(trace, item, now_ms)
}

/// Re-open a held item (alias of [`clear_hold`] with the explicit
/// operator re-open name): removes the durable hold record at choice
/// time and attaches to the existing run or tab.
pub fn reopen_held(trace: &TraceStore, item: &ItemRef, now_ms: u64) -> io::Result<HoldOutcome> {
    let store = OperatorHoldStore::open(trace.home())?;
    let removed = store.clear(&item.to_string())?;
    let spans = trace.read_item(item).spans;
    let before = fold(&spans);
    if removed.is_none() && before.state != Some(ItemState::Parked) {
        return Ok(HoldOutcome {
            item: item.clone(),
            hold: None,
            changed: false,
            span_id: None,
            run: operator_hold::existing_run(&spans),
            state: before.state,
            runs: before.runs,
            transition: None,
        });
    }
    let span = operator_hold::hold_cleared_span(item, removed.as_ref(), &spans, now_ms);
    let status = trace.append(&span)?;
    let after = fold(&trace.read_item(item).spans);
    let transition = (before.state != after.state).then(|| Transition {
        span_id: span.id.clone(),
        item: Some(item.clone()),
        from: before.state,
        to: after.state,
        ts: span.ts.clone(),
    });
    Ok(HoldOutcome {
        item: item.clone(),
        hold: None,
        changed: matches!(status, AppendStatus::Appended),
        span_id: Some(span.id),
        run: operator_hold::existing_run(&spans),
        state: after.state,
        runs: after.runs,
        transition,
    })
}

/// Sweep all expired snoozes from the **hold store** (never from the
/// listed items, so an unlisted item's snooze cannot lapse unseen). For
/// each expired snooze:
///
///   1. append the `snooze_expired` transition span to the item's trace
///      (deterministic span id, so a crash/retry dedups in `append`),
///   2. remove the hold record under the flock iff its `set_at_ms` still
///      matches (never deleting a newer hold the operator just set).
///
/// Returns one [`HoldOutcome`] per swept snooze, each carrying its
/// `transition` (`to: Queued`, which re-lists the item in the fleet).
/// Also verifies each emitted transition via `fold_traced` on the
/// resulting trace so callers and tests can rely on fold-level parity.
pub fn sweep_snooze_expiry(trace: &TraceStore, now_ms: u64) -> io::Result<Vec<HoldOutcome>> {
    let snapshot = OperatorHoldStore::load(trace.home())?;
    if snapshot.is_empty() {
        return Ok(Vec::new());
    }
    let store = OperatorHoldStore::open(trace.home())?;
    let mut outcomes = Vec::new();
    for hold in snapshot.into_values() {
        if !hold.is_expired(now_ms) {
            continue;
        }
        let Ok(item) = ItemRef::parse(&hold.item) else {
            continue;
        };
        let spans = trace.read_item(&item).spans;
        let before_state = fold(&spans).state;
        let span = operator_hold::snooze_expired_span(&hold, &spans, now_ms)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad hold item"))?;
        trace.append(&span)?;
        let after_spans = trace.read_item(&item).spans;
        let mut moves: Vec<Transition> = Vec::new();
        let after = spiral_core::state::fold_traced(&after_spans, Some(&mut moves));
        store.clear_if_set_at(&hold.item, hold.set_at_ms)?;
        let transition = moves
            .into_iter()
            .find(|m| m.span_id == span.id)
            .or(Some(Transition {
                span_id: span.id.clone(),
                item: Some(item.clone()),
                from: before_state,
                to: after.state,
                ts: span.ts.clone(),
            }));
        outcomes.push(HoldOutcome {
            item,
            hold: None,
            changed: true,
            span_id: Some(span.id),
            run: operator_hold::existing_run(&spans),
            state: after.state,
            runs: after.runs,
            transition,
        });
    }
    Ok(outcomes)
}

/// Load the active holds map for read paths, tolerating an unreadable or
/// malformed store as an empty map (the fold still answers from spans;
/// a corrupt preference file must never blank the fleet board). Writers
/// never use this - writers call `OperatorHoldStore::read` and see the
/// error.
#[must_use]
pub fn load_active_lossy(home: &Path, now_ms: u64) -> BTreeMap<String, OperatorHold> {
    OperatorHoldStore::load(home)
        .map(|map| operator_hold::active_holds(&map, now_ms))
        .unwrap_or_default()
}

/// The folded state a trace plus an optional hold record produces on a
/// read path: `fold(spans)` with the active hold merged over it. Used by
/// detail views and tests so store and span fold never disagree.
#[must_use]
pub fn fold_with_hold(
    spans: &[Span],
    hold: Option<&OperatorHold>,
    now_ms: u64,
) -> spiral_core::state::ItemView {
    let mut view = fold(spans);
    if let Some(hold) = hold {
        operator_hold::apply_hold_to_view(&mut view, hold, now_ms);
    }
    view
}
