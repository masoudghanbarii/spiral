//! spiral_store::factory_files - the file side of the factory definition
//! (ADR-0001 D9, issue #15, F5). Reads every regular file under
//! `factory/` of a repo checkout, parses `factory.toml` and
//! `invariants.toml` through `spiral_core::factory`, validates the pair,
//! and returns the factory version over all of those files. The factory
//! definition is owner data (D11): ordinary loads only read it, and the
//! only write path is [`save_factory_file`] (issue #5987), which refuses
//! to overwrite an existing file when the store fails to load. Corrupt or
//! unreadable bytes can only be replaced after an explicit
//! [`recover_factory_file`] step archives them, followed by a separate
//! [`replace_recovered_factory_file`] call.

use crate::secrets::{AclBackend, SecretsDir};
use spiral_core::definition::{self, Imported};
use spiral_core::factory::{factory_version, validate, Factory, Invariants};
use spiral_core::secrets::SecretsHardening;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// The factory definition relative to the checkout root (ADR-0001 D9).
const FACTORY_DIR: &str = "factory";
/// The two files every factory must define, relative to `factory/`.
const FACTORY_TOML: &str = "factory.toml";
/// The verifier's prompt template, relative to `factory/` (issue #29):
/// rendered by [`spiral_exec::executor`] into the verifier prompt.
const VERIFIER_PROMPT: &str = "prompts/verifier.md";
/// The engine analysis's prompt template, relative to `factory/`
/// (issue #37): rendered by spiral-cli's `analyze` into the analysis
/// prompt.
const ANALYSIS_PROMPT: &str = "prompts/analysis.md";
const BUILDER_PROMPT: &str = "prompts/builder.md";
const INVARIANTS_TOML: &str = "invariants.toml";

/// Why `factory/` could not be loaded, classified so callers can branch
/// without parsing error strings (issue #5987). Only
/// [`LoadErrorKind::Missing`] permits treating a store as a fresh start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadErrorKind {
    /// `factory/` or a required TOML does not exist (and nothing present
    /// failed to read or parse).
    Missing,
    /// A file exists but cannot be read, or is zero-byte / empty.
    Unreadable,
    /// A file was read but its TOML / schema did not parse.
    Parse,
    /// Both files parsed but failed cross-file validation.
    Invalid,
}

impl LoadErrorKind {
    fn rank(self) -> u8 {
        match self {
            Self::Missing => 0,
            Self::Invalid => 1,
            Self::Parse => 2,
            Self::Unreadable => 3,
        }
    }

    /// Combine two problems into the store's overall classification:
    /// `Missing` only wins when nothing else went wrong.
    fn upgrade(&mut self, other: Self) {
        if other.rank() > self.rank() {
            *self = other;
        }
    }
}

/// Why `factory/` could not be loaded, with every problem found collected
/// (issue #15): a missing or unreadable file, a file that does not parse,
/// and every [`validate`] problem - so one load reports all of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadError {
    /// One human-readable problem per entry, ready for `{"ok": false,
    /// "errors": [...]}`.
    pub errors: Vec<String>,
    /// The load failure classification (issue #5987).
    pub kind: LoadErrorKind,
}

impl LoadError {
    /// Unknown single errors default to `Unreadable`, never `Missing`, so
    /// an unclassified failure never looks like a fresh start.
    fn one(error: impl Into<String>) -> LoadError {
        Self::new(LoadErrorKind::Unreadable, vec![error.into()])
    }

    pub fn new(kind: LoadErrorKind, errors: Vec<String>) -> LoadError {
        LoadError { errors, kind }
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.errors.join("; "))
    }
}

impl std::error::Error for LoadError {}

/// Read `factory/` under `repo_root` recursively (every regular file,
/// paths relative to `factory/` with `/` separators), parse the two TOML
/// files, validate them against each other and return `(Factory,
/// Invariants, factory version)`. Any missing file - `factory/` itself or
/// either TOML - is a [`LoadError`]; so is a file that does not parse.
pub fn load_factory(repo_root: &Path) -> Result<(Factory, Invariants, String), LoadError> {
    load_factory_with_hints(repo_root)
        .map(|loaded| (loaded.factory, loaded.invariants, loaded.version))
}

/// Startup secrets-hardening gate (issue #3154), run beside factory
/// definition validation when the daemon starts.
///
/// - Missing native ACL binding or a failed DACL rewrite returns `Err`
///   (`LoadError`), aborting daemon startup before any secret is written.
/// - A volume without ACL support (FAT/exFAT) is NOT reported as a hard
///   failure or as protected: it returns `Ok` with the distinct
///   [`spiral_core::secrets::HardeningState::WarningNoAcl`] state, and the
///   resulting [`SecretsDir`] refuses every secret write.
pub fn validate_secrets_startup(
    data_root: &Path,
    backend: Arc<dyn AclBackend>,
) -> Result<SecretsHardening, LoadError> {
    match SecretsDir::open_with(data_root, backend) {
        Ok(dir) => Ok(dir.state()),
        Err(e) => Err(LoadError::one(format!(
            "secrets directory hardening failed at startup; refusing to run daemon unprotected: {e}"
        ))),
    }
}

/// Daemon startup factory-definition load: validates `factory.toml` and
/// `invariants.toml` (targets, capability modes, budgets, frozen paths)
/// AND hardens the secrets directory before returning. A hardening
/// failure aborts startup with a clear [`LoadError`].
pub fn load_factory_for_daemon(
    repo_root: &Path,
    data_root: &Path,
    backend: Arc<dyn AclBackend>,
) -> Result<(LoadedFactory, SecretsHardening), LoadError> {
    let loaded = load_factory_with_hints(repo_root)?;
    let hardening = validate_secrets_startup(data_root, backend.clone())?;
    // Issue #470: every secret identifier a profile declares must exist
    // in the known secret store. Reject the definition at load time
    // rather than dispatching runs whose editor scope and runtime
    // credentials could diverge.
    if spiral_core::secret_scope::declares_secret_scopes(&loaded.factory) {
        let secrets = SecretsDir::open_with(data_root, backend).map_err(|e| LoadError {
            errors: vec![format!(
                "secret store unavailable to validate agent secret scopes: {e}"
            )],
            kind: LoadErrorKind::Invalid,
        })?;
        let known = secrets.list_secrets();
        spiral_core::secret_scope::validate_known_secrets(&loaded.factory, &known).map_err(
            |errors| LoadError {
                errors,
                kind: LoadErrorKind::Invalid,
            },
        )?;
    }
    Ok((loaded, hardening))
}

/// The loaded factory definition with the simplified-loader's migration
/// hints (issue #185): the same parse + validate [`load_factory`] runs,
/// plus the hints the import produced - the legacy renames
/// (`timeout_seconds` → `[agent] timeout`, `task_target` →
/// `[agent] run_context`), the credential-shaped keys it omitted - and
/// the import's rejection list among the errors when the load refused.
pub struct LoadedFactory {
    pub factory: Factory,
    pub invariants: Invariants,
    pub version: String,
    pub hints: Vec<String>,
}

/// The same load [`load_factory`] performs, keeping the migration hints
/// (issue #185). The parse goes through [`spiral_core::definition::import`]
/// the single legacy-tolerant definition loader: a definition still
/// carrying the renamed keys imports (one hint per rename), a removed
/// key rejects naming its replacement, and a modern definition loads
/// hint-free exactly as before.
pub fn load_factory_with_hints(repo_root: &Path) -> Result<LoadedFactory, LoadError> {
    let factory_dir = repo_root.join(FACTORY_DIR);
    let files = read_factory_files(&factory_dir)?;

    let mut errors = Vec::new();
    let mut kind = LoadErrorKind::Missing;
    let factory_text = toml_of(&files, FACTORY_TOML, &mut errors, &mut kind);
    let invariants_text = toml_of(&files, INVARIANTS_TOML, &mut errors, &mut kind);
    let mut hints: Vec<String> = Vec::new();
    let factory: Option<Factory> = factory_text.and_then(|text| match definition::import(&text) {
        Ok(Imported {
            factory,
            hints: imported,
        }) => {
            hints = imported;
            Some(factory)
        }
        Err(problems) => {
            kind.upgrade(LoadErrorKind::Parse);
            errors.extend(problems);
            None
        }
    });
    let invariants = invariants_text.and_then(|text| match Invariants::parse(&text) {
        Ok(invariants) => Some(invariants),
        Err(e) => {
            kind.upgrade(LoadErrorKind::Parse);
            errors.push(e);
            None
        }
    });

    // Validation runs only when both files parsed; the parse problems are
    // in `errors` already, and the caller sees everything together.
    if let (Some(factory), Some(invariants)) = (&factory, &invariants) {
        if let Err(validation) = validate(factory, invariants) {
            kind.upgrade(LoadErrorKind::Invalid);
            errors.extend(validation);
        }
    }

    match (factory, invariants) {
        (Some(factory), Some(invariants)) if errors.is_empty() => {
            let version = factory_version(&files);
            Ok(LoadedFactory {
                factory,
                invariants,
                version,
                hints,
            })
        }
        _ => Err(LoadError { errors, kind }),
    }
}

/// Read the verifier's prompt template, `factory/prompts/verifier.md`
/// under `repo_root` (issue #29). The caller decides what a missing or
/// unreadable template means; the factory loader itself does not require
/// the file.
pub fn load_verifier_prompt(repo_root: &Path) -> io::Result<String> {
    fs::read_to_string(repo_root.join(FACTORY_DIR).join(VERIFIER_PROMPT))
}

/// The engine analysis's prompt template (issue #37), the same shape
/// [`load_verifier_prompt`] reads the verifier's with.
pub fn load_analysis_prompt(repo_root: &Path) -> io::Result<String> {
    fs::read_to_string(repo_root.join(FACTORY_DIR).join(ANALYSIS_PROMPT))
}

/// The builder's prompt template (ADR-0001 Phase 5, issue #41), the
/// same shape [`load_verifier_prompt`] reads the verifier's with.
pub fn load_builder_prompt(repo_root: &Path) -> io::Result<String> {
    fs::read_to_string(repo_root.join(FACTORY_DIR).join(BUILDER_PROMPT))
}

/// The principle registry's directory, relative to `factory/` (issue
/// #153): one principle per file, one short paragraph each.
const PRINCIPLES_DIR: &str = "principles";
/// The skill registry's directory, relative to `factory/` (issue #153):
/// one skill definition per file.
const SKILLS_DIR: &str = "skills";

/// The skill and principle definitions one startup carries (issue #153):
/// the two registries loaded together, both optional (a factory without
/// the directories routes nothing) and never half-loaded - a registry
/// file that fails to parse or validate loads nothing.
pub fn load_skillset(repo_root: &Path) -> Result<spiral_core::skills::SkillSet, LoadError> {
    let principles = load_principles(repo_root);
    let skills = load_skills(repo_root);
    match (principles, skills) {
        (Ok(principles), Ok(skills)) => Ok(spiral_core::skills::SkillSet { skills, principles }),
        (left, right) => {
            let mut errors = Vec::new();
            let mut kind = LoadErrorKind::Missing;
            for result in [left.map(|_| ()), right.map(|_| ())] {
                if let Err(e) = result {
                    kind.upgrade(e.kind);
                    errors.extend(e.errors);
                }
            }
            Err(LoadError { errors, kind })
        }
    }
}

/// Every principle file (issue #153), `factory/principles/*.toml` under
/// `repo_root`, sorted by file name, each parsed and validated against
/// the schema - every problem collected, the registry loaded as a
/// whole or not at all. A missing directory is an empty registry (a
/// factory without principles injects none); a directory that carries
/// one bad file is a [`LoadError`] naming every bad file and every
/// registry-level problem.
pub fn load_principles(repo_root: &Path) -> Result<Vec<spiral_core::skills::Principle>, LoadError> {
    let texts = match registry_dir(repo_root, PRINCIPLES_DIR) {
        Ok(texts) => texts,
        Err(e) => return Err(LoadError::one(e)),
    };
    let mut principles = Vec::new();
    let mut errors = Vec::new();
    for (name, text) in texts {
        match spiral_core::skills::Principle::parse(&text) {
            Ok(principle) => principles.push(principle),
            Err(problem) => errors.push(format!("{PRINCIPLES_DIR}/{name}: {problem}")),
        }
    }
    errors.extend(spiral_core::skills::registry_errors(&[], &principles));
    if errors.is_empty() {
        Ok(principles)
    } else {
        Err(LoadError::new(LoadErrorKind::Parse, errors))
    }
}

/// Every skill file (issue #153), `factory/skills/*.toml` under
/// `repo_root`, the same shape [`load_principles`] loads the
/// principles' with.
pub fn load_skills(
    repo_root: &Path,
) -> Result<Vec<spiral_core::skills::SkillDefinition>, LoadError> {
    let texts = match registry_dir(repo_root, SKILLS_DIR) {
        Ok(texts) => texts,
        Err(e) => return Err(LoadError::one(e)),
    };
    let mut skills = Vec::new();
    let mut errors = Vec::new();
    for (name, text) in texts {
        match spiral_core::skills::SkillDefinition::parse(&text) {
            Ok(skill) => skills.push(skill),
            Err(problem) => errors.push(format!("{SKILLS_DIR}/{name}: {problem}")),
        }
    }
    errors.extend(spiral_core::skills::registry_errors(&skills, &[]));
    if errors.is_empty() {
        Ok(skills)
    } else {
        Err(LoadError::new(LoadErrorKind::Parse, errors))
    }
}

/// One registry directory's TOML files, `(file name, file text)` pairs
/// sorted by name. A missing directory is no files at all; every other
/// read failure is a problem.
fn registry_dir(repo_root: &Path, dir: &str) -> Result<Vec<(String, String)>, String> {
    let path = repo_root.join(FACTORY_DIR).join(dir);
    let entries = match fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{dir}/ reads not: {e}")),
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".toml") && entry.path().is_file() {
            names.push((name, entry.path()));
        }
    }
    names.sort_by(|left, right| left.0.cmp(&right.0));
    let mut texts = Vec::new();
    for (name, path) in names {
        let text = fs::read_to_string(&path).map_err(|e| format!("{dir}/{name} reads not: {e}"))?;
        texts.push((name, text));
    }
    Ok(texts)
}

/// Every regular file under `factory/`, recursively, as `(path relative to
/// `factory/` with `/` separators, content)` pairs, sorted by path.
/// Subdirectories are walked; anything that is not a regular file (a
/// directory, a broken symlink) is skipped. The factory directory must
/// exist, and every file must be readable - a file that cannot be read
/// cannot take part in the version or the hash input.
fn read_factory_files(factory_dir: &Path) -> Result<Vec<(String, String)>, LoadError> {
    let mut files = Vec::new();
    walk(factory_dir, factory_dir, &mut files).map_err(|e| match e {
        WalkError::Missing => LoadError::new(
            LoadErrorKind::Missing,
            vec![
                "factory/ is missing under this checkout (no factory definition here)".to_string(),
            ],
        ),
        WalkError::Read(rel, source) => LoadError::new(
            LoadErrorKind::Unreadable,
            vec![format!("could not read factory/{rel}: {source}")],
        ),
    })?;
    files.sort();
    Ok(files)
}

enum WalkError {
    Missing,
    /// The relative path of the unreadable entry, and the error.
    Read(String, io::Error),
}

/// The text of `name` (relative to `factory/`) from the loaded files, or
/// `None` with a problem pushed - a missing TOML is reported, not fatal
/// here, so every problem is collected before the error returns.
fn toml_of(
    files: &[(String, String)],
    name: &str,
    errors: &mut Vec<String>,
    kind: &mut LoadErrorKind,
) -> Option<String> {
    match files.iter().find(|(path, _)| path == name) {
        Some((_, content)) if content.trim().is_empty() => {
            // A zero-byte / whitespace-only store file is corrupt owner data,
            // never an empty fresh store (issue #5987).
            kind.upgrade(LoadErrorKind::Unreadable);
            errors.push(format!(
                "{FACTORY_DIR}/{name} is empty (zero-byte store file is not a fresh store)"
            ));
            None
        }
        Some((_, content)) => Some(content.clone()),
        None => {
            errors.push(format!(
                "{FACTORY_DIR}/{name} is missing (every factory defines both)"
            ));
            None
        }
    }
}

/// Walk `dir`, collecting `(path relative to `base`)`, content` pairs.
fn walk(dir: &Path, base: &Path, files: &mut Vec<(String, String)>) -> Result<(), WalkError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(WalkError::Missing),
        Err(e) => {
            return Err(WalkError::Read(rel_path(dir, base), e));
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // `fs::metadata` follows symlinks: a linked file is a regular file
        // of this factory; a broken link or a directory is not.
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) => return Err(WalkError::Read(rel_path(&path, base), e)),
        };
        if metadata.is_dir() {
            walk(&path, base, files)?;
        } else if metadata.is_file() {
            let rel = rel_path(&path, base);
            let content = match fs::read_to_string(&path) {
                Ok(content) => content,
                Err(e) => return Err(WalkError::Read(rel, e)),
            };
            files.push((rel, content));
        }
    }
    Ok(())
}

/// The path of `path` relative to `base`, with `/` separators.
fn rel_path(path: &Path, base: &Path) -> String {
    let rel = path
        .strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    rel
}

// ---------------------------------------------------------------------
// Guarded writes (issue #5987)
// ---------------------------------------------------------------------

static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// One of the two factory definition store files that writers may save
/// through [`save_factory_file`]. Prompts and registries are not targets
/// of this entry point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactoryStoreFile {
    FactoryToml,
    InvariantsToml,
}

impl FactoryStoreFile {
    /// File name inside `factory/` (`factory.toml` or `invariants.toml`).
    pub fn file_name(self) -> &'static str {
        match self {
            Self::FactoryToml => FACTORY_TOML,
            Self::InvariantsToml => INVARIANTS_TOML,
        }
    }

    /// Path relative to the checkout root.
    pub fn relative_path(self) -> String {
        format!("{FACTORY_DIR}/{}", self.file_name())
    }

    fn active_path(self, repo_root: &Path) -> PathBuf {
        repo_root.join(FACTORY_DIR).join(self.file_name())
    }
}

/// An error from a guarded store save, recovery or replacement.
#[derive(Debug)]
pub enum SaveError {
    /// The write was refused; carries the original [`LoadError`] (with
    /// its [`LoadErrorKind`]) and wrote no bytes to the active path.
    Load(LoadError),
    /// An I/O error while archiving or writing. Writes are atomic
    /// (temp file + rename in the target directory), so a failure never
    /// leaves a partially written active file.
    Io { path: PathBuf, source: io::Error },
}

impl SaveError {
    /// The original [`LoadError`] when the refusal came from load
    /// classification, `None` for archive/write I/O errors.
    pub fn load_error(&self) -> Option<&LoadError> {
        match self {
            Self::Load(e) => Some(e),
            Self::Io { .. } => None,
        }
    }
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(e) => write!(f, "store save refused: {e}"),
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for SaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Load(e) => Some(e),
            Self::Io { source, .. } => Some(source),
        }
    }
}

impl From<LoadError> for SaveError {
    fn from(e: LoadError) -> Self {
        Self::Load(e)
    }
}

/// The single store save entry point (issue #5987).
///
/// First attempts [`load_factory`] and branches on [`LoadErrorKind`]:
/// - A genuinely absent target file is the only fresh start: it is
///   created (with parent directories as needed) and the save succeeds.
/// - An existing target is written only when the store loads cleanly.
///   An unreadable, zero-byte or parse-failed target returns the original
///   [`LoadError`] with no bytes written to the active path.
pub fn save_factory_file(
    repo_root: &Path,
    file: FactoryStoreFile,
    content: &str,
) -> Result<(), SaveError> {
    let active = file.active_path(repo_root);
    let loaded = load_factory(repo_root);
    match fs::read(&active) {
        Ok(existing) => {
            if existing.iter().all(|b| b.is_ascii_whitespace()) {
                let err = match &loaded {
                    Err(e) if e.kind != LoadErrorKind::Missing => e.clone(),
                    _ => LoadError::new(
                        LoadErrorKind::Unreadable,
                        vec![format!(
                            "{} is empty (zero-byte store file is not a fresh store)",
                            file.relative_path()
                        )],
                    ),
                };
                return Err(SaveError::Load(err));
            }
            match loaded {
                Ok(_) => write_atomic(&active, content.as_bytes()),
                Err(e) => Err(SaveError::Load(e)),
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A dangling symlink also fails `fs::read` with NotFound, but
            // occupies the active path: only `symlink_metadata` NotFound is
            // genuinely absent.
            match fs::symlink_metadata(&active) {
                Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound => {
                    write_atomic(&active, content.as_bytes())
                }
                _ => Err(SaveError::Load(refusal_load_error(&loaded, file, &e))),
            }
        }
        Err(e) => Err(SaveError::Load(refusal_load_error(&loaded, file, &e))),
    }
}

/// Build the refusal [`LoadError`] for an active file that exists (or
/// cannot be confirmed absent) but could not be read as a store file.
/// Preserves the original `LoadError` whenever it is not a `Missing`
/// classification caused only by *other* absent files.
fn refusal_load_error(
    loaded: &Result<(Factory, Invariants, String), LoadError>,
    file: FactoryStoreFile,
    io_err: &io::Error,
) -> LoadError {
    match loaded {
        Err(e) if e.kind != LoadErrorKind::Missing => e.clone(),
        _ => LoadError::new(
            LoadErrorKind::Unreadable,
            vec![format!("could not read {}: {io_err}", file.relative_path())],
        ),
    }
}

/// Proof that [`recover_factory_file`] archived an active store file's
/// bytes. Fields are private so a replacement cannot be attempted
/// without recovery having returned.
#[derive(Debug, Clone)]
pub struct RecoveryHandle {
    active_path: PathBuf,
    archive_path: PathBuf,
    archived_bytes: Vec<u8>,
}

impl RecoveryHandle {
    /// The timestamped archive path holding the pre-recovery bytes.
    pub fn archive_path(&self) -> &Path {
        &self.archive_path
    }

    /// The active store path, which recovery leaves untouched.
    pub fn active_path(&self) -> &Path {
        &self.active_path
    }
}

/// Explicit recovery step (issue #5987): copy the active file's current
/// bytes to a timestamped archive under `.spiral/factory-recovery/` and
/// return a [`RecoveryHandle`] for them.
///
/// This operation never modifies the active path and never writes a
/// replacement. The archive lives outside `factory/` so archived corrupt
/// files never alter `factory_version` or get walked as definitions.
pub fn recover_factory_file(
    repo_root: &Path,
    file: FactoryStoreFile,
) -> Result<RecoveryHandle, SaveError> {
    let active_path = file.active_path(repo_root);
    let archived_bytes = fs::read(&active_path).map_err(|source| SaveError::Io {
        path: active_path.clone(),
        source,
    })?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let archive_path = repo_root
        .join(".spiral")
        .join("factory-recovery")
        .join(format!("{millis:013}-{seq:04}-{}", file.file_name()));
    write_atomic(&archive_path, &archived_bytes)?;
    Ok(RecoveryHandle {
        active_path,
        archive_path,
        archived_bytes,
    })
}

/// Replacement write, a separate call after [`recover_factory_file`]
/// (issue #5987). Requires the `RecoveryHandle` recovery returned and
/// refuses without writing when:
/// - the archive is missing or altered,
/// - the active path is still unreadable as bytes (I/O error), or
/// - the active bytes changed since they were archived.
///
/// Archiving alone never calls this; callers decide when to write the
/// replacement content.
pub fn replace_recovered_factory_file(
    handle: &RecoveryHandle,
    content: &str,
) -> Result<(), SaveError> {
    let archived_on_disk = fs::read(&handle.archive_path).map_err(|source| SaveError::Io {
        path: handle.archive_path.clone(),
        source,
    })?;
    if archived_on_disk != handle.archived_bytes {
        return Err(SaveError::Load(LoadError::new(
            LoadErrorKind::Unreadable,
            vec![format!(
                "recovery archive {} does not match the archived bytes; refusing to replace active store",
                handle.archive_path.display()
            )],
        )));
    }
    let current = match fs::read(&handle.active_path) {
        Ok(current) => current,
        Err(source) => {
            return Err(SaveError::Load(LoadError::new(
                LoadErrorKind::Unreadable,
                vec![format!(
                    "active store {} is still unreadable after recovery: {source}",
                    handle.active_path.display()
                )],
            )));
        }
    };
    if current != handle.archived_bytes {
        return Err(SaveError::Load(LoadError::new(
            LoadErrorKind::Unreadable,
            vec![format!(
                "active store {} changed since recovery; recover again before replacing",
                handle.active_path.display()
            )],
        )));
    }
    write_atomic(&handle.active_path, content.as_bytes())
}

/// Atomic file write shared by save, archive and replacement: write a
/// sibling temp file, then rename it over `path` so an interrupted write
/// never leaves partial bytes at an active store path.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SaveError> {
    let parent = path.parent().ok_or_else(|| SaveError::Io {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory"),
    })?;
    fs::create_dir_all(parent).map_err(|source| SaveError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "store".to_string());
    let tmp = parent.join(format!(".{name}.tmp-{}-{seq}", std::process::id()));
    if let Err(source) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(SaveError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(SaveError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}
