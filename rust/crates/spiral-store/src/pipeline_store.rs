//! spiral_store::pipeline — the durable half of the iterative pipeline
//! definitions (issue #206): one JSON document per definition under the
//! store home's `pipelines/` artifact.
//!
//! File layout under the store home (`$SPIRAL_HOME` / `~/.spiral`):
//!
//! ```text
//! pipelines/
//!   <name>.json   one PipelineDefinition, atomically written (0600)
//! ```
//!
//! The artifact is strictly opt-in, like every store artifact (ADR-0001
//! D12, the trigger store's precedent): nothing in the normal ingest
//! or run paths touches `pipelines/`; [`present`] is the one check a
//! caller makes before serving the feature, and a store that never had
//! the artifact returns none of its records.

use spiral_core::pipeline::{pipeline_errors, PipelineDefinition, PIPELINE_SCHEMA};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The artifact directory under the store home.
pub const DIR: &str = "pipelines";

/// The store errors of the pipeline artifact.
#[derive(Debug, Clone, PartialEq)]
pub enum PipelineStoreError {
    /// The definition is not valid ([`pipeline_errors`]' report).
    Invalid(Vec<String>),
    /// The name is not a safe file key (empty, a path escape, a
    /// separator).
    BadName(String),
    /// The document on disk is not a definition this reader speaks.
    Corrupt(String),
    /// The file read or write failed.
    Io(String),
}

impl std::fmt::Display for PipelineStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PipelineStoreError::Invalid(errors) => write!(f, "{}", errors.join("; ")),
            PipelineStoreError::BadName(name) => {
                write!(f, "pipeline name {name:?} is not a safe store key")
            }
            PipelineStoreError::Corrupt(reason) => write!(f, "pipeline store: {reason}"),
            PipelineStoreError::Io(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for PipelineStoreError {}

fn io_error(e: impl std::fmt::Display, what: &str) -> PipelineStoreError {
    PipelineStoreError::Io(format!("{what}: {e}"))
}

/// Whether the `pipelines/` artifact exists under `home` — the opt-in
/// check the control plane and CLI make before serving the feature,
/// mirroring the trigger store's.
pub fn present(home: &Path) -> bool {
    home.join(DIR).is_dir()
}

/// The definition's file path under the store home, or
/// [`PipelineStoreError::BadName`] for a name that could escape the
/// artifact's directory: it must be non-empty, free of path
/// separators and parent-directory references, and must not begin with
/// a dot (a hidden file).
fn definition_path(home: &Path, name: &str) -> Result<PathBuf, PipelineStoreError> {
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name == ".."
        || name.contains("..")
    {
        return Err(PipelineStoreError::BadName(name.to_string()));
    }
    Ok(home.join(DIR).join(format!("{name}.json")))
}

/// Read one definition; `Ok(None)` when it was never written.
pub fn load(home: &Path, name: &str) -> Result<Option<PipelineDefinition>, PipelineStoreError> {
    let path = definition_path(home, name)?;
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(e, "could not read the pipeline definition")),
    };
    let def: PipelineDefinition = serde_json::from_str(&raw)
        .map_err(|e| PipelineStoreError::Corrupt(format!("{}: {e}", path.display())))?;
    // The document's own schema stamp decides what this reader does;
    // a reader that does not speak the stamp refuses it.
    if def.schema != PIPELINE_SCHEMA {
        return Err(PipelineStoreError::Corrupt(format!(
            "{}: unknown schema {} (this reader speaks {PIPELINE_SCHEMA})",
            path.display(),
            def.schema
        )));
    }
    Ok(Some(def))
}

/// Every stored definition, ordered by name; a store without the
/// artifact is empty, an error never surfaces.
pub fn list(home: &Path) -> Vec<PipelineDefinition> {
    let dir = home.join(DIR);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "json" {
                return None;
            }
            path.file_stem()?.to_str().map(str::to_string)
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|name| load(home, &name).ok().flatten())
        .collect()
}

/// Store a definition, validated first: an invalid definition is
/// [`PipelineStoreError::Invalid`] with the whole
/// [`pipeline_errors`] report — the store never holds an invalid
/// document (the control plane surfaces the same report as its 400).
/// The write is atomic (temp + rename) and owner-only (0600; the
/// artifact names run actions and models, ADR-0001 D12).
pub fn upsert(home: &Path, def: &PipelineDefinition) -> Result<(), PipelineStoreError> {
    let errors = pipeline_errors(def);
    if !errors.is_empty() {
        return Err(PipelineStoreError::Invalid(errors));
    }
    upsert_unchecked(home, def)
}

/// [`PipelineStore::upsert`] without the validation — the caller has
/// validated. Kept for the tests that want byte-exact round trips.
pub fn upsert_unchecked(home: &Path, def: &PipelineDefinition) -> Result<(), PipelineStoreError> {
    let path = definition_path(home, &def.name)?;
    let dir = home.join(DIR);
    fs::create_dir_all(&dir)
        .map_err(|e| PipelineStoreError::Io(format!("could not create {}: {e}", dir.display())))?;
    enforce_dir_mode(&dir, 0o700).map_err(|e| io_error(e, "could not seal the pipeline store"))?;
    let body = serde_json::to_string_pretty(def)
        .map_err(|e| io_error(e, "could not serialise the pipeline definition"))?;
    write_atomic(&path, &body)
        .map_err(|e| PipelineStoreError::Io(format!("could not write {}: {e}", path.display())))?;
    Ok(())
}

/// Remove one definition; `Ok(false)` when it was never there.
pub fn delete(home: &Path, name: &str) -> Result<bool, PipelineStoreError> {
    let path = definition_path(home, name)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_error(e, "could not delete the pipeline definition")),
    }
}

/// Write a file owner-only (0600 on creation, ADR-0001 D12), never
/// through a world-readable instant.
fn write_private(path: &Path, body: &str) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| {
            io::Error::new(e.kind(), format!("could not write {}: {e}", path.display()))
        })?;
    file.write_all(body.as_bytes())?;
    Ok(())
}

/// Atomic replace: a fresh `0600` next to the target, then `rename`,
/// which readers see whole or not at all.
fn write_atomic(path: &Path, body: &str) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    write_private(&temp, body)?;
    if let Err(e) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(io::Error::new(
            e.kind(),
            format!("could not replace {}: {e}", path.display()),
        ));
    }
    Ok(())
}

/// Keep a directory owner-only (ADR-0001 D12): created `0700`; an
/// existing lax directory is tightened back.
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}
