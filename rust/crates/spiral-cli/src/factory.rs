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
use spiral_store::factory_files::load_factory;
use std::path::{Path, PathBuf};
use std::process::Command;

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
            // The build-environment half of the image-variant validation
            // (issue #341): every declared variant's required tools are
            // probed against the build environment — `tool --version`,
            // matched against the declared minimum. Deferred tools are
            // never probed here: they install on demand at runtime.
            errors.extend(build_environment_errors(&factory));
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

/// The build-environment errors of the factory's declared image variants
/// (issue #341): for each variant every required tool is probed —
/// `tool --version` — and the reported version checked against the
/// declared minimum. Every problem is collected, never first-fail: the
/// check answers in one report so an operator fixes every missing tool
/// in one pass. A factory without image variants never spawns anything,
/// so this check stays CI-safe on checkouts without the tools.
fn build_environment_errors(factory: &spiral_core::factory::Factory) -> Vec<String> {
    if factory.image_variants.is_empty() {
        return Vec::new();
    }
    let errors = spiral_core::image_variant::validate_build_environment(
        factory,
        |tool: &spiral_core::factory::RequiredTool| probe_tool(tool),
    )
    .err()
    .unwrap_or_default();
    errors
        .into_iter()
        .map(|error| {
            format!(
                "image variant {:?}: {}",
                error.variant_name,
                error
                    .tool_name
                    .map(|tool| format!("{tool:?}: {}", error.message))
                    .unwrap_or_else(|| error.message)
            )
        })
        .collect()
}

/// Probe one required tool: spawn `<tool> --version`, read the reported
/// version, and check it against the declared minimum. `Ok(())` when the
/// tool is present and meets its constraint; `Err` describing the problem
/// otherwise (missing tool, unparseable version, below the minimum).
/// The version parse is deliberately forgiving: the first run of digits
/// and dots in the output is the version (`git version 2.39.3 (Apple
/// Git-88)` → `2.39.3`), and a constraint-less tool only needs to exist.
fn probe_tool(tool: &spiral_core::factory::RequiredTool) -> Result<(), String> {
    let output = Command::new(&tool.name)
        .arg("--version")
        .output()
        .map_err(|e| format!("not found (cannot run: {e})"))?;
    if !output.status.success() {
        return Err(format!(
            "present but failed `--version` (exit {})",
            output
                .status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string())
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let version = first_version(&text).ok_or_else(|| {
        format!("present but no version found in its --version output ({})", text.trim())
    })?;
    match tool.min_version.as_deref() {
        Some(constraint) if !spiral_core::image_variant::meets_version_constraint(&version, constraint) => {
            Err(format!(
                "version {version} is below the minimum {constraint}"
            ))
        }
        _ => Ok(()),
    }
}

/// The first version-looking token of a `--version` output: a run of
/// digits and dots that contains at least one dot (`2.39.3`, `1.70`),
/// skipping leading text like `git version` or `node v`.
fn first_version(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_start_matches('v');
        if cleaned.contains('.')
            && cleaned
                .chars()
                .all(|c| c.is_ascii_digit() || c == '.')
        {
            return Some(cleaned.to_string());
        }
    }
    None
}
