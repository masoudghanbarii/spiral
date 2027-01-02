//! spiral_store::retry_store - the durable half of the quota-aware
//! step retry's checkpoint-and-requeue (issue #158), under the store
//! home, the mirror of the checkpoint store's layout:
//!
//! ```text
//! retry/
//!   qr-<token>.json    one RetryCheckpoint document per quota wait
//!                      (schema-stamped, serde_json, 0600)
//! ```
//!
//! The record is written once at the pause and rewritten exactly at
//! its endings - the resume, the cancel and the expiry stamp their
//! end - the checkpoint store's whole write window: a temp file and
//! an atomic rename-into-place, so a reader never meets a
//! half-written record and an interrupted writer leaves the previous
//! record entirely intact. The requeue-across-restart contract reads
//! these records on the sweep: a wait still `open` past its deadline
//! expires, one still `open` inside its window requeues from the
//! record's own payload.
//!
//! Dirs are `0700` and files `0600` (ADR-0001 D12): the record names
//! the work item's repository facts, so it stays owner-only.

use crate::trace::spiral_home;
use spiral_core::quota::{RetryCheckpoint, RetryStatus, SCHEMA};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The retry store's directory under the store home.
const DIR: &str = "retry";

/// The writer lock's file (issue #4686). Not a `.json`, so no listing
/// reads it as a record.
const LOCK_FILE: &str = "lock";

/// The retry store's errors. `Schema` is the fail-closed one: a
/// record stamped otherwise is never reinterpreted, never reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryStoreError {
    /// The record's schema stamp is one this build does not read.
    Schema(u64),
    /// The filesystem failed under the operation.
    Io(String),
}

impl std::fmt::Display for RetryStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RetryStoreError::Schema(found) => {
                write!(
                    f,
                    "unknown retry record schema {found} - the record is not read"
                )
            }
            RetryStoreError::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for RetryStoreError {}

/// The retry store's writer lock (issue #4686), released on drop or by
/// the kernel when its holder dies.
pub struct RetryLock {
    file: fs::File,
}

impl Drop for RetryLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// The retry store: one JSON document per quota wait under
/// `<home>/retry/`.
pub struct RetryStore {
    dir: PathBuf,
}

impl RetryStore {
    /// Opens (and creates) the store's directory under `home`.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<Self> {
        let home = home.into();
        let dir = home.join(DIR);
        fs::create_dir_all(&dir)?;
        // The directory the store owns stays owner-only (ADR-0001
        // D12); an existing directory keeps whatever it already had -
        // the mode set is a best-effort on creation, never a chmod
        // pass on open.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&dir)?.permissions();
            perms.set_mode(0o700);
            let _ = fs::set_permissions(&dir, perms);
        }
        Ok(RetryStore { dir })
    }

    /// Opens the store under the resolved `SPIRAL_HOME` (the runner's
    /// default when no explicit home is wired).
    pub fn from_default_home() -> io::Result<Self> {
        Self::open(spiral_home())
    }

    /// The one record's path.
    pub fn path(&self, token: &str) -> PathBuf {
        self.dir.join(format!("{token}.json"))
    }

    /// Takes the store's writer lock, blocking until it is free (issue
    /// #4686). A read-change-write of a record - and the spans that must
    /// agree with it: a hold written only while its wait is open, a
    /// settlement that clears every hold - runs under it, against the
    /// runner and an operator's `spiral holds` alike. Not reentrant.
    pub fn lock(&self) -> io::Result<RetryLock> {
        let mut options = fs::OpenOptions::new();
        options.create(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(self.dir.join(LOCK_FILE))?;
        file.lock()?;
        Ok(RetryLock { file })
    }

    /// Changes one open record under the writer lock (issue #4686) and
    /// answers the record as written, or `None` when no open record
    /// carries the token.
    pub fn update_open(
        &self,
        token: &str,
        change: impl FnOnce(&mut RetryCheckpoint),
    ) -> Result<Option<RetryCheckpoint>, RetryStoreError> {
        let io = |error: io::Error| RetryStoreError::Io(error.to_string());
        let _lock = self.lock().map_err(io)?;
        let Some(mut record) = self
            .load(token)?
            .filter(|record| record.status == RetryStatus::Open)
        else {
            return Ok(None);
        };
        change(&mut record);
        self.save(&record).map_err(io)?;
        Ok(Some(record))
    }

    /// Writes one record atomically: temp file, rename-into-place.
    /// The file is `0600` from the first byte (ADR-0001 D12).
    pub fn save(&self, record: &RetryCheckpoint) -> io::Result<()> {
        let body = serde_json::to_string_pretty(record)
            .map_err(|e| io::Error::other(format!("the retry record serialises not: {e}")))?;
        let path = self.path(&record.token);
        let tmp = path.with_extension(format!(
            "json.tmp-{}-{}",
            std::process::id(),
            WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        {
            use std::io::Write;
            let mut file = fs::File::create(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)
    }

    /// Reads one record by token: `None` when no record of the token
    /// exists. A schema-stamped-otherwise record is refused
    /// (`Schema`) - fail-closed, the rotation precedent.
    pub fn load(&self, token: &str) -> Result<Option<RetryCheckpoint>, RetryStoreError> {
        let path = self.path(token);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(RetryStoreError::Io(e.to_string())),
        };
        parse_record(&text).map(Some)
    }

    /// Every record in the store, in `read_dir` order (the listing
    /// order is the directory's; callers that display sort). Records
    /// of unknown schema are skipped, never reset and never listed -
    /// the fail-closed precedent, one honest record at a time.
    pub fn list(&self) -> Result<Vec<RetryCheckpoint>, RetryStoreError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(RetryStoreError::Io(e.to_string())),
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(e) => return Err(RetryStoreError::Io(e.to_string())),
            };
            if let Ok(record) = parse_record(&text) {
                records.push(record);
            }
        }
        Ok(records)
    }
}

/// The record's text, schema-checked: a stamp this build does not
/// read is refused (the fail-closed precedent), the file never
/// reinterpreted.
fn parse_record(text: &str) -> Result<RetryCheckpoint, RetryStoreError> {
    let record: RetryCheckpoint = serde_json::from_str(text)
        .map_err(|e| RetryStoreError::Io(format!("the retry record reads not: {e}")))?;
    if record.schema != SCHEMA {
        return Err(RetryStoreError::Schema(record.schema));
    }
    Ok(record)
}

/// Uniquifier for the atomic-write staging name: a crashed writer's
/// leftover staging file never blocks a later one.
static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The home a caller names relative (tests mostly resolve
/// `SPIRAL_HOME`) - kept for the trace store's parity of shape.
pub fn retry_path(home: &Path, token: &str) -> PathBuf {
    home.join(DIR).join(format!("{token}.json"))
}
