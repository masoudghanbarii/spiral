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

use serde_json::json;
use spiral_core::owners::OwnerError;
use spiral_store::factory_files::{load_factory, load_skillset};
use std::path::{Path, PathBuf};

use crate::quality::enforce_quality_budget;
use crate::serve;

/// Run one factory verb; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("check") => check(&args[1..]),
        Some("export") => export(&args[1..]),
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
            // The skill and principle registries (issue #153): validated
            // with the definition they ship beside. Both directories are
            // optional; any parse, schema or registry problem fails the
            // check — one bad file loads nothing.
            if let Err(e) = load_skillset(Path::new(&root)) {
                errors.extend(e.errors);
            }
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
