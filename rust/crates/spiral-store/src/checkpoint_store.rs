//! spiral_store::checkpoint_store - the durable half of the mid-step
//! human input checkpoint (issue #160), under the store home:
//!
//! ```text
//! checkpoints/
//!   cp-<token>.json    one CheckpointRecord document per pause
//!                      (schema-stamped, serde_json, 0600)
//! ```
//!
//! The pause's record is written once at the checkpoint and rewritten
//! exactly at its endings - the resume carries the answer, the
//! cancel and the expiry stamp their end. [`save`] is the whole write
//! window: a temp file and an atomic rename-into-place, so a reader
//! never meets a half-written record and an interrupted writer leaves
//! the previous record entirely intact (the hooks ledger's guarantee,
//! one record per file instead of one ledger).
//!
//! Dirs are `0700` and files `0600` (ADR-0001 D12): the record names
//! the work item's repository facts, so it stays owner-only.

use crate::trace::spiral_home;
use spiral_core::checkpoint::{CheckpointRecord, SCHEMA};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The checkpoint store's directory under the store home.
const DIR: &str = "checkpoints";

/// The checkpoint store's errors. `Schema` is the fail-closed one: a
/// record stamped otherwise is never reinterpreted, never reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointStoreError {
    /// The record's schema stamp is one this build does not read.
    Schema(u64),
    /// The filesystem failed under the operation.
    Io(String),
}

impl std::fmt::Display for CheckpointStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CheckpointStoreError::Schema(found) => {
                write!(
                    f,
                    "unknown checkpoint schema {found} - the record is not read"
                )
            }
            CheckpointStoreError::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for CheckpointStoreError {}

/// The checkpoint store: one JSON document per pause under
/// `<home>/checkpoints/`.
pub struct CheckpointStore {
    dir: PathBuf,
}

impl CheckpointStore {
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
        Ok(CheckpointStore { dir })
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

    /// The one writer lock: a record and an answer never interleave.
    fn lock(&self) -> io::Result<fs::File> {
        // Beside the directory, which holds only records.
        let lock = fs::File::create(self.dir.with_extension("lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    /// Records a person's answer on an open pause (issue #4982); the
    /// runner's sweep resumes the asking item from it. The first answer
    /// stands. `false` when no open, unanswered pause has the token.
    pub fn record_answer(&self, token: &str, answer: &str, now_epoch: f64) -> io::Result<bool> {
        let _lock = self.lock()?;
        let Some(mut record) = self.load(token).map_err(io::Error::other)? else {
            return Ok(false);
        };
        if record.answer.is_some()
            || spiral_core::checkpoint::resume_refusal(Some(&record), now_epoch).is_some()
        {
            return Ok(false);
        }
        record.answer = Some(answer.to_string());
        self.write(&record)?;
        Ok(true)
    }

    /// Writes one record atomically: temp file, rename-into-place.
    /// The file is `0600` from the first byte (ADR-0001 D12).
    pub fn save(&self, record: &CheckpointRecord) -> io::Result<()> {
        let _lock = self.lock()?;
        self.write(record)
    }

    fn write(&self, record: &CheckpointRecord) -> io::Result<()> {
        let body = serde_json::to_string_pretty(record)
            .map_err(|e| io::Error::other(format!("the checkpoint record serialises not: {e}")))?;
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
    pub fn load(&self, token: &str) -> Result<Option<CheckpointRecord>, CheckpointStoreError> {
        let path = self.path(token);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(CheckpointStoreError::Io(e.to_string())),
        };
        parse_record(&text).map(Some)
    }

    /// Every record in the store, in `read_dir` order (the listing
    /// order is the directory's; callers that display sort). Records
    /// of unknown schema are skipped, never reset and never listed -
    /// the fail-closed precedent, one honest record at a time.
    pub fn list(&self) -> Result<Vec<CheckpointRecord>, CheckpointStoreError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(CheckpointStoreError::Io(e.to_string())),
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(e) => return Err(CheckpointStoreError::Io(e.to_string())),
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
fn parse_record(text: &str) -> Result<CheckpointRecord, CheckpointStoreError> {
    let record: CheckpointRecord = serde_json::from_str(text)
        .map_err(|e| CheckpointStoreError::Io(format!("the checkpoint record reads not: {e}")))?;
    if record.schema != SCHEMA {
        return Err(CheckpointStoreError::Schema(record.schema));
    }
    Ok(record)
}

/// Uniquifier for the atomic-write staging name: a crashed writer's
/// leftover staging file never blocks a later one.
static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The home a caller names relative (tests mostly resolve
/// `SPIRAL_HOME`) - kept for the trace store's parity of shape.
pub fn checkpoint_path(home: &Path, token: &str) -> PathBuf {
    home.join(DIR).join(format!("{token}.json"))
}
