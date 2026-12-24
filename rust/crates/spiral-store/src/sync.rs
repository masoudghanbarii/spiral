//! spiral_store::sync — the durable Git sync source (issue #182): the
//! `sync/` artifact of the store home, holding the binding definitions,
//! the versioned per-binding source record (generation, cursor, claim,
//! durable inbox), the reconciliation state, and the mkdir locks in the
//! annotated binding-then-source order.
//!
//! File layout under the store home (`$SPIRAL_HOME`):
//!
//! ```text
//! sync/
//!   schema.json             the artifact's schema declaration, incl. the
//!                           machine-readable lock-order annotation
//!   bindings.jsonl          one SyncBinding per line (the binding
//!                           definition table: repo, credential ref by
//!                           key id, the service-actor registry, version)
//!   sources/<owner>__<repo>.json   the versioned sync source record per
//!                           binding (schema, generation, cursor, claim,
//!                           inbox rows, next position). Every mutation —
//!                           a batched enqueue, an attempt's begin or
//!                           completion, a coalescing — is ONE atomic
//!                           rewrite (temp + rename): an aborted write
//!                           leaves attempt state exactly as before, no
//!                           half-written attempt rows or advanced cursors
//!   reconcile/<owner>__<repo>.json the binding's reconciliation state:
//!                           position cursor, backoff, last-pass stamp
//!   locks/binding/          the binding-level mkdir lock
//!   locks/source/<owner>__<repo>/  one source mkdir lock per binding
//!   locks/reconcile/        the reconciliation coordination lock — one
//!                           pass at a time across replicas
//! ```
//!
//! Every lock is one atomic `mkdir` whose directory mtime is the freshness
//! signal (the automation store's pattern, issue #101: there is NO marker
//! file — a marker written after the mkdir leaves a window in which a
//! concurrent waiter sees no marker and steals a lock that is already
//! held). A lease past [`SYNC_STALE_AFTER`] is reclaimed by the next
//! acquirer.
//!
//! **Lock ordering (issue #182, annotated here and in `spiral-core::sync`,
//! and persisted in `schema.json`): any operation touching both the
//! binding definition and the sync source takes the binding-level lock
//! first, then the source lock.** The only such path is the batched
//! enqueue's auto-provisioning (it writes the binding definition and the
//! source record) — [`SyncStore::enqueue_batch`] walks
//! [`SyncStore::with_both_locks`], which asserts the order through
//! `spiral_core::sync::check_lock_order` and takes the locks in exactly
//! that sequence. Single-side paths take one lock only
//! (`binding` for the table's writers, `source` for record writers). The
//! reverse order is a deadlock, never an alternative.
//!
//! Permissions follow ADR-0001 D12: directories `0700`, files `0600`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use spiral_core::sync::{
    begin_attempt, check_lock_order, coalesce, complete_attempt, consume_rows, enqueue,
    release_claim, stamp, AttemptFence, InboxEvent, LockKind, SourceRowInput, SyncBinding,
    SyncSource,
};
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The sync artifact's directory under the store home.
const SYNC: &str = "sync";
/// The binding definition table.
const BINDINGS: &str = "bindings.jsonl";
/// The schema declaration.
const SCHEMA_FILE: &str = "schema.json";
/// A lock older than this is reclaimed (the mkdir lease).
pub const SYNC_STALE_AFTER: Duration = Duration::from_secs(120);

/// The sync store's failures (issue #182).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStoreError {
    /// A lock is held by an in-flight writer (or a replica): retryable,
    /// the `busy is retryable` shape the assignment store reports.
    Busy(String),
    /// The attempt's fence failed: the record is untouched, the caller
    /// re-reads and re-begins. Nothing was written.
    Stale,
    /// The record's schema is not this build's (a future record); the
    /// caller stops rather than overwrites a record it cannot read.
    Schema,
    /// Anything else I/O.
    Io(String),
}

impl std::fmt::Display for SyncStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncStoreError::Busy(reason) => f.write_str(reason),
            SyncStoreError::Stale => {
                f.write_str("attempt aborted: the claim or generation changed")
            }
            SyncStoreError::Schema => f.write_str("the sync source record's schema is not known"),
            SyncStoreError::Io(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for SyncStoreError {}

impl From<io::Error> for SyncStoreError {
    fn from(e: io::Error) -> Self {
        SyncStoreError::Io(e.to_string())
    }
}

/// The reconcile state record per binding (issue #182), the durable side
/// of the bounded schedule: where the next pass pages, how long it waits
/// after a rate limit, and when the last pass ran.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReconcileState {
    /// The first row index the next pass pages from (across the binding's
    /// candidate rows in fold order — the position cursor keeps a sticky
    /// still-open window from starving the remainder of the open set).
    pub position: usize,
    /// Seconds the next pass waits because of rate-limit backoff.
    pub backoff_s: f64,
    /// The last pass's stamp (epoch seconds; `None` before the first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass_s: Option<f64>,
}

impl Default for ReconcileState {
    fn default() -> Self {
        ReconcileState {
            position: 0,
            backoff_s: spiral_core::sync::RECONCILE_BACKOFF_FLOOR_S,
            last_pass_s: None,
        }
    }
}

/// The `sync/` artifact, rooted at a store home.
#[derive(Debug, Clone)]
pub struct SyncStore {
    home: PathBuf,
    stale_after: Duration,
}

impl SyncStore {
    /// Open the artifact (no side effects on a plain open: every pass
    /// treats an absent artifact as `None` and touches nothing — the
    /// feature is strictly opt-in, the trigger store's shape).
    pub fn open(home: impl Into<PathBuf>) -> SyncStore {
        SyncStore {
            home: home.into(),
            stale_after: SYNC_STALE_AFTER,
        }
    }

    /// The store home the artifact lives under.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Whether the artifact exists under the home.
    pub fn present(&self) -> bool {
        self.sync_dir().join(SCHEMA_FILE).is_file()
    }

    /// Create the artifact fresh (idempotent): `schema.json` (never an
    /// overwrite — an existing declaration stays) and an empty bindings
    /// table. Two replicas migrating concurrently both land idempotently.
    pub fn migrate_up(&self) -> io::Result<()> {
        self.mkdir_0700(&self.sync_dir())?;
        let schema_path = self.sync_dir().join(SCHEMA_FILE);
        if !schema_path.is_file() {
            self.write_json_atomic(
                &schema_path,
                &json!({
                    "schema": spiral_core::sync::SYNC_SCHEMA,
                    "lock_order": spiral_core::sync::LOCK_ORDER,
                }),
            )?;
        }
        if !self.binding_path().is_file() {
            self.write_lines_atomic(&self.binding_path(), &[])?;
        }
        Ok(())
    }

    /// Remove the artifact whole (the rollback): `false` when absent,
    /// nothing else is touched, and nothing references into `sync/` —
    /// `spiral ingest`, `serve` and `run` keep their behaviour after a
    /// rollback (the trigger store's two-way migration contract).
    pub fn migrate_down(&self) -> io::Result<bool> {
        match fs::remove_dir_all(self.sync_dir()) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    // ----------------------------------------------------------- paths

    fn sync_dir(&self) -> PathBuf {
        self.home.join(SYNC)
    }
    fn binding_path(&self) -> PathBuf {
        self.sync_dir().join(BINDINGS)
    }
    /// The flat file name for a repo (the trace store's `owner__repo`
    /// convention — `owner/name` never becomes a nested directory).
    fn file_stem(repo: &str) -> String {
        repo.replace('/', "__")
    }

    fn source_path(&self, repo: &str) -> PathBuf {
        self.sync_dir()
            .join("sources")
            .join(format!("{}.json", Self::file_stem(repo)))
    }
    fn reconcile_path(&self, repo: &str) -> PathBuf {
        self.sync_dir()
            .join("reconcile")
            .join(format!("{}.json", Self::file_stem(repo)))
    }
    fn binding_lock_dir(&self) -> PathBuf {
        self.sync_dir().join("locks").join("binding")
    }
    fn source_lock_dir(&self, repo: &str) -> PathBuf {
        self.sync_dir()
            .join("locks")
            .join("source")
            .join(format!("{}.lock", Self::file_stem(repo)))
    }

    /// The source lock's path (the tests' and the status projection's
    /// evidence seam).
    pub fn source_lock_path(&self, repo: &str) -> PathBuf {
        self.source_lock_dir(repo)
    }
    fn reconcile_lock_dir(&self) -> PathBuf {
        self.sync_dir().join("locks").join("reconcile")
    }

    // ---------------------------------------------------------- files

    /// Read one JSON document, `None` when absent; a malformed document
    /// is `Some(None)`-shaped failure the caller degrades on (this read
    /// never panics; the artifact's tolerances live in the read paths).
    fn read_json(&self, path: &Path) -> Option<Value> {
        let text = fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Write one JSON document atomically (temp write `0600`, fsync,
    /// rename): a crash mid-write leaves the previous document whole.
    fn write_json_atomic(&self, path: &Path, doc: &Value) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            self.mkdir_0700(parent)?;
        }
        let temp = path.with_extension("json.tmp");
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(&serde_json::to_vec(doc).expect("document serialisation"))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    }

    /// The batched enqueue's whole-file commit: every line of the record's
    /// document, one temp write, one rename. A failed commit removes the
    /// temp and leaves the previous record exactly as before (the
    /// rollback that leaves the rows and the seqs as they were).
    fn write_lines_atomic(&self, path: &Path, lines: &[String]) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            self.mkdir_0700(parent)?;
        }
        let temp = path.with_extension("tmp");
        {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)?;
            for line in lines {
                file.write_all(line.as_bytes())?;
                file.write_all(b"\n")?;
            }
            file.sync_all()?;
        }
        let result = fs::rename(&temp, path);
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    fn mkdir_0700(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    fn sync_dir_0700(&self) -> io::Result<()> {
        self.mkdir_0700(&self.sync_dir())
    }

    // ------------------------------------------------------- bindings

    /// The binding table (each row of `bindings.jsonl` in file order). A
    /// malformed row is skipped, never fatal (the trace store's reader
    /// tolerance, ADR-0001 D4).
    pub fn bindings(&self) -> Vec<SyncBinding> {
        let Ok(text) = fs::read_to_string(self.binding_path()) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.is_empty())
            .filter_map(|line| serde_json::from_str::<SyncBinding>(line).ok())
            .collect()
    }

    /// The binding definition of `repo`.
    pub fn binding(&self, repo: &str) -> Option<SyncBinding> {
        self.bindings().into_iter().find(|row| row.repo == repo)
    }

    /// Whether any binding is configured (the pass edge's cheap gate).
    pub fn has_bindings(&self) -> bool {
        !self.bindings().is_empty()
    }

    /// Upsert the binding definition — the table's one locked write path
    /// (the **binding** lock first; a writer that also touches a source
    /// record comes through [`SyncStore::with_both_locks`], never here).
    pub fn put_binding(&self, binding: &SyncBinding) -> io::Result<()> {
        let _binding = self.acquire_binding_lock()?;
        self.put_binding_locked(binding)
    }

    fn put_binding_locked(&self, binding: &SyncBinding) -> io::Result<()> {
        let mut rows: Vec<SyncBinding> = self
            .bindings()
            .into_iter()
            .filter(|row| row.repo != binding.repo)
            .collect();
        rows.push(binding.clone());
        rows.sort_by(|a, b| a.repo.cmp(&b.repo));
        let lines: Vec<String> = rows
            .iter()
            .map(|row| serde_json::to_string(row).expect("binding serialisation"))
            .collect();
        self.sync_dir_0700()?;
        self.write_lines_atomic(&self.binding_path(), &lines)
    }

    // -------------------------------------------------------- sources

    /// The versioned sync source record of `repo`. `None` before the
    /// first receipt; a record whose schema this build does not know is
    /// also `None` (a future record is not one the store may re-write —
    /// the mutations below refuse through [`SyncStoreError::Schema`]).
    pub fn source(&self, repo: &str) -> Option<SyncSource> {
        let doc = self.read_json(&self.source_path(repo))?;
        match serde_json::from_value::<SyncSource>(doc) {
            Ok(record) if record.is_current() => Some(record),
            _ => None,
        }
    }

    /// Read the record typed for the mutation surface: `None` becomes the
    /// zero record; a foreign schema is a [`SyncStoreError::Schema`].
    fn source_or_zero(&self, repo: &str) -> io::Result<SyncSource> {
        let path = self.source_path(repo);
        if !path.is_file() {
            return Ok(SyncSource::zero());
        }
        let Some(doc) = self.read_json(&path) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                SyncStoreError::Io("the sync source record does not read".into()).to_string(),
            ));
        };
        match serde_json::from_value::<SyncSource>(doc) {
            Ok(record) if record.is_current() => Ok(record),
            Ok(_) | Err(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                SyncStoreError::Schema.to_string(),
            )),
        }
    }

    /// Commit one source record (the mutation surface's one atomic write).
    fn commit_source(&self, repo: &str, record: &SyncSource) -> io::Result<()> {
        let doc = serde_json::to_value(record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.write_json_atomic(&self.source_path(repo), &doc)
    }

    /// Whether the source record exists yet.
    pub fn has_source(&self, repo: &str) -> bool {
        self.source_path(repo).is_file()
    }

    // ---------------------------------------------------------- locks

    /// One mkdir lock acquisition helper: create the lock directory; the
    /// existing-dir case is answered by the caller (fresh → Busy, stale
    /// lease → reclaim). The lease is the mtime's age.
    fn lock_dir_fresh(&self, dir: &Path) -> io::Result<bool> {
        let metadata = match fs::metadata(dir) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Ok(true), // unreadable: not claimed stale
        };
        let age = metadata
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .unwrap_or(Duration::ZERO);
        Ok(age <= self.stale_after)
    }

    /// Take one mkdir lock with the stale-lease reclaim: a live holder
    /// answers `Busy`; a crashed writer's lease-past dir is reclaimed
    /// (one remove-then-retry); anything un-removable means a live
    /// holder. Created `0700`.
    fn acquire(&self, dir: &Path, reason: &str) -> io::Result<SyncGuard> {
        self.sync_dir_0700()?;
        if let Some(parent) = dir.parent() {
            self.mkdir_0700(parent)?;
        }
        loop {
            match fs::create_dir(dir) {
                Ok(()) => {
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
                    return Ok(SyncGuard {
                        dir: dir.to_path_buf(),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if !self.lock_dir_fresh(dir)? {
                        // A crashed holder's lease has run out: reclaim.
                        if fs::remove_dir_all(dir).is_err() {
                            return Err(io::Error::new(
                                io::ErrorKind::AlreadyExists,
                                reason.to_string(),
                            ));
                        }
                        continue;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        reason.to_string(),
                    ));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Take the **binding-level** lock (single-side; the ordering path's
    /// first half when [`SyncStore::with_both_locks`] runs it).
    pub fn acquire_binding_lock(&self) -> io::Result<SyncGuard> {
        self.acquire(&self.binding_lock_dir(), "the binding lock is held")
    }

    /// Take one binding's **source** lock (single-side). A path that also
    /// touches the binding table comes through
    /// [`SyncStore::with_both_locks`] — the reverse order is annotated as
    /// the deadlock and asserted away.
    pub fn acquire_source_lock(&self, repo: &str) -> io::Result<SyncGuard> {
        self.acquire(&self.source_lock_dir(repo), "the sync source lock is held")
    }

    /// Take the reconciliation coordination lock (issue #182): only one
    /// pass runs at a time across replicas; a second replica answers
    /// `Busy` and retries after the lease. Double-processing one range is
    /// impossible by construction.
    pub fn acquire_reconcile_lock(&self) -> io::Result<SyncGuard> {
        self.acquire(
            &self.reconcile_lock_dir(),
            "the reconciliation lock is held by another replica",
        )
    }

    /// The paired acquisition (issue #182): the binding lock first, then
    /// the source lock — the annotated order, asserted through the pure
    /// `check_lock_order` before the first mkdir, the sequence the body's
    /// handles drop in reverse (Rust's drop order releases safely).
    pub fn with_both_locks<T>(
        &self,
        repo: &str,
        then: impl FnOnce() -> Result<T, SyncStoreError>,
    ) -> Result<T, SyncStoreError> {
        // The assert, before any lock: binding first, then source.
        check_lock_order(&[LockKind::Binding, LockKind::Source])
            .map_err(|e| SyncStoreError::Io(e.to_string()))?;
        let _binding = self.acquire_binding_lock().map_err(lock_error)?;
        let _source = self.acquire_source_lock(repo).map_err(lock_error)?;
        then()
    }

    // ---------------------------------------------------------- inbox

    /// The **batched enqueue** (issue #182): the only way rows enter a
    /// record's durable inbox. The whole batch is **one write
    /// transaction** — the rows join the record's inbox with contiguous
    /// positions, deduplicated by delivery id (a retransmitted delivery
    /// is the host's retry, not a second event), and one atomic commit
    /// lands them together. A failed commit leaves the record exactly as
    /// before: rows, seqs, cursor, generation — the rollback the issue
    /// asks for. First receipt of a repo auto-provisions the binding
    /// (under the both-locks order, the one path that takes both).
    pub fn enqueue_batch(
        &self,
        repo: &str,
        rows: &[SourceRowInput],
        now: f64,
        default_credential: Option<&str>,
    ) -> Result<Vec<InboxEvent>, SyncStoreError> {
        self.with_both_locks(repo, || {
            // The binding definition: auto-provisioned on first receipt
            // (the D1 observe-first stranglehold), configured later
            // through `put_binding` (whose caller takes the binding lock
            // alone).
            if self.binding(repo).is_none() {
                let mut binding = SyncBinding::new(repo, default_credential.unwrap_or(""), now);
                binding.version = 0;
                self.put_binding_locked(&binding)
                    .map_err(SyncStoreError::from)?;
            }
            let record = self.source_or_zero(repo).map_err(SyncStoreError::from)?;
            let deliveries: Vec<String> = rows.iter().map(|row| row.delivery.clone()).collect();
            let appended = enqueue(&record, &deliveries, now);
            let appended: Vec<InboxEvent> = appended
                .into_iter()
                .map(|row| {
                    let input = rows
                        .iter()
                        .find(|input| input.delivery == row.delivery)
                        .expect("rows come from rows");
                    stamp(row, input)
                })
                .collect();
            if appended.is_empty() {
                return Ok(Vec::new());
            }
            let committed = spiral_core::sync::enqueue_applied(&record, appended.clone());
            self.commit_source(repo, &committed)
                .map_err(SyncStoreError::from)?;
            Ok(appended)
        })
    }

    /// Begin the attempt (issue #182): the pure fence first (the source
    /// lock held), then **one** atomic commit of the taken claim and the
    /// generation bump (with the queued rows anchored to the new
    /// generation). A stale fence writes nothing; an I/O failure before
    /// the commit leaves the record exactly as before.
    pub fn begin_attempt(
        &self,
        repo: &str,
        holder: &str,
        now: f64,
    ) -> Result<AttemptFence, SyncStoreError> {
        let _source = self
            .acquire_source_lock(repo)
            .map_err(|e| SyncStoreError::Busy(reason_lock_held(&e)))?;
        let record = self.source_or_zero(repo).map_err(SyncStoreError::from)?;
        let next = begin_attempt(&record, holder, now).map_err(|_| SyncStoreError::Stale)?;
        let fence = AttemptFence {
            generation: next.generation,
            holder: holder.to_string(),
        };
        self.commit_source(repo, &next)
            .map_err(SyncStoreError::from)?;
        Ok(fence)
    }

    /// Complete the attempt (issue #182): the **generation fence at
    /// completion time** — the record's claim must still be the caller's,
    /// unexpired, and the generation must not have moved; a stale caller
    /// is refused with `Err(Stale)` and **nothing written** (no advanced
    /// cursor, no consumed rows, no released claim). A passing fence
    /// commits once: the consumed rows leave the record, the cursor
    /// advances to their high-water mark, and the claim drops — the whole
    /// mutation still one atomic rewrite.
    pub fn complete_attempt(
        &self,
        repo: &str,
        consumed_seqs: &[u64],
        fence: &AttemptFence,
        now: f64,
    ) -> Result<SyncSource, SyncStoreError> {
        let _source = self
            .acquire_source_lock(repo)
            .map_err(|e| SyncStoreError::Busy(reason_lock_held(&e)))?;
        let record = self.source_or_zero(repo).map_err(SyncStoreError::from)?;
        complete_attempt(&record, fence, now).map_err(|_| SyncStoreError::Stale)?;
        let next = consume_rows(&record, consumed_seqs);
        let next = release_claim(&next);
        self.commit_source(repo, &next)
            .map_err(SyncStoreError::from)?;
        Ok(next)
    }

    /// Abort the attempt cleanly: the claim's fence failed, its holder
    /// reports the abort, and the record stays exactly as before except
    /// for what the abort names. Under the source lock: when the caller's
    /// claim is still live, the claim releases and the anchored rows are
    /// unanchored (they re-anchor at the next attempt); when the record's
    /// claim has moved on, the caller holds a stale fence and nothing is
    /// written — the newer claim and its anchors stand.
    pub fn abort_attempt(&self, repo: &str, fence: &AttemptFence) -> Result<usize, SyncStoreError> {
        let _source = self
            .acquire_source_lock(repo)
            .map_err(|e| SyncStoreError::Busy(reason_lock_held(&e)))?;
        let record = self.source_or_zero(repo).map_err(SyncStoreError::from)?;
        let Some(claim) = &record.claim else {
            return Ok(0);
        };
        if claim.holder != fence.holder || record.generation != fence.generation {
            // A stale caller: a newer claim stands, nothing released.
            return Ok(0);
        }
        let unanchored = record
            .rows
            .iter()
            .filter(|row| row.attempt == Some(fence.generation))
            .count();
        let next = spiral_core::sync::release_claim(&record);
        let next = spiral_core::sync::unanchor_rows(&next);
        self.commit_source(repo, &next)
            .map_err(SyncStoreError::from)?;
        Ok(unanchored)
    }

    /// Coalesce the record's queued pushes at the processing boundary
    /// (issue #182): under the source lock, one commit. Returns how many
    /// rows the coalescing dropped.
    pub fn coalesce(&self, repo: &str) -> Result<usize, SyncStoreError> {
        let _source = self
            .acquire_source_lock(repo)
            .map_err(|e| SyncStoreError::Busy(reason_lock_held(&e)))?;
        let record = self.source_or_zero(repo).map_err(SyncStoreError::from)?;
        let next = coalesce(&record);
        let dropped = record.rows.len() - next.rows.len();
        if dropped > 0 {
            self.commit_source(repo, &next)
                .map_err(SyncStoreError::from)?;
        }
        Ok(dropped)
    }

    // ----------------------------------------------------- reconcile

    /// The binding's reconciliation state (the bounded schedule's durable
    /// half): `None` before the first pass.
    pub fn reconcile_state(&self, repo: &str) -> Option<ReconcileState> {
        let doc = self.read_json(&self.reconcile_path(repo))?;
        serde_json::from_value::<ReconcileState>(doc).ok()
    }

    /// Save the reconciliation state (one atomic rewrite).
    pub fn save_reconcile_state(&self, repo: &str, state: &ReconcileState) -> io::Result<()> {
        let doc = serde_json::to_value(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.write_json_atomic(&self.reconcile_path(repo), &doc)
    }

    /// The binding table's removal (the one locked write under the
    /// **binding** lock, one atomic rewrite). Future receipts stop; the
    /// record stays readable history — a durable fact is never deleted
    /// by a configuration change, only `sync down` removes the whole.
    pub fn remove_binding(&self, repo: &str) -> Result<bool, SyncStoreError> {
        let _binding = self
            .acquire_binding_lock()
            .map_err(|e| SyncStoreError::Busy(reason_lock_held(&e)))?;
        let before = self.bindings();
        let rows: Vec<SyncBinding> = before
            .iter()
            .filter(|row| row.repo != repo)
            .cloned()
            .collect();
        if rows.len() == before.len() {
            return Ok(false);
        }
        self.sync_dir_0700()?;
        let lines: Vec<String> = rows
            .iter()
            .map(|row| serde_json::to_string(row).expect("binding serialisation"))
            .collect();
        self.write_lines_atomic(&self.binding_path(), &lines)?;
        Ok(true)
    }
}

/// The lock failure's store error: an already-held lock is the retryable
/// Busy; anything else is an I/O failure, never a misnamed Busy.
fn lock_error(e: io::Error) -> SyncStoreError {
    if e.kind() == io::ErrorKind::AlreadyExists {
        SyncStoreError::Busy(reason_lock_held(&e))
    } else {
        SyncStoreError::Io(e.to_string())
    }
}

/// The lock-error reason the CLI prints (never the holder's identity —
/// a name only).
fn reason_lock_held(_error: &io::Error) -> String {
    "the sync lock is held by another writer".to_string()
}

/// One held lock (issue #182): released by dropping — the lease is the
/// mkdir's mtime age.
#[derive(Debug)]
pub struct SyncGuard {
    dir: PathBuf,
}

impl SyncGuard {
    /// The lock's directory (the tests' evidence).
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for SyncGuard {
    fn drop(&mut self) {
        // A failed release stays recoverable through the lease — the
        // next acquirer removes the past-lease dir; never a panic here.
        if let Err(_e) = fs::remove_dir_all(&self.dir) {}
    }
}
