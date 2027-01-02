//! spiral_store::trace_health - store health classification and safe
//! maintenance operations for the JSONL trace store (issue #6073).
//!
//! The trace store is append-only evidence. A file that exists but cannot
//! be read, is empty (zero bytes), exceeds [`MAX_STORE_BYTES`], or fails
//! span validation is never a "fresh" store: appending to it is refused
//! with a typed [`StoreWriteRefusal`] carrying the path and reason, and
//! the original bytes are left untouched. Only [`StoreHealth::Absent`]
//! permits creating a new store; [`StoreHealth::Readable`] permits an
//! append after validation.
//!
//! Operators who need to act on a blocked store have three explicit
//! operations, each reporting its own outcome distinctly from a write
//! refusal:
//! - [`quarantine_store`] copies the bytes to a side directory and leaves
//!   the active store byte-identical (never a rename or remove);
//! - [`delete_store_path`] removes a store file, returning `Ok(false)`
//!   only when it was already absent and `Err` whenever removal cannot
//!   proceed or cannot be confirmed;
//! - [`reset_store_path`] resets an item's store to the `Absent` state,
//!   verifying the file is gone before reporting success.

use serde::{Deserialize, Serialize};
use spiral_core::span::parse_line;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Upper bound on one trace store file's size (64 MiB). A larger existing
/// file is classified `Corrupt` and never read into memory or treated as
/// a fresh store.
pub const MAX_STORE_BYTES: u64 = 64 * 1024 * 1024;

/// Directory under the store home holding quarantined byte copies.
pub const QUARANTINE_DIR: &str = "quarantine";

/// Health of a trace store file on disk, computed before any write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum StoreHealth {
    /// No file exists at the path; the only case that may create a store.
    Absent,
    /// The file exists, is non-empty, bounded in size and every line is a
    /// valid span ending in a newline.
    Readable {
        /// Size of the file in bytes.
        size_bytes: u64,
        /// Number of parsed spans in the file.
        span_count: usize,
    },
    /// The file exists (or its stat/read failed) and could not be read.
    Unreadable {
        /// Why the store could not be read.
        reason: String,
    },
    /// The file exists and could be read, but failed validation (zero
    /// bytes, oversized, non-UTF-8, non-regular file, truncated line or
    /// an invalid span record).
    Corrupt {
        /// Why the store failed validation.
        reason: String,
    },
}

impl StoreHealth {
    /// Stable name of this classification (`absent`, `readable`,
    /// `unreadable` or `corrupt`).
    pub fn kind(&self) -> &'static str {
        match self {
            StoreHealth::Absent => "absent",
            StoreHealth::Readable { .. } => "readable",
            StoreHealth::Unreadable { .. } => "unreadable",
            StoreHealth::Corrupt { .. } => "corrupt",
        }
    }

    /// Whether a new span may be appended to a store in this state. Only
    /// `absent` and `readable` permit a write; `unreadable` and `corrupt`
    /// block it without touching the file.
    pub fn is_writable(&self) -> bool {
        matches!(self, StoreHealth::Absent | StoreHealth::Readable { .. })
    }

    /// Whether an existing store blocks writes and needs operator action.
    pub fn is_blocked(&self) -> bool {
        matches!(
            self,
            StoreHealth::Unreadable { .. } | StoreHealth::Corrupt { .. }
        )
    }

    /// The human-readable reason when the store is unreadable or corrupt.
    pub fn reason(&self) -> Option<&str> {
        match self {
            StoreHealth::Absent | StoreHealth::Readable { .. } => None,
            StoreHealth::Unreadable { reason } | StoreHealth::Corrupt { reason } => Some(reason),
        }
    }
}

/// Compute a store's health from the file on disk (issue #6073). Pure
/// read: never creates, opens for write, truncates or modifies `path`.
pub fn classify_store(path: &Path) -> StoreHealth {
    classify_inner(path).0
}

/// Full health scan also returning every parsed span id, for the append
/// path's verified-stamp dedup cache (issue #6073). Corrupt or unreadable
/// stores return an empty set.
pub(crate) fn scan_store_with_ids(path: &Path) -> (StoreHealth, std::collections::HashSet<String>) {
    classify_inner(path)
}

/// File size and mtime stamp used to validate a cached append scan. `None`
/// when the file is absent or cannot be stat'd (never cached).
pub(crate) fn file_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

fn classify_inner(path: &Path) -> (StoreHealth, std::collections::HashSet<String>) {
    use std::collections::HashSet;
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return (StoreHealth::Absent, HashSet::new())
        }
        Err(e) => {
            return (
                StoreHealth::Unreadable {
                    reason: format!("could not stat {}: {e}", path.display()),
                },
                HashSet::new(),
            );
        }
    };
    if !meta.is_file() {
        return (
            StoreHealth::Corrupt {
                reason: "store path is not a regular file".to_string(),
            },
            HashSet::new(),
        );
    }
    // No read bits set means no ordinary reader can open it; check before
    // reading so even a privileged process reports the truth.
    if meta.permissions().mode() & 0o444 == 0 {
        return (
            StoreHealth::Unreadable {
                reason: "store file has no read permission bits".to_string(),
            },
            HashSet::new(),
        );
    }
    let size = meta.len();
    if size == 0 {
        return (
            StoreHealth::Corrupt {
                reason: "zero-byte store file (empty or truncated, not a fresh store)".to_string(),
            },
            HashSet::new(),
        );
    }
    if size > MAX_STORE_BYTES {
        return (
            StoreHealth::Corrupt {
                reason: format!(
                    "store file is {size} bytes, over the {MAX_STORE_BYTES}-byte limit"
                ),
            },
            HashSet::new(),
        );
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            return (
                StoreHealth::Unreadable {
                    reason: format!("could not read {}: {e}", path.display()),
                },
                HashSet::new(),
            );
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(e) => {
            return (
                StoreHealth::Corrupt {
                    reason: format!("store is not valid UTF-8: {e}"),
                },
                HashSet::new(),
            );
        }
    };
    if !text.ends_with('\n') {
        return (
            StoreHealth::Corrupt {
                reason: "store does not end with a newline (truncated mid-line)".to_string(),
            },
            HashSet::new(),
        );
    }
    let mut ids = HashSet::new();
    for (idx, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        match parse_line(line) {
            Ok(span) => {
                ids.insert(span.id);
            }
            Err(e) => {
                return (
                    StoreHealth::Corrupt {
                        reason: format!("line {} is not a valid span: {e}", idx + 1),
                    },
                    HashSet::new(),
                );
            }
        }
    }
    if ids.is_empty() {
        return (
            StoreHealth::Corrupt {
                reason: "store holds no span records".to_string(),
            },
            HashSet::new(),
        );
    }
    (
        StoreHealth::Readable {
            size_bytes: size,
            span_count: ids.len(),
        },
        ids,
    )
}

/// Typed refusal returned when an append targets an unreadable or corrupt
/// store. Carries the store `path`, its classified `health` and a
/// human-readable `reason`. Also usable as the inner error of an
/// [`io::Error`] for legacy callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoreWriteRefusal {
    /// The active store file that was left untouched.
    pub path: PathBuf,
    /// The health classification computed before the write.
    pub health: StoreHealth,
    /// Why the write was refused.
    pub reason: String,
}

impl std::fmt::Display for StoreWriteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing write to {} trace store {}: {}",
            self.health.kind(),
            self.path.display(),
            self.reason
        )
    }
}

impl std::error::Error for StoreWriteRefusal {}

/// Error from [`crate::trace::TraceStore::append`]: either a health-based
/// refusal (`Refused`) that never opened the store for writing, or an I/O
/// failure (`Io`) on an otherwise writable store.
#[derive(Debug)]
pub enum TraceWriteError {
    /// Store is unreadable or corrupt: refused before opening for write.
    Refused(StoreWriteRefusal),
    /// Underlying I/O error (permissions on create, disk full, etc.).
    Io(io::Error),
}

impl TraceWriteError {
    /// `io::ErrorKind` view for callers inspecting legacy error kinds.
    pub fn kind(&self) -> io::ErrorKind {
        match self {
            TraceWriteError::Refused(_) => io::ErrorKind::InvalidData,
            TraceWriteError::Io(e) => e.kind(),
        }
    }

    /// The typed refusal, when this is a health-based write refusal.
    pub fn refusal(&self) -> Option<&StoreWriteRefusal> {
        match self {
            TraceWriteError::Refused(r) => Some(r),
            TraceWriteError::Io(_) => None,
        }
    }
}

impl std::fmt::Display for TraceWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TraceWriteError::Refused(r) => r.fmt(f),
            TraceWriteError::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for TraceWriteError {}

impl From<io::Error> for TraceWriteError {
    fn from(e: io::Error) -> Self {
        TraceWriteError::Io(e)
    }
}

impl From<TraceWriteError> for io::Error {
    fn from(e: TraceWriteError) -> Self {
        match e {
            TraceWriteError::Refused(r) => io::Error::new(io::ErrorKind::InvalidData, r),
            TraceWriteError::Io(io_err) => io_err,
        }
    }
}

/// Report of a successful quarantine copy. The active store was never
/// modified, renamed or removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuarantineReport {
    /// The active store file (still in place, byte-identical).
    pub source: PathBuf,
    /// The side copy that holds the copied bytes.
    pub quarantined_to: PathBuf,
    /// Number of bytes copied and verified at the side location.
    pub bytes_copied: u64,
}

/// Error from a quarantine attempt. Distinct from a write refusal: the
/// store stays in place and the operator sees whether copying failed.
#[derive(Debug)]
pub struct QuarantineError {
    /// The active store that remains in place.
    pub source: PathBuf,
    /// Why the quarantine copy failed.
    pub reason: String,
}

impl std::fmt::Display for QuarantineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "quarantine failed for {}: {}",
            self.source.display(),
            self.reason
        )
    }
}

impl std::error::Error for QuarantineError {}

fn quarantine_err(source: &Path, reason: impl Into<String>) -> QuarantineError {
    QuarantineError {
        source: source.to_path_buf(),
        reason: reason.into(),
    }
}

/// Copy a store's bytes to `quarantine_dir` without touching the active
/// store (issue #6073): no rename, no truncate, no delete. The side copy
/// is written with `create_new` (never overwrites an earlier quarantine
/// copy) and verified byte-for-byte before success is reported. On any
/// failure, returns `Err(QuarantineError)` and cleans up a partial side
/// file while leaving the source untouched.
pub fn quarantine_store(
    path: &Path,
    quarantine_dir: &Path,
) -> Result<QuarantineReport, QuarantineError> {
    let bytes =
        fs::read(path).map_err(|e| quarantine_err(path, format!("could not read source: {e}")))?;
    if let Err(e) = fs::create_dir_all(quarantine_dir) {
        return Err(quarantine_err(
            path,
            format!("could not create {}: {e}", quarantine_dir.display()),
        ));
    }
    if let Err(e) = fs::set_permissions(quarantine_dir, fs::Permissions::from_mode(0o700)) {
        return Err(quarantine_err(
            path,
            format!("could not set mode on {}: {e}", quarantine_dir.display()),
        ));
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "store".to_string());
    let dest = quarantine_dir.join(format!("{stem}.{stamp}.{seq}.jsonl"));

    let write_result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&dest)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&dest);
        return Err(quarantine_err(
            path,
            format!("could not write side copy {}: {e}", dest.display()),
        ));
    }

    let verify = fs::read(&dest)
        .map_err(|e| quarantine_err(path, format!("could not verify side copy: {e}")));
    match verify {
        Ok(copied) if copied == bytes => Ok(QuarantineReport {
            source: path.to_path_buf(),
            quarantined_to: dest,
            bytes_copied: bytes.len() as u64,
        }),
        Ok(_) => {
            let _ = fs::remove_file(&dest);
            Err(quarantine_err(path, "side copy bytes differ from source"))
        }
        Err(e) => {
            let _ = fs::remove_file(&dest);
            Err(e)
        }
    }
}

/// Report of a verified reset: the store is now `Absent` (a fresh store
/// may be created by the next append). `removed` says whether a file was
/// present and removed by this call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetStoreReport {
    /// The store path that is now verified absent.
    pub path: PathBuf,
    /// The health classification observed before the reset.
    pub previous_health: StoreHealth,
    /// Whether an existing file was removed (`false` when already absent).
    pub removed: bool,
}

/// Delete a store file with an explicit result (issue #6073):
/// - `Ok(true)` only after the file was removed and confirmed gone;
/// - `Ok(false)` only when the path was already absent;
/// - `Err` when removal cannot proceed (permissions, wrong file type,
///   directory entries, or post-delete verification failure) — never a
///   silent no-op reported as success.
pub fn delete_store_path(path: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Distinguish a truly absent path from a missing parent that
            // is itself blocked: symlink_metadata already reported ENOENT,
            // so the file is genuinely absent.
            return Ok(false);
        }
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("could not stat {} before delete: {e}", path.display()),
            ));
        }
    };
    if meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to delete directory {} as a trace store",
                path.display()
            ),
        ));
    }
    fs::remove_file(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("could not delete {}: {e}", path.display()),
        )
    })?;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Ok(_) => Err(io::Error::other(format!(
            "store {} still exists after delete",
            path.display()
        ))),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("could not confirm delete of {}: {e}", path.display()),
        )),
    }
}

/// Reset a store to the `Absent` state by removing its file and verifying
/// removal. Leaves a zero-byte file nowhere (zero-byte stores are corrupt,
/// never fresh). Returns `Err` on any failure — a failed reset is never
/// reported as success. Callers that want to keep the history should run
/// [`quarantine_store`] first.
pub fn reset_store_path(path: &Path) -> io::Result<ResetStoreReport> {
    let previous_health = classify_store(path);
    let removed = delete_store_path(path)?;
    // Double-check that no file exists at the path before reporting success.
    if fs::symlink_metadata(path).is_ok() {
        return Err(io::Error::other(format!(
            "reset of {} did not leave the path absent",
            path.display()
        )));
    }
    Ok(ResetStoreReport {
        path: path.to_path_buf(),
        previous_health,
        removed,
    })
}
