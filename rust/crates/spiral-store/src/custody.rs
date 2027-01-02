//! spiral-store::custody — the credential vault, task custody records and
//! pilot configuration cache (issue #697).
//!
//! Storage follows ADR-0001 D4/D12 and `credentials.rs`: owner-only JSON
//! documents (`0700` directories, `0600` files), atomic replace writes,
//! and kernel `flock` row locks rather than an external database.
//!
//! - [`CredentialVault`] seals each fleet member's subscription secret at
//!   rest with a machine-local secret (a `0600` key file created on first
//!   open, or an explicit [`KeySource`]). Only ciphertext, nonce and tag
//!   are ever persisted. Its narrow API is `store_credential`, `claim`,
//!   `release` and `invalidate` (plus bulk cleanup helpers for task and
//!   owner lifecycle events). `claim` uses non-blocking `try_lock` on the
//!   vault lock — skip-locked semantics, identical to
//!   `assignment_store.rs` — and re-reads the document under the lock so
//!   concurrent claims can never double-admit a member's credentials.
//! - [`CustodyTaskStore`] persists [`CustodyTaskRecord`] values and clears
//!   their authorization fields atomically on every terminal transition.
//! - [`PilotConfigCache`] caches the parsed pilot config JSON (and its
//!   `env` object) keyed by file modification time and size, with a
//!   generation counter: repeated claims never re-parse unchanged config.

use crate::credentials::{open_seal, seal, sha256, CredError, KeySource, NONCE_LEN, TAG_LEN};
use hex::{decode as hex_decode, encode as hex_encode};
use serde_json::{json, Value};
use spiral_core::custody::CustodyTaskRecord;
use spiral_core::state::ItemState;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

/// Schema stamp of both custody JSON documents.
const SCHEMA: u64 = 1;
const VAULT_FILE: &str = "vault.json";
const TASKS_FILE: &str = "tasks.json";
const KEY_FILE: &str = "machine.key";
const VAULT_LOCK: &str = "vault.lock";
const TASKS_LOCK: &str = "tasks.lock";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Why a vault, task-store or config-cache operation refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustodyError {
    /// The named entry or task is not in the store.
    NotFound(&'static str),
    /// Another task holds this member's exclusive claim.
    AlreadyClaimed,
    /// The row lock is held by another in-flight claim (skip-locked).
    Busy,
    /// The vault entry was invalidated by owner replacement/deprovisioning.
    Invalidated,
    /// The operation does not match the active claim's task.
    ClaimMismatch,
    /// The seal could not be opened or ciphertext is no longer present.
    Sealed(&'static str),
    /// A filesystem I/O failure (never carries key material).
    Io(String),
    /// The pilot configuration file could not be read or parsed.
    Config(String),
}

impl std::fmt::Display for CustodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CustodyError::NotFound(what) => write!(f, "no such {what} in custody store"),
            CustodyError::AlreadyClaimed => {
                write!(f, "credential claim already held by another task")
            }
            CustodyError::Busy => write!(f, "credential row lock is held (skipped)"),
            CustodyError::Invalidated => write!(f, "credential entry was invalidated"),
            CustodyError::ClaimMismatch => write!(f, "task does not hold the active claim"),
            CustodyError::Sealed(why) => write!(f, "sealed credential unavailable: {why}"),
            CustodyError::Io(msg) => write!(f, "custody I/O failed: {msg}"),
            CustodyError::Config(msg) => write!(f, "pilot config failed: {msg}"),
        }
    }
}

impl std::error::Error for CustodyError {}

fn map_cred_error(err: CredError) -> CustodyError {
    match err {
        CredError::Sealed(why) => CustodyError::Sealed(why),
        CredError::Io(msg) => CustodyError::Io(msg),
        _ => CustodyError::Sealed("machine key unavailable"),
    }
}

fn lock_error(context: &str, e: io::Error) -> CustodyError {
    CustodyError::Io(format!("{context}: {e}"))
}

fn ensure_dir_0700(dir: &Path) -> Result<(), CustodyError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| lock_error("create directory", e))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| lock_error("set directory permissions", e))
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), CustodyError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| CustodyError::Io(format!("serialize json: {e}")))?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let tmp = path.with_file_name(format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("custody"),
        std::process::id(),
        seq
    ));
    let write_result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(lock_error("atomic write", e));
    }
    Ok(())
}

/// An open advisory lock held for the guard's lifetime. The kernel
/// releases the flock on drop/crash, so a crashed claim never wedges the
/// vault.
struct HeldLock {
    file: File,
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn open_lock_file(path: &Path) -> Result<File, CustodyError> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|e| lock_error("open lock file", e))
}

fn lock_blocking(path: &Path) -> Result<HeldLock, CustodyError> {
    let file = open_lock_file(path)?;
    file.lock().map_err(|e| lock_error("lock", e))?;
    Ok(HeldLock { file })
}

fn try_lock_skip_locked(path: &Path) -> Result<HeldLock, CustodyError> {
    let file = open_lock_file(path)?;
    match file.try_lock() {
        Ok(()) => Ok(HeldLock { file }),
        Err(TryLockError::WouldBlock) => Err(CustodyError::Busy),
        Err(TryLockError::Error(e)) => Err(lock_error("try_lock", e)),
    }
}

fn read_json_doc(path: &Path) -> Result<Value, CustodyError> {
    match fs::read_to_string(path) {
        Ok(body) => {
            let doc: Value = serde_json::from_str(&body)
                .map_err(|e| CustodyError::Io(format!("parse {}: {e}", path.display())))?;
            let schema = doc.get("schema").and_then(Value::as_u64).unwrap_or(0);
            if schema != SCHEMA {
                return Err(CustodyError::Io(format!(
                    "{} has unsupported schema {schema}",
                    path.display()
                )));
            }
            Ok(doc)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(json!({"schema": SCHEMA})),
        Err(e) => Err(lock_error("read json document", e)),
    }
}

fn clear_entry_fields(entry: &mut Value) {
    entry["ciphertext"] = json!("");
    entry["nonce"] = json!("");
    entry["tag"] = json!("");
    entry["claim"] = Value::Null;
}

// ------------------------------------------------------------ vault

/// The encrypted credential vault keyed by fleet member identity (issue
/// #697). Plaintext secrets are only held transiently inside `claim` and
/// returned to the broker; at rest only the authenticated seal exists.
pub struct CredentialVault {
    dir: PathBuf,
    path: PathBuf,
    lock_path: PathBuf,
    key: KeySource,
    nonce_seq: AtomicU64,
}

impl CredentialVault {
    /// Open (or create) the vault under `dir` using a machine-local secret:
    /// a `0600` random key file `machine.key` inside `dir`, generated on
    /// first open and never stored in the vault document.
    pub fn open(dir: &Path) -> Result<Self, CustodyError> {
        ensure_dir_0700(dir)?;
        let key_path = dir.join(KEY_FILE);
        if !key_path.exists() {
            let mut bytes = [0u8; 32];
            if let Ok(mut urandom) = File::open("/dev/urandom") {
                let _ = io::Read::read_exact(&mut urandom, &mut bytes);
            }
            if bytes.iter().all(|b| *b == 0) {
                bytes = sha256(
                    format!(
                        "{}:{}",
                        std::process::id(),
                        TEMP_SEQ.fetch_add(1, Ordering::SeqCst)
                    )
                    .as_bytes(),
                );
            }
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&key_path)
            {
                Ok(mut f) => {
                    f.write_all(&bytes)
                        .map_err(|e| lock_error("write machine key", e))?;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(lock_error("create machine key", e)),
            }
        }
        let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
        Self::open_with_key(dir, KeySource::File(key_path))
    }

    /// Open (or create) the vault with an explicit master key source.
    pub fn open_with_key(dir: &Path, key: KeySource) -> Result<Self, CustodyError> {
        ensure_dir_0700(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            path: dir.join(VAULT_FILE),
            lock_path: dir.join(VAULT_LOCK),
            key,
            nonce_seq: AtomicU64::new(1),
        })
    }

    /// The vault's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn read_doc(&self) -> Result<Value, CustodyError> {
        let mut doc = read_json_doc(&self.path)?;
        if doc.get("entries").and_then(Value::as_object).is_none() {
            doc["entries"] = json!({});
        }
        Ok(doc)
    }

    fn write_doc(&self, doc: &Value) -> Result<(), CustodyError> {
        write_json_atomic(&self.path, doc)
    }

    fn master_key(&self) -> Result<[u8; 32], CustodyError> {
        self.key.key().map_err(map_cred_error)
    }

    fn next_nonce(&self, master: &[u8; 32], member_id: &str) -> [u8; NONCE_LEN] {
        let seq = self.nonce_seq.fetch_add(1, Ordering::SeqCst);
        let mut seed = Vec::with_capacity(32 + 64);
        seed.extend_from_slice(master);
        seed.extend_from_slice(format!(":{seq}:{}:{member_id}", std::process::id()).as_bytes());
        let digest = sha256(&seed);
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&digest[..NONCE_LEN]);
        nonce
    }

    /// Seal and store a member's subscription secret as ciphertext. Any
    /// prior release/invalidation state is reset; the plaintext is never
    /// written to disk.
    pub fn store_credential(
        &self,
        member_id: &str,
        credential_id: &str,
        secret: &str,
    ) -> Result<(), CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        let master = self.master_key()?;
        let nonce = self.next_nonce(&master, member_id);
        let (ciphertext, tag) = seal(&master, nonce, secret.as_bytes());
        let mut doc = self.read_doc()?;
        doc["entries"][member_id] = json!({
            "member_id": member_id,
            "credential_id": credential_id,
            "ciphertext": hex_encode(ciphertext),
            "nonce": hex_encode(nonce),
            "tag": hex_encode(tag),
            "claim": Value::Null,
            "invalidated": false,
        });
        self.write_doc(&doc)
    }

    /// Alias for [`CredentialVault::store_credential`].
    pub fn store(
        &self,
        member_id: &str,
        credential_id: &str,
        secret: &str,
    ) -> Result<(), CustodyError> {
        self.store_credential(member_id, credential_id, secret)
    }

    /// Claim a member's credentials for `task_id` and return the opened
    /// secret to the caller (the broker).
    ///
    /// Serialization uses skip-locked row locking (`try_lock`, never a
    /// blocking wait): if another claim or write holds the vault lock the
    /// caller gets `CustodyError::Busy` immediately. Under the lock the
    /// document is re-read from disk, so a claim committed by an earlier
    /// holder is visible and a second task is refused with
    /// `AlreadyClaimed`. Re-claiming by the *same* `task_id` is idempotent
    /// so its socket can re-verify and release on subsequent requests.
    pub fn claim(&self, member_id: &str, task_id: &str) -> Result<String, CustodyError> {
        let _guard = try_lock_skip_locked(&self.lock_path)?;
        let mut doc = self.read_doc()?;
        let entry = doc["entries"]
            .get(member_id)
            .cloned()
            .ok_or(CustodyError::NotFound("member credential"))?;
        if entry["invalidated"].as_bool() == Some(true) {
            return Err(CustodyError::Invalidated);
        }
        if let Some(holder) = entry["claim"].as_str() {
            if holder != task_id {
                return Err(CustodyError::AlreadyClaimed);
            }
        }
        let ciphertext_hex = entry["ciphertext"].as_str().unwrap_or("");
        if ciphertext_hex.is_empty() {
            return Err(CustodyError::Sealed("ciphertext is not present"));
        }
        let ciphertext = hex_decode(ciphertext_hex)
            .map_err(|_| CustodyError::Sealed("ciphertext hex corrupt"))?;
        let nonce_bytes = hex_decode(entry["nonce"].as_str().unwrap_or(""))
            .map_err(|_| CustodyError::Sealed("nonce hex corrupt"))?;
        if nonce_bytes.len() != NONCE_LEN {
            return Err(CustodyError::Sealed("nonce length invalid"));
        }
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&nonce_bytes);
        let tag_bytes = hex_decode(entry["tag"].as_str().unwrap_or(""))
            .map_err(|_| CustodyError::Sealed("tag hex corrupt"))?;
        if tag_bytes.len() != TAG_LEN {
            return Err(CustodyError::Sealed("tag length invalid"));
        }
        let mut tag = [0u8; TAG_LEN];
        tag.copy_from_slice(&tag_bytes);
        let master = self.master_key()?;
        let plaintext = open_seal(&master, nonce, &ciphertext, &tag)
            .ok_or(CustodyError::Sealed("seal authentication failed"))?;
        let secret = String::from_utf8(plaintext)
            .map_err(|_| CustodyError::Sealed("opened secret is not utf-8"))?;

        doc["entries"][member_id]["claim"] = json!(task_id);
        self.write_doc(&doc)?;
        Ok(secret)
    }

    /// Release `task_id`'s claim on `member_id` and clear the vault
    /// entry's ciphertext, nonce and tag. Releasing an already-released
    /// entry is a no-op success; releasing a claim held by a different
    /// task is refused with `ClaimMismatch`.
    pub fn release(&self, member_id: &str, task_id: &str) -> Result<(), CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        let mut doc = self.read_doc()?;
        let entry = doc["entries"]
            .get_mut(member_id)
            .ok_or(CustodyError::NotFound("member credential"))?;
        if let Some(holder) = entry["claim"].as_str() {
            if holder != task_id {
                return Err(CustodyError::ClaimMismatch);
            }
        }
        clear_entry_fields(entry);
        self.write_doc(&doc)
    }

    /// Clear ciphertext and claim for a vault entry unconditionally (used
    /// on terminal task transitions for the entry named in the task's
    /// authorization fields).
    pub fn clear_entry(&self, member_id: &str) -> Result<(), CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        let mut doc = self.read_doc()?;
        if let Some(entry) = doc["entries"].get_mut(member_id) {
            clear_entry_fields(entry);
            self.write_doc(&doc)?;
        }
        Ok(())
    }

    /// Clear ciphertext and claims on every entry currently claimed by
    /// `task_id`; returns the member ids whose ciphertext was cleared.
    pub fn release_task(&self, task_id: &str) -> Result<Vec<String>, CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        let mut doc = self.read_doc()?;
        let mut cleared = Vec::new();
        if let Some(entries) = doc["entries"].as_object_mut() {
            for (member_id, entry) in entries.iter_mut() {
                if entry["claim"].as_str() == Some(task_id) {
                    clear_entry_fields(entry);
                    cleared.push(member_id.clone());
                }
            }
        }
        if !cleared.is_empty() {
            self.write_doc(&doc)?;
        }
        Ok(cleared)
    }

    /// Invalidate a member's vault entry: clear its ciphertext and mark
    /// it invalidated so subsequent claims are refused until an explicit
    /// `store_credential` re-provisions the member.
    pub fn invalidate(&self, member_id: &str) -> Result<(), CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        let mut doc = self.read_doc()?;
        let entry = doc["entries"]
            .get_mut(member_id)
            .ok_or(CustodyError::NotFound("member credential"))?;
        clear_entry_fields(entry);
        entry["invalidated"] = json!(true);
        self.write_doc(&doc)
    }

    /// The stored ciphertext hex for `member_id` (`Some("")` after release).
    pub fn ciphertext_for(&self, member_id: &str) -> Option<String> {
        self.read_doc()
            .ok()?
            .get("entries")?
            .get(member_id)?
            .get("ciphertext")?
            .as_str()
            .map(str::to_string)
    }

    /// Whether non-empty ciphertext remains for `member_id`.
    pub fn has_ciphertext(&self, member_id: &str) -> bool {
        self.ciphertext_for(member_id)
            .map(|ct| !ct.is_empty())
            .unwrap_or(false)
    }

    /// The raw persisted document (for audits proving no plaintext or
    /// residual ciphertext remains).
    pub fn document(&self) -> Value {
        self.read_doc().unwrap_or_else(|_| json!({}))
    }
}

// ------------------------------------------------- config cache

struct PilotCacheInner {
    mtime: Option<SystemTime>,
    size: u64,
    parsed: Option<Value>,
    generation: u64,
    parse_count: u64,
}

/// In-memory cache of parsed pilot configuration (issue #697). Re-parses
/// only when the config file's modification time or size changes, or
/// after an explicit [`PilotConfigCache::invalidate`]. Tracks both a
/// monotonic generation counter and a parse counter so performance
/// regressions are directly observable.
pub struct PilotConfigCache {
    path: PathBuf,
    inner: Mutex<PilotCacheInner>,
}

impl PilotConfigCache {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            inner: Mutex::new(PilotCacheInner {
                mtime: None,
                size: 0,
                parsed: None,
                generation: 0,
                parse_count: 0,
            }),
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, PilotCacheInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Return the parsed config JSON for a credential claim, reusing the
    /// in-memory value when mtime and size are unchanged.
    pub fn config_for_claim(&self) -> Result<Value, CustodyError> {
        let meta = fs::metadata(&self.path)
            .map_err(|e| CustodyError::Config(format!("stat {}: {e}", self.path.display())))?;
        let mtime = meta.modified().ok();
        let size = meta.len();
        let mut guard = self.lock_inner();
        if let (Some(value), Some(cached_mtime)) = (&guard.parsed, guard.mtime) {
            if mtime == Some(cached_mtime) && guard.size == size {
                return Ok(value.clone());
            }
        }
        let text = fs::read_to_string(&self.path)
            .map_err(|e| CustodyError::Config(format!("read {}: {e}", self.path.display())))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| CustodyError::Config(format!("parse {}: {e}", self.path.display())))?;
        guard.mtime = mtime;
        guard.size = size;
        guard.parsed = Some(value.clone());
        guard.generation = guard.generation.saturating_add(1);
        guard.parse_count = guard.parse_count.saturating_add(1);
        Ok(value)
    }

    /// Return the cached pilot environment JSON (the `env` field of the
    /// pilot config document, or the whole document when `env` is absent).
    pub fn env_for_claim(&self) -> Result<Value, CustodyError> {
        let doc = self.config_for_claim()?;
        Ok(doc.get("env").cloned().unwrap_or(doc))
    }

    /// Explicitly invalidate cached config (for in-band config updates
    /// that do not rely on mtime resolution).
    pub fn invalidate(&self) {
        let mut guard = self.lock_inner();
        guard.parsed = None;
        guard.mtime = None;
        guard.generation = guard.generation.saturating_add(1);
    }

    /// Generation counter: bumps once per re-parse and per explicit invalidation.
    pub fn generation(&self) -> u64 {
        self.lock_inner().generation
    }

    /// Number of times the file has actually been parsed.
    pub fn parse_count(&self) -> u64 {
        self.lock_inner().parse_count
    }
}

// ------------------------------------------------- task store

/// The persisted task custody store (`tasks.json` under `dir`) with its
/// own advisory row lock.
pub struct CustodyTaskStore {
    dir: PathBuf,
    path: PathBuf,
    lock_path: PathBuf,
}

impl CustodyTaskStore {
    pub fn open(dir: &Path) -> Result<Self, CustodyError> {
        ensure_dir_0700(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            path: dir.join(TASKS_FILE),
            lock_path: dir.join(TASKS_LOCK),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn read_map(&self) -> Result<BTreeMap<String, CustodyTaskRecord>, CustodyError> {
        let doc = read_json_doc(&self.path)?;
        match doc.get("tasks") {
            Some(v) if !v.is_null() => {
                serde_json::from_value::<BTreeMap<String, CustodyTaskRecord>>(v.clone())
                    .map_err(|e| CustodyError::Io(format!("decode task records: {e}")))
            }
            _ => Ok(BTreeMap::new()),
        }
    }

    fn write_map(&self, map: &BTreeMap<String, CustodyTaskRecord>) -> Result<(), CustodyError> {
        let tasks = serde_json::to_value(map)
            .map_err(|e| CustodyError::Io(format!("encode task records: {e}")))?;
        write_json_atomic(&self.path, &json!({"schema": SCHEMA, "tasks": tasks}))
    }

    /// Insert or replace a task custody record.
    pub fn put_task(&self, record: &CustodyTaskRecord) -> Result<(), CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        let mut map = self.read_map()?;
        map.insert(record.task_id.clone(), record.clone());
        self.write_map(&map)
    }

    /// Fetch one task's custody record.
    pub fn get_task(&self, task_id: &str) -> Result<Option<CustodyTaskRecord>, CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        Ok(self.read_map()?.get(task_id).cloned())
    }

    /// All task records, ordered by task id.
    pub fn all_tasks(&self) -> Result<Vec<CustodyTaskRecord>, CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        Ok(self.read_map()?.into_values().collect())
    }

    /// All non-terminal (in-flight) tasks bound to `member_id`.
    pub fn in_flight_for_member(
        &self,
        member_id: &str,
    ) -> Result<Vec<CustodyTaskRecord>, CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        Ok(self
            .read_map()?
            .into_values()
            .filter(|rec| {
                !rec.is_terminal() && rec.assigned_member_id.as_deref() == Some(member_id)
            })
            .collect())
    }

    /// Transition a task to `next`. Terminal states (`merged`, `closed`,
    /// `failed`, `parked`, `rolled back`) always clear all authorization
    /// fields in the same locked write before returning.
    pub fn transition(
        &self,
        task_id: &str,
        next: ItemState,
    ) -> Result<CustodyTaskRecord, CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        let mut map = self.read_map()?;
        let rec = map
            .get_mut(task_id)
            .ok_or(CustodyError::NotFound("custody task"))?;
        rec.transition_to(next);
        let out = rec.clone();
        self.write_map(&map)?;
        Ok(out)
    }

    /// Transition a task to `failed` (if present), clearing authorization
    /// fields and recording `reason`. Used by cancellation, owner
    /// replacement and crash-recovery cleanup.
    pub fn mark_failed(
        &self,
        task_id: &str,
        reason: Option<String>,
    ) -> Result<Option<CustodyTaskRecord>, CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        let mut map = self.read_map()?;
        if let Some(rec) = map.get_mut(task_id) {
            rec.transition_to(ItemState::Failed);
            rec.invalidated_reason = reason;
            let out = rec.clone();
            self.write_map(&map)?;
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    /// Invalidate all in-flight tasks bound to `member_id` (transition to
    /// `failed`, clear authorization fields and member binding) in one
    /// locked transaction. Returns the invalidated records (with their
    /// pre-clear socket paths removed — callers tear down sockets by task
    /// id via the broker's socket registry).
    pub fn invalidate_member(
        &self,
        member_id: &str,
        reason: &str,
    ) -> Result<Vec<CustodyTaskRecord>, CustodyError> {
        let _guard = lock_blocking(&self.lock_path)?;
        let mut map = self.read_map()?;
        let mut out = Vec::new();
        for rec in map.values_mut() {
            if !rec.is_terminal() && rec.assigned_member_id.as_deref() == Some(member_id) {
                rec.transition_to(ItemState::Failed);
                rec.invalidated_reason = Some(reason.to_string());
                out.push(rec.clone());
            }
        }
        if !out.is_empty() {
            self.write_map(&map)?;
        }
        Ok(out)
    }
}
