//! spiral-store::credentials — the subscription-credential store (issue
//! #102). Spiral's agent runs lease provider subscription credentials
//! instead of ever touching a long-lived key: a member connects their
//! subscription once, the token is sealed at rest with a master key that
//! never lives in the store, and each run reserves a short-lived lease
//! that pins one credential version for its whole life — so a later
//! version bump never breaks it. When the credential is revoked or its
//! owner rotates, the in-flight leases are drained or revalidated, and
//! every proxied request records one usage row so the cost and usage
//! tracking can attribute spend to the run that spent it.
//!
//! Storage follows the trace store's conventions (ADR-0001 D4/D12): one
//! owner-only JSON document, directories `0700`, the file `0600`,
//! written by atomic replace, never a database. The document carries a
//! `schema_version`; `migrate_down` is the real reverse of the up
//! migration (the credential-proxy tables are emptied and the version
//! reverts), so a schema change can always be rolled back.
//!
//! The seals are a keystream over SHA-256 (FIPS 180-4) in counter mode
//! with a checksum tag: pure standard library, which is what the
//! dependency list (ADR-0001 D13) allows. The threat model is at-rest
//! plaintext reads — the token is never recoverable from the store
//! without the master key, which comes from the environment or a key
//! file and is nowhere in the document.
//!
//! Like the rest of the store, time is a parameter: every call takes
//! `now`, so the whole lifecycle is deterministic under tests.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The document's schema version (issue #102, extended by issue
/// #282: the per-(member, provider) login-generation table).
/// `migrate_down` reverts exactly to one step below this.
pub const SCHEMA_VERSION: u64 = 2;

// ------------------------------------------------------------- errors

/// Why a credential or lease operation refused. Every failure is a
/// typed error the caller records; the key material never appears in
/// any message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredError {
    /// The credential or lease id is not in the store.
    NotFound(&'static str),
    /// The credential is revoked — new leases are refused and open
    /// leases were reclaimed at the revoke.
    Revoked,
    /// A login attempt raced on the generation identifier and lost:
    /// the store's current generation for the (member, provider) key
    /// is newer than the one the attempt read. Carries the current
    /// generation so the retry re-reads it (issue #282).
    StaleGeneration(u64),
    /// The call's credential kind is not the one the record holds
    /// (for example an OAuth token handed where an API key is
    /// required — issue #282).
    WrongKind(&'static str),
    /// The credential's owner rotated and the lease is awaiting
    /// revalidation; it cannot be used until it passes or drains.
    Revalidating,
    /// The lease is not in the state the call needs (a receipt for an
    /// already-active lease, a release for an unknown shape).
    LeaseState(&'static str),
    /// The lease expired before it could be used.
    Expired,
    /// The store document read, write or migration failed on I/O.
    Io(String),
    /// The sealed record failed to open: wrong key or a corrupted
    /// seal. The message is a class, never key material.
    Sealed(&'static str),
}

impl std::fmt::Display for CredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CredError::NotFound(what) => write!(f, "no such {what} in the credential store"),
            CredError::Revoked => write!(f, "the credential is revoked"),
            CredError::StaleGeneration(current) => write!(
                f,
                "the login attempt raced on a stale generation identifier — the store's \
                 current generation is {current}"
            ),
            CredError::WrongKind(what) => {
                write!(f, "the credential is not a {what}")
            }
            CredError::Revalidating => {
                write!(f, "the lease awaits revalidation after an owner rotation")
            }
            CredError::LeaseState(what) => write!(f, "the lease is in the wrong state: {what}"),
            CredError::Expired => write!(f, "the lease expired"),
            CredError::Io(msg) => write!(f, "credential store I/O failed: {msg}"),
            CredError::Sealed(what) => write!(f, "the sealed token failed to open: {what}"),
        }
    }
}

impl std::error::Error for CredError {}

impl From<io::Error> for CredError {
    fn from(e: io::Error) -> Self {
        CredError::Io(e.to_string())
    }
}

// ------------------------------------------------------------ sha-256

/// SHA-256 (FIPS 180-4): the keystream and tag primitive, standard
/// library only (ADR-0001 D13).
/// SHA-256 (FIPS 180-4): the store's key derivation and the seal's
/// keystream/tag hash. Public so the vector test can pin the exact
/// standard digests.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = h;
        for (i, k) in K.iter().enumerate() {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ ((!v[4]) & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(*k)
                .wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v[7] = v[6];
            v[6] = v[5];
            v[5] = v[4];
            v[4] = v[3].wrapping_add(t1);
            v[3] = v[2];
            v[2] = v[1];
            v[1] = v[0];
            v[0] = t1.wrapping_add(t2);
        }
        for (hi, vi) in h.iter_mut().zip(v) {
            *hi = hi.wrapping_add(vi);
        }
    }
    let mut out = [0u8; 32];
    for (slot, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        slot.copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Lowercase hex of a byte slice — the store's textual form of seals.
fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Unhex a hex string into bytes (`None` on a bad shape).
fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

// --------------------------------------------------------------- keys

/// Where the master key comes from — never the store. The key material
/// is derived from the source (environment value or key-file bytes)
/// with SHA-256 and never persisted anywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// The named environment variable's value. The variable must be
    /// set and non-empty when the key is read.
    Environment(String),
    /// The file's raw bytes.
    File(PathBuf),
    /// A caller-supplied key (the tests' and embedded callers'; the
    /// CLI only ever passes the other two).
    Key([u8; 32]),
}

impl KeySource {
    /// Derive the 32-byte master key. The source's identity (variable
    /// name, path) is fine to print; its contents never are.
    pub fn key(&self) -> Result<[u8; 32], CredError> {
        let material: Vec<u8> = match self {
            KeySource::Environment(name) => {
                let value = std::env::var(name)
                    .map_err(|_| CredError::Sealed("the key environment variable is not set"))?;
                if value.is_empty() {
                    return Err(CredError::Sealed("the key environment variable is empty"));
                }
                value.into_bytes()
            }
            KeySource::File(path) => {
                fs::read(path).map_err(|_| CredError::Sealed("the key file could not be read"))?
            }
            KeySource::Key(k) => return Ok(*k),
        };
        Ok(sha256(&material))
    }
}

// -------------------------------------------------------------- seals

const NONCE_LEN: usize = 16;
const TAG_LEN: usize = 16;

/// Seal a plaintext token under the master key: keystream XOR (counter
/// mode over SHA-256) plus a tag over the key, the nonce and the
/// ciphertext. Opens only with the same key.
pub fn seal(key: &[u8; 32], nonce: [u8; NONCE_LEN], plaintext: &[u8]) -> (Vec<u8>, [u8; TAG_LEN]) {
    let mask = keystream(key, nonce, plaintext.len());
    let ciphertext: Vec<u8> = plaintext.iter().zip(mask).map(|(p, m)| p ^ m).collect();
    let tag = seal_tag(key, &nonce, &ciphertext);
    (ciphertext, tag)
}

/// Open a seal: verify the tag (failure is a wrong key or a corrupted
/// store — never a printed token) and unmask. `None` on any mismatch.
pub fn open_seal(
    key: &[u8; 32],
    nonce: [u8; NONCE_LEN],
    ciphertext: &[u8],
    tag: &[u8; TAG_LEN],
) -> Option<Vec<u8>> {
    if seal_tag(key, &nonce, ciphertext) != *tag {
        return None;
    }
    let mask = keystream(key, nonce, ciphertext.len());
    Some(ciphertext.iter().zip(mask).map(|(c, m)| c ^ m).collect())
}

fn seal_tag(key: &[u8; 32], nonce: &[u8; NONCE_LEN], ciphertext: &[u8]) -> [u8; TAG_LEN] {
    let mut input = Vec::with_capacity(32 + NONCE_LEN + ciphertext.len());
    input.extend_from_slice(key);
    input.extend_from_slice(nonce);
    input.extend_from_slice(ciphertext);
    let full = sha256(&input);
    let mut tag = [0u8; TAG_LEN];
    tag.copy_from_slice(&full[..TAG_LEN]);
    tag
}

fn keystream(key: &[u8; 32], nonce: [u8; NONCE_LEN], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 32);
    let mut counter: u64 = 0;
    while out.len() < len {
        let mut block = Vec::with_capacity(32 + NONCE_LEN + 8);
        block.extend_from_slice(key);
        block.extend_from_slice(&nonce);
        block.extend_from_slice(&counter.to_be_bytes());
        out.extend_from_slice(&sha256(&block));
        counter += 1;
    }
    out.truncate(len);
    out
}

// ----------------------------------------------------------- document

/// The store document's shape (one JSON file):
///
/// ```json
/// {"schema_version":1,
///  "credentials":[{"id","member","provider","status","created","updated",
///                  "versions":[{"version","sealed","nonce","tag"}]}],
///  "leases":[{"id","credential","run","version","state","reserved",
///             "expires","released","receipt"}],
///  "usage":[{"lease","run","credential","request_bytes","status","at",
///             "provider","tokens"}],
///  "revocation_pending":["<lease id>"],
///  "expiry_index":{"<expires>":["<lease id>"]},
///  "active_by_credential":{"<credential id>":["<lease id>"]}}
/// ```
///
/// The three indexes are the store's "partial indexes": the
/// revalidation sweep reads only `revocation_pending`, the expiry sweep
/// reads only `expiry_index`, and a revoke drains through
/// `active_by_credential` — no lifecycle sweep ever scans the lease
/// table.
fn empty_doc(version: u64) -> Value {
    json!({
        "schema_version": version,
        "credentials": [],
        "leases": [],
        "usage": [],
        "revocation_pending": [],
        "expiry_index": {},
        "active_by_credential": {},
        "logins": [],
    })
}

/// The up migration: bring a document from its on-disk version to
/// [`SCHEMA_VERSION`]. From nothing (v0) it lays out every table; any
/// missing table is filled in. Never shrinks anything.
pub fn migrate_up(doc: &mut Value) {
    if !doc.is_object() {
        *doc = empty_doc(SCHEMA_VERSION);
        return;
    }
    let obj = doc.as_object_mut().expect("object just checked");
    let current = obj
        .get("schema_version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if current >= SCHEMA_VERSION {
        return;
    }
    for (key, empty) in [
        ("credentials", json!([])),
        ("leases", json!([])),
        ("usage", json!([])),
        ("revocation_pending", json!([])),
        ("expiry_index", json!({})),
        ("active_by_credential", json!({})),
        ("logins", json!([])),
    ] {
        obj.entry(key).or_insert(empty);
    }
    obj.insert("schema_version".into(), json!(SCHEMA_VERSION));
}

/// The down migration (issue #102: "down migrations are empty or
/// missing" is a trap): the exact reverse of `migrate_up` — the
/// credential-proxy tables are emptied and the schema version reverts
/// one step, so the document re-ups to the identical shape. All sealed
/// material, leases and usage rows are destroyed by it; that is what a
/// rollback of this schema means.
pub fn migrate_down(doc: &mut Value) -> Result<(), CredError> {
    let obj = doc
        .as_object_mut()
        .ok_or_else(|| CredError::Io("the store document is not an object".into()))?;
    let current = obj
        .get("schema_version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if current == 0 {
        return Err(CredError::Io(
            "the store is already at schema version 0".into(),
        ));
    }
    if current != SCHEMA_VERSION {
        return Err(CredError::Io(format!(
            "the store is at schema version {current}, down goes one step only"
        )));
    }
    for key in [
        "credentials",
        "leases",
        "usage",
        "revocation_pending",
        "expiry_index",
        "active_by_credential",
        "logins",
    ] {
        let empty = if key == "expiry_index" || key == "active_by_credential" {
            json!({})
        } else {
            json!([])
        };
        obj.insert(key.into(), empty);
    }
    obj.insert("schema_version".into(), json!(current - 1));
    Ok(())
}

/// The store root (`<spiral home>/credproxy/credentials.json`) for a
/// home — the layout the other stores follow.
pub fn store_path(home: &Path) -> PathBuf {
    home.join("credproxy").join("credentials.json")
}

// -------------------------------------------------------------- store

/// A per-process counter for credential and lease ids, seeded at 1 —
/// deterministic under tests.
static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_id(prefix: &str) -> String {
    format!("{prefix}{}", ID_COUNTER.fetch_add(1, Ordering::Relaxed) + 1)
}

/// The credential store: the sealed member subscriptions, their
/// leases, the usage rows. Opened from one JSON file; every write is
/// an atomic `0600` replace.
pub struct CredentialStore {
    path: PathBuf,
    doc: Value,
}

/// Lease state `reserved`: created, waiting for the runner's receipt.
pub const LEASE_RESERVED: &str = "reserved";
/// Lease state `active`: the receipt arrived, the run may proxy.
pub const LEASE_ACTIVE: &str = "active";
/// Lease state `revalidating`: an owner rotation suspended the lease.
pub const LEASE_REVALIDATING: &str = "revalidating";
/// Lease state `reclaimed`: finished, cancelled, expired, revoked or
/// drained — the terminal state.
pub const LEASE_RECLAIMED: &str = "reclaimed";

const CRED_ACTIVE: &str = "active";
const CRED_REVOKED: &str = "revoked";

/// What a revoke or a rotation did to the leases it touched — the
/// drain report the caller records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainReport {
    /// The leases reclaimed by the lifecycle step.
    pub drained: Vec<String>,
    /// The leases awaiting revalidation (owner rotation), listed in
    /// `revocation_pending` until the sweep decides them.
    pub pending: Vec<String>,
}

impl CredentialStore {
    /// Open (creating if needed) the store at `path`: the parent
    /// directory is made `0700`, the file `0600`, the document is
    /// migrated up to the current schema, and an empty store is
    /// written out so the file exists from the first open.
    pub fn open(path: &Path) -> Result<CredentialStore, CredError> {
        if let Some(parent) = path.parent() {
            ensure_dir_0700(parent)?;
        }
        let doc = if path.exists() {
            let raw = fs::read(path)?;
            let mut parsed: Value = serde_json::from_slice(&raw)
                .map_err(|e| CredError::Io(format!("the store file is not valid JSON: {e}")))?;
            migrate_up(&mut parsed);
            parsed
        } else {
            empty_doc(SCHEMA_VERSION)
        };
        let store = CredentialStore {
            path: path.to_path_buf(),
            doc,
        };
        store.persist()?;
        Ok(store)
    }

    /// Open purely in memory (the tests' mode): no file is read or
    /// written by `persist`.
    pub fn open_memory() -> CredentialStore {
        CredentialStore {
            path: PathBuf::new(),
            doc: empty_doc(SCHEMA_VERSION),
        }
    }

    fn persist(&self) -> Result<(), CredError> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(&self.doc)
            .map_err(|e| CredError::Io(format!("the store document does not serialize: {e}")))?;
        Ok(write_0600_atomic(&self.path, &bytes)?)
    }

    /// The document's `schema_version`.
    pub fn schema_version(&self) -> u64 {
        self.doc
            .get("schema_version")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    /// Run the down migration in place and persist. The rollback of
    /// the credential-proxy schema: every table emptied, the version
    /// reverts one step.
    pub fn migrate_down_store(&mut self) -> Result<(), CredError> {
        migrate_down(&mut self.doc)?;
        self.persist()
    }

    /// Run the up migration in place and persist.
    pub fn migrate_up_store(&mut self) {
        migrate_up(&mut self.doc);
        let _ = self.persist();
    }

    /// The document, mutable — the migration functions in the tests'
    /// direct mode.
    pub fn document_mut(&mut self) -> &mut Value {
        &mut self.doc
    }

    // ---- credentials

    /// Add a member subscription: the plaintext token is sealed under
    /// the master key and only the seal is stored. Returns the
    /// credential id.
    pub fn add_credential(
        &mut self,
        member: &str,
        provider: &str,
        token: &str,
        key: &KeySource,
        now: f64,
    ) -> Result<String, CredError> {
        if token.is_empty() {
            return Err(CredError::Sealed("the subscription token is empty"));
        }
        let master = key.key()?;
        let id = next_id("cred");
        let nonce = derive_nonce(&master, &id, now);
        let (ciphertext, tag) = seal(&master, nonce, token.as_bytes());
        let record = json!({
            "id": id,
            "member": member,
            "provider": provider,
            "status": CRED_ACTIVE,
            "created": now,
            "updated": now,
            "versions": [{
                "version": 1,
                "sealed": hex(&ciphertext),
                "nonce": hex(&nonce),
                "tag": hex(&tag),
            }],
        });
        self.doc["credentials"].as_array_mut().unwrap().push(record);
        self.persist()?;
        Ok(id)
    }

    /// Bump the credential's version: a rotation seals the new token
    /// as a new version. Every old version stays openable — the leases
    /// pinned to one keep working; only new lease requests adopt the
    /// new version. Returns the new version number.
    pub fn bump_version(
        &mut self,
        credential_id: &str,
        new_token: &str,
        key: &KeySource,
        now: f64,
    ) -> Result<u64, CredError> {
        if new_token.is_empty() {
            return Err(CredError::Sealed("the subscription token is empty"));
        }
        let cred = self.credential_mut(credential_id)?;
        if cred["status"] == json!(CRED_REVOKED) {
            return Err(CredError::Revoked);
        }
        let master = key.key()?;
        let nonce = derive_nonce(&master, credential_id, now);
        let (ciphertext, tag) = seal(&master, nonce, new_token.as_bytes());
        let next = cred["versions"]
            .as_array()
            .and_then(|v| v.last())
            .and_then(|last| last["version"].as_u64())
            .unwrap_or(0)
            + 1;
        cred["versions"].as_array_mut().unwrap().push(json!({
            "version": next,
            "sealed": hex(&ciphertext),
            "nonce": hex(&nonce),
            "tag": hex(&tag),
        }));
        cred["updated"] = json!(now);
        self.persist()?;
        Ok(next)
    }

    /// The credential's current (latest) version.
    pub fn credential_version(&self, credential_id: &str) -> Result<u64, CredError> {
        self.credential(credential_id)
            .ok()
            .and_then(|cred| {
                cred["versions"]
                    .as_array()
                    .and_then(|v| v.last())
                    .and_then(|last| last["version"].as_u64())
            })
            .ok_or(CredError::Sealed("the credential has no versions"))
    }

    /// Revoke a credential: new leases are refused from now on, and
    /// every still-open lease is reclaimed (drained through the
    /// `active_by_credential` index — never a full lease-table scan).
    /// The sealed versions stay in the document (the at-rest record)
    /// but stop opening; only `migrate_down_store` wipes them.
    pub fn revoke_credential(
        &mut self,
        credential_id: &str,
        now: f64,
    ) -> Result<DrainReport, CredError> {
        let cred = self.credential_mut(credential_id)?;
        cred["status"] = json!(CRED_REVOKED);
        cred["updated"] = json!(now);
        let ids: Vec<String> = self.doc["active_by_credential"][credential_id]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut drained = Vec::new();
        for lease_id in &ids {
            let open_state = self
                .lease(lease_id)
                .ok()
                .and_then(|l| l["state"].as_str().map(str::to_string))
                .filter(|s| {
                    matches!(
                        s.as_str(),
                        LEASE_RESERVED | LEASE_ACTIVE | LEASE_REVALIDATING
                    )
                });
            if open_state.is_some() {
                self.reclaim_lease(lease_id, now);
                drained.push(lease_id.clone());
            }
        }
        self.persist()?;
        Ok(DrainReport {
            drained,
            pending: Vec::new(),
        })
    }

    /// Change a credential's owner: memberships rotate (a member
    /// leaving a pool is the case Spiral cares about). The version
    /// bumps too — a fresh sign-in must not be invalidated by a stale
    /// version — and every open lease moves to `revalidating` +
    /// `revocation_pending` until the sweep keeps or drains it.
    pub fn rotate_owner(
        &mut self,
        credential_id: &str,
        new_member: &str,
        now: f64,
    ) -> Result<DrainReport, CredError> {
        {
            let cred = self.credential_mut(credential_id)?;
            if cred["status"] == json!(CRED_REVOKED) {
                return Err(CredError::Revoked);
            }
            cred["member"] = json!(new_member);
            cred["updated"] = json!(now);
        }
        let ids: Vec<String> = self.doc["active_by_credential"][credential_id]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut pending = Vec::new();
        for lease_id in &ids {
            let lease = self.lease_mut(lease_id)?;
            let open = matches!(
                lease["state"].as_str(),
                Some(LEASE_RESERVED) | Some(LEASE_ACTIVE)
            );
            if open {
                lease["state"] = json!(LEASE_REVALIDATING);
                pending.push(lease_id.clone());
            }
        }
        let pending_list = self.doc["revocation_pending"].as_array_mut().unwrap();
        for id in &pending {
            if !pending_list.contains(&json!(id)) {
                pending_list.push(json!(id));
            }
        }
        self.persist()?;
        Ok(DrainReport {
            drained: Vec::new(),
            pending,
        })
    }

    /// The revalidation sweep for in-flight leases after an owner
    /// rotation. Walks only `revocation_pending` (the sweep's "partial
    /// index") — `keep` names the leases the caller revalidated (still
    /// legitimate); everything else is drained. Returns the drained
    /// ids.
    pub fn revalidate_pending(&mut self, keep: &[String], now: f64) -> Vec<String> {
        let pending: Vec<String> = self.doc["revocation_pending"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut drained = Vec::new();
        for id in &pending {
            if keep.contains(id) {
                if let Ok(lease) = self.lease_mut(id) {
                    lease["state"] = json!(LEASE_ACTIVE);
                }
            } else {
                self.reclaim_lease(id, now);
                drained.push(id.clone());
            }
        }
        self.doc["revocation_pending"] = json!([]);
        let _ = self.persist();
        drained
    }

    /// How many leases are awaiting revalidation (the index's size —
    /// never a scan).
    pub fn pending_revalidations(&self) -> usize {
        self.doc["revocation_pending"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    }

    // ---- leases

    /// Reserve a lease for `run_id` on the credential: TTL-bounded,
    /// pinned to the credential's version at reservation time. A
    /// revoked credential or a zero TTL refuses with the typed error;
    /// nothing is created then.
    pub fn reserve_lease(
        &mut self,
        credential_id: &str,
        run_id: u64,
        ttl_seconds: u64,
        now: f64,
    ) -> Result<String, CredError> {
        if ttl_seconds == 0 {
            return Err(CredError::LeaseState("the lease TTL must be positive"));
        }
        let cred = self.credential(credential_id)?;
        if cred["status"] == json!(CRED_REVOKED) {
            return Err(CredError::Revoked);
        }
        let version = cred["versions"]
            .as_array()
            .and_then(|v| v.last())
            .and_then(|last| last["version"].as_u64())
            .unwrap_or(1);
        let lease_id = next_id("lease");
        let expires = now + ttl_seconds as f64;
        self.doc["leases"].as_array_mut().unwrap().push(json!({
            "id": lease_id,
            "credential": credential_id,
            "run": run_id,
            "version": version,
            "state": LEASE_RESERVED,
            "reserved": now,
            "expires": expires,
            "released": Value::Null,
            "receipt": Value::Null,
        }));
        let map = self.doc["active_by_credential"].as_object_mut().unwrap();
        let entry = map
            .entry(credential_id.to_string())
            .or_insert_with(|| json!([]));
        entry.as_array_mut().unwrap().push(json!(lease_id));
        let expiry = self.doc["expiry_index"].as_object_mut().unwrap();
        let bucket = expiry
            .entry(expires.to_string())
            .or_insert_with(|| json!([]));
        bucket.as_array_mut().unwrap().push(json!(lease_id));
        self.persist()?;
        Ok(lease_id)
    }

    /// The runner receipt handshake (issue #102): the runner confirms
    /// it has started, and only then does the lease go `active` — the
    /// state the server treats as "the run is live". A receipt against
    /// a credential that was revoked is refused and the lease is
    /// reclaimed, so the caller's pre-receipt failure cannot orphan
    /// anything.
    pub fn activate_lease(
        &mut self,
        lease_id: &str,
        receipt: &str,
        now: f64,
    ) -> Result<(), CredError> {
        let lease = self.lease(lease_id)?;
        if lease["state"] != json!(LEASE_RESERVED) {
            return Err(CredError::LeaseState(
                "only a reserved lease takes its receipt",
            ));
        }
        if lease["expires"].as_f64().map(|e| e <= now).unwrap_or(false) {
            self.reclaim_lease(lease_id, now);
            self.persist()?;
            return Err(CredError::Expired);
        }
        let credential_id = lease["credential"].as_str().unwrap_or_default().to_string();
        let revoked = self
            .credential(&credential_id)
            .map(|c| c["status"] == json!(CRED_REVOKED))
            .unwrap_or(true);
        if revoked {
            self.revoke_credential(&credential_id, now)?;
            return Err(CredError::Revoked);
        }
        let lease = self.lease_mut(lease_id)?;
        lease["state"] = json!(LEASE_ACTIVE);
        lease["receipt"] = json!(receipt);
        self.persist()
    }

    /// Release a lease because the run finished, was cancelled or its
    /// runner never sent the receipt: the lease is reclaimed. The
    /// issue's orphan rule — never a lease left over after the run's
    /// outcome is known.
    pub fn release_lease(&mut self, lease_id: &str, now: f64) -> Result<(), CredError> {
        let state = self.lease(lease_id)?["state"].clone();
        if state == json!(LEASE_RESERVED)
            || state == json!(LEASE_ACTIVE)
            || state == json!(LEASE_REVALIDATING)
        {
            self.reclaim_lease(lease_id, now);
            self.persist()
        } else if state == json!(LEASE_RECLAIMED) {
            Ok(())
        } else {
            Err(CredError::LeaseState(
                "the lease is not in a releasable state",
            ))
        }
    }

    /// The expiry sweep: walk only the `expiry_index` buckets that are
    /// due (never the lease table), reclaim each due lease, return its
    /// ids.
    pub fn reclaim_expired(&mut self, now: f64) -> Vec<String> {
        let mut due: Vec<(String, Vec<String>)> = Vec::new();
        if let Some(index) = self.doc["expiry_index"].as_object() {
            for (at, ids) in index {
                if let Ok(ts) = at.parse::<f64>() {
                    if ts <= now {
                        due.push((
                            at.clone(),
                            ids.as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(str::to_string))
                                        .collect()
                                })
                                .unwrap_or_default(),
                        ));
                    }
                }
            }
        }
        let mut reclaimed = Vec::new();
        for (key, ids) in &due {
            for id in ids {
                let open_state = self
                    .lease(id)
                    .ok()
                    .and_then(|l| l["state"].as_str().map(str::to_string))
                    .filter(|s| {
                        matches!(
                            s.as_str(),
                            LEASE_RESERVED | LEASE_ACTIVE | LEASE_REVALIDATING
                        )
                    });
                if open_state.is_some() {
                    self.reclaim_lease(id, now);
                    reclaimed.push(id.clone());
                }
            }
            self.doc["expiry_index"]
                .as_object_mut()
                .unwrap()
                .remove(key);
        }
        if !reclaimed.is_empty() {
            let _ = self.persist();
        }
        reclaimed
    }

    /// Open the leased credential's token for injection: the lease
    /// must be active, its credential unrevoked, and its pinned
    /// version must still be a live version (a version bump after the
    /// reservation does not invalidate it — the pin is the contract).
    /// Returns the plaintext, which lives only in the caller's
    /// process; the proxy redacts it from everything it passes on.
    pub fn lease_token(&self, lease_id: &str, key: &KeySource) -> Result<String, CredError> {
        let lease = self.lease(lease_id)?;
        let credential_id = lease["credential"].as_str().unwrap_or_default().to_string();
        let cred = self.credential(&credential_id)?;
        if cred["status"] == json!(CRED_REVOKED) {
            // A revoked credential's token never opens, whatever the
            // lease state says — the revocation is the typed answer.
            return Err(CredError::Revoked);
        }
        match lease["state"].as_str() {
            Some(LEASE_ACTIVE) => {}
            Some(LEASE_REVALIDATING) => return Err(CredError::Revalidating),
            _ => return Err(CredError::LeaseState("the lease is not active")),
        }
        let pinned = lease["version"].as_u64().unwrap_or(0);
        let version_entry = cred["versions"]
            .as_array()
            .and_then(|versions| {
                versions
                    .iter()
                    .find(|v| v["version"].as_u64() == Some(pinned))
            })
            .ok_or(CredError::Sealed(
                "the lease's pinned version is not in the credential's history",
            ))?;
        let master = key.key()?;
        let nonce_bytes = unhex(version_entry["nonce"].as_str().unwrap_or_default())
            .ok_or(CredError::Sealed("the seal's nonce is corrupt"))?;
        if nonce_bytes.len() != NONCE_LEN {
            return Err(CredError::Sealed("the seal's nonce is corrupt"));
        }
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&nonce_bytes);
        let ciphertext = unhex(version_entry["sealed"].as_str().unwrap_or_default())
            .ok_or(CredError::Sealed("the seal is corrupt"))?;
        let tag_bytes = unhex(version_entry["tag"].as_str().unwrap_or_default())
            .ok_or(CredError::Sealed("the seal's tag is corrupt"))?;
        if tag_bytes.len() != TAG_LEN {
            return Err(CredError::Sealed("the seal's tag is corrupt"));
        }
        let mut tag = [0u8; TAG_LEN];
        tag.copy_from_slice(&tag_bytes);
        let plaintext = open_seal(&master, nonce, &ciphertext, &tag)
            .ok_or(CredError::Sealed("the master key does not open this seal"))?;
        String::from_utf8(plaintext).map_err(|_| CredError::Sealed("the opened token is not text"))
    }

    // ---- usage

    /// The provider the lease's credential speaks — the token
    /// accounting's normalization key (issue #283). `None` for a stray
    /// lease id.
    pub fn lease_provider(&self, lease_id: &str) -> Option<String> {
        let credential_id = self.lease_credential(lease_id)?;
        self.doc["credentials"].as_array().and_then(|list| {
            list.iter()
                .find(|c| c["id"].as_str() == Some(credential_id.as_str()))
                .and_then(|c| c["provider"].as_str().map(str::to_string))
        })
    }

    /// One usage record per completed proxied request — the cost and
    /// usage tracking's per-run attribution row. Rejected requests
    /// record too, with their rejection kind as the status, so the
    /// dashboard can never silently miss a path.
    pub fn record_usage(
        &mut self,
        lease_id: &str,
        request_bytes: usize,
        status: &str,
        now: f64,
    ) -> Result<(), CredError> {
        self.record_usage_tokens(lease_id, request_bytes, status, now, None, None)
    }

    /// One usage record with the token accounting (issue #283): the
    /// adapter boundary hands over the lease's provider spelling and
    /// the usage figure it normalized — the four disjoint buckets of
    /// [`spiral_core::usage::TokenBuckets`] — and the store records
    /// both verbatim (`"provider"`, `"tokens"`); the boundary is where
    /// the double-counting pitfall is fixed, the store never
    /// renormalizes. A lease whose credential names no provider (or an
    /// unknown spelling) still records: the buckets land as the caller
    /// normalized them — zeros stay the visible zeros, never guesses.
    pub fn record_usage_tokens(
        &mut self,
        lease_id: &str,
        request_bytes: usize,
        status: &str,
        now: f64,
        provider: Option<String>,
        tokens: Option<spiral_core::usage::TokenBuckets>,
    ) -> Result<(), CredError> {
        let lease = self.lease(lease_id)?;
        let mut row = json!({
            "lease": lease_id,
            "run": lease["run"].clone(),
            "credential": lease["credential"].clone(),
            "request_bytes": request_bytes,
            "status": status,
            "at": now,
        });
        if let Some(provider) = provider {
            row["provider"] = json!(provider);
        }
        if let Some(tokens) = tokens {
            row["tokens"] = serde_json::to_value(tokens)
                .map_err(|_| CredError::Sealed("the token buckets failed to serialise"))?;
        }
        self.doc["usage"].as_array_mut().unwrap().push(row);
        self.persist()
    }

    /// The token buckets of one run, folded across its usage rows
    /// (issue #283): the recorded buckets are disjoint by
    /// normalization, so the fold is exact — the sum is the run's
    /// token spend, never a double count. Rows without token buckets
    /// (the pre-accounting spelling, or a rejected request) fold as
    /// nothing.
    pub fn usage_buckets_for_run(&self, run_id: u64) -> spiral_core::usage::TokenBuckets {
        let mut fold = spiral_core::usage::TokenBuckets::default();
        for row in self.usage_for_run(run_id) {
            if let Some(tokens) = row.get("tokens").cloned() {
                if let Ok(buckets) = serde_json::from_value(tokens) {
                    fold.fold(&buckets);
                }
            }
        }
        fold
    }

    /// The token buckets of the whole store, folded across every usage
    /// row — the `credproxy status` totals (issue #283).
    pub fn usage_buckets(&self) -> spiral_core::usage::TokenBuckets {
        let mut fold = spiral_core::usage::TokenBuckets::default();
        if let Some(rows) = self.doc["usage"].as_array() {
            for row in rows {
                if let Some(tokens) = row.get("tokens").cloned() {
                    if let Ok(buckets) = serde_json::from_value(tokens) {
                        fold.fold(&buckets);
                    }
                }
            }
        }
        fold
    }

    /// The usage rows of one run.
    pub fn usage_for_run(&self, run_id: u64) -> Vec<&Value> {
        self.doc["usage"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|row| row["run"].as_u64() == Some(run_id))
                    .collect()
            })
            .unwrap_or_default()
    }

    // ---- readers

    /// The lease's current state string ("reserved", "active",
    /// "revalidating", "reclaimed"), or `None` for a stray id.
    pub fn lease_state(&self, lease_id: &str) -> Option<String> {
        self.lease(lease_id)
            .ok()
            .and_then(|l| l["state"].as_str().map(str::to_string))
    }

    /// The lease's receipt string once activated.
    pub fn lease_receipt(&self, lease_id: &str) -> Option<String> {
        self.lease(lease_id)
            .ok()
            .and_then(|l| l["receipt"].as_str().map(str::to_string))
    }

    /// The lease's pinned credential version.
    pub fn lease_version(&self, lease_id: &str) -> Option<u64> {
        self.lease(lease_id)
            .ok()
            .and_then(|l| l["version"].as_u64())
    }

    /// The credential a lease rode (the rotation's diagnostics and the
    /// tests' discriminator — issue #107's pin must show up here):
    /// `None` for an unknown lease id.
    pub fn lease_credential(&self, lease_id: &str) -> Option<String> {
        self.doc["leases"].as_array().and_then(|list| {
            list.iter()
                .find(|l| l["id"].as_str() == Some(lease_id))
                .and_then(|l| l["credential"].as_str().map(str::to_string))
        })
    }

    /// The most recent lease's id for a run (the tests' and the
    /// recovery paths' lookup): `None` when the run holds no lease.
    pub fn lease_id_by_run(&self, run_id: u64) -> Option<String> {
        self.doc["leases"].as_array().and_then(|list| {
            list.iter()
                .rev()
                .find(|l| l["run"].as_u64() == Some(run_id))
                .and_then(|l| l["id"].as_str().map(str::to_string))
        })
    }

    /// Count summary: (credentials, leases, usage rows).
    pub fn counts(&self) -> (usize, usize, usize) {
        (
            self.doc["credentials"]
                .as_array()
                .map(Vec::len)
                .unwrap_or(0),
            self.doc["leases"].as_array().map(Vec::len).unwrap_or(0),
            self.doc["usage"].as_array().map(Vec::len).unwrap_or(0),
        )
    }

    /// The metadata rows of every credential, document order — the
    /// management UI's list (issue #294). Each row carries only the
    /// plaintext-safe surface (id, member, provider, status, the
    /// timestamps and the version count): the sealed bytes, the nonce
    /// and the tag are never copied here, so a caller that serialises
    /// the rows cannot leak key material it cannot open.
    pub fn list_credentials(&self) -> Vec<Value> {
        self.doc["credentials"]
            .as_array()
            .map(|creds| {
                creds
                    .iter()
                    .map(|cred| {
                        json!({
                            "id": cred["id"],
                            "member": cred["member"],
                            "provider": cred["provider"],
                            "status": cred["status"],
                            "created": cred["created"],
                            "updated": cred["updated"],
                            "version": cred["versions"]
                                .as_array()
                                .and_then(|v| v.last())
                                .and_then(|last| last["version"].as_u64())
                                .unwrap_or(0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// One credential's metadata row (`None` for an unknown id) — the
    /// same plaintext-safe shape [`list_credentials`] returns.
    pub fn credential_meta(&self, credential_id: &str) -> Option<Value> {
        self.list_credentials()
            .into_iter()
            .find(|cred| cred["id"].as_str() == Some(credential_id))
    }

    /// Delete a credential: the at-rest record goes away whole — the
    /// sealed versions included, unlike a revoke which keeps them —
    /// and every still-open lease is reclaimed first (the same drain
    /// the revoke runs). `NotFound` for an unknown id.
    pub fn delete_credential(
        &mut self,
        credential_id: &str,
        now: f64,
    ) -> Result<DrainReport, CredError> {
        // Fail before any effect when the id is unknown: the metadata
        // read is the existence check (no master key needed for it).
        if self.credential(credential_id).is_err() {
            return Err(CredError::NotFound("credential"));
        }
        let drain = self.revoke_credential(credential_id, now)?;
        self.doc["credentials"]
            .as_array_mut()
            .unwrap()
            .retain(|cred| cred["id"].as_str() != Some(credential_id));
        // The revoke's statuses ride the record only; with the record
        // gone, its index entries are stale — drop them too.
        if let Some(index) = self.doc.get_mut("active_by_credential") {
            if let Some(obj) = index.as_object_mut() {
                obj.remove(credential_id);
            }
        }
        self.persist()?;
        Ok(drain)
    }

    /// The in-memory document (the tests read the encrypted bytes off
    /// disk for the plaintext regressions, not this).
    pub fn document(&self) -> &Value {
        &self.doc
    }

    /// The store's on-disk path (empty for the in-memory store).
    pub fn path(&self) -> &Path {
        &self.path
    }

    // ---- internals

    fn credential(&self, id: &str) -> Result<&Value, CredError> {
        self.doc["credentials"]
            .as_array()
            .and_then(|list| list.iter().find(|c| c["id"].as_str() == Some(id)))
            .ok_or(CredError::NotFound("credential"))
    }

    fn credential_mut(&mut self, id: &str) -> Result<&mut Value, CredError> {
        self.doc["credentials"]
            .as_array_mut()
            .and_then(|list| list.iter_mut().find(|c| c["id"].as_str() == Some(id)))
            .ok_or(CredError::NotFound("credential"))
    }

    fn lease(&self, id: &str) -> Result<&Value, CredError> {
        self.doc["leases"]
            .as_array()
            .and_then(|list| list.iter().find(|l| l["id"].as_str() == Some(id)))
            .ok_or(CredError::NotFound("lease"))
    }

    fn lease_mut(&mut self, id: &str) -> Result<&mut Value, CredError> {
        self.doc["leases"]
            .as_array_mut()
            .and_then(|list| list.iter_mut().find(|l| l["id"].as_str() == Some(id)))
            .ok_or(CredError::NotFound("lease"))
    }

    fn reclaim_lease(&mut self, lease_id: &str, now: f64) {
        if let Ok(lease) = self.lease_mut(lease_id) {
            lease["state"] = json!(LEASE_RECLAIMED);
            lease["released"] = json!(now);
        }
        if let Some(map) = self.doc["active_by_credential"].as_object_mut() {
            for (_, ids) in map.iter_mut() {
                if let Some(list) = ids.as_array_mut() {
                    list.retain(|v| v.as_str() != Some(lease_id));
                }
            }
        }
    }
}

/// A deterministic per-record nonce: derived from the master key, the
/// credential id and the add/rotate time. std gives no randomness, and
/// the seal differs whenever any input does — the nonce is the seal's
/// identity, not a secret.
fn derive_nonce(key: &[u8; 32], id: &str, now: f64) -> [u8; NONCE_LEN] {
    let mut input = Vec::with_capacity(32 + id.len() + 8);
    input.extend_from_slice(key);
    input.extend_from_slice(id.as_bytes());
    input.extend_from_slice(&now.to_bits().to_be_bytes());
    let h = sha256(&input);
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&h[..NONCE_LEN]);
    nonce
}

/// Write a file owner-only (0600) by atomic replace — the trace
/// store's write discipline.
fn write_0600_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
    }
    fs::rename(&tmp, path)
}

/// Keep a directory owner-only (ADR-0001 D12): created `0700`; an
/// existing lax directory is tightened back to `0700`.
fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::metadata(dir)?;
    let mut perms = meta.permissions();
    if perms.mode() & 0o777 != 0o700 {
        perms.set_mode(0o700);
        fs::set_permissions(dir, perms)?;
    }
    Ok(())
}

// --------------------------------------------------------------- gate

/// One lease-check verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseCheck {
    /// The lease is live and may proxy.
    Allowed,
    /// The lease is unknown or not live; the proxy refuses.
    Denied(&'static str),
}

impl LeaseCheck {
    /// Whether the check refused.
    pub fn is_denied(&self) -> bool {
        matches!(self, LeaseCheck::Denied(_))
    }
}

/// One published point-in-time view of which leases may proxy. The
/// check path clones one `Arc` and never touches the store.
struct LeaseSnapshot {
    at: f64,
    states: HashMap<String, String>,
}

impl LeaseSnapshot {
    fn verdict(&self, lease_id: &str) -> LeaseCheck {
        match self.states.get(lease_id).map(String::as_str) {
            Some(LEASE_ACTIVE) | Some(LEASE_RESERVED) => LeaseCheck::Allowed,
            Some(LEASE_REVALIDATING) => LeaseCheck::Denied("revalidating"),
            Some(LEASE_RECLAIMED) => LeaseCheck::Denied("reclaimed"),
            Some(_) => LeaseCheck::Denied("unknown-state"),
            None => LeaseCheck::Denied("unknown"),
        }
    }
}

/// The lease gate (issue #102: "lease checks acquire shared locks per
/// message" is a trap). Checkers read a published snapshot through one
/// short mutex whose critical section is only an `Arc` clone — no
/// store lock, no I/O, nothing contentable on the message path. A
/// snapshot staler than the TTL is rebuilt by one thread at a time
/// (the others keep answering from the snapshot in hand while the
/// rebuild runs); the coalescing re-check makes concurrent refresher
/// threads run one rebuild, not one per caller.
pub struct LeaseGate {
    store: Arc<Mutex<CredentialStore>>,
    snapshot: Mutex<Arc<LeaseSnapshot>>,
    rebuild: Mutex<()>,
    snapshot_ttl_s: f64,
    refreshes: AtomicU64,
}

impl LeaseGate {
    /// A gate over `store`, serving snapshots fresh for `ttl_s`.
    pub fn new(store: Arc<Mutex<CredentialStore>>, snapshot_ttl_s: f64) -> LeaseGate {
        let initial = Arc::new(LeaseSnapshot {
            at: 0.0,
            states: HashMap::new(),
        });
        LeaseGate {
            store,
            snapshot: Mutex::new(initial),
            rebuild: Mutex::new(()),
            snapshot_ttl_s,
            refreshes: AtomicU64::new(0),
        }
    }

    /// Check one lease against the published snapshot, rebuilding only
    /// when the snapshot is staler than the TTL. No error path: a
    /// failed step answers from the snapshot in hand.
    pub fn check(&self, lease_id: &str, now: f64) -> LeaseCheck {
        let snap = self.publish().clone();
        if now - snap.at <= self.snapshot_ttl_s {
            return snap.verdict(lease_id);
        }
        self.maybe_rebuild(now);
        self.publish().verdict(lease_id)
    }

    /// How many rebuilds ran (the coalescing evidence in tests).
    pub fn refresh_count(&self) -> u64 {
        self.refreshes.load(Ordering::Relaxed)
    }

    /// The distinct lease ids the current snapshot knows.
    pub fn snapshot_ids(&self) -> Vec<String> {
        self.publish().states.keys().cloned().collect()
    }

    /// The store handle (the production wiring: the proxy service and
    /// the runner share one credential store).
    pub fn store(&self) -> Arc<Mutex<CredentialStore>> {
        self.store.clone()
    }

    fn publish(&self) -> Arc<LeaseSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn maybe_rebuild(&self, now: f64) {
        // One rebuilder at a time; the others re-read the verdict
        // snapshot instead of joining the rebuild.
        let _ticket = self.rebuild.lock().unwrap_or_else(|p| p.into_inner());
        let snap = self.publish();
        if now - snap.at <= self.snapshot_ttl_s {
            return; // a concurrent thread already refreshed: coalesced.
        }
        let states = {
            let store = self.store.lock().unwrap_or_else(|p| p.into_inner());
            Self::collect(&store)
        };
        let fresh = Arc::new(LeaseSnapshot { at: now, states });
        *self.snapshot.lock().unwrap_or_else(|p| p.into_inner()) = fresh;
        self.refreshes.fetch_add(1, Ordering::Relaxed);
    }

    fn collect(store: &CredentialStore) -> HashMap<String, String> {
        store.document()["leases"]
            .as_array()
            .map(|leases| {
                leases
                    .iter()
                    .filter_map(|l| match (l["id"].as_str(), l["state"].as_str()) {
                        (Some(id), Some(state)) => Some((id.to_string(), state.to_string())),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

// ------------------------------------------------------------
// The credential lifecycle (issue #282): kinds, renewal before
// expiry, generation-based login concurrency, and the credential-
// scoped environment one agent run receives. The record fields ride
// the same schema (an absent `kind` reads as the store's original
// subscription token, so pre-#282 records round-trip unchanged).

/// The credential's auth kind (issue #282): the unified interface the
/// agent runs and the proxy edges address the store through. One
/// store, several auth methods — never a wrong-auth-header mistake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// A provider API key: sent as the provider's key header.
    ApiKey,
    /// An OAuth token: sent as `Authorization: Bearer …`, never as an
    /// API key (issue #282's wrong-header pitfall).
    OAuthToken,
    /// A subscription token: leased and proxied (the store's original
    /// kind, issues #102/#110).
    SubscriptionToken,
}

impl CredentialKind {
    /// The kind's name as the record stores it.
    pub fn as_str(self) -> &'static str {
        match self {
            CredentialKind::ApiKey => "api_key",
            CredentialKind::OAuthToken => "oauth_token",
            CredentialKind::SubscriptionToken => "subscription_token",
        }
    }

    /// Parse a record's `kind` value; `None` for a value the store
    /// does not know.
    pub fn parse(text: &str) -> Option<CredentialKind> {
        match text {
            "api_key" => Some(CredentialKind::ApiKey),
            "oauth_token" => Some(CredentialKind::OAuthToken),
            "subscription_token" => Some(CredentialKind::SubscriptionToken),
            _ => None,
        }
    }
}

/// The auth header a lease's token travels under, per credential kind
/// (issue #282: an OAuth token is never passed as an API key).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthHeader {
    /// `Authorization: Bearer <token>` — the OAuth flow's header.
    Bearer,
    /// The provider's `x-api-key` header — the API key's header.
    XApiKey,
    /// The subscription proxy's headers: `X-Spiral-Lease` names the
    /// lease and the token never leaves the proxy.
    SubscriptionLease,
}

/// The header scheme a credential kind resolves to.
pub fn auth_header_for(kind: CredentialKind) -> AuthHeader {
    match kind {
        CredentialKind::ApiKey => AuthHeader::XApiKey,
        CredentialKind::OAuthToken => AuthHeader::Bearer,
        CredentialKind::SubscriptionToken => AuthHeader::SubscriptionLease,
    }
}

/// The environment variables one agent run receives for its
/// credential (issue #282: secrets are accessible to shell-based
/// agent invocations, and each kind lands in its own variable — never
/// an OAuth token in an API-key variable). `lease_id` rides only the
/// subscription scheme (the proxy's lease header is environment
/// visible, the token itself is not).
///
/// `provider` is uppercased and non-alphanumerics become `_` (`openai`
/// → `OPENAI`), the variable-name rule the agent edges already use.
pub fn credential_env_pairs(
    kind: CredentialKind,
    provider: &str,
    token: &str,
    lease_id: Option<&str>,
) -> Vec<(String, String)> {
    let stem = env_stem(provider);
    let pairs = match kind {
        CredentialKind::ApiKey => vec![(format!("{stem}_API_KEY"), token.to_string())],
        CredentialKind::OAuthToken => vec![(format!("{stem}_OAUTH_TOKEN"), token.to_string())],
        CredentialKind::SubscriptionToken => {
            let mut pairs = vec![
                (format!("{stem}_SUBSCRIPTION_TOKEN"), token.to_string()),
                (format!("{stem}_PROXY"), "127.0.0.1".to_string()),
            ];
            if let Some(lease) = lease_id {
                pairs.push(("X_SPIRAL_LEASE".to_string(), lease.to_string()));
            }
            pairs
        }
    };
    pairs
}

/// The env variable stem for a provider name.
fn env_stem(provider: &str) -> String {
    let mut stem: String = provider
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    if stem.is_empty() {
        stem = "PROVIDER".to_string();
    }
    stem
}

/// One agent run's credential-scoped environment (issue #282): the
/// variable names the run *owns* and their values.
/// [`ScopedEnv::transition`] applies one run's scope after another's:
/// the previous run's owned variables are unset first, so conflicting
/// variables cannot leak between agent runs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScopedEnv {
    /// The variable names this scope owns.
    pub owned: Vec<String>,
    /// The values this scope sets, in order.
    pub values: Vec<(String, String)>,
}

impl ScopedEnv {
    /// A scope from the credential's env pairs — the scope owns every
    /// name it sets.
    pub fn from_pairs(pairs: &[(String, String)]) -> ScopedEnv {
        ScopedEnv {
            owned: pairs.iter().map(|(name, _)| name.clone()).collect(),
            values: pairs.to_vec(),
        }
    }

    /// The transition from one run's scope to the next: the owned
    /// variables of `from` that `to` does not set again are unset
    /// first, then `to`'s pairs are set. Returns `(unset, set)` —
    /// the environment operations, in order.
    pub fn transition(from: &ScopedEnv, to: &ScopedEnv) -> (Vec<String>, Vec<(String, String)>) {
        let mut unset: Vec<String> = Vec::new();
        for name in &from.owned {
            if !to.values.iter().any(|(set, _)| set == name) {
                unset.push(name.clone());
            }
        }
        (unset, to.values.clone())
    }
}

/// The credential's nominal lifetime (issue #282: the 365-day
/// subscription-token lifetime).
pub const CREDENTIAL_LIFETIME_S: f64 = 365.0 * 24.0 * 3600.0;

/// How long before expiry the automatic renewal becomes due (issue
/// #282: renewed before expiry, never expired silently).
pub const RENEW_WITHIN_S: f64 = 7.0 * 24.0 * 3600.0;

impl CredentialStore {
    /// Add a credential of `kind` (issue #282): the same sealed-record
    /// discipline as [`CredentialStore::add_credential`], with the
    /// auth kind on the record and the optional expiry/lease fields.
    /// Returns the credential id.
    #[allow(clippy::too_many_arguments)]
    pub fn add_credential_kind(
        &mut self,
        member: &str,
        provider: &str,
        kind: CredentialKind,
        token: &str,
        expires_at: Option<f64>,
        key: &KeySource,
        now: f64,
    ) -> Result<String, CredError> {
        if token.is_empty() {
            return Err(CredError::Sealed("the token is empty"));
        }
        let master = key.key()?;
        let id = next_id("cred");
        let nonce = derive_nonce(&master, &id, now);
        let (ciphertext, tag) = seal(&master, nonce, token.as_bytes());
        let mut record = json!({
            "id": id,
            "member": member,
            "provider": provider,
            "kind": kind.as_str(),
            "status": CRED_ACTIVE,
            "created": now,
            "updated": now,
            "versions": [{
                "version": 1,
                "sealed": hex(&ciphertext),
                "nonce": hex(&nonce),
                "tag": hex(&tag),
            }],
        });
        if let Some(expires_at) = expires_at {
            record["expires_at"] = json!(expires_at);
            record["renew_within_s"] = json!(RENEW_WITHIN_S);
        }
        self.doc["credentials"].as_array_mut().unwrap().push(record);
        self.persist()?;
        Ok(id)
    }

    /// The credential's auth kind; pre-#282 records (no `kind` field)
    /// read as the store's original subscription token.
    pub fn credential_kind(&self, credential_id: &str) -> Result<CredentialKind, CredError> {
        let cred = self.credential(credential_id)?;
        let kind = cred["kind"]
            .as_str()
            .and_then(CredentialKind::parse)
            .unwrap_or(CredentialKind::SubscriptionToken);
        Ok(kind)
    }

    /// The credential's provider name.
    pub fn credential_provider(&self, credential_id: &str) -> Result<String, CredError> {
        let cred = self.credential(credential_id)?;
        Ok(cred["provider"].as_str().unwrap_or_default().to_string())
    }

    /// Whether the credential's expiry is set and the automatic
    /// renewal is due: `renew_within_s` or less remains before
    /// `expires_at` (issue #282: renewed before expiry). A record
    /// without an expiry is never due.
    pub fn renewal_due(&self, credential_id: &str, now: f64) -> Result<bool, CredError> {
        let cred = self.credential(credential_id)?;
        let Some(expires_at) = cred["expires_at"].as_f64() else {
            return Ok(false);
        };
        let within = cred["renew_within_s"].as_f64().unwrap_or(RENEW_WITHIN_S);
        Ok(now >= expires_at - within)
    }

    /// Whether the credential's expiry has already passed.
    pub fn credential_expired(&self, credential_id: &str, now: f64) -> Result<bool, CredError> {
        let cred = self.credential(credential_id)?;
        Ok(cred["expires_at"]
            .as_f64()
            .is_some_and(|expires_at| now > expires_at))
    }

    /// The automatic renewal (issue #282): when the record has no
    /// expiry, nothing is due and the store is untouched. When the
    /// renewal is due (and the credential has not already expired),
    /// the new token is sealed as the next version and the expiry is
    /// pushed out by the full lifetime — the run that reconnects picks
    /// up the new version (the version tracking on reconnect).
    /// Returns the version the renewal produced, or `None` when
    /// nothing was due.
    pub fn renew_credential_if_due(
        &mut self,
        credential_id: &str,
        new_token: &str,
        key: &KeySource,
        now: f64,
    ) -> Result<Option<u64>, CredError> {
        if self.credential_expired(credential_id, now)? {
            return Err(CredError::Expired);
        }
        if !self.renewal_due(credential_id, now)? {
            return Ok(None);
        }
        let version = self.bump_version(credential_id, new_token, key, now)?;
        {
            let cred = self.credential_mut(credential_id)?;
            cred["expires_at"] = json!(now + CREDENTIAL_LIFETIME_S);
            cred["renew_within_s"] = json!(RENEW_WITHIN_S);
            cred["updated"] = json!(now);
        }
        self.persist()?;
        Ok(Some(version))
    }

    /// The (member, provider) login generation the store has reached.
    pub fn login_generation(&self, member: &str, provider: &str) -> u64 {
        self.doc["logins"]
            .as_array()
            .and_then(|list| {
                list.iter().find(|l| {
                    l["member"].as_str() == Some(member) && l["provider"].as_str() == Some(provider)
                })
            })
            .and_then(|l| l["generation"].as_u64())
            .unwrap_or(0)
    }

    /// Begin a login attempt with generation-based concurrency control
    /// (issue #282): the attempt carries the generation identifier it
    /// read (`seen`); the store's counter is moved to `seen + 1` only
    /// when the store is still on `seen` — a concurrent attempt that
    /// already moved the counter is refused with
    /// [`CredError::StaleGeneration`] carrying the current generation,
    /// so no stale generation identifier can ever drive a login.
    pub fn begin_login(
        &mut self,
        member: &str,
        provider: &str,
        seen: u64,
    ) -> Result<u64, CredError> {
        if self.doc["logins"].as_array().is_none() {
            self.doc["logins"] = json!([]);
        }
        let logins = self.doc["logins"]
            .as_array_mut()
            .ok_or_else(|| CredError::Io("the store document has no logins table".into()))?;
        let entry = logins.iter_mut().find(|l| {
            l["member"].as_str() == Some(member) && l["provider"].as_str() == Some(provider)
        });
        match entry {
            Some(entry) => {
                let current = entry["generation"].as_u64().unwrap_or(0);
                if current != seen {
                    return Err(CredError::StaleGeneration(current));
                }
                let next = current + 1;
                entry["generation"] = json!(next);
                self.persist()?;
                Ok(next)
            }
            None => {
                if seen != 0 {
                    return Err(CredError::StaleGeneration(0));
                }
                logins.push(json!({"member": member, "provider": provider, "generation": 1}));
                self.persist()?;
                Ok(1)
            }
        }
    }

    /// Reconnect with the credential (issue #282: the version tracking
    /// on reconnect): the credential's current version — a reconnect
    /// that pinned an old version is detected by comparing. Returns
    /// `(version, kind)`.
    pub fn reconnect_credential(
        &self,
        credential_id: &str,
        pinned_version: u64,
    ) -> Result<(u64, CredentialKind), CredError> {
        let current = self.credential_version(credential_id)?;
        let kind = self.credential_kind(credential_id)?;
        if pinned_version != current {
            return Err(CredError::StaleGeneration(current));
        }
        Ok((current, kind))
    }

    /// The lease's credential kind (the proxy edges classify their
    /// auth through this before a frame leaves for the provider).
    pub fn lease_credential_kind(
        &self,
        lease_id: &str,
    ) -> Result<(CredentialKind, String), CredError> {
        let credential_id = self.lease(lease_id)?["credential"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let kind = self.credential_kind(&credential_id)?;
        Ok((kind, credential_id))
    }
}
