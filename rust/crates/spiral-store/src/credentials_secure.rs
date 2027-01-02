//! The sealed secure credential store (issue #296) - the issue's store
//! contract implemented over the credproxy seal primitives.
//!
//! Where the credproxy store (`crate::credentials`) seals provider
//! subscription tokens for leases, this store is the dashboard's own
//! credential index: every `x-spiral-key` entry of the legacy plaintext
//! registry, keyed by the SHA-256 digest of the presented key and
//! sealed at rest under a master key the caller holds. The key name
//! itself is never on disk (the index entry is its digest); the value
//! is the sealed JSON credential document.
//!
//! The store implements [`spiral_core::credential_session::CredentialStore`]
//! the pure contract of issue #296 - and answers it with the same
//! discipline the trace store uses: files under the spiral home, owner
//! permissions (`0700` directory, `0600` file, atomic replace), and JSON
//! documents with a schema version.
//!
//! Every sealed write and every delete bumps the document's generation
//! counter - the stale-process gate ([`CredentialStore::generation_current`]):
//! a caller holding an old generation re-reads before it trusts its
//! cached answer.
//!
//! Nonces are deterministic, exactly as the credproxy store's are (no
//! randomness source in std): the nonce of a seal derives from the
//! master key, the entry's key digest and the generation it lands on.
//! A generation moves on every write, so no two values of one entry
//! ever share a keystream.
//!
//! Legacy migration ([`migrate_legacy_registry`]): the pre-#296 registry
//! file holds every credential's key **in plaintext** - the acceptance
//! criterion "no plaintext credentials on disk after migration" is this
//! module's job. It reads the registry, seals each entry into this
//! store (bumping the generation), and deletes the plaintext file, then
//! reports what happened. A failure never leaves a partial migration
//! behind silently: every step is reported.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

use spiral_core::credential_session::{CredentialStore, CredentialStoreError};

use crate::credentials::{
    derive_nonce, ensure_dir_0700, hex as hex_lower, open_seal, seal, sha256, write_0600_atomic,
    KeySource, NONCE_LEN, TAG_LEN,
};

/// The secure store's default file name, under the credproxy directory
/// (the same owner-checked directory the credential store keeps).
pub const SECURE_CREDENTIALS_FILE: &str = "secure_credentials.json";
pub const LEGACY_REGISTRY_FILE: &str = "api_credentials.json";
const SCHEMA_VERSION: u64 = 1;

// --------------------------------------------------------------- store

/// A sealed secure credential store rooted at one spiral home. Open it
/// with [`SecureCredentialStore::new`] (no I/O happens until the first
/// call); the on-disk document lives at
/// `<home>/credproxy/`[`SECURE_CREDENTIALS_FILE`].
#[derive(Debug, Clone)]
pub struct SecureCredentialStore {
    path: PathBuf,
    key: KeySource,
}

impl SecureCredentialStore {
    /// A store over `<home>/credproxy/`[`SECURE_CREDENTIALS_FILE`],
    /// sealed under `key`. The key source is read (`key()`) on every
    /// seal or open - an env-held key stays env-held.
    pub fn new(home: &Path, key: KeySource) -> Self {
        Self {
            path: home.join("credproxy").join(SECURE_CREDENTIALS_FILE),
            key,
        }
    }

    /// A sealed store over the on-disk document shaped for tests and
    /// embedding: the document lives in [`MemorySealedStore`]'s guard,
    /// never a file.
    pub fn unbacked(key: KeySource) -> Self {
        Self {
            path: PathBuf::new(),
            key,
        }
    }

    /// The on-disk document, or a fresh empty one when the file does
    /// not exist yet.
    pub fn load_document(&self) -> Result<Value, CredentialStoreError> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| CredentialStoreError::Io(format!("{}: {e}", self.path.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(secure_document(0)),
            Err(e) => Err(CredentialStoreError::Io(format!(
                "{}: {e}",
                self.path.display()
            ))),
        }
    }

    /// Load the document from the store's backing without validating it
    /// (used by `reset`, which replaces a bad document and verifies its
    /// own write). All ordinary operations use `read_doc`.
    fn raw_doc(&self, guard: Option<&Mutex<Value>>) -> Result<Value, CredentialStoreError> {
        match guard {
            Some(mutex) => Ok(mutex.lock().expect("secure store document").clone()),
            None => self.load_document(),
        }
    }

    /// Load and validate the document from the store's backing. An
    /// invalid entry in the encrypted map, a non-object `credentials`
    /// map or a bad generation/schema stamp is rejected with an explicit
    /// error rather than accepted, skipped or defaulted to `0`
    /// (issue #6073).
    fn read_doc(&self, guard: Option<&Mutex<Value>>) -> Result<Value, CredentialStoreError> {
        let doc = self.raw_doc(guard)?;
        validate_document(&doc)?;
        Ok(doc)
    }

    /// The master key.
    fn master(&self) -> Result<[u8; 32], CredentialStoreError> {
        let master = self.key.key().map_err(|_| {
            CredentialStoreError::KeyUnavailable(
                "the sealed-store master key is not available".to_string(),
            )
        })?;
        Ok(master)
    }

    fn doc_path(&self) -> Option<&Path> {
        if self.path.as_os_str().is_empty() {
            None
        } else {
            Some(self.path.as_path())
        }
    }
}

/// The store document's shape: schema version, the generation counter,
/// and one sealed record per credential - key digest, hex nonce,
/// ciphertext and tag.
fn secure_document(generation: u64) -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "generation": generation,
        "credentials": {},
    })
}

/// The credential records of a document, ordered by their key digest
/// (deterministic iteration for lists and rewrites).
fn records_mut(
    doc: &mut Value,
) -> Result<&mut serde_json::Map<String, Value>, CredentialStoreError> {
    doc.as_object_mut()
        .ok_or_else(|| CredentialStoreError::Io("secure store document is not an object".into()))?
        .entry("credentials")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| {
            CredentialStoreError::Io("secure store credentials field is not an object".into())
        })
}

fn is_digest_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_hex_field(
    record: &Value,
    field: &str,
    expected_len: Option<usize>,
    digest: &str,
) -> Result<(), CredentialStoreError> {
    let text = record.get(field).and_then(Value::as_str).ok_or_else(|| {
        CredentialStoreError::Io(format!(
            "encrypted map entry {digest} is missing string field '{field}'"
        ))
    })?;
    if text.is_empty() && expected_len != Some(0) {
        return Err(CredentialStoreError::Io(format!(
            "encrypted map entry {digest} has an empty '{field}' field"
        )));
    }
    let decoded = unhex(text).ok_or_else(|| {
        CredentialStoreError::Io(format!(
            "encrypted map entry {digest} has non-hex '{field}'"
        ))
    })?;
    if let Some(len) = expected_len {
        if decoded.len() != len {
            return Err(CredentialStoreError::Io(format!(
                "encrypted map entry {digest} has wrong '{field}' length"
            )));
        }
    }
    Ok(())
}

/// Validate a sealed record inside the encrypted map (issue #6073): a
/// SHA-256 digest key and hex `n`/`c`/`t` fields of valid sizes, with
/// `t` and `n` sized to the seal primitives. Invalid entries are
/// rejected rather than accepted or silently ignored.
fn validate_record(key_digest: &str, record: &Value) -> Result<(), CredentialStoreError> {
    if !is_digest_key(key_digest) {
        return Err(CredentialStoreError::Io(
            "encrypted map key is not a lowercase sha256 digest".to_string(),
        ));
    }
    if !record.is_object() {
        return Err(CredentialStoreError::Io(format!(
            "encrypted map entry {key_digest} is not an object"
        )));
    }
    validate_hex_field(record, "n", Some(NONCE_LEN), key_digest)?;
    validate_hex_field(record, "c", None, key_digest)?;
    validate_hex_field(record, "t", Some(TAG_LEN), key_digest)?;
    Ok(())
}

/// Validate the whole encrypted credential map document (issue #6073).
/// Any malformed entry, non-object map, unknown schema or missing
/// generation is an explicit error; nothing defaults or passes through.
fn validate_document(doc: &Value) -> Result<(), CredentialStoreError> {
    let obj = doc.as_object().ok_or_else(|| {
        CredentialStoreError::Io("secure store document is not a JSON object".to_string())
    })?;
    if obj.get("schema_version").and_then(Value::as_u64) != Some(SCHEMA_VERSION) {
        return Err(CredentialStoreError::Io(
            "secure store schema_version is missing or unsupported".to_string(),
        ));
    }
    if obj.get("generation").and_then(Value::as_u64).is_none() {
        return Err(CredentialStoreError::Io(
            "secure store generation is missing or not an unsigned integer".to_string(),
        ));
    }
    let records = obj
        .get("credentials")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            CredentialStoreError::Io(
                "secure store credentials map is missing or not an object".into(),
            )
        })?;
    for (key_digest, record) in records {
        validate_record(key_digest, record)?;
    }
    Ok(())
}

/// Store the document: file-backed stores write under the shared
/// `0600`-atomic discipline, directory first; in-memory stores push
/// into the guard.
fn persist_doc(
    store: &SecureCredentialStore,
    guard: Option<&Mutex<Value>>,
    doc: &Value,
) -> Result<(), CredentialStoreError> {
    match (guard, store.doc_path()) {
        (Some(mutex), _) => {
            let mut held = mutex.lock().expect("secure store document");
            *held = doc.clone();
            Ok(())
        }
        (None, Some(path)) => {
            let dir = path.parent().unwrap_or(Path::new("."));
            ensure_dir_0700(dir)
                .and_then(|()| write_0600_atomic(path, doc.to_string().as_bytes()))
                .map_err(|e| CredentialStoreError::Io(format!("{}: {e}", path.display())))
        }
        (None, None) => Err(CredentialStoreError::Io(
            "the secure store has no backing".to_string(),
        )),
    }
}

impl CredentialStore for SecureCredentialStore {
    fn store(&mut self, key: &str, secret: &str) -> Result<(), CredentialStoreError> {
        self.store_at(key, secret, None)
    }

    fn retrieve(&self, key: &str) -> Result<Option<String>, CredentialStoreError> {
        self.retrieve_from(key, None)
    }

    fn delete(&mut self, key: &str) -> Result<bool, CredentialStoreError> {
        self.delete_at(key, None)
    }

    fn list_keys(&self) -> Result<Vec<String>, CredentialStoreError> {
        self.keys_from(None)
    }

    fn generation(&self) -> Result<u64, CredentialStoreError> {
        self.generation_of(None)
    }
}

impl SecureCredentialStore {
    /// The store variant the trait methods delegate to: the caller may
    /// hand the in-memory guard (tests) or hold none (file backing).
    fn store_at(
        &mut self,
        key: &str,
        secret: &str,
        guard: Option<&Mutex<Value>>,
    ) -> Result<(), CredentialStoreError> {
        if key.is_empty() || secret.is_empty() {
            return Err(CredentialStoreError::Io(
                "the key and the secret are both required".to_string(),
            ));
        }
        let master = self.master()?;
        let mut doc = self.read_doc(guard)?;
        let key_digest = hex_lower(&sha256(key.as_bytes()));
        let current = doc.get("generation").and_then(Value::as_u64).unwrap_or(0) + 1;
        // A generation movement for every write: the nonce identities
        // the seal (one generation per write - no keystream reuse, no
        // equality leaks past an identical rewrite), and callers
        // holding the previous generation re-read (issue #296).
        let nonce = derive_nonce(&master, &key_digest, current as f64);
        let (ciphertext, tag) = seal(&master, nonce, secret.as_bytes());
        let record = json!({
            "n": hex_lower(&nonce),
            "c": hex_lower(&ciphertext),
            "t": hex_lower(&tag),
        });
        records_mut(&mut doc)?.insert(key_digest, record);
        doc["generation"] = json!(current);
        persist_doc(self, guard, &doc)
    }

    fn retrieve_from(
        &self,
        key: &str,
        guard: Option<&Mutex<Value>>,
    ) -> Result<Option<String>, CredentialStoreError> {
        let master = self.master()?;
        let doc = self.read_doc(guard)?;
        let key_digest = hex_lower(&sha256(key.as_bytes()));
        let Some(record) = doc
            .get("credentials")
            .and_then(Value::as_object)
            .and_then(|records| records.get(&key_digest))
        else {
            return Ok(None);
        };
        let nonce_bytes = unhex(
            record
                .get("n")
                .and_then(Value::as_str)
                .ok_or_else(|| CredentialStoreError::Io("a record is missing its nonce".into()))?,
        );
        let ciphertext = unhex(record.get("c").and_then(Value::as_str).ok_or_else(|| {
            CredentialStoreError::Io("a record is missing its ciphertext".into())
        })?);
        let tag = unhex(
            record
                .get("t")
                .and_then(Value::as_str)
                .ok_or_else(|| CredentialStoreError::Io("a record is missing its tag".into()))?,
        );
        let (Some(nonce_bytes), Some(ciphertext), Some(tag)) = (nonce_bytes, ciphertext, tag)
        else {
            return Err(CredentialStoreError::Io(format!(
                "{}: a record is malformed",
                self.path.display()
            )));
        };
        if nonce_bytes.len() != NONCE_LEN || tag.len() != TAG_LEN {
            return Err(CredentialStoreError::Io(format!(
                "{}: a record is malformed",
                self.path.display()
            )));
        }
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&nonce_bytes);
        let mut tag_bytes = [0u8; TAG_LEN];
        tag_bytes.copy_from_slice(&tag);
        match open_seal(&master, nonce, &ciphertext, &tag_bytes) {
            Some(plaintext) => {
                Ok(Some(String::from_utf8(plaintext).map_err(|_| {
                    CredentialStoreError::Io("a record is not text".to_string())
                })?))
            }
            // The tag refused: a wrong master key or a corrupted entry.
            // The key's absence is distinguishable from a wrong key by
            // `master()`; reaching here means the store's key does not
            // open this record.
            None => Err(CredentialStoreError::KeyUnavailable(
                "the sealed record does not open under this key".to_string(),
            )),
        }
    }

    fn delete_at(
        &mut self,
        key: &str,
        guard: Option<&Mutex<Value>>,
    ) -> Result<bool, CredentialStoreError> {
        let mut doc = self.read_doc(guard)?;
        let key_digest = hex_lower(&sha256(key.as_bytes()));
        let removed = records_mut(&mut doc)?.remove(&key_digest).is_some();
        if removed {
            doc["generation"] =
                json!(doc.get("generation").and_then(Value::as_u64).unwrap_or(0) + 1);
            persist_doc(self, guard, &doc)?;
        }
        Ok(removed)
    }

    /// Explicit reset of the sealed map to a fresh empty document
    /// (issue #6073). Returns `Ok(())` only after the fresh document was
    /// persisted and read back equal and valid; any persistence or
    /// verification failure is an `Err`, never reported as success.
    pub fn reset(&self) -> Result<(), CredentialStoreError> {
        self.reset_at(None)
    }

    fn reset_at(&self, guard: Option<&Mutex<Value>>) -> Result<(), CredentialStoreError> {
        let raw = self.raw_doc(guard)?;
        let generation = raw
            .get("generation")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(1);
        let doc = secure_document(generation);
        persist_doc(self, guard, &doc)?;
        let back = self.raw_doc(guard)?;
        validate_document(&back)?;
        if back != doc {
            return Err(CredentialStoreError::Io(
                "secure store reset verification failed: persisted map differs".to_string(),
            ));
        }
        Ok(())
    }

    fn keys_from(&self, guard: Option<&Mutex<Value>>) -> Result<Vec<String>, CredentialStoreError> {
        let doc = self.read_doc(guard)?;
        Ok(doc
            .get("credentials")
            .and_then(Value::as_object)
            .map(|records| {
                let mut keys: Vec<String> = records.keys().cloned().collect();
                keys.sort();
                keys
            })
            .unwrap_or_default())
    }

    fn generation_of(&self, guard: Option<&Mutex<Value>>) -> Result<u64, CredentialStoreError> {
        Ok(self
            .read_doc(guard)?
            .get("generation")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }
}

/// The trait's in-memory oracle: the real seals, the same document
/// shape, no disk. The pure module's
/// [`spiral_core::credential_session::MemoryCredentialStore`] is its
/// semantic twin.
pub struct MemorySealedStore {
    store: SecureCredentialStore,
    doc: std::sync::Arc<Mutex<Value>>,
}

impl MemorySealedStore {
    pub fn new(key: KeySource) -> Self {
        Self {
            store: SecureCredentialStore::unbacked(key),
            doc: std::sync::Arc::new(Mutex::new(secure_document(0))),
        }
    }

    /// A snapshot of the backing document, for at-rest inspections.
    pub fn document(&self) -> Value {
        self.doc.lock().expect("secure store document").clone()
    }

    /// A store over a caller-supplied document (the wrong-key test
    /// runs one record through two keys' hands: the document moves,
    /// the key does not).
    pub fn from_document(key: KeySource, document: Value) -> Self {
        Self {
            store: SecureCredentialStore::unbacked(key),
            doc: std::sync::Arc::new(Mutex::new(document)),
        }
    }

    /// Reset the in-memory sealed map to an empty document with an
    /// explicit result (verified persisted, never silent success).
    pub fn reset(&mut self) -> Result<(), CredentialStoreError> {
        self.store.reset_at(Some(&self.doc))
    }
}

impl CredentialStore for MemorySealedStore {
    fn store(&mut self, key: &str, secret: &str) -> Result<(), CredentialStoreError> {
        self.store.store_at(key, secret, Some(&self.doc))
    }

    fn retrieve(&self, key: &str) -> Result<Option<String>, CredentialStoreError> {
        self.store.retrieve_from(key, Some(&self.doc))
    }

    fn delete(&mut self, key: &str) -> Result<bool, CredentialStoreError> {
        self.store.delete_at(key, Some(&self.doc))
    }

    fn list_keys(&self) -> Result<Vec<String>, CredentialStoreError> {
        self.store.keys_from(Some(&self.doc))
    }

    fn generation(&self) -> Result<u64, CredentialStoreError> {
        self.store.generation_of(Some(&self.doc))
    }
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

// ------------------------------------------- legacy plaintext migration

/// The legacy registry migration's report (issue #296).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyMigrationReport {
    /// The legacy file the migration ran against.
    pub source: PathBuf,
    /// Whether the legacy file existed at all (an absent file is a
    /// trivially complete migration).
    pub missing: bool,
    /// How many registry entries were sealed.
    pub sealed: usize,
    /// Entries that could not be sealed.
    pub failed: usize,
    /// Whether the plaintext file was deleted (the acceptance
    /// criterion's `no plaintext credentials on disk after migration`).
    pub deleted: bool,
    /// The generation the store landed on after sealing.
    pub generation: u64,
}

impl LegacyMigrationReport {
    /// Whether the migration left nothing plaintext behind and sealed
    /// everything it found.
    pub fn is_clean(&self) -> bool {
        (self.missing || self.deleted) && self.failed == 0
    }
}

/// Migrate the legacy plaintext registry (`api_credentials.json`, the
/// pre-#296 x-spiral-key registry in the spiral home) into the sealed
/// store, then delete the file (issue #296: "migrate legacy plaintext
/// credentials into secure storage").
///
/// Each entry's `key` moves out of the document before sealing: the
/// presented key names the entry (the store indexes entries by the
/// digest of the key, never the key itself), the sealed payload carries
/// the credential's id/scopes/resources. The store's document grows a
/// generation with every sealed entry.
///
/// Errors: an unreadable or malformed registry is an `Err` - the caller
/// keeps the file and the plaintext status quo rather than a half-read
/// migration; a missing file is `Ok` with `missing: true`.
pub fn migrate_legacy_registry(
    home: &Path,
    key: &KeySource,
    file_name: &str,
) -> Result<LegacyMigrationReport, String> {
    let source = home.join(file_name);
    let bytes = match std::fs::read(&source) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(LegacyMigrationReport {
                source,
                missing: true,
                sealed: 0,
                failed: 0,
                deleted: false,
                generation: 0,
            })
        }
        Err(e) => return Err(format!("{}: {e}", source.display())),
    };
    let document: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", source.display()))?;
    let Some(entries) = document.get("credentials").and_then(Value::as_array) else {
        return Err(format!("{}: no credentials array", source.display()));
    };
    let mut entries_out: Vec<(String, String)> = Vec::new();
    for entry in entries {
        let Some(key_value) = entry.get("key").and_then(Value::as_str) else {
            return Err(format!(
                "{}: a credential is missing its key",
                source.display()
            ));
        };
        if key_value.is_empty() {
            return Err(format!("{}: a credential's key is empty", source.display()));
        }
        // The payload drops the plaintext `key` field - the store
        // indexes the entry by the key digest; the key bytes never
        // reach the disk in any form.
        let mut payload = entry.clone();
        if let Some(object) = payload.as_object_mut() {
            object.remove("key");
        }
        entries_out.push((key_value.to_string(), payload.to_string()));
    }
    let mut store = SecureCredentialStore::new(home, key.clone());
    let mut generation = store
        .generation()
        .map_err(|e| format!("{}: {e}", source.display()))?;
    let mut sealed = 0usize;
    let mut failed = 0usize;
    for (entry_key, payload) in &entries_out {
        match store.store(entry_key, payload) {
            Ok(()) => {
                sealed += 1;
                generation = generation.max(
                    store
                        .generation()
                        .map_err(|e| format!("{}: {e}", source.display()))?,
                );
            }
            Err(_) => {
                failed += 1;
            }
        }
    }
    // Delete the plaintext file only when every entry sealed - a
    // partial seal keeps the file so the caller can retry; deleting on
    // a partial run would silently drop credentials from every reader.
    let deleted = if entries_out.is_empty() || failed == 0 {
        let removed = std::fs::remove_file(&source).map(|_| true).or_else(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                Ok(true)
            } else {
                Err(e)
            }
        });
        match removed {
            Ok(removed) => removed,
            Err(e) => {
                return Err(format!(
                    "{}: removing the plaintext file: {e}",
                    source.display()
                ))
            }
        }
    } else {
        false
    };
    Ok(LegacyMigrationReport {
        source,
        missing: false,
        sealed,
        failed,
        deleted,
        generation,
    })
}

/// A convenience alias the serve edge calls with the registry's fixed
/// name ([`LEGACY_REGISTRY_FILE`]).
pub fn migrate_legacy_api_credentials(
    home: &Path,
    key: &KeySource,
) -> Result<LegacyMigrationReport, String> {
    migrate_legacy_registry(home, key, LEGACY_REGISTRY_FILE)
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> KeySource {
        KeySource::Key([7u8; 32])
    }

    #[test]
    fn stores_seals_and_retrieves_round_trip() {
        let mut store = MemorySealedStore::new(key());
        store.store("alpha", "{\"id\":\"a\"}").expect("store");
        let back = store.retrieve("alpha").expect("retrieve").expect("value");
        assert_eq!(back, "{\"id\":\"a\"}");
        assert_eq!(store.retrieve("ghost"), Ok(None));
        // The generation moved once per sealed write.
        assert_eq!(store.generation(), Ok(1));
    }

    #[test]
    fn at_rest_the_document_holds_no_plaintext() {
        let store = MemorySealedStore::new(key());
        let mut store = store;
        store
            .store("alpha", "{\"id\":\"a\",\"scopes\":[\"read:runs\"]}")
            .expect("store");
        let doc = store.document();
        let text = doc.to_string();
        // Neither the value nor the key name survives in the clear.
        assert!(!text.contains("read:runs"), "plaintext leaked: {text}");
        assert!(!text.contains("alpha"), "key name leaked: {text}");
        // The record is the digest + hexed seal parts.
        let digest = hex_lower(&sha256(b"alpha"));
        assert!(doc.to_string().contains(&digest));
    }

    #[test]
    fn deletes_bump_the_generation_and_stale_holders_re_read() {
        let mut store = MemorySealedStore::new(key());
        store.store("a", "va").expect("store");
        let held = store.generation().expect("generation");
        assert!(!store.delete("ghost").expect("delete"));
        assert_eq!(store.generation(), Ok(held), "a miss is not a movement");
        assert!(store.delete("a").expect("delete"));
        assert_ne!(store.generation(), Ok(held), "a delete is a movement");
        assert_eq!(store.retrieve("a"), Ok(None));
    }

    #[test]
    fn wrong_key_cannot_open_the_sealed_records() {
        let mut store = MemorySealedStore::new(key());
        store.store("alpha", "secret-value").expect("store");
        let document = store.document();
        let other = MemorySealedStore::from_document(KeySource::Key([9u8; 32]), document);
        match other.retrieve("alpha") {
            Err(CredentialStoreError::KeyUnavailable(_)) => {}
            other => panic!("the wrong key must refuse, not reveal: {other:?}"),
        }
    }

    #[test]
    fn list_keys_returns_key_digests_not_key_names() {
        let mut store = MemorySealedStore::new(key());
        store.store("openai", "sk-1").expect("store");
        store.store("github", "gh-1").expect("store");
        let keys = store.list_keys().expect("list");
        assert_eq!(keys.len(), 2);
        for key in keys {
            assert!(!key.contains("openai") && !key.contains("github"));
            assert_eq!(key.len(), 64, "a sha256 hex digest, not a name");
        }
    }

    #[test]
    fn migration_seals_then_deletes_the_plaintext_file() {
        let home = tempfile_home();
        let registry = home.join(LEGACY_REGISTRY_FILE);
        std::fs::write(
            &registry,
            r#"{"credentials":[
                {"id":"ci","key":"sk-legacy-1","scopes":["read:runs"],"resources":[]},
                {"id":"deploy","key":"sk-legacy-2","scopes":["write:runs"],"resources":["runs"]}
            ]}"#,
        )
        .expect("registry");
        let report = migrate_legacy_api_credentials(&home, &key()).expect("migration");
        assert_eq!(report.sealed, 2);
        assert!(report.deleted);
        assert!(report.is_clean());
        assert!(!registry.exists(), "the plaintext file must be gone");
        // The sealed store resolves both keys, values equal to the
        // credential JSON minus the key field.
        let store = SecureCredentialStore::new(&home, key());
        let first = store.retrieve("sk-legacy-1").expect("retrieve").expect("a");
        assert!(first.contains("ci"));
        assert!(!first.contains("sk-legacy-1"), "no key in the value");
        let second = store.retrieve("sk-legacy-2").expect("retrieve").expect("b");
        assert!(second.contains("deploy"));
        assert!(store.retrieve("sk-unknown") == Ok(None));
    }

    #[test]
    fn migration_of_a_missing_file_is_a_clean_noop() {
        let home = tempfile_home();
        let report = migrate_legacy_api_credentials(&home, &key()).expect("migration");
        assert!(report.missing);
        assert!(report.is_clean());
    }

    #[test]
    fn a_failed_seal_keeps_the_plaintext_file() {
        let home = tempfile_home();
        let registry = home.join(LEGACY_REGISTRY_FILE);
        std::fs::write(
            &registry,
            r#"{"credentials":[{"id":"x","key":"k","scopes":[]}]}"#,
        )
        .expect("registry");
        // The wrong key opens nothing (the store lands empty): simulate
        // by making the store's writes fail with an empty key source.
        let empty = KeySource::Environment("SPIRAL_NO_SUCH_KEY_296".to_string());
        match migrate_legacy_api_credentials(&home, &empty) {
            Err(_) => {} // the key is unavailable in this environment
            Ok(report) => {
                // Some CI environments export the variable; a report
                // with a zero seal that deleted nothing is still safe.
                assert!(!report.deleted || report.sealed > 0);
            }
        }
        // The plaintext file survives every failed path.
        assert!(registry.exists());
    }

    fn tempfile_home() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "spiral-secure-test-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("home");
        dir
    }
}
