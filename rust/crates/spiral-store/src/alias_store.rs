//! spiral_store::alias_store — the durable display-alias table (issue
//! #1673). One JSON document mapping a work-item identity
//! (`owner/repo#issue`) to the user-chosen alias the fleet shows instead
//! of the raw number.
//!
//! The table is *user input, never derived* (issue #1673's contract):
//! no run, clone or state fold writes here; only an explicit user edit
//! (the app's palette rename or the JSON API) does. An alias is a
//! presentation-layer convenience — the trace stays keyed by the raw
//! identity and every reader still sees the raw issue id.
//!
//! File layout under the store home (`$SPIRAL_HOME`; on macOS the
//! default is `~/Library/Application Support/spiral`, elsewhere
//! `~/.spiral`):
//!
//! ```text
//! aliases/aliases.json      the whole table, one JSON document
//! aliases/lock              the whole-table writer lock
//! ```
//!
//! Writes serialize against a *freshly re-read* map under a single
//! blocking flock (the assignment store's skip-lock is wrong here:
//! issue #1673 requires that concurrent sets on different keys both
//! persist, never drop one), and each write is atomic — a temp sibling
//! renamed over the document — so a crash leaves the previous table,
//! never a torn one. Permissions follow ADR-0001 D12: directories
//! `0700`, files `0600`.

use crate::trace::spiral_home;
use spiral_core::span::ItemRef;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The alias store's directory under the store home.
const DIR: &str = "aliases";
/// The durable table document.
const STATE_FILE: &str = "aliases.json";
/// The whole-table writer lock.
const LOCK_FILE: &str = "lock";
/// The document's schema stamp; a future unknown version fails closed.
const SCHEMA: u32 = 1;

/// What one [`AliasStore::set`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasSetOutcome {
    /// The alias changed; the previous value (if any) is carried so the
    /// caller can stamp it into the trace.
    Written {
        /// The alias on disk immediately before this write, if any.
        previous: Option<String>,
    },
    /// The item already carried exactly this alias: the value is
    /// returned, and *nothing is rewritten* (issue #1673: set is
    /// idempotent and answers with the current value).
    Unchanged,
}

/// One failure mode of the alias table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasStoreError {
    /// The document carries a schema this build does not read:
    /// fail-closed — the file is never reinterpreted, never reset.
    Schema(u32),
    /// The filesystem failed under the operation.
    Io(String),
}

impl fmt::Display for AliasStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AliasStoreError::Schema(v) => write!(
                f,
                "aliases.json carries schema {v}, which this build does not read"
            ),
            AliasStoreError::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for AliasStoreError {}

/// The whole-table writer lock (issue #1673): one flock over the whole
/// table — not per item — so concurrent sets serialize and both persist.
/// Blocking, unlike the assignment store's skip-lock: two users renaming
/// two different items must never lose either write.
struct TableLock {
    file: File,
}

impl Drop for TableLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// The alias store: the `aliases/` directory of a spiral home.
pub struct AliasStore {
    dir: PathBuf,
    state_path: PathBuf,
    lock_path: PathBuf,
}

impl AliasStore {
    /// The store under the spiral home (`$SPIRAL_HOME`, the standard
    /// discovery): `home/aliases/`.
    pub fn default_store() -> io::Result<Self> {
        Self::open(&spiral_home())
    }

    /// The store under `home` — `home/aliases/`, directories made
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

    /// The directory this store owns.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Every alias in the table, ordered by item identity. A missing
    /// document is an empty table — first run, not an error.
    pub fn list(&self) -> Result<BTreeMap<String, String>, AliasStoreError> {
        self.read_table().map(|document| document.aliases)
    }

    /// The alias for one item, `None` when it has never been aliased.
    pub fn get(&self, item: &ItemRef) -> Result<Option<String>, AliasStoreError> {
        Ok(self.read_table()?.aliases.get(&item.to_string()).cloned())
    }

    /// Set the alias for one item (issue #1673). The write serializes
    /// against a freshly re-read map under the whole-table lock, so
    /// concurrent sets on different keys both persist; the write itself
    /// is atomic (temp sibling + rename). Setting the alias an item
    /// already carries changes nothing on disk and answers
    /// [`AliasSetOutcome::Unchanged`] with the current value.
    pub fn set(&self, item: &ItemRef, alias: &str) -> Result<AliasSetOutcome, AliasStoreError> {
        let alias = alias.trim();
        if alias.is_empty() {
            return Err(AliasStoreError::Io(
                "an alias must not be empty (clear it instead)".into(),
            ));
        }
        let _lock = self.acquire_lock()?;
        let mut document = self.read_table()?;
        let key = item.to_string();
        let current = document.aliases.get(&key).cloned();
        if current.as_deref() == Some(alias) {
            return Ok(AliasSetOutcome::Unchanged);
        }
        let previous = current;
        document.aliases.insert(key, alias.to_string());
        self.write_document(&document)?;
        Ok(AliasSetOutcome::Written { previous })
    }

    /// Remove the alias for one item, returning the value that was
    /// removed (the caller stamps the edit into the trace either way —
    /// an empty alias is the "show the raw id" state and is stored by
    /// removing the key, never by writing an empty string).
    pub fn clear(&self, item: &ItemRef) -> Result<Option<String>, AliasStoreError> {
        let _lock = self.acquire_lock()?;
        let mut document = self.read_table()?;
        let key = item.to_string();
        let previous = document.aliases.remove(&key);
        if previous.is_some() {
            self.write_document(&document)?;
        }
        Ok(previous)
    }

    // ------------------------------------------------ internals

    /// The whole-table document as it stands on disk right now.
    fn read_table(&self) -> Result<AliasDocument, AliasStoreError> {
        let bytes = match fs::read(&self.state_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(AliasDocument::empty()),
            Err(e) => {
                return Err(AliasStoreError::Io(format!(
                    "could not read {}: {e}",
                    self.state_path.display()
                )))
            }
        };
        let document: AliasDocument = serde_json::from_slice(&bytes).map_err(|e| {
            AliasStoreError::Io(format!(
                "{} is not a valid alias table: {e}",
                self.state_path.display()
            ))
        })?;
        if document.schema != SCHEMA {
            return Err(AliasStoreError::Schema(document.schema));
        }
        Ok(document)
    }

    /// Write the document atomically: 0600 from the first byte, renamed
    /// over the previous document.
    fn write_document(&self, document: &AliasDocument) -> Result<(), AliasStoreError> {
        let body = serde_json::to_string_pretty(document)
            .map_err(|e| AliasStoreError::Io(format!("aliases.json: {e}")))?;
        write_0600_atomic(&self.state_path, body.as_bytes()).map_err(|e| {
            AliasStoreError::Io(format!(
                "could not write {}: {e}",
                self.state_path.display()
            ))
        })
    }

    /// Acquire the whole-table lock, blocking until it is free. The
    /// kernel owns the lock's lifetime — a crashed writer's fd is closed
    /// and its flock released, so there is no lease to reclaim.
    fn acquire_lock(&self) -> Result<TableLock, AliasStoreError> {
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
                AliasStoreError::Io(format!(
                    "could not open the alias lock {}: {e}",
                    self.lock_path.display()
                ))
            })?;
        file.lock().map_err(|e| {
            AliasStoreError::Io(format!(
                "could not lock the alias {}: {e}",
                self.lock_path.display()
            ))
        })?;
        Ok(TableLock { file })
    }
}

/// The durable alias document.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AliasDocument {
    /// The schema stamp; unknown versions fail closed.
    pub schema: u32,
    /// `owner/repo#issue` → alias, ordered by identity.
    pub aliases: BTreeMap<String, String>,
}

impl AliasDocument {
    fn empty() -> Self {
        Self {
            schema: SCHEMA,
            aliases: BTreeMap::new(),
        }
    }
}

/// Create a directory owner-only (ADR-0001 D12).
fn create_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    set_dir_mode_0700(dir)
}

/// Tighten a directory to `0700` (an existing lax one is fixed, never
/// left world-readable).
fn set_dir_mode_0700(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Write a file owner-only (0600 from the first byte): a temp sibling,
/// then rename over the target. A reader never sees a half file; a
/// crash leaves the previous contents untouched.
fn write_0600_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_0700(parent)?;
    }
    let mut temp = path.as_os_str().to_os_string();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all().ok();
    }
    fs::rename(&temp, path)
}
