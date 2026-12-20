//! spiral_store::factory_specs — the durable half of the factory-spec
//! lifecycle (issue #299): the `factory_specs/` artifact of the store
//! home, holding one installed factory spec per file and the outcome
//! streams the lifecycle's operations append to.
//!
//! File layout under the store home (`$SPIRAL_HOME`):
//!
//! ```text
//! factory_specs/
//!   schema.json                 the artifact's schema declaration
//!   specs/<spec-id>.json        one FactorySpecRecord per installed spec,
//!                               written atomically (temp + rename)
//!   outcomes/<stream>.jsonl     one OutcomeEntry per line, append-only:
//!                               written with open-append, never rewritten,
//!                               and never removed by a spec delete — the
//!                               entries a deleted spec wrote stay
//!                               queryable under their original stream id
//!                               (issue #299's pitfall 4)
//! ```
//!
//! The store knows the records and the streams, nothing of preflight or
//! confirmation tokens: the pure rules live in
//! `spiral_core::factory_lifecycle` (ADR-0001 D2), the API half in
//! `spiral_cli::factory_spec`. The API half owns time: every store call
//! takes the timestamp as a parameter, never reading the clock here.
//!
//! The migration is out of this module's scope: the artifact is created
//! on first use and carries no cross-artifact references, so there is
//! nothing a down migration would leave behind.

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::io;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The artifact directory under the store home.
pub const DIR: &str = "factory_specs";
/// The schema declaration inside the artifact.
pub const SCHEMA_VERSION: u64 = 1;
const SPECS: &str = "specs";
const OUTCOMES: &str = "outcomes";
const SCHEMA_FILE: &str = "schema.json";

/// One installed factory spec record (issue #299 step 1): the unique
/// identifier, the version bumped by every applied change, the owned
/// resource references, the member-protection flag, both TOML texts and
/// the lifecycle timestamps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpecRecord {
    pub id: String,
    pub name: String,
    pub version: u64,
    pub member_protected: bool,
    pub owned_resources: Vec<String>,
    pub factory_toml: String,
    pub invariants_toml: String,
    pub installed_at: f64,
    pub updated_at: Option<f64>,
}

/// One append-only outcome entry (issue #299 step 7), tagged with the
/// spec id and the version that was current when the entry was written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutcomeEntry {
    /// The wall-clock timestamp the caller passed (the I/O layer never
    /// reads the clock).
    pub ts: f64,
    /// The lifecycle operation that produced the entry — `install`,
    /// `apply`, `delete`, `outcome`, ….
    pub op: String,
    /// The spec id the entry describes.
    pub spec_id: String,
    /// The spec version that was current at write time.
    pub spec_version: u64,
    /// The operation's structured detail (what changed, what was
    /// preserved), spelt in the endpoint vocabulary.
    pub detail: serde_json::Value,
}

/// A stream's read: the entries in file order, plus the lines that did
/// not parse (reported, never silently dropped).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct OutcomeRead {
    pub entries: Vec<OutcomeEntry>,
    pub parse_errors: Vec<String>,
    /// `false` when the stream file does not exist.
    pub present: bool,
}

/// Why a spec store call failed: I/O, a duplicate id or name, or an
/// unknown spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    pub kind: StoreErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreErrorKind {
    Io,
    Duplicate,
    NotFound,
    Invalid,
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for StoreError {}

impl StoreError {
    fn io(error: io::Error, what: &str) -> StoreError {
        StoreError {
            kind: StoreErrorKind::Io,
            message: format!("{what}: {error}"),
        }
    }

    fn duplicate(message: impl Into<String>) -> StoreError {
        StoreError {
            kind: StoreErrorKind::Duplicate,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> StoreError {
        StoreError {
            kind: StoreErrorKind::NotFound,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> StoreError {
        StoreError {
            kind: StoreErrorKind::Invalid,
            message: message.into(),
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> StoreError {
        StoreError::io(error, "factory_specs")
    }
}

/// One record's JSON bytes (issue #299): the serialise failure mapped
/// to the store's IO edge instead of a panic. These records' fields are
/// strings, integers and arrays, so `serde_json` cannot fail a write
/// here — the mapping keeps the store's API panic-free either way.
fn serialise<T: serde::Serialize>(value: &T, what: &str) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(value).map_err(|error| StoreError::io(io::Error::other(error), what))
}

/// Create `dir` (and its parents) as `0700` (ADR-0001 D12).
fn create_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Write one file atomically: the bytes land in a `0600` temporary
/// sibling, then rename over the target. A reader never sees a half
/// file; a crash leaves the previous contents untouched.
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

/// Whether the artifact is present (any installed spec created it).
pub fn present(store_home: &Path) -> bool {
    store_home.join(DIR).is_dir()
}

/// Ensure the artifact exists with its schema declaration (idempotent).
pub fn ensure_schema(store_home: &Path) -> io::Result<()> {
    let dir = store_home.join(DIR);
    if !dir.join(SCHEMA_FILE).exists() {
        write_0600_atomic(
            &dir.join(SCHEMA_FILE),
            json!({
                "artifact": DIR,
                "schema": SCHEMA_VERSION,
                "specs": "one spec record per file under specs/",
                "outcomes": "append-only JSONL per stream id under outcomes/",
            })
            .to_string()
            .as_bytes(),
        )?;
    }
    Ok(())
}

// ------------------------------------------------------------------ specs

/// The file of one spec record, keyed by the spec id.
fn spec_file(store_home: &Path, id: &str) -> PathBuf {
    store_home.join(DIR).join(SPECS).join(format!("{id}.json"))
}

/// Every installed spec record, sorted by id (a walk is reproducible).
pub fn list_specs(store_home: &Path) -> io::Result<Vec<SpecRecord>> {
    let dir = store_home.join(DIR).join(SPECS);
    let mut records = Vec::new();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(records),
        Err(error) => return Err(error),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => continue,
        };
        if let Ok(record) = serde_json::from_str::<SpecRecord>(&text) {
            records.push(record);
        }
    }
    records.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(records)
}

/// One spec record by id, `None` when it is not installed.
pub fn load_spec(store_home: &Path, id: &str) -> Result<Option<SpecRecord>, StoreError> {
    match fs::read_to_string(spec_file(store_home, id)) {
        Ok(text) => {
            let record: SpecRecord = serde_json::from_str(&text)
                .map_err(|e| StoreError::invalid(format!("spec {id:?}: {e}")))?;
            Ok(Some(record))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StoreError::io(error, &format!("spec {id:?}"))),
    }
}

/// Install one spec record (issue #299 step 3): refuses a duplicate id,
/// a duplicate factory name, and any id that is not the spec-id shape.
/// The registry (the specs directory) is scanned for the name, so the
/// name uniqueness holds across every installed spec. Time is a
/// parameter — the caller's clock stamps `installed_at`.
pub fn install_spec(
    store_home: &Path,
    record: SpecRecord,
    now: f64,
) -> Result<SpecRecord, StoreError> {
    if !spiral_core::factory_lifecycle::spec_id_is_valid(&record.id) {
        return Err(StoreError::invalid(format!(
            "spec id {:?} is not the spec-id shape (lowercase letters, digits and -)",
            record.id
        )));
    }
    let mut record = record;
    record.version = record.version.max(1);
    record.installed_at = now;
    record.updated_at = None;
    if load_spec(store_home, &record.id)?.is_some() {
        return Err(StoreError::duplicate(format!(
            "spec id {:?} is already installed",
            record.id
        )));
    }
    for other in list_specs(store_home)? {
        if other.name == record.name {
            return Err(StoreError::duplicate(format!(
                "factory name {:?} is already governed by spec {:?}",
                record.name, other.id
            )));
        }
        // A spec owns its record and its version-scoped streams.
        for resource in &other.owned_resources {
            if record.owned_resources.contains(resource) {
                return Err(StoreError::duplicate(format!(
                    "resource {resource:?} is already owned by spec {:?}",
                    other.id
                )));
            }
        }
    }
    write_0600_atomic(
        &spec_file(store_home, &record.id),
        &serialise(&record, &format!("spec {:?}", record.id))?,
    )
    .map_err(|error| StoreError::io(error, &format!("spec {:?}", record.id)))?;
    ensure_schema(store_home).map_err(|error| StoreError::io(error, "factory_specs schema"))?;
    Ok(record)
}

/// Persist the next version of one spec (issue #299 step 4, the apply
/// phase): refuses to overwrite a different version (the caller bumps
/// before saving), stamps `updated_at`.
pub fn save_spec(
    store_home: &Path,
    mut record: SpecRecord,
    now: f64,
) -> Result<SpecRecord, StoreError> {
    let expected_version = record.version;
    let stored = load_spec(store_home, &record.id)?;
    match &stored {
        None => {
            return Err(StoreError::not_found(format!(
                "spec {:?} is not installed",
                record.id
            )))
        }
        Some(stored) => {
            if stored.version > expected_version {
                return Err(StoreError::invalid(format!(
                    "spec {:?} is at version {}, refusing to overwrite with version {}",
                    record.id, stored.version, expected_version
                )));
            }
        }
    }
    record.updated_at = Some(now);
    write_0600_atomic(
        &spec_file(store_home, &record.id),
        &serialise(&record, &format!("spec {:?}", record.id))?,
    )
    .map_err(|error| StoreError::io(error, &format!("spec {:?}", record.id)))?;
    Ok(record)
}

/// Delete one spec (issue #299 step 5): only the spec's own record file
/// is removed — the automations, runs, spans and any other store
/// artifact that references the factory are untouched, and the outcome
/// streams are never removed. `Ok(false)` when the spec was not installed.
pub fn delete_spec(store_home: &Path, id: &str) -> Result<bool, StoreError> {
    match fs::remove_file(spec_file(store_home, id)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StoreError::io(error, &format!("spec {id:?}"))),
    }
}

// --------------------------------------------------------------- outcomes

/// The file of one outcome stream, keyed by the stream id.
fn stream_file(store_home: &Path, stream: &str) -> PathBuf {
    store_home
        .join(DIR)
        .join(OUTCOMES)
        .join(format!("{stream}.jsonl"))
}

/// Whether a stream id is the stream name shape (lowercase letters,
/// digits, `-` and `_`; no separators of the filesystem — so a caller
/// can never walk out of the outcomes directory).
pub fn outcome_stream_is_valid(stream: &str) -> bool {
    !stream.is_empty()
        && stream.len() <= 128
        && stream
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Append one entry to one stream (issue #299 step 7): a plain
/// open-append — the file is created on the first entry and never
/// rewritten, so a written entry is immutable and a later spec update
/// or delete cannot unwrite it. The stream id must be the stream shape.
pub fn append_outcome(
    store_home: &Path,
    stream: &str,
    entry: &OutcomeEntry,
) -> Result<(), StoreError> {
    if !outcome_stream_is_valid(stream) {
        return Err(StoreError::invalid(format!(
            "outcome stream {stream:?} is not the stream-name shape"
        )));
    }
    let path = stream_file(store_home, stream);
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("the stream path has no parent directory"))?;
    create_dir_0700(dir).map_err(|error| StoreError::io(error, "outcomes directory"))?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| StoreError::io(error, &format!("stream {stream:?}")))?;
    let mut entry_bytes = serialise(entry, "outcome entry")?;
    entry_bytes.push(b'\n');
    file.write_all(&entry_bytes)
        .map_err(|error| StoreError::io(error, &format!("stream {stream:?}")))?;
    file.sync_all().ok();
    ensure_schema(store_home).map_err(|error| StoreError::io(error, "factory_specs schema"))?;
    Ok(())
}

/// Read one stream's entries in write order (issue #299 step 7): one
/// file open, never a cross-stream scan; unparsable lines are reported,
/// never silently dropped.
pub fn read_outcomes(store_home: &Path, stream: &str) -> Result<OutcomeRead, StoreError> {
    if !outcome_stream_is_valid(stream) {
        return Err(StoreError::invalid(format!(
            "outcome stream {stream:?} is not the stream-name shape"
        )));
    }
    let text = match fs::read_to_string(stream_file(store_home, stream)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(OutcomeRead {
                entries: Vec::new(),
                parse_errors: Vec::new(),
                present: false,
            })
        }
        Err(error) => return Err(StoreError::io(error, &format!("stream {stream:?}"))),
    };
    let mut read = OutcomeRead {
        present: true,
        ..OutcomeRead::default()
    };
    for (index, line) in text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
    {
        match serde_json::from_str::<OutcomeEntry>(line) {
            Ok(entry) => read.entries.push(entry),
            Err(e) => read.parse_errors.push(format!("line {}: {e}", index + 1)),
        }
    }
    Ok(read)
}

/// Every outcome stream id with an entry count, sorted by id: the list
/// the deleted spec's history stays visible through (issue #299
/// pitfall 4).
pub fn list_streams(store_home: &Path) -> io::Result<Vec<(String, usize)>> {
    let dir = store_home.join(DIR).join(OUTCOMES);
    let mut streams = Vec::new();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(streams),
        Err(error) => return Err(error),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".jsonl"))
            .unwrap_or_default()
            .to_string();
        if name.is_empty() {
            continue;
        }
        let count = fs::read_to_string(&path)
            .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
            .unwrap_or(0);
        streams.push((name, count));
    }
    streams.sort();
    Ok(streams)
}
