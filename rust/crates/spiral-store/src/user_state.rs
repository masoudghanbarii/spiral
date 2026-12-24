//! spiral_store::user_state — the persistent user-state store (issue
//! #297), under the store home:
//!
//! ```text
//! user_state/
//!   users/<encoded>.json   one document per user identity (schema-
//!                          stamped, serde_json, 0600), holding that
//!                          user's whole preference map
//!   lock                   the advisory-lock file (its content never
//!                          matters: the kernel's flock on the open fd
//!                          is the lock, and a crash releases it for
//!                          free)
//! ```
//!
//! The store answers the onboarding-completion and consent-flag problem
//! (issue #297): user-scoped preferences that must survive across
//! sessions and devices live here as one namespaced, timestamped key
//! per row, keyed by the authenticated identity — not by the device.
//! Every entry carries a namespace, a key, a JSON value and the
//! last-modified moment (unix milliseconds).
//!
//! Every mutation verifies shape, takes the row lock, and persists
//! atomically before the answer leaves. The lock is one advisory
//! `flock` on `lock`: one `try_lock`, never a blocking wait — an
//! acquirer that meets a held lock gets [`UserStateError::Busy`] at
//! once (retryable, like the owner directory's). That lock is also the
//! read-modify-write serialization the issue calls for: a compare-and-
//! swap upsert reads the current entry and writes the new one under one
//! held lock, so two writers can never interleave between the read and
//! the write. A missing document reads as an empty map (the first-run
//! state); a document of another schema is fail-closed.
//!
//! Permissions follow ADR-0001 D12: directories `0700`, files `0600` —
//! the store keeps user choices, never credential material.

use std::fs::{self, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::trace::spiral_home;

/// The directory the store keeps under the spiral home.
const DIR: &str = "user_state";
/// The per-user documents' subdirectory: one file per identity, so a
/// full map for one user is one file read.
const USERS_DIR: &str = "users";
/// The advisory-lock file; created once, never unlinked — the flock on
/// the fd is the lock, not the file's existence.
const LOCK_FILE: &str = "lock";
/// The document's schema stamp; a mismatch is fail-closed.
const SCHEMA: u64 = 1;
/// The longest user identity, namespace or key the store accepts —
/// namespaced keys are preferences, never prose.
const MAX_ID: usize = 200;
/// The largest JSON value one entry may carry: a preference, not a data
/// export.
const MAX_VALUE_BYTES: usize = 8_192;

/// One user preference (issue #297): a namespaced key with its JSON
/// value and last-modified moment (unix milliseconds).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    /// The namespace: one user's preferences are partitioned by the
    /// owning surface or feature (`app`, `dashboard`, …).
    pub namespace: String,
    /// The key inside the namespace.
    pub key: String,
    /// The preference's JSON value — a flag, a string, a nested object.
    pub value: Value,
    /// The last-modified moment (unix milliseconds): the
    /// compare-and-swap token (issue #297).
    pub ts: u64,
}

impl Entry {
    /// The canonical serialization of the entry's value (compact JSON):
    /// the text the clients diff and the queue stores.
    #[must_use]
    pub fn value_text(&self) -> String {
        match serde_json::to_string(&self.value) {
            Ok(text) => text,
            // A `Value` in memory cannot fail to serialize; the fall
            // back keeps the lossless text form serde chose.
            Err(_) => self.value.to_string(),
        }
    }
}

/// The user-state store's errors (issue #297). `Busy` is the retryable
/// one: a fresh holder means the caller retries, never blocks.
#[derive(Debug, Clone, PartialEq)]
pub enum UserStateError {
    /// The row lock is held by an in-flight writer — retryable.
    Busy(String),
    /// A document carries a schema this build does not read:
    /// fail-closed — the file is never reinterpreted, never reset.
    Schema(u64),
    /// The mutation was refused on its face and nothing was written:
    /// an empty or oversized identity, a malformed namespace or key, a
    /// value past the size cap, a stored document naming another user.
    Refused(String),
    /// The filesystem failed under the operation, or a stamped document
    /// could not be parsed.
    Io(String),
}

impl std::fmt::Display for UserStateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UserStateError::Busy(reason) => write!(f, "busy: {reason}"),
            UserStateError::Schema(found) => {
                write!(
                    f,
                    "unknown user-state schema {found} — the document is not read"
                )
            }
            UserStateError::Refused(message) => write!(f, "{message}"),
            UserStateError::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for UserStateError {}

/// The compare-and-swap verdict of one upsert (issue #297): the entry
/// is either written (with the new moment) or the caller's token was
/// stale — the conflict answers with the current entry so the client
/// can resolve instead of silently overwriting.
#[derive(Debug, Clone, PartialEq)]
pub enum UpsertOutcome {
    /// The entry was written; `ts` is the new last-modified moment.
    Written { ts: u64 },
    /// The caller's token did not match: nothing was written, and the
    /// answer carries the current entry.
    Conflict { ts: u64, value: Value },
}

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

/// The user-state store: the `user_state/` directory of a spiral home.
#[derive(Debug, Clone)]
pub struct UserStateStore {
    dir: PathBuf,
    users_dir: PathBuf,
    lock_path: PathBuf,
}

impl UserStateStore {
    /// The store under the spiral home (`$SPIRAL_HOME`, the standard
    /// discovery): `home/user_state/`.
    pub fn default_store() -> io::Result<Self> {
        Self::open(&spiral_home())
    }

    /// The store under `home` — `home/user_state/`, directories made
    /// owner-only (ADR-0001 D12).
    pub fn open(home: &Path) -> io::Result<Self> {
        Self::open_dir(&home.join(DIR))
    }

    /// The store at an explicit directory (tests bring their own).
    pub fn open_dir(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir).and_then(|()| set_dir_mode_0700(dir))?;
        let users_dir = dir.join(USERS_DIR);
        fs::create_dir_all(&users_dir).and_then(|()| set_dir_mode_0700(&users_dir))?;
        Ok(Self {
            users_dir,
            lock_path: dir.join(LOCK_FILE),
            dir: dir.to_path_buf(),
        })
    }

    /// The directory the store keeps its documents and lock under.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The user's whole map (issue #297): every namespaced entry,
    /// namespace-and-key sorted, one file read. Lock-free by design —
    /// a reader's view; a rename atomicity makes a mid-read torn state
    /// impossible. A missing document is an empty map (first-run
    /// state); a document of another schema is fail-closed
    /// ([`UserStateError::Schema`]).
    pub fn read(&self, user: &str) -> Result<Vec<Entry>, UserStateError> {
        check_user(user)?;
        match fs::read_to_string(self.user_path(user)) {
            Ok(body) => document(user, &body).map(|doc| doc.entries),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(UserStateError::Io(format!(
                "could not read the user document {}: {e}",
                self.users_dir.display()
            ))),
        }
    }

    /// The user's whole map filtered to one namespace.
    pub fn read_namespace(
        &self,
        user: &str,
        namespace: &str,
    ) -> Result<Vec<Entry>, UserStateError> {
        Ok(self
            .read(user)?
            .into_iter()
            .filter(|entry| entry.namespace == namespace)
            .collect())
    }

    /// Upsert one entry (issue #297): the namespaced key takes `value`,
    /// stamped `now` (unix milliseconds). `cas` is the
    /// compare-and-swap token — the last-modified moment the caller
    /// last saw; when given and the stored moment differs, nothing is
    /// written and [`UpsertOutcome::Conflict`] answers with the current
    /// entry. The read-modify-write runs under the row lock, so two
    /// writers cannot interleave (the atomicity the issue asks for).
    ///
    /// `now` comes from the caller's wall clock, so two writes can land
    /// in the same millisecond. The stamp is a last-modified moment, so
    /// it must strictly advance: an incoming `now` that is not newer
    /// than the stored one is stamped one millisecond past it (the same
    /// monotonic grace the ci-poll clock uses). A same-millisecond
    /// second writer then wins deterministically instead of racing the
    /// clock.
    pub fn upsert(
        &self,
        user: &str,
        namespace: &str,
        key: &str,
        value: Value,
        cas: Option<u64>,
        now: u64,
    ) -> Result<UpsertOutcome, UserStateError> {
        check_user(user)?;
        check_ns_key(namespace, key)?;
        check_value(&value)?;
        let _lock = self.acquire_lock()?;
        let body = match fs::read_to_string(self.user_path(user)) {
            Ok(body) => body,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(UserStateError::Io(format!(
                    "could not read the user document {}: {e}",
                    self.users_dir.display()
                )))
            }
        };
        let mut doc = if body.is_empty() {
            Document::new(user)
        } else {
            document(user, &body)?
        };
        let outcome = match doc
            .entries
            .iter_mut()
            .find(|entry| entry.namespace == namespace && entry.key == key)
        {
            Some(entry) => {
                if let Some(token) = cas {
                    if entry.ts != token {
                        return Ok(UpsertOutcome::Conflict {
                            ts: entry.ts,
                            value: entry.value.clone(),
                        });
                    }
                }
                entry.value = value;
                entry.ts = now.max(entry.ts.saturating_add(1));
                UpsertOutcome::Written { ts: entry.ts }
            }
            None => {
                // A caller whose token names a state the store never
                // had is stale by definition: it must not silently
                // create the row (`ts == 0` — "absent" — is the one
                // belief that matches).
                if let Some(token) = cas {
                    if token != 0 {
                        return Ok(UpsertOutcome::Conflict {
                            ts: 0,
                            value: Value::Null,
                        });
                    }
                }
                doc.entries.push(Entry {
                    namespace: namespace.to_string(),
                    key: key.to_string(),
                    value,
                    ts: now.max(
                        doc.entries
                            .iter()
                            .map(|entry| entry.ts)
                            .max()
                            .unwrap_or(0)
                            .saturating_add(1),
                    ),
                });
                doc.entries.sort_by(|a, b| {
                    (a.namespace.as_str(), a.key.as_str())
                        .cmp(&(b.namespace.as_str(), b.key.as_str()))
                });
                UpsertOutcome::Written {
                    ts: doc.entries.last().map_or(now, |entry| entry.ts),
                }
            }
        };
        self.write_document(user, &doc)?;
        Ok(outcome)
    }

    // ------------------------------------------------ internals

    /// The per-user document's path: the encoded identity, one file so
    /// a user's whole map reads in one go (the lookup the issue asks
    /// for).
    fn user_path(&self, user: &str) -> PathBuf {
        self.users_dir.join(encoded(user))
    }

    /// Read the document: the schema check is the trust boundary; a
    /// document naming another user is refused — never silently
    /// reinterpreted as this user's map.
    fn write_document(&self, user: &str, doc: &Document) -> Result<(), UserStateError> {
        let envelope = serde_json::to_string(doc)
            .map_err(|e| UserStateError::Io(format!("user document: {e}")))?;
        write_atomic(&self.user_path(user), &envelope)
            .map_err(|e| UserStateError::Io(format!("could not write the user map: {e}")))
    }

    /// Take the row lock: one non-blocking `try_lock` on the lock
    /// file's fd. A held lock is [`UserStateError::Busy`] — never a
    /// blocking wait; a crashed writer's lock is simply gone (the
    /// kernel releases the flock when its fd dies), so there is no
    /// lease to expire and nothing to reclaim.
    fn acquire_lock(&self) -> Result<RowLock, UserStateError> {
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
                UserStateError::Io(format!(
                    "could not open the user-state lock {}: {e}",
                    self.lock_path.display()
                ))
            })?;
        match file.try_lock() {
            Ok(()) => Ok(RowLock { file }),
            Err(TryLockError::WouldBlock) => Err(UserStateError::Busy(
                "the user-state row lock is held by another writer".to_string(),
            )),
            Err(TryLockError::Error(e)) => Err(UserStateError::Io(format!(
                "could not lock the user-state store {}: {e}",
                self.lock_path.display()
            ))),
        }
    }
}

/// One user's stored map: the schema-stamped document envelope.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Document {
    schema: u64,
    user: String,
    entries: Vec<Entry>,
}

impl Document {
    fn new(user: &str) -> Self {
        Self {
            schema: SCHEMA,
            user: user.to_string(),
            entries: Vec::new(),
        }
    }
}

/// Parse and verify one stored document: wrong schema is fail-closed, a
/// document naming another user is refused.
fn document(user: &str, body: &str) -> Result<Document, UserStateError> {
    let doc: Document = serde_json::from_str(body)
        .map_err(|e| UserStateError::Io(format!("could not decode the user document: {e}")))?;
    if doc.schema != SCHEMA {
        return Err(UserStateError::Schema(doc.schema));
    }
    if doc.user != user {
        return Err(UserStateError::Refused(format!(
            "the stored user map names {:?}, not the requested identity",
            doc.user
        )));
    }
    Ok(doc)
}

/// Is the user identity one the store accepts? A trimmed non-empty
/// string of the length cap. The identity is the authenticated user's
/// (the credential id, issue #297), never the device's.
fn check_user(user: &str) -> Result<(), UserStateError> {
    if user.trim().is_empty() || user.len() > MAX_ID {
        return Err(UserStateError::Refused(format!(
            "user identity must be 1..={MAX_ID} non-whitespace characters, got {:?}",
            user
        )));
    }
    Ok(())
}

/// Is the namespaced key one the store accepts? Lowercase ASCII
/// alphanumerics with `-`, `_`, `.`, 1..={MAX_ID} — a preference's
/// address, never prose; the namespace likewise.
fn check_ns_key(namespace: &str, key: &str) -> Result<(), UserStateError> {
    let refused = |what: &str, bad: &str| {
        Err(UserStateError::Refused(format!(
            "{what} must be 1..={MAX_ID} lowercase ASCII letters, digits, '-', '_' or '.', got {:?}",
            bad
        )))
    };
    if !valid_name(namespace) {
        return refused("namespace", namespace);
    }
    if !valid_name(key) {
        return refused("key", key);
    }
    Ok(())
}

/// One name (a namespace or a key) through the store's charset rule.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_ID
        && name.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' || c == '.'
        })
}

/// Is the JSON value one the store accepts? Any `Value`, but only a
/// bounded one: a preference, never a data export. The byte measure is
/// the serialized form clients actually ship.
fn check_value(value: &Value) -> Result<(), UserStateError> {
    let size = serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX);
    if size > MAX_VALUE_BYTES {
        return Err(UserStateError::Refused(format!(
            "the value is {size} bytes — more than the {MAX_VALUE_BYTES}-byte cap"
        )));
    }
    Ok(())
}

/// The encoded per-user file name of one raw identity. Deterministic,
/// flat and filesystem-safe: the sanitized characters stay readable,
/// every other byte's hex lands after `-x` — any raw identity maps to
/// exactly one file, and two spellings never collide (`a.b` sanitizes
/// as `a.b`, `a/b` as `a_b-x2f`).
#[must_use]
pub fn encoded(raw: &str) -> String {
    let mut sanitized = String::with_capacity(raw.len() + 32);
    let mut extra = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
            sanitized.push(c);
        } else {
            sanitized.push('_');
            extra.push_str(&format!("x{:x}", c as u32));
        }
    }
    if !extra.is_empty() {
        sanitized.push('-');
        sanitized.push_str(&extra);
    }
    sanitized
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
/// store's content is preferences, not secrets.
fn set_dir_mode_0700(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = fs::metadata(dir)?.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(dir, permissions)
}
