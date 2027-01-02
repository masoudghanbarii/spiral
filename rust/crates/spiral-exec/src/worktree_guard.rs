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
//! Destructive-cleanup guard (issue #3546): every removal in `delete` (and
//! therefore every `execute_plan` entry and [`remove_worktree_guarded`])
//! first passes [`inspect_worktree_with`] and
//! [`guard_worktree_removal`]. Clean worktrees proceed with forced removal
//! (required for checked-out submodules). Dirty worktrees refuse unless a
//! confirmation token matching a fresh inspection of the exact loss report
//! is supplied, and unknown inspections (any failed/timed-out status read,
//! including inside ignored submodules) refuse with a warning rather than
//! ever proceeding silently. Inspection runs local git only — no network,
//! no serial VCS queue, no waiting on remote refreshes.
//!
//! All checkout filesystem reads happen on worker threads — never on the
//! caller thread — so even `open`/`stat` on a dead network share is
//! bounded by the caller's deadline.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

pub use spiral_core::worktree_guard::{
    check_checkout_identity, guard_worktree_removal, CheckoutIdentity, DeleteWorktreeError,
    DeleteWorktreeRequest, InspectionState, LostChange, StaleTargetError, WorktreeChangeKind,
    WorktreeCleanupPlan, WorktreeConfirmation, WorktreeInspection, WorktreeListing,
    WorktreePlanEntry, WorktreePlanEntryReport, WorktreePlanReport, WorktreeRemovalStatus,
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

/// Per-call budget for a single local git status/plumbing invocation in
/// the destructive-cleanup inspection (issue #3546).
pub const DEFAULT_INSPECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum submodule nesting descended into explicitly. Beyond this the
/// inspection reports `Unknown` with a warning rather than claiming clean.
const MAX_SUBMODULE_DEPTH: usize = 8;

/// Configuration for the local-only pre-removal worktree inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectionConfig {
    /// Git executable to invoke (default `"git"`). Tests can point this at
    /// a stub binary/script without mutating process-global `PATH`.
    pub git_program: OsString,
    /// Maximum time any single git invocation may take before being killed
    /// and reported as an inspection failure (`Unknown`).
    pub timeout: Duration,
}

impl Default for InspectionConfig {
    fn default() -> Self {
        Self {
            git_program: OsString::from("git"),
            timeout: DEFAULT_INSPECTION_TIMEOUT,
        }
    }
}

/// Runs one local git command with no network-triggering operations, no
/// optional index locks (`--no-optional-locks`, `GIT_OPTIONAL_LOCKS=0` so a
/// concurrent refresh or status lock never blocks it), no terminal prompts
/// and a hard wall-clock deadline via `branch_status::output_within`.
///
/// It is spawned directly as its own process — never enqueued on a serial
/// VCS/status queue where it could sit behind a slow `git fetch` — and it
/// never runs `fetch`, `pull`, `ls-remote` or remote update.
fn run_local_git(repo: &Path, config: &InspectionConfig, args: &[&str]) -> Result<Output, String> {
    let mut cmd = Command::new(&config.git_program);
    cmd.arg("--no-optional-locks")
        .arg("-c")
        .arg("gc.auto=0")
        .arg("-c")
        .arg("diff.ignoreSubmodules=none")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .current_dir(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    let output = crate::branch_status::output_within(&mut cmd, config.timeout)?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(format!(
            "git {} failed ({}): {}",
            args.first().copied().unwrap_or(""),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Extracts submodule relative paths from the index (`160000` gitlink
/// entries) and `.gitmodules`. Neither source is affected by
/// `submodule.<name>.ignore` settings. Sorted and deduplicated.
fn discover_submodules(
    repo: &Path,
    config: &InspectionConfig,
    warnings: &mut Vec<String>,
) -> Vec<PathBuf> {
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();

    match run_local_git(repo, config, &["ls-files", "--stage", "-z"]) {
        Ok(out) => {
            for record in out.stdout.split(|&b| b == 0) {
                if record.is_empty() {
                    continue;
                }
                let Some(tab) = record.iter().position(|&b| b == b'\t') else {
                    continue;
                };
                let meta = String::from_utf8_lossy(&record[..tab]);
                if meta.split_whitespace().next() == Some("160000") {
                    let path = String::from_utf8_lossy(&record[tab + 1..]);
                    if !path.is_empty() {
                        paths.insert(PathBuf::from(path.as_ref()));
                    }
                }
            }
        }
        Err(err) => warnings.push(format!("submodule index read failed: {err}")),
    }

    let gitmodules = repo.join(".gitmodules");
    if gitmodules.is_file() {
        if let Ok(text) = fs::read_to_string(&gitmodules) {
            let mut in_submodule_section = false;
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with('[') {
                    in_submodule_section = line.starts_with("[submodule");
                    continue;
                }
                if !in_submodule_section || line.starts_with('#') || line.starts_with(';') {
                    continue;
                }
                if let Some((key, value)) = line.split_once('=') {
                    if key.trim() == "path" {
                        let path = value.trim().trim_matches('"').trim();
                        if !path.is_empty() {
                            paths.insert(PathBuf::from(path));
                        }
                    }
                }
            }
        }
    }

    paths.into_iter().collect()
}

fn classify_xy(x: u8, y: u8) -> Option<WorktreeChangeKind> {
    if x == b'?' && y == b'?' {
        return Some(WorktreeChangeKind::Untracked);
    }
    if x == b'!' && y == b'!' {
        return None;
    }
    let unmerged = x == b'U' || y == b'U' || (x == b'A' && y == b'A') || (x == b'D' && y == b'D');
    if unmerged {
        return Some(WorktreeChangeKind::Conflicted);
    }
    if x == b'R' || y == b'R' || x == b'C' || y == b'C' {
        return Some(WorktreeChangeKind::Renamed);
    }
    if y == b'D' {
        return Some(WorktreeChangeKind::Deleted);
    }
    if y == b'T' {
        return Some(WorktreeChangeKind::TypeChanged);
    }
    if y == b'M' || y == b'A' {
        return Some(WorktreeChangeKind::Modified);
    }
    if x == b'A' {
        return Some(WorktreeChangeKind::Added);
    }
    if x == b'M' {
        return Some(WorktreeChangeKind::Staged);
    }
    if x == b'D' {
        return Some(WorktreeChangeKind::Deleted);
    }
    Some(WorktreeChangeKind::Modified)
}

fn inspect_level(
    dir: &Path,
    rel_prefix: &Path,
    depth: usize,
    config: &InspectionConfig,
    changes: &mut Vec<LostChange>,
    submodules: &mut Vec<PathBuf>,
    warnings: &mut Vec<String>,
) {
    let scope_label = if rel_prefix.as_os_str().is_empty() {
        dir.display().to_string()
    } else {
        rel_prefix.display().to_string()
    };
    let level_submodule = if rel_prefix.as_os_str().is_empty() {
        None
    } else {
        Some(rel_prefix.to_path_buf())
    };

    match run_local_git(
        dir,
        config,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "--no-renames",
        ],
    ) {
        Ok(out) => {
            let sub_rel_paths = discover_submodules(dir, config, warnings);
            let sub_set: BTreeSet<&Path> = sub_rel_paths.iter().map(PathBuf::as_path).collect();
            for record in out.stdout.split(|&b| b == 0) {
                if record.len() < 4 || record[2] != b' ' {
                    continue;
                }
                let rel_path = String::from_utf8_lossy(&record[3..]);
                if rel_path.is_empty() {
                    continue;
                }
                let path = PathBuf::from(rel_path.as_ref());
                let kind = if sub_set.contains(path.as_path()) {
                    WorktreeChangeKind::SubmoduleChanges
                } else {
                    match classify_xy(record[0], record[1]) {
                        Some(kind) => kind,
                        None => continue,
                    }
                };
                let full_path = if rel_prefix.as_os_str().is_empty() {
                    path
                } else {
                    rel_prefix.join(&path)
                };
                changes.push(LostChange {
                    path: full_path,
                    kind,
                    submodule: level_submodule.clone(),
                });
            }

            // Explicit submodule traversal: a naive parent `status` read
            // hides edits when `submodule.<name>.ignore=all` is configured.
            // Running `status` inside each submodule directly ignores the
            // parent's ignore setting by construction.
            for sub in sub_rel_paths {
                let full_sub_rel = if rel_prefix.as_os_str().is_empty() {
                    sub.clone()
                } else {
                    rel_prefix.join(&sub)
                };
                submodules.push(full_sub_rel.clone());
                let sub_dir = dir.join(&sub);
                if !sub_dir.exists() {
                    continue;
                }
                if !sub_dir.join(".git").exists() {
                    // Uninitialized submodule directory: empty is nothing to
                    // lose, but stray files placed there are untracked work.
                    let has_entries = fs::read_dir(&sub_dir)
                        .ok()
                        .and_then(|mut iter| iter.next().map(|_| ()))
                        .is_some();
                    if has_entries {
                        changes.push(LostChange {
                            path: full_sub_rel,
                            kind: WorktreeChangeKind::Untracked,
                            submodule: level_submodule.clone(),
                        });
                    }
                    continue;
                }
                if depth >= MAX_SUBMODULE_DEPTH {
                    warnings.push(format!(
                        "submodule nesting limit reached at {}; contents not inspected",
                        full_sub_rel.display()
                    ));
                    continue;
                }
                inspect_level(
                    &sub_dir,
                    &full_sub_rel,
                    depth + 1,
                    config,
                    changes,
                    submodules,
                    warnings,
                );
            }
        }
        Err(err) => {
            warnings.push(format!("status read failed in {scope_label}: {err}"));
            // Best-effort: still try to surface submodule edits even if the
            // parent's own status failed. State stays `Unknown` via warning.
            for sub in discover_submodules(dir, config, warnings) {
                let sub_dir = dir.join(&sub);
                if !sub_dir.join(".git").exists() || depth >= MAX_SUBMODULE_DEPTH {
                    continue;
                }
                let full_sub_rel = if rel_prefix.as_os_str().is_empty() {
                    sub
                } else {
                    rel_prefix.join(&sub)
                };
                submodules.push(full_sub_rel.clone());
                inspect_level(
                    &sub_dir,
                    &full_sub_rel,
                    depth + 1,
                    config,
                    changes,
                    submodules,
                    warnings,
                );
            }
        }
    }
}

/// Inspects a worktree before removal with default local git settings.
/// See [`inspect_worktree_with`].
pub fn inspect_worktree(path: &Path) -> WorktreeInspection {
    inspect_worktree_with(path, &InspectionConfig::default())
}

/// Pre-removal destructive-cleanup inspection (issue #3546).
///
/// Reads local `git status` (unstaged, staged, untracked, conflicts) with
/// submodule ignores overridden, then explicitly descends into every
/// submodule (including nested submodules and even those configured with
/// `ignore = all` in `.gitmodules` or `.git/config`).
///
/// Never runs a network operation and never waits on a serial VCS queue.
/// Any failed or timed-out status/submodule read yields
/// [`InspectionState::Unknown`] with warnings — never `Clean`.
pub fn inspect_worktree_with(path: &Path, config: &InspectionConfig) -> WorktreeInspection {
    if !path.exists() {
        return WorktreeInspection {
            state: InspectionState::Clean,
            ..WorktreeInspection::default()
        };
    }
    if !path.join(".git").exists() {
        return WorktreeInspection {
            state: InspectionState::Unknown,
            warnings: vec![format!(
                "{} has no .git metadata; cannot read git status",
                path.display()
            )],
            ..WorktreeInspection::default()
        };
    }

    let mut changes = Vec::new();
    let mut submodules = Vec::new();
    let mut warnings = Vec::new();
    inspect_level(
        path,
        Path::new(""),
        0,
        config,
        &mut changes,
        &mut submodules,
        &mut warnings,
    );

    changes.sort_by(|a, b| (&a.path, a.kind, &a.submodule).cmp(&(&b.path, b.kind, &b.submodule)));
    changes.dedup();
    submodules.sort();
    submodules.dedup();

    let state = if !warnings.is_empty() {
        InspectionState::Unknown
    } else if changes.is_empty() {
        InspectionState::Clean
    } else {
        InspectionState::Dirty
    };
    WorktreeInspection {
        state,
        changes,
        submodules,
        warnings,
    }
}

/// Guarded worktree deletion over a shared [`CheckoutIdentityReader`].
pub struct WorktreeRemover {
    reader: CheckoutIdentityReader,
    deadline: Duration,
    inspection: InspectionConfig,
}

impl Default for WorktreeRemover {
    fn default() -> Self {
        Self::new(CheckoutIdentityReader::new())
    }
}

impl WorktreeRemover {
    pub fn new(reader: CheckoutIdentityReader) -> Self {
        let deadline = reader.default_deadline();
        Self {
            reader,
            deadline,
            inspection: InspectionConfig::default(),
        }
    }

    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    pub fn with_inspection_config(mut self, inspection: InspectionConfig) -> Self {
        self.inspection = inspection;
        self
    }

    pub fn inspection_config(&self) -> &InspectionConfig {
        &self.inspection
    }

    pub fn reader(&self) -> &CheckoutIdentityReader {
        &self.reader
    }

    /// Lists worktrees under `root` with their checkout identities.
    pub fn list(&self, root: &Path) -> Vec<WorktreeListing> {
        list_worktrees(root, &self.reader, self.deadline)
    }

    /// Single guarded removal entry point for one worktree (issue #7001,
    /// destructive-cleanup guard added by issue #3546).
    ///
    /// Order of operations (never reordered):
    ///
    /// First the echoed checkout identity is rechecked against a fresh read.
    /// Next, on git worktrees, the pre-removal inspection runs
    /// (`inspect_worktree_with`) and the pure guard rule
    /// (`guard_worktree_removal`) decides:
    ///
    /// - verifiably clean: approved immediately;
    /// - dirty: blocked with a [`WorktreeConfirmation`] listing every
    ///   affected path and change kind unless `confirm_token` matches a
    ///   fresh inspection of that exact loss report;
    /// - unknown (failed or timed-out status or submodule read): blocked
    ///   with an explicit warning unless `confirm_token` matches that
    ///   fresh unknown report. Never silently proceeds.
    ///
    /// Only once approved does the forced directory removal run (forced
    /// removal is required so clean worktrees with checked-out submodules
    /// still delete). Unforced removal and unforced-then-forced retry do
    /// not exist anywhere in this path.
    ///
    /// Non-git container directories (cleanup-plan parents whose children
    /// were already removed, or checkouts whose `.git` was wiped) carry no
    /// git status to inspect and pass only the identity guard. A path that
    /// is already gone is treated as removed (idempotent).
    pub fn delete(&self, request: &DeleteWorktreeRequest) -> Result<(), DeleteWorktreeError> {
        if let Some(expected) = &request.identity {
            // Force a fresh read at delete time (never serve a cached
            // listing-time identity for verification): single-flight only
            // coalesces reads that overlap in time.
            let current = self.reader.read(&request.path, self.deadline);
            check_checkout_identity(&request.path, Some(expected), current)?;
        }
        if !request.path.exists() {
            return Ok(());
        }
        if request.path.join(".git").exists() {
            let inspection = inspect_worktree_with(&request.path, &self.inspection);
            guard_worktree_removal(&request.path, &inspection, request.confirm_token.as_deref())
                .map_err(DeleteWorktreeError::Blocked)?;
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
                Err(DeleteWorktreeError::Blocked(conf)) => {
                    if conf.is_unknown() {
                        WorktreeRemovalStatus::RefusedUnknown(conf)
                    } else {
                        WorktreeRemovalStatus::RefusedDirty(conf)
                    }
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

/// Convenience wrapper over the single guarded removal entry point for
/// callers holding only a worktree path (e.g. run teardown `put_away`).
pub fn remove_worktree_guarded(
    path: &Path,
    confirm_token: Option<String>,
) -> Result<(), DeleteWorktreeError> {
    WorktreeRemover::default()
        .delete(&DeleteWorktreeRequest::unguarded(path).with_optional_confirm_token(confirm_token))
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
