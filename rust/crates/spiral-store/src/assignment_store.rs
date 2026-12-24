//! spiral_store::assignment — the durable half of the agent-assignment
//! rotation (issue #107), under the store home:
//!
//! ```text
//! assignment/
//!   rotation.json      the RotationState document (schema-stamped,
//!                      serde_json, 0600)
//!   lock               the advisory-lock file (its content never
//!                      matters: the kernel's flock on the open fd is
//!                      the lock, and a crash releases it for free)
//! ```
//!
//! Every rotation turn and every mutation persists: the state is
//! rewritten atomically under the row lock before the answer leaves, so
//! the pointer, the seen-delivery ring and the pending taskless
//! reservation all survive a daemon restart — the intake's in-memory
//! duplicate guard forgets on restart, and the rotation's persistent
//! ring is the layer that keeps a redelivered event from spending a
//! second turn.
//!
//! The lock is one advisory `flock` on `lock`: one `try_lock`, never a
//! blocking wait — an acquirer that meets a held lock gets
//! [`AssignmentStoreError::Busy`] at once (skip-locked semantics; the
//! runner's dispatcher degrades to an unpinned run rather than ever
//! blocks the queue). The kernel owns the lock's lifetime — a writer
//! that crashes has its fd closed and its flock released, so there is
//! no lease, no reclaim, and no remove-while-held race for a path-based
//! lock to lose (a mkdir row lock loses exactly that race when a
//! release interleaves with a waiter's re-creation; the concurrency
//! test in the store's test harness pins this store to flock).
//! Permissions follow ADR-0001 D12: directories `0700`, files `0600` —
//! the state names credentials and stays owner-only.

use crate::trace::spiral_home;
use spiral_core::assignment::{Assignment, AssignmentError, RotationState, SCHEMA};
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The assignment store's directory under the store home.
const DIR: &str = "assignment";
/// The durable rotation document.
const STATE_FILE: &str = "rotation.json";
/// The advisory-lock file; created once, never unlinked — the flock on
/// the fd is the lock, not the file's existence.
const LOCK_FILE: &str = "lock";
/// Uniquifier for the atomic-write staging name: a crashed writer's
/// leftover staging file never blocks a later one, and two writes in
/// one process (the tests, or a caller racing itself) never share a
/// staging path.
static WRITES: AtomicU64 = AtomicU64::new(0);

/// The assignment store's errors (issue #107). `Busy` is the retryable
/// one: a fresh holder means the caller retries, never blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignmentStoreError {
    /// The row lock is held by an in-flight (fresh) writer — retryable:
    /// a bounded wait-or-skip later, the operation runs again.
    Busy(String),
    /// The mutation named a revision other than the fresh state's: the
    /// caller's snapshot is stale and was refused before any rewrite
    /// (issue #107: a stale snapshot never silently discards another
    /// operator's change).
    Conflict {
        /// The revision the caller's snapshot was cut against.
        expected: u64,
        /// The fresh state's revision.
        actual: u64,
    },
    /// The pure assignment layer refused (empty selection, unknown or
    /// disconnected member, empty rotation, empty delivery id).
    Assignment(AssignmentError),
    /// The rotation document carries a schema this build does not read:
    /// fail-closed — the file is never reinterpreted, never reset.
    Schema(u64),
    /// The filesystem failed under the operation.
    Io(String),
}

impl AssignmentStoreError {
    /// Whether the caller can usefully retry the operation as-is
    /// (issue #107: dispatch never blocks — a busy rotation read is
    /// answered with a retryable refusal, and the runner treats it as
    /// "unpinned this once").
    pub fn is_retryable(&self) -> bool {
        matches!(self, AssignmentStoreError::Busy(_))
    }
}

impl std::fmt::Display for AssignmentStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AssignmentStoreError::Busy(reason) => write!(f, "busy: {reason}"),
            AssignmentStoreError::Conflict { expected, actual } => {
                write!(
                    f,
                    "stale rotation snapshot: revision {expected} named, state at {actual}"
                )
            }
            AssignmentStoreError::Assignment(e) => write!(f, "{e}"),
            AssignmentStoreError::Schema(found) => {
                write!(
                    f,
                    "unknown rotation schema {found} — the document is not read"
                )
            }
            AssignmentStoreError::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for AssignmentStoreError {}

impl From<AssignmentError> for AssignmentStoreError {
    fn from(e: AssignmentError) -> Self {
        AssignmentStoreError::Assignment(e)
    }
}

// -------------------------------------------------------------- locks

/// The held row lock: the open fd carries the kernel's flock. Released
/// on drop — an explicit unlock, then the fd closes; either releases
/// it, and a crashed writer's release is the kernel's, not ours to
/// fake.
struct RowLock {
    file: File,
}

impl Drop for RowLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// The assignment store: the `assignment/` directory of a spiral home.
pub struct AssignmentStore {
    dir: PathBuf,
    state_path: PathBuf,
    lock_path: PathBuf,
}

impl AssignmentStore {
    /// The store under the spiral home (`$SPIRAL_HOME`, the standard
    /// discovery): `home/assignment/`.
    pub fn default_store() -> io::Result<Self> {
        Self::open(&spiral_home())
    }

    /// The store under `home` — `home/assignment/`, directories made
    /// owner-only (ADR-0001 D12).
    pub fn open(home: &Path) -> io::Result<Self> {
        Self::open_dir(&home.join(DIR))
    }

    /// The store at an explicit directory (tests bring their own).
    pub fn open_dir(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir).and_then(|()| set_dir_mode_0700(dir))?;
        let store = Self {
            state_path: dir.join(STATE_FILE),
            lock_path: dir.join(LOCK_FILE),
            dir: dir.to_path_buf(),
        };
        Ok(store)
    }

    /// The directory the store keeps its document and lock under.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the rotation document exists (issue #210): the
    /// dispatch-time signal that the rotation is *configured*. An
    /// absent document is the unconfigured legacy rotation — the
    /// runner dispatches unpinned, exactly as #107 shipped. A present
    /// document turns every dispatch refusal (an empty or
    /// fully-ineligible pool above all) into a loud parked failure:
    /// the job waits with its reason instead of silently falling back
    /// to the default credential path. The check is the file's
    /// existence alone — no read, no parse (the reads happen under the
    /// dispatch queries, already fail-closed).
    pub fn has_document(&self) -> bool {
        self.state_path.exists()
    }

    /// The fresh state (issue #107), lock-free by design: a reader's
    /// view of the rotation for the CLI and operators — never a
    /// mutation's base (those are cut fresh under the lock). A missing
    /// document is an empty, unconfigured rotation — the runner
    /// dispatches unpinned, the CLI shows an empty roster. A document
    /// of another schema is fail-closed ([`AssignmentStoreError::Schema`]).
    pub fn state(&self) -> Result<RotationState, AssignmentStoreError> {
        self.read_fresh()
    }

    /// The fresh state under the row lock (the same reading rules as
    /// [`AssignmentStore::state`], for callers already holding the
    /// lock): a missing document is the empty rotation, a foreign
    /// schema propagates fail-closed — never silently treated as
    /// empty, which would let a dispatch rewrite the operator's
    /// document.
    fn read_fresh(&self) -> Result<RotationState, AssignmentStoreError> {
        match self.read_state()? {
            Some(state) => Ok(state),
            None => Ok(RotationState::empty()),
        }
    }

    fn read_state(&self) -> Result<Option<RotationState>, AssignmentStoreError> {
        let body = match fs::read_to_string(&self.state_path) {
            Ok(body) => body,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(AssignmentStoreError::Io(format!(
                    "could not read {}: {e}",
                    self.state_path.display()
                )))
            }
        };
        let doc: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
            AssignmentStoreError::Io(format!(
                "could not parse {}: {e}",
                self.state_path.display()
            ))
        })?;
        let schema = doc
            .get("schema")
            .and_then(|v| v.as_u64())
            .ok_or(AssignmentStoreError::Io(format!(
                "{} carries no schema stamp",
                self.state_path.display()
            )))?;
        if schema != SCHEMA {
            return Err(AssignmentStoreError::Schema(schema));
        }
        let state = serde_json::from_value::<RotationState>(
            doc.get("state").cloned().unwrap_or(serde_json::Value::Null),
        )
        .map_err(|e| {
            AssignmentStoreError::Io(format!(
                "could not decode {}: {e}",
                self.state_path.display()
            ))
        })?;
        Ok(Some(state))
    }

    // ------------------------------------------------ mutations

    /// Apply `mutation` under the row lock with optimistic concurrency
    /// control (issue #107): `mutation` reads the state fresh under the
    /// lock, its revision is checked against `expected_revision` (a
    /// stale snapshot is refused with [`AssignmentStoreError::Conflict`]
    /// before any rewrite), the pure mutation runs, and the result
    /// persists atomically before the lock drops. A fresh lock is
    /// `Busy` — retryable, never blocking.
    pub fn mutate<T>(
        &self,
        expected_revision: u64,
        mutation: impl FnOnce(&mut RotationState) -> Result<T, AssignmentError>,
    ) -> Result<T, AssignmentStoreError> {
        let _lock = self.acquire_lock()?;
        let mut state = self.read_fresh()?;
        if state.revision != expected_revision {
            return Err(AssignmentStoreError::Conflict {
                expected: expected_revision,
                actual: state.revision,
            });
        }
        let result = mutation(&mut state)?;
        self.write_state(&state)?;
        Ok(result)
    }

    /// The next real task's agent (issue #107): the runner's dispatch
    /// query. Non-blocking end to end — the turn is taken under the row
    /// lock and persisted before the answer leaves. A fresh lock, an
    /// unconfigured rotation, or any refusal returns without ever
    /// blocking the caller.
    pub fn next_task_agent(
        &self,
        delivery: &str,
    ) -> Result<Option<Assignment>, AssignmentStoreError> {
        let _lock = self.acquire_lock()?;
        let mut state = self.read_fresh()?;
        let assignment = state.next_task_agent(delivery)?;
        self.write_state(&state)?;
        Ok(assignment)
    }

    /// The taskless run's agent (issue #107): reserves the next real
    /// task's turn instead of consuming it, non-blocking like the
    /// dispatch query.
    pub fn taskless_agent(
        &self,
        delivery: &str,
    ) -> Result<Option<Assignment>, AssignmentStoreError> {
        let _lock = self.acquire_lock()?;
        let mut state = self.read_fresh()?;
        let assignment = state.taskless_agent(delivery)?;
        self.write_state(&state)?;
        Ok(assignment)
    }

    // ------------------------------------------------ internals

    /// Write the state atomically: the envelope carries the schema
    /// stamp, the file is 0600 from the first byte and renamed over the
    /// previous document (a crash mid-write leaves the old state, never
    /// a torn one).
    fn write_state(&self, state: &RotationState) -> Result<(), AssignmentStoreError> {
        let envelope = serde_json::json!({ "schema": SCHEMA, "state": state });
        let body = serde_json::to_string(&envelope)
            .map_err(|e| AssignmentStoreError::Io(format!("rotation.json: {e}")))?;
        write_atomic(&self.state_path, &body)
            .map_err(|e| AssignmentStoreError::Io(format!("could not write rotation.json: {e}")))?;
        Ok(())
    }

    /// Take the row lock: one non-blocking `try_lock` on the lock
    /// file's fd. A held lock is [`AssignmentStoreError::Busy`] — never
    /// a blocking wait; a crashed writer's lock is simply GONE (the
    /// kernel releases the flock when its fd dies), so there is no
    /// lease to expire and nothing to reclaim. The file itself is
    /// created on first use and never unlinked: its existence carries
    /// nothing, the flock on the inode does.
    fn acquire_lock(&self) -> Result<RowLock, AssignmentStoreError> {
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            // The lock file's content never matters and its byte length
            // never changes: an open that truncates would race a
            // co-holder and buys nothing.
            .truncate(false)
            .mode(0o600)
            .open(&self.lock_path)
            .map_err(|e| {
                AssignmentStoreError::Io(format!(
                    "could not open the rotation lock {}: {e}",
                    self.lock_path.display()
                ))
            })?;
        match file.try_lock() {
            Ok(()) => Ok(RowLock { file }),
            Err(TryLockError::WouldBlock) => Err(AssignmentStoreError::Busy(reason_lock_held())),
            Err(TryLockError::Error(e)) => Err(AssignmentStoreError::Io(format!(
                "could not lock the rotation {}: {e}",
                self.lock_path.display()
            ))),
        }
    }
}

fn reason_lock_held() -> String {
    "the rotation row lock is held by another writer".to_string()
}

/// Write a file owner-only (0600 on creation, ADR-0001 D12), never
/// through a world-readable instant, renamed over `path` atomically.
fn write_atomic(path: &Path, body: &str) -> io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("write path has no parent"))?;
    set_dir_mode_0700(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("spiral"),
        WRITES.fetch_add(1, Ordering::Relaxed),
        std::process::id()
    ));
    {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.flush()?;
    }
    fs::rename(&tmp, path)
}

/// A directory to `0700` (ADR-0001 D12) — chmod is best effort, the
/// store's content is names, not secrets.
fn set_dir_mode_0700(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = fs::metadata(dir)?.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(dir, permissions)
}
