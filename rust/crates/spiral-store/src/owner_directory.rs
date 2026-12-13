//! spiral_store::owner_directory — the durable half of the owner
//! identity resolution (issue #126), under the store home:
//!
//! ```text
//! owner_directory/
//!   accounts.json      the account document (schema-stamped,
//!                      serde_json, 0600)
//!   lock               the advisory-lock file (its content never
//!                      matters: the kernel's flock on the open fd is
//!                      the lock, and a crash releases it for free)
//! ```
//!
//! The accounts are the operator's stand-in for the account system the
//! factory talks about: one row per human (or bot, or service), with the
//! opaque numeric id the system keeps, the email the factory speaks, and
//! the three conditions resolution checks — active membership, human
//! account type, connected subscription.
//!
//! Every mutation verifies shape and uniqueness, takes the row lock and
//! persists atomically before the answer leaves. The lock is one advisory
//! `flock` on `lock`: one `try_lock`, never a blocking wait — an acquirer
//! that meets a held lock gets [`OwnerStoreError::Busy`] at once
//! (retryable, like the assignment store's). A missing document reads as
//! an empty directory (the first-run state every owner then resolves as
//! unknown); a document of another schema is fail-closed.
//!
//! Permissions follow ADR-0001 D12: directories `0700`, files `0600` —
//! the directory stores names and states, never credential material.

use spiral_core::owners::Account;
use std::fs::{self, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::trace::spiral_home;

/// The directory the store keeps under the spiral home.
const DIR: &str = "owner_directory";
/// The account document: schema-stamped, rewritten atomically.
const STATE_FILE: &str = "accounts.json";
/// The advisory-lock file; created once, never unlinked — the flock on
/// the fd is the lock, not the file's existence.
const LOCK_FILE: &str = "lock";
/// The document's schema stamp (issue #126); a mismatch is fail-closed.
const SCHEMA: u64 = 1;

/// The owner directory store's errors (issue #126). `Busy` is the
/// retryable one: a fresh holder means the caller retries, never blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerStoreError {
    /// The row lock is held by an in-flight writer — retryable.
    Busy(String),
    /// The document carries a schema this build does not read:
    /// fail-closed — the file is never reinterpreted, never reset.
    Schema(u64),
    /// The mutation was refused on its face and nothing was written:
    /// a non-email address, a duplicate email or duplicate opaque id.
    Refused(String),
    /// The filesystem failed under the operation, or the document could
    /// not be parsed (a parse of an existing, stamped document).
    Io(String),
}

impl std::fmt::Display for OwnerStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OwnerStoreError::Busy(reason) => write!(f, "busy: {reason}"),
            OwnerStoreError::Schema(found) => {
                write!(
                    f,
                    "unknown account-directory schema {found} — the document is not read"
                )
            }
            OwnerStoreError::Refused(message) => write!(f, "{message}"),
            OwnerStoreError::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for OwnerStoreError {}

/// The held row lock: the open fd carries the kernel's flock. Released
/// on drop — an explicit unlock, then the fd closes; either releases
/// it, and a crashed writer's release is the kernel's, not ours to
/// fake.
struct RowLock {
    file: std::fs::File,
}

impl Drop for RowLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Uniquifier for the atomic-write staging name: a crashed writer's
/// leftover staging file never blocks a later one, and two writes in
/// one process (the tests, or a caller racing itself) never share a
/// staging path.
static WRITES: AtomicU64 = AtomicU64::new(0);

/// The owner directory store: the `owner_directory/` directory of a
/// spiral home.
pub struct OwnerDirectory {
    dir: PathBuf,
    state_path: PathBuf,
    lock_path: PathBuf,
}

impl OwnerDirectory {
    /// The store under the spiral home (`$SPIRAL_HOME`, the standard
    /// discovery): `home/owner_directory/`.
    pub fn default_store() -> io::Result<Self> {
        Self::open(&spiral_home())
    }

    /// The store under `home` — `home/owner_directory/`, directories
    /// made owner-only (ADR-0001 D12).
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

    /// The accounts, lock-free by design — a reader's view for the CLI
    /// and the resolution. A missing document is an empty directory
    /// (first-run state); a document of another schema is fail-closed
    /// ([`OwnerStoreError::Schema`]).
    pub fn accounts(&self) -> Result<Vec<Account>, OwnerStoreError> {
        self.read_accounts()
    }

    /// Add one account (issue #126). Shape and uniqueness are checked
    /// under the row lock against the fresh document, and the result
    /// persists atomically before the lock drops: an email (or an
    /// opaque id) the directory already carries is refused with a named
    /// message — never silently re-added or overwritten.
    pub fn add(&self, account: Account) -> Result<(), OwnerStoreError> {
        if !spiral_core::owners::is_email(&account.email) {
            return Err(OwnerStoreError::Refused(format!(
                "account email {:?} is not an email address",
                account.email
            )));
        }
        let _lock = self.acquire_lock()?;
        let mut accounts = self.read_accounts()?;
        if accounts
            .iter()
            .any(|existing| existing.email == account.email)
        {
            return Err(OwnerStoreError::Refused(format!(
                "the email {:?} is already in the account directory",
                account.email
            )));
        }
        if accounts.iter().any(|existing| existing.id == account.id) {
            return Err(OwnerStoreError::Refused(format!(
                "the id {} is already in the account directory",
                account.id
            )));
        }
        accounts.push(account);
        self.write_accounts(&accounts)?;
        Ok(())
    }

    /// Remove the account `email` names (issue #126). `Ok(true)` when a
    /// row was removed, `Ok(false)` when none carried that email — the
    /// caller decides which of those is the answer it can act on.
    pub fn remove(&self, email: &str) -> Result<bool, OwnerStoreError> {
        let _lock = self.acquire_lock()?;
        let mut accounts = self.read_accounts()?;
        let before = accounts.len();
        accounts.retain(|existing| existing.email != email);
        let removed = accounts.len() != before;
        if removed {
            self.write_accounts(&accounts)?;
        }
        Ok(removed)
    }

    // ------------------------------------------------ internals

    /// Read the document: `None` is a missing file (an empty
    /// directory), a foreign schema is fail-closed, and a parse failure
    /// of an existing document is refused — never a silent reset.
    fn read_accounts(&self) -> Result<Vec<Account>, OwnerStoreError> {
        let body = match fs::read_to_string(&self.state_path) {
            Ok(body) => body,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(OwnerStoreError::Io(format!(
                    "could not read {}: {e}",
                    self.state_path.display()
                )))
            }
        };
        let doc: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
            OwnerStoreError::Io(format!(
                "could not parse {}: {e}",
                self.state_path.display()
            ))
        })?;
        let schema = doc.get("schema").and_then(|v| v.as_u64()).ok_or_else(|| {
            OwnerStoreError::Io(format!(
                "{} carries no schema stamp",
                self.state_path.display()
            ))
        })?;
        if schema != SCHEMA {
            return Err(OwnerStoreError::Schema(schema));
        }
        let accounts = serde_json::from_value::<Vec<Account>>(
            doc.get("accounts")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        )
        .map_err(|e| {
            OwnerStoreError::Io(format!(
                "could not decode {}: {e}",
                self.state_path.display()
            ))
        })?;
        Ok(accounts)
    }

    /// Write the document atomically: the envelope carries the schema
    /// stamp, the file is 0600 from the first byte and renamed over the
    /// previous document (a crash mid-write leaves the old state, never
    /// a torn one).
    fn write_accounts(&self, accounts: &[Account]) -> Result<(), OwnerStoreError> {
        let envelope = serde_json::json!({ "schema": SCHEMA, "accounts": accounts });
        let body = serde_json::to_string(&envelope)
            .map_err(|e| OwnerStoreError::Io(format!("accounts.json: {e}")))?;
        write_atomic(&self.state_path, &body)
            .map_err(|e| OwnerStoreError::Io(format!("could not write accounts.json: {e}")))?;
        Ok(())
    }

    /// Take the row lock: one non-blocking `try_lock` on the lock
    /// file's fd. A held lock is [`OwnerStoreError::Busy`] — never a
    /// blocking wait; a crashed writer's lock is simply gone (the
    /// kernel releases the flock when its fd dies), so there is no
    /// lease to expire and nothing to reclaim.
    fn acquire_lock(&self) -> Result<RowLock, OwnerStoreError> {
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
                OwnerStoreError::Io(format!(
                    "could not open the account-directory lock {}: {e}",
                    self.lock_path.display()
                ))
            })?;
        match file.try_lock() {
            Ok(()) => Ok(RowLock { file }),
            Err(TryLockError::WouldBlock) => Err(OwnerStoreError::Busy(
                "the account-directory row lock is held by another writer".to_string(),
            )),
            Err(TryLockError::Error(e)) => Err(OwnerStoreError::Io(format!(
                "could not lock the account directory {}: {e}",
                self.lock_path.display()
            ))),
        }
    }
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
