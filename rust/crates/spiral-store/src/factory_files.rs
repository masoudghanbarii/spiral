//! spiral_store::factory_files — the file side of the factory definition
//! (ADR-0001 D9, issue #15, F5). Reads every regular file under
//! `factory/` of a repo checkout, parses `factory.toml` and
//! `invariants.toml` through `spiral_core::factory`, validates the pair,
//! and returns the factory version over all of those files. Files are
//! read, never written: the factory definition is owner data (D11).
//!
//! Pure logic lives in the core (ADR-0001 D2); this module only walks and
//! reads.

use spiral_core::factory::{factory_version, validate, Factory, Invariants};
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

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
/// and every [`validate`] problem — so one load reports all of them.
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
/// Invariants, factory version)`. Any missing file — `factory/` itself or
/// either TOML — is a [`LoadError`]; so is a file that does not parse.
pub fn load_factory(repo_root: &Path) -> Result<(Factory, Invariants, String), LoadError> {
    let factory_dir = repo_root.join(FACTORY_DIR);
    let files = read_factory_files(&factory_dir).map_err(LoadError::one)?;

    let mut errors = Vec::new();
    let factory_text = toml_of(&files, FACTORY_TOML, &mut errors);
    let invariants_text = toml_of(&files, INVARIANTS_TOML, &mut errors);
    let factory = factory_text.and_then(|text| match Factory::parse(&text) {
        Ok(factory) => Some(factory),
        Err(e) => {
            errors.push(e);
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
            Ok((factory, invariants, version))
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

/// Every regular file under `factory/`, recursively, as `(path relative to
/// `factory/` with `/` separators, content)` pairs, sorted by path.
/// Subdirectories are walked; anything that is not a regular file (a
/// directory, a broken symlink) is skipped. The factory directory must
/// exist, and every file must be readable — a file that cannot be read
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
/// `None` with a problem pushed — a missing TOML is reported, not fatal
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
