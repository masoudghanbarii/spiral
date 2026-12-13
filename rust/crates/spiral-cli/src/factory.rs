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

use serde_json::json;
use spiral_store::factory_files::load_factory;
use std::path::{Path, PathBuf};

use crate::quality::enforce_quality_budget;
use crate::serve;

/// Run one factory check; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("check") => check(&args[1..]),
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
                        return 2;
                    }
                }
            }
            other => match other.strip_prefix("--root=") {
                Some(value) => root = value.to_string(),
                None => {
                    eprintln!("spiral: unrecognized flag: {other}");
                    return 2;
                }
            },
        }
        i += 1;
    }

    match load_factory(PathBuf::from(&root).as_path()) {
        Ok((factory, _, version)) => {
            let errors = match enforce_quality_budget(Path::new(&root), &factory) {
                Ok(Some(errors)) => errors,
                Ok(None) => Vec::new(),
                Err(e) => vec![e],
            };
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
