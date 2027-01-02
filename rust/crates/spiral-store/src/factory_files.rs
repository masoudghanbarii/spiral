//! spiral_store::factory_files - the file side of the factory definition
//! (ADR-0001 D9, issue #15, F5). Reads every regular file under
//! `factory/` of a repo checkout, parses `factory.toml` and
//! `invariants.toml` through `spiral_core::factory`, validates the pair,
//! and returns the factory version over all of those files. Files are
//! read, never written: the factory definition is owner data (D11).
//!
//! Pure logic lives in the core (ADR-0001 D2); this module only walks and
//! reads.

use crate::secrets::{AclBackend, SecretsDir};
use spiral_core::definition::{self, Imported};
use spiral_core::factory::{factory_version, validate, Factory, Invariants};
use spiral_core::secrets::SecretsHardening;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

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

/// Why `factory/` could not be loaded, with every problem found collected
/// (issue #15): a missing or unreadable file, a file that does not parse,
/// and every [`validate`] problem - so one load reports all of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadError {
    /// One human-readable problem per entry, ready for `{"ok": false,
    /// "errors": [...]}`.
    pub errors: Vec<String>,
}

impl LoadError {
    fn one(error: impl Into<String>) -> LoadError {
        LoadError {
            errors: vec![error.into()],
        }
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
    let hardening = validate_secrets_startup(data_root, backend)?;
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
    let files = read_factory_files(&factory_dir).map_err(LoadError::one)?;

    let mut errors = Vec::new();
    let factory_text = toml_of(&files, FACTORY_TOML, &mut errors);
    let invariants_text = toml_of(&files, INVARIANTS_TOML, &mut errors);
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
            errors.extend(problems);
            None
        }
    });
    let invariants = invariants_text.and_then(|text| match Invariants::parse(&text) {
        Ok(invariants) => Some(invariants),
        Err(e) => {
            errors.push(e);
            None
        }
    });

    // Validation runs only when both files parsed; the parse problems are
    // in `errors` already, and the caller sees everything together.
    if let (Some(factory), Some(invariants)) = (&factory, &invariants) {
        if let Err(validation) = validate(factory, invariants) {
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
        _ => Err(LoadError { errors }),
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
            for result in [left.map(|_| ()), right.map(|_| ())] {
                if let Err(e) = result {
                    errors.extend(e.errors);
                }
            }
            Err(LoadError { errors })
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
        Err(LoadError { errors })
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
        Err(LoadError { errors })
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
fn read_factory_files(factory_dir: &Path) -> Result<Vec<(String, String)>, String> {
    let mut files = Vec::new();
    walk(factory_dir, factory_dir, &mut files).map_err(|e| match e {
        WalkError::Missing => {
            "factory/ is missing under this checkout (no factory definition here)".to_string()
        }
        WalkError::Read(rel, source) => format!("could not read factory/{rel}: {source}"),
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
fn toml_of(files: &[(String, String)], name: &str, errors: &mut Vec<String>) -> Option<String> {
    match files.iter().find(|(path, _)| path == name) {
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
