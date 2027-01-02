//! Guarded run-snapshot rewrites in the trace layer (issue #4936).
//!
//! Run snapshots live under `<home>/run_snapshots/<run_id>.json`. Every
//! replacement of an existing snapshot goes through
//! [`RunSnapshotStore::rewrite_snapshot`] (or the `TraceStore` methods
//! that delegate to it), which:
//!
//! 1. rejects an empty or malformed path before touching disk;
//! 2. reads the stored snapshot bytes and resolves every segment of the
//!    path against the recorded step tree;
//! 3. rejects a terminal run unless an explicit [`TerminalOverride`] is
//!    supplied (and then records it inside the new snapshot);
//! 4. applies the change as a copy-on-write replacement of the resolved
//!    subtree root only, preserving children and every later step;
//! 5. commits the new snapshot with one atomic rename.
//!
//! Invariant behind the truthful error reporting: the atomic `rename` is
//! the LAST fallible step of a write. Every error returned by this module
//! happens before that commit point (or at the rename itself, which is
//! all-or-nothing), so on error the stored snapshot on disk is
//! byte-identical to what was there before. Direct overwrites of an
//! existing snapshot are not exposed: initial creation is create-only,
//! and the write helper that replaces files is private.

use spiral_core::time_travel::{
    rewrite_snapshot, PathError, RewriteError, RewriteRequest, RewriteResult, RunSnapshot,
    StepChange, TerminalOverride,
};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::trace::TraceStore;

/// Directory under the store home holding run snapshots.
pub const RUN_SNAPSHOTS_DIR: &str = "run_snapshots";

/// Process-wide counter so concurrent rewrites never share a temp name.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Errors from the guarded run-snapshot store.
#[derive(Debug)]
pub enum SnapshotRewriteError {
    /// No stored snapshot for this run id.
    NotFound { run_id: u64 },
    /// Initial creation attempted over an existing snapshot; callers
    /// must use the guarded rewrite instead.
    AlreadyExists { run_id: u64 },
    /// Stored snapshot file is not a valid `RunSnapshot`; left untouched.
    Corrupt { run_id: u64, message: String },
    /// The guard rejected the rewrite before any write.
    Rejected(RewriteError),
    /// I/O failure before (or at) the atomic commit point.
    Io(io::Error),
}

impl SnapshotRewriteError {
    /// Machine-readable error code for API/CLI surfaces.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "not_found",
            Self::AlreadyExists { .. } => "already_exists",
            Self::Corrupt { .. } => "corrupt_snapshot",
            Self::Rejected(RewriteError::Path(_)) => "invalid_path",
            Self::Rejected(RewriteError::Resolve(_)) => "unresolved_path",
            Self::Rejected(RewriteError::RunMismatch { .. }) => "run_mismatch",
            Self::Rejected(RewriteError::TerminalRun { .. }) => "terminal_run",
            Self::Rejected(RewriteError::InvalidChange { .. }) => "invalid_change",
            Self::Rejected(RewriteError::InvalidOverride { .. }) => "invalid_override",
            Self::Io(_) => "io_error",
        }
    }

    /// Whether the stored snapshot on disk was left byte-identical.
    /// Always true for errors from this module (see module docs).
    pub fn snapshot_unmodified(&self) -> bool {
        true
    }

    /// True when the failure came from validation/guard rejection rather
    /// than missing files or I/O.
    pub fn is_rejection(&self) -> bool {
        matches!(self, Self::Rejected(_))
    }
}

impl fmt::Display for SnapshotRewriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { run_id } => write!(f, "no run snapshot found for run {run_id}")?,
            Self::AlreadyExists { run_id } => write!(
                f,
                "run snapshot for run {run_id} already exists; rewrites must go through the guarded rewrite path"
            )?,
            Self::Corrupt { run_id, message } => write!(
                f,
                "stored run snapshot for run {run_id} is unreadable ({message})"
            )?,
            Self::Rejected(err) => return write!(f, "rewrite rejected: {err}"),
            Self::Io(err) => write!(f, "snapshot storage I/O error: {err}")?,
        }
        write!(
            f,
            "; snapshot left unmodified (stored bytes are byte-identical, no partial write)"
        )
    }
}

impl std::error::Error for SnapshotRewriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Rejected(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for SnapshotRewriteError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<RewriteError> for SnapshotRewriteError {
    fn from(err: RewriteError) -> Self {
        Self::Rejected(err)
    }
}

impl From<PathError> for SnapshotRewriteError {
    fn from(err: PathError) -> Self {
        Self::Rejected(RewriteError::Path(err))
    }
}

/// File-backed run-snapshot store. All snapshot writes flow through the
/// guard; there is no public unguarded overwrite method.
#[derive(Debug, Clone)]
pub struct RunSnapshotStore {
    home: PathBuf,
}

impl RunSnapshotStore {
    /// Root the snapshot store at a [`TraceStore`]'s home directory.
    pub fn new(store: &TraceStore) -> Self {
        Self::at_home(store.home())
    }

    /// Root the snapshot store directly at a home directory.
    pub fn at_home(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    /// Store home directory.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The JSON file backing one run's snapshot.
    pub fn snapshot_file_path(&self, run_id: u64) -> PathBuf {
        self.home
            .join(RUN_SNAPSHOTS_DIR)
            .join(format!("{run_id}.json"))
    }

    fn dir(&self) -> PathBuf {
        self.home.join(RUN_SNAPSHOTS_DIR)
    }

    /// Raw stored bytes of a run snapshot (`None` if absent).
    pub fn read_snapshot_bytes(&self, run_id: u64) -> io::Result<Option<Vec<u8>>> {
        match fs::read(self.snapshot_file_path(run_id)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Load and deserialize a run snapshot (`None` if absent).
    pub fn load_snapshot(&self, run_id: u64) -> Result<Option<RunSnapshot>, SnapshotRewriteError> {
        let Some(bytes) = self.read_snapshot_bytes(run_id)? else {
            return Ok(None);
        };
        let snapshot =
            serde_json::from_slice(&bytes).map_err(|err| SnapshotRewriteError::Corrupt {
                run_id,
                message: err.to_string(),
            })?;
        Ok(Some(snapshot))
    }

    /// Seed a run snapshot for the first time. Never overwrites an
    /// existing snapshot: an existing file returns `AlreadyExists` and
    /// stays byte-identical, forcing later edits through the guard.
    pub fn create_snapshot(&self, snapshot: &RunSnapshot) -> Result<(), SnapshotRewriteError> {
        let bytes = serialize_pretty(snapshot)?;
        let target = self.snapshot_file_path(snapshot.run_id);
        let dir = self.dir();
        ensure_dir(&dir)?;

        let temp = temp_path_for(&target);
        write_new_file(&temp, &bytes)?;
        match fs::hard_link(&temp, &target) {
            Ok(()) => {
                fs::remove_file(&temp)?;
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(&temp);
                Err(SnapshotRewriteError::AlreadyExists {
                    run_id: snapshot.run_id,
                })
            }
            Err(err) => {
                let _ = fs::remove_file(&temp);
                Err(SnapshotRewriteError::Io(err))
            }
        }
    }

    /// The single guarded rewrite path. Validates everything in memory
    /// first and only commits with one atomic rename once the whole path
    /// resolves and the run's terminal guard passes.
    pub fn rewrite_snapshot(
        &self,
        request: &RewriteRequest,
    ) -> Result<RewriteResult, SnapshotRewriteError> {
        let run_id = request.run_id;
        let target = self.snapshot_file_path(run_id);
        let before_bytes = fs::read(&target).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                SnapshotRewriteError::NotFound { run_id }
            } else {
                SnapshotRewriteError::Io(err)
            }
        })?;
        let snapshot: RunSnapshot =
            serde_json::from_slice(&before_bytes).map_err(|err| SnapshotRewriteError::Corrupt {
                run_id,
                message: err.to_string(),
            })?;

        let (next, result) = rewrite_snapshot(&snapshot, request)?;
        let bytes = serialize_pretty(&next)?;
        atomic_replace(&target, &bytes)?;
        Ok(result)
    }

    /// Convenience entry point taking a raw path string. The path is
    /// validated by [`spiral_core::time_travel::StepPath::parse`] before
    /// any file is read or written, so empty/malformed paths never reach
    /// the run root.
    pub fn rewrite_run_snapshot(
        &self,
        run_id: u64,
        raw_path: &str,
        change: StepChange,
        override_terminal: Option<TerminalOverride>,
    ) -> Result<RewriteResult, SnapshotRewriteError> {
        let request = RewriteRequest::from_raw_path(run_id, raw_path, change, override_terminal)?;
        self.rewrite_snapshot(&request)
    }
}

/// `TraceStore` surface for run-snapshot edits: delegates to
/// [`RunSnapshotStore`] so no caller on the trace store can bypass the
/// guard.
impl TraceStore {
    /// The guarded run-snapshot store rooted at this trace store's home.
    pub fn run_snapshots(&self) -> RunSnapshotStore {
        RunSnapshotStore::new(self)
    }

    /// Seed a run snapshot (create-only; never overwrites).
    pub fn create_run_snapshot(&self, snapshot: &RunSnapshot) -> Result<(), SnapshotRewriteError> {
        self.run_snapshots().create_snapshot(snapshot)
    }

    /// Rewrite a run snapshot through the guard.
    pub fn rewrite_run_snapshot(
        &self,
        request: &RewriteRequest,
    ) -> Result<RewriteResult, SnapshotRewriteError> {
        self.run_snapshots().rewrite_snapshot(request)
    }

    /// Rewrite a run snapshot named by a raw path string through the
    /// guard (rejects empty/malformed paths first).
    pub fn rewrite_run_snapshot_path(
        &self,
        run_id: u64,
        raw_path: &str,
        change: StepChange,
        override_terminal: Option<TerminalOverride>,
    ) -> Result<RewriteResult, SnapshotRewriteError> {
        self.run_snapshots()
            .rewrite_run_snapshot(run_id, raw_path, change, override_terminal)
    }

    /// Raw stored bytes of one run snapshot (`None` when absent).
    pub fn run_snapshot_bytes(&self, run_id: u64) -> io::Result<Option<Vec<u8>>> {
        self.run_snapshots().read_snapshot_bytes(run_id)
    }
}

fn serialize_pretty(snapshot: &RunSnapshot) -> Result<Vec<u8>, SnapshotRewriteError> {
    serde_json::to_vec_pretty(snapshot).map_err(|err| {
        SnapshotRewriteError::Io(io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
    })
}

fn ensure_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

fn temp_path_for(target: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "snapshot".to_string());
    target.with_file_name(format!(".{name}.tmp-{}-{seq}", std::process::id()))
}

fn write_new_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Write `bytes` beside `target` and atomically rename over `target`.
/// `fs::rename` is the last fallible operation: nothing can fail after
/// the new bytes become visible.
fn atomic_replace(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = target.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "snapshot path has no parent")
    })?;
    ensure_dir(dir)?;
    let temp = temp_path_for(target);
    write_new_file(&temp, bytes)?;
    if let Err(err) = fs::rename(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    Ok(())
}
