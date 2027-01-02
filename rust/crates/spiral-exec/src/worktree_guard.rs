//! spiral-exec::worktree_guard — checkout-identity guarded worktree
//! listing and removal (issue #7001).
//!
//! Entry points ( Spiral's worktree/fleet checkout cleanup boundary ):
//! - [`CheckoutIdentityReader`] reads checkout identities off the calling
//!   thread on a small bounded worker pool with a deadline per read and
//!   single-flight coalescing per path, so a hung mount can neither pin
//!   every caller nor consume one worker per waiting caller.
//! - [`WorktreeRemover::list`] captures each checkout's identity when a
//!   directory of worktrees is listed.
//! - [`WorktreeRemover::delete`] deletes one worktree addressed by path +
//!   echoed identity, refusing with an explanatory error only when both
//!   the supplied and current identities were read and differ.
//! - [`WorktreeRemover::execute_plan`] runs a multi-entry cleanup plan:
//!   every entry is rechecked immediately before its own removal, a
//!   stale mismatch stops later removals, and a parent directory is
//!   never removed while any child in the plan was refused or left
//!   unremoved.
//!
//! All checkout filesystem reads happen on worker threads — never on the
//! caller thread — so even `open`/`stat` on a dead network share is
//! bounded by the caller's deadline.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

pub use spiral_core::worktree_guard::{
    check_checkout_identity, CheckoutIdentity, DeleteWorktreeError, DeleteWorktreeRequest,
    StaleTargetError, WorktreeCleanupPlan, WorktreeListing, WorktreePlanEntry,
    WorktreePlanEntryReport, WorktreePlanReport, WorktreeRemovalStatus,
};

/// Default deadline for a single checkout identity read.
pub const DEFAULT_IDENTITY_READ_DEADLINE: Duration = Duration::from_millis(250);
/// Default worker threads performing identity reads.
pub const DEFAULT_IDENTITY_WORKERS: usize = 4;
/// Upper bound on bytes read from any one git metadata file.
const MAX_META_FILE_BYTES: u64 = 4096;
/// Upper bound on bytes read from `packed-refs` when resolving HEAD.
const MAX_PACKED_REFS_BYTES: u64 = 8 * 1024 * 1024;

pub type ReadHook = Arc<dyn Fn(&Path) + Send + Sync>;

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentityReaderConfig {
    pub workers: usize,
    pub queue_capacity: usize,
    pub default_deadline: Duration,
}

impl Default for IdentityReaderConfig {
    fn default() -> Self {
        Self {
            workers: DEFAULT_IDENTITY_WORKERS,
            queue_capacity: DEFAULT_IDENTITY_WORKERS * 4,
            default_deadline: DEFAULT_IDENTITY_READ_DEADLINE,
        }
    }
}

enum FlightState {
    Pending,
    Done(Option<CheckoutIdentity>),
}

struct Flight {
    state: Mutex<FlightState>,
    cv: Condvar,
}

impl Flight {
    fn new() -> Self {
        Self {
            state: Mutex::new(FlightState::Pending),
            cv: Condvar::new(),
        }
    }

    fn complete(&self, value: Option<CheckoutIdentity>) {
        {
            let mut state = lock_unpoison(&self.state);
            *state = FlightState::Done(value);
        }
        self.cv.notify_all();
    }
}

struct Job {
    path: PathBuf,
    flight: Arc<Flight>,
}

type FlightMap = Arc<Mutex<HashMap<PathBuf, Arc<Flight>>>>;

struct ReaderInner {
    tx: SyncSender<Job>,
    flights: FlightMap,
    hook: Arc<Mutex<Option<ReadHook>>>,
    default_deadline: Duration,
}

/// Reads checkout identities with a deadline and single-flight coalescing
/// per path (issue #7001). Cloning the reader shares the same worker pool
/// and single-flight table.
///
/// Workers are intentionally never joined on drop: a thread stuck inside
/// a dead mount's kernel call must never block dropping the reader. The
/// command channel closes on drop so every non-stuck worker exits once
/// its queue drains.
#[derive(Clone)]
pub struct CheckoutIdentityReader {
    inner: Arc<ReaderInner>,
}

impl Default for CheckoutIdentityReader {
    fn default() -> Self {
        Self::new()
    }
}

impl CheckoutIdentityReader {
    pub fn new() -> Self {
        Self::with_config(IdentityReaderConfig::default())
    }

    pub fn with_config(config: IdentityReaderConfig) -> Self {
        let workers = config.workers.max(1);
        let queue_capacity = config.queue_capacity.max(workers);
        let (tx, rx) = mpsc::sync_channel::<Job>(queue_capacity);
        let rx = Arc::new(Mutex::new(rx));
        let flights: FlightMap = Arc::new(Mutex::new(HashMap::new()));
        let hook: Arc<Mutex<Option<ReadHook>>> = Arc::new(Mutex::new(None));

        for i in 0..workers {
            let rx = Arc::clone(&rx);
            let flights = Arc::clone(&flights);
            let hook = Arc::clone(&hook);
            let spawn = thread::Builder::new()
                .name(format!("spiral-checkout-id-{i}"))
                .spawn(move || worker_loop(rx, flights, hook));
            if spawn.is_err() {
                // Fewer worker threads than requested is still a working
                // bounded pool; callers never block past their deadline.
                continue;
            }
        }

        Self {
            inner: Arc::new(ReaderInner {
                tx,
                flights,
                hook,
                default_deadline: config.default_deadline,
            }),
        }
    }

    pub fn default_deadline(&self) -> Duration {
        self.inner.default_deadline
    }

    /// Installs a hook run on the worker immediately before reading a
    /// path's checkout identity. Fault-injection seam for tests of
    /// stalled mounts and single-flight behavior (also usable for
    /// metrics/tracing). Pass `None` to clear.
    pub fn set_before_read_hook(&self, hook: Option<ReadHook>) {
        *lock_unpoison(&self.inner.hook) = hook;
    }

    /// Reads the checkout identity at `path`, waiting at most `deadline`.
    ///
    /// Concurrent calls for the same `path` share ONE underlying read
    /// (single-flight). On timeout, queue saturation or unreadable
    /// checkout metadata returns `None`; a stuck worker never blocks the
    /// caller past `deadline`, and concurrent callers never spawn extra
    /// reads of the stalled path.
    pub fn read(&self, path: &Path, deadline: Duration) -> Option<CheckoutIdentity> {
        // No filesystem access on the caller thread (not even canonicalize):
        // a dead mount must not stall the caller before its deadline starts.
        let key = path.to_path_buf();
        let (flight, is_owner) = {
            let mut map = lock_unpoison(&self.inner.flights);
            match map.get(&key) {
                Some(existing) => (Arc::clone(existing), false),
                None => {
                    let created = Arc::new(Flight::new());
                    map.insert(key.clone(), Arc::clone(&created));
                    (created, true)
                }
            }
        };

        if !is_owner {
            return wait_for_flight(&flight, deadline);
        }

        let job = Job {
            path: key.clone(),
            flight: Arc::clone(&flight),
        };
        match self.inner.tx.try_send(job) {
            Ok(()) => wait_for_flight(&flight, deadline),
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                let mut map = lock_unpoison(&self.inner.flights);
                if map.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, &flight)) {
                    map.remove(&key);
                }
                drop(map);
                flight.complete(None);
                None
            }
        }
    }

    pub fn read_default(&self, path: &Path) -> Option<CheckoutIdentity> {
        self.read(path, self.default_deadline())
    }
}

fn wait_for_flight(flight: &Flight, timeout: Duration) -> Option<CheckoutIdentity> {
    let start = Instant::now();
    let mut state = lock_unpoison(&flight.state);
    loop {
        if let FlightState::Done(value) = &*state {
            return value.clone();
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return None;
        }
        state = match flight.cv.wait_timeout(state, remaining) {
            Ok((next, _)) => next,
            Err(poisoned) => poisoned.into_inner().0,
        };
    }
}

fn worker_loop(
    rx: Arc<Mutex<Receiver<Job>>>,
    flights: FlightMap,
    hook: Arc<Mutex<Option<ReadHook>>>,
) {
    loop {
        // Lock is held ONLY across `recv()`, released before running the
        // job — a worker stuck on a dead mount never holds the receiver
        // mutex and never blocks its sibling workers from receiving jobs.
        let job = {
            let receiver = lock_unpoison(&rx);
            receiver.recv()
        };
        let Ok(job) = job else {
            break;
        };
        run_job(job, &flights, &hook);
    }
}

fn run_job(job: Job, flights: &FlightMap, hook: &Arc<Mutex<Option<ReadHook>>>) {
    let before = lock_unpoison(hook).clone();
    let path = job.path.clone();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(hook_fn) = before {
            hook_fn(&path);
        }
        read_identity_at(&path)
    }));
    job.flight.complete(outcome.ok().flatten());

    let mut map = lock_unpoison(flights);
    if map
        .get(&job.path)
        .is_some_and(|cur| Arc::ptr_eq(cur, &job.flight))
    {
        map.remove(&job.path);
    }
}

/// Reads identity from git checkout metadata content (`.git` dir or
/// `gitdir:` pointer file, `HEAD`, loose ref / `packed-refs`, `commondir`).
/// Never reads directory inode, birthtime or mtime into the identity.
fn read_identity_at(path: &Path) -> Option<CheckoutIdentity> {
    let dot_git = path.join(".git");
    let meta = fs::metadata(&dot_git).ok()?;
    let git_dir = if meta.is_dir() {
        fs::canonicalize(&dot_git).ok()?
    } else if meta.is_file() {
        let text = read_bounded_text(&dot_git, MAX_META_FILE_BYTES)?;
        let line = text.lines().next()?.trim();
        let raw = line.strip_prefix("gitdir:")?.trim();
        if raw.is_empty() {
            return None;
        }
        let candidate = Path::new(raw);
        let full = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            path.join(candidate)
        };
        fs::canonicalize(full).ok()?
    } else {
        return None;
    };

    let head = read_bounded_text(&git_dir.join("HEAD"), MAX_META_FILE_BYTES)?
        .trim()
        .to_owned();
    if head.is_empty() {
        return None;
    }
    let commit = resolve_head_commit(&git_dir, &head);
    Some(CheckoutIdentity {
        git_dir,
        head,
        commit,
    })
}

fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn read_bounded_text(path: &Path, max_bytes: u64) -> Option<String> {
    let bytes = read_bounded_bytes(path, max_bytes)?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_loose_ref(path: &Path) -> Option<String> {
    let text = read_bounded_text(path, MAX_META_FILE_BYTES)?;
    let sha = text.lines().next()?.trim();
    if sha.is_empty() {
        return None;
    }
    Some(sha.to_owned())
}

fn common_git_dir(git_dir: &Path) -> PathBuf {
    if let Some(text) = read_bounded_text(&git_dir.join("commondir"), MAX_META_FILE_BYTES) {
        let rel = text.trim();
        if !rel.is_empty() {
            let candidate = Path::new(rel);
            let full = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                git_dir.join(candidate)
            };
            return fs::canonicalize(&full).unwrap_or(full);
        }
    }
    git_dir.to_path_buf()
}

fn resolve_head_commit(git_dir: &Path, head: &str) -> Option<String> {
    if let Some(refname) = head.strip_prefix("ref:").map(str::trim) {
        // Ref names come from HEAD inside .git; refuse traversal anyway.
        if !refname.starts_with("refs/") || refname.contains("..") {
            return None;
        }
        if let Some(sha) = read_loose_ref(&git_dir.join(refname)) {
            return Some(sha);
        }
        let common = common_git_dir(git_dir);
        if let Some(sha) = read_loose_ref(&common.join(refname)) {
            return Some(sha);
        }
        if let Some(packed) = read_bounded_text(&common.join("packed-refs"), MAX_PACKED_REFS_BYTES)
        {
            for line in packed.lines() {
                if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((sha, name)) = line.split_once(' ') {
                    if name.trim() == refname {
                        return Some(sha.trim().to_owned());
                    }
                }
            }
        }
        None
    } else if (head.len() == 40 || head.len() == 64) && head.chars().all(|c| c.is_ascii_hexdigit())
    {
        Some(head.to_owned())
    } else {
        None
    }
}

/// Lists the git worktree/checkout subdirectories of `root`, capturing
/// each checkout's identity at listing time via the bounded, single-flight
/// reader. Non-checkout directories (no `.git`) are skipped. Results are
/// sorted by path for deterministic rendering.
pub fn list_worktrees(
    root: &Path,
    reader: &CheckoutIdentityReader,
    deadline: Duration,
) -> Vec<WorktreeListing> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.join(".git").exists())
        .collect();
    paths.sort();

    paths
        .into_iter()
        .map(|path| {
            let identity = reader.read(&path, deadline);
            let branch = identity
                .as_ref()
                .and_then(CheckoutIdentity::branch_name)
                .map(str::to_owned);
            WorktreeListing {
                path,
                branch,
                identity,
            }
        })
        .collect()
}

/// Guarded worktree deletion over a shared [`CheckoutIdentityReader`].
pub struct WorktreeRemover {
    reader: CheckoutIdentityReader,
    deadline: Duration,
}

impl Default for WorktreeRemover {
    fn default() -> Self {
        Self::new(CheckoutIdentityReader::new())
    }
}

impl WorktreeRemover {
    pub fn new(reader: CheckoutIdentityReader) -> Self {
        let deadline = reader.default_deadline();
        Self { reader, deadline }
    }

    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    pub fn reader(&self) -> &CheckoutIdentityReader {
        &self.reader
    }

    /// Lists worktrees under `root` with their checkout identities.
    pub fn list(&self, root: &Path) -> Vec<WorktreeListing> {
        list_worktrees(root, &self.reader, self.deadline)
    }

    /// Deletes one worktree by path + echoed identity.
    ///
    /// Refuses with [`DeleteWorktreeError::Stale`] only when the caller
    /// supplied an identity AND the current identity was read AND they
    /// differ. Unguarded requests (`identity: None`) and requests whose
    /// current identity cannot be read proceed. A path that is already
    /// gone is treated as removed (idempotent).
    pub fn delete(&self, request: &DeleteWorktreeRequest) -> Result<(), DeleteWorktreeError> {
        if let Some(expected) = &request.identity {
            // Force a fresh read at delete time (never serve a cached
            // listing-time identity for verification): single-flight only
            // coalesces reads that overlap in time.
            let current = self.reader.read(&request.path, self.deadline);
            check_checkout_identity(&request.path, Some(expected), current)?;
        }
        remove_dir_all(&request.path)
    }

    /// Executes a multi-entry cleanup plan.
    ///
    /// - Every leaf entry's identity is rechecked immediately before its
    ///   own removal — never validated up front as a whole.
    /// - The first stale mismatch stops subsequent removals; later leaf
    ///   entries are reported `SkippedAfterMismatch` and left on disk.
    /// - Any parent/container entry in the plan is removed only after all
    ///   of its planned children were removed and none was refused,
    ///   skipped or failed; otherwise it is reported `BlockedByChild`.
    pub fn execute_plan(&self, plan: &WorktreeCleanupPlan) -> WorktreePlanReport {
        self.execute_plan_with(plan, |_, _| {})
    }

    /// Like [`Self::execute_plan`], invoking `before_entry` immediately
    /// before an entry's recheck-and-remove step (a cleanup view can use
    /// this for per-row progress; tests use it to replace a checkout
    /// mid-plan, after earlier entries already ran).
    pub fn execute_plan_with<F>(
        &self,
        plan: &WorktreeCleanupPlan,
        mut before_entry: F,
    ) -> WorktreePlanReport
    where
        F: FnMut(usize, &WorktreePlanEntry),
    {
        let mut statuses: Vec<Option<WorktreeRemovalStatus>> = vec![None; plan.entries.len()];
        let mut stop_for_mismatch = false;

        for idx in plan.execution_order() {
            let Some(entry) = plan.entries.get(idx) else {
                continue;
            };

            if plan.has_children(idx) {
                let unremoved_children: Vec<PathBuf> = plan
                    .children_of(idx)
                    .into_iter()
                    .filter(|&child_idx| {
                        statuses[child_idx]
                            .as_ref()
                            .is_none_or(|status| !status.is_removed())
                    })
                    .map(|child_idx| plan.entries[child_idx].path.clone())
                    .collect();
                if !unremoved_children.is_empty() {
                    statuses[idx] =
                        Some(WorktreeRemovalStatus::BlockedByChild { unremoved_children });
                    continue;
                }
            } else if stop_for_mismatch {
                statuses[idx] = Some(WorktreeRemovalStatus::SkippedAfterMismatch);
                continue;
            }

            before_entry(idx, entry);
            let request = DeleteWorktreeRequest::new(entry.path.clone(), entry.identity.clone());
            statuses[idx] = Some(match self.delete(&request) {
                Ok(()) => WorktreeRemovalStatus::Removed,
                Err(DeleteWorktreeError::Stale(stale)) => {
                    stop_for_mismatch = true;
                    WorktreeRemovalStatus::RefusedStale(stale)
                }
                Err(DeleteWorktreeError::Io { message, .. }) => {
                    WorktreeRemovalStatus::Failed(message)
                }
            });
        }

        let entries = plan
            .entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| WorktreePlanEntryReport {
                path: entry.path.clone(),
                status: statuses[idx]
                    .clone()
                    .unwrap_or(WorktreeRemovalStatus::SkippedAfterMismatch),
            })
            .collect();
        WorktreePlanReport { entries }
    }
}

fn remove_dir_all(path: &Path) -> Result<(), DeleteWorktreeError> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(DeleteWorktreeError::Io {
            path: path.to_path_buf(),
            message: err.to_string(),
        }),
    }
}
