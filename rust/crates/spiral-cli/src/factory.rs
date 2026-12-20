//! `spiral factory check` — validate the factory definition of a checkout
//! (ADR-0001 D9/D14, issue #15, F5): loads `factory/` under `--root`
//! (default: the current directory), and prints one JSON line —
//! `{"ok": true, "version": "…"}` with exit 0, or `{"ok": false,
//! "errors": [...]}` with every problem and exit 2. `scripts/ci.sh full`
//! runs this against the committed factory files. When the definition
//! carries a `[quality_budget]` (spiral #116), the check also enforces
//! it against the codebase: every metric above its limit joins the
//! errors and fails the step, so a PR that regresses a metric cannot
//! pass CI — the verification-pipeline gate.
//!
//! `spiral factory export` (issue #126) serialises the loaded definition
//! back to factory.toml text on stdout — the email-only round-trip an
//! export's consumers rely on (`parse(export(parse(text)))` equals the
//! first parse): a target's `owner` serialises as the email the factory
//! speaks, never an opaque account id, and an owner-less target carries
//! no owner line at all.
//!
//! `spiral factory diff` and `spiral factory merge` (issue #163) compare
//! the release's default configuration (the checkout's
//! `factory/factory.toml`) against the user's local configuration
//! (`$SPIRAL_HOME/local.toml`): `diff` classifies every dotted key as
//! added, removed or changed — the silent-misconfiguration visibility an
//! upgrade needs — and `merge` writes the local values on top of the
//! defaults, preserving every intentional customization. The pure
//! logic lives in [`crate::config_diff`].

use serde_json::{json, Value};
use spiral_core::owners::OwnerError;
use spiral_store::factory_files::load_factory;
use std::path::{Path, PathBuf};

use crate::config_diff::{self, DiffEntry};
use crate::quality::enforce_quality_budget;
use crate::serve;

/// Run one factory verb; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("check") => check(&args[1..]),
        Some("export") => export(&args[1..]),
        Some("diff") => diff(&args[1..]),
        Some("merge") => merge(&args[1..]),
        Some(other) => {
            eprintln!(
                "spiral: unrecognized subcommand: factory {other}\n\n{}",
                serve::USAGE
            );
            2
        }
        None => {
            eprintln!("spiral: expected `factory check`\n\n{}", serve::USAGE);
            2
        }
    }
}

/// One `factory check` over `--root <dir>` (default: the current
/// directory); prints the JSON verdict and returns its exit code.
fn check(flags: &[String]) -> i32 {
    let root = match check_root(flags) {
        Ok(root) => root,
        Err(code) => return code,
    };

    match load_factory(PathBuf::from(&root).as_path()) {
        Ok((factory, _, version)) => {
            let mut errors = match enforce_quality_budget(Path::new(&root), &factory) {
                Ok(Some(errors)) => errors,
                Ok(None) => Vec::new(),
                Err(e) => vec![e],
            };
            // The directory-dependent half of the owner validation
            // (issue #126): the load's `validate` has already checked
            // email shape; here each declared owner must also resolve
            // against the account directory — active membership, a
            // human account, a connected subscription — every failure
            // collected, never first-fail. A factory without owners
            // never touches the directory, so this check stays
            // CI-safe on checkouts whose home carries no accounts
            // (e.g. the runner's).
            errors.extend(resolution_errors(&factory));
            if errors.is_empty() {
                println!("{}", json!({ "ok": true, "version": version }));
                0
            } else {
                println!("{}", json!({ "ok": false, "errors": errors }));
                2
            }
        }
        Err(e) => {
            println!("{}", json!({ "ok": false, "errors": e.errors }));
            2
        }
    }
}

/// The factory definition serialised to factory.toml text on stdout
/// (issue #126): the round-trip an export's consumers rely on. Exit 0
/// with the TOML body, 2 when the definition does not load or cannot
/// be serialised (the error named, never a partial document).
fn export(flags: &[String]) -> i32 {
    let root = match check_root(flags) {
        Ok(root) => root,
        Err(code) => return code,
    };
    match load_factory(PathBuf::from(&root).as_path()) {
        Ok((factory, _, _)) => match factory.to_toml() {
            Ok(body) => {
                println!("{body}");
                0
            }
            Err(message) => {
                println!("{}", json!({ "ok": false, "errors": vec![message] }));
                2
            }
        },
        Err(e) => {
            println!("{}", json!({ "ok": false, "errors": e.errors }));
            2
        }
    }
}

/// `spiral factory diff`: the release defaults against the user's local
/// configuration (issue #163) as one JSON line — every dotted key
/// classified added (the local file carries it, the defaults do not),
/// removed (the defaults carry it, the local file does not) or changed
/// (both carry it, different values). Exit 0 when the two agree, 2 on
/// disagreement or a load error: the silent-misconfiguration visibility
/// an upgrade needs.
fn diff(flags: &[String]) -> i32 {
    let root = match check_root(flags) {
        Ok(root) => root,
        Err(code) => return code,
    };
    let defaults = match defaults_text(&root) {
        Ok(text) => text,
        Err(message) => return config_error(&message),
    };
    let local = match local_text() {
        Ok(Some(text)) => text,
        Ok(None) => String::new(),
        Err(message) => return config_error(&message),
    };
    let entries = match config_diff::diff_entries(&defaults, &local) {
        Ok(entries) => entries,
        Err(message) => return config_error(&message),
    };
    let summary = config_diff::DiffSummary::of(&entries);
    let ok = summary.clean;
    let diff: Vec<Value> = entries.iter().map(DiffEntry::to_json).collect();
    println!(
        "{}",
        json!({ "ok": ok, "summary": summary.to_json(), "diff": diff })
    );
    if ok {
        0
    } else {
        2
    }
}

/// `spiral factory merge`: the release defaults with the local
/// configuration's values on top (issue #163) — one JSON verdict line,
/// then the merged TOML document on stdout: every local value
/// preserved, every default the local file does not carry filled in,
/// nothing clobbered. Exit 0 when the merge completed, 2 on a load or
/// parse error.
fn merge(flags: &[String]) -> i32 {
    let root = match check_root(flags) {
        Ok(root) => root,
        Err(code) => return code,
    };
    let defaults = match defaults_text(&root) {
        Ok(text) => text,
        Err(message) => return config_error(&message),
    };
    let local = match local_text() {
        Ok(Some(text)) => text,
        Ok(None) => String::new(),
        Err(message) => return config_error(&message),
    };
    let merged = match config_diff::merge_defaults(&defaults, &local) {
        Ok(merged) => merged,
        Err(message) => return config_error(&message),
    };
    let added = match config_diff::added_defaults(&defaults, &local) {
        Ok(added) => added,
        Err(message) => return config_error(&message),
    };
    println!(
        "{}",
        json!({ "ok": true, "merged": true, "added_defaults": added })
    );
    print!("{merged}");
    0
}

/// The defaults text: `factory/factory.toml` of the checkout (the
/// release's default configuration, loaded and re-serialised through
/// the schema so both sides of the diff speak the same field names).
fn defaults_text(root: &str) -> Result<String, String> {
    let (factory, _, _) = load_factory(Path::new(root)).map_err(|e| e.errors.join("; "))?;
    factory
        .to_toml()
        .map_err(|e| format!("factory.toml could not be read: {e}"))
}

/// The user's local configuration text: `local.toml` under the spiral
/// home when it exists, empty when it does not (a fresh home simply has
/// nothing to diverge from). `Err` is only an unreadable file.
fn local_text() -> Result<Option<String>, String> {
    let path = spiral_store::trace::spiral_home().join("local.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read local.toml: {e}")),
    }
}

/// The one-line config error shape: `{"ok": false, "errors": [message]}`
/// and exit 2.
fn config_error(message: &str) -> i32 {
    println!("{}", json!({ "ok": false, "errors": vec![message] }));
    2
}

/// The `--root` extraction shared by the verbs.
fn check_root(flags: &[String]) -> Result<String, i32> {
    let mut root = String::from(".");
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--root" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => root = value.clone(),
                    None => {
                        eprintln!("spiral: --root requires a value");
                        return Err(2);
                    }
                }
            }
            other => match other.strip_prefix("--root=") {
                Some(value) => root = value.to_string(),
                None => {
                    eprintln!("spiral: unrecognized flag: {other}");
                    return Err(2);
                }
            },
        }
        i += 1;
    }
    Ok(root)
}

/// The owner resolution errors of the factory's declared owners
/// (issue #126), from the spiral home's account directory: one message
/// per unresolved target — `owner directory: target "repo" …` — every
/// target walked, none short-circuiting. A home whose directory cannot
/// read at all joins as one error too: fail-closed, the shape of
/// never silently accepting an owner the directory says nothing about.
fn resolution_errors(factory: &spiral_core::factory::Factory) -> Vec<String> {
    if !factory.target.iter().any(|target| target.owner.is_some()) {
        return Vec::new();
    }
    let directory = match spiral_store::owner_directory::OwnerDirectory::default_store() {
        Ok(directory) => directory,
        Err(e) => {
            return vec![format!(
                "owner directory: cannot open the account directory: {e}"
            )];
        }
    };
    let accounts = match directory.accounts() {
        Ok(accounts) => accounts,
        Err(e) => {
            return vec![format!(
                "owner directory: cannot read the account directory: {e}"
            )];
        }
    };
    let resolutions = match spiral_core::owners::AccountDirectory::build(accounts) {
        Ok(built) => built.resolve_targets(factory),
        Err(message) => {
            return vec![message];
        }
    };
    resolutions
        .failures
        .into_iter()
        .map(|(target, error)| render_resolution_error(&target, &error))
        .collect()
}

/// The one-line spelling of one unresolved owner (issue #126).
fn render_resolution_error(target: &str, error: &OwnerError) -> String {
    format!("owner directory: target {target:?} owner: {error}")
}
