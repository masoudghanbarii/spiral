//! `spiral models plan` — the resolved dispatch plan of a factory's
//! model configuration (issue #254). The chain a run walks is not the
//! chain `factory.toml` declares but its resolution: portable refs,
//! priorities deduplicated, every entry stamped with the funding route
//! it dispatches through, an explicit selection standing alone. This
//! command prints that resolution as one JSON line — the operator's
//! read of what the fleet will dispatch — without touching any store:
//!
//!   {"ok": true, "explicit": null, "plan": [{"model":
//!    "ollama-cloud/glm-5.3-flash:cloud", "route": "subscription",
//!    "origin": "primary"}, ...]}
//!
//! `--model <text>` resolves as the explicit selection: the one
//! entry that stands, the chain not walked — a selection that
//! resolves to nothing is an error in the same line, never a silent
//! fallback. A definition that loads not, or a chain that does not
//! resolve, prints `{"ok": false, "errors": [...]}` and exits 2 (the
//! `factory check` shape), so tooling reads one shape everywhere.

use serde_json::{json, Value};
use spiral_store::factory_files::load_factory;
use std::path::Path;

/// Run one `models` verb; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("plan") => plan(&args[1..]),
        Some(other) => {
            eprintln!(
                "spiral: unrecognized subcommand: models {other}\n\n{}",
                crate::serve::USAGE
            );
            2
        }
        None => {
            eprintln!("spiral: expected `models plan`\n\n{}", crate::serve::USAGE);
            2
        }
    }
}

/// One `models plan` over `--root <dir>` (default: the current
/// directory) and the optional `--model <text>` explicit selection; a
/// flag problem exits 2 before any load.
fn plan(flags: &[String]) -> i32 {
    let mut root = String::from(".");
    let mut explicit: Option<String> = None;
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
            "--model" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => explicit = Some(value.clone()),
                    None => {
                        eprintln!("spiral: --model requires a value");
                        return 2;
                    }
                }
            }
            other => match other.strip_prefix("--root=") {
                Some(value) => root = value.to_string(),
                None => match other.strip_prefix("--model=") {
                    Some(value) => explicit = Some(value.to_string()),
                    None => {
                        eprintln!("spiral: unrecognized flag: {other}");
                        return 2;
                    }
                },
            },
        }
        i += 1;
    }
    plan_body(Path::new(&root), explicit.as_deref())
}

/// The real body, split for the tests: the resolved plan as one JSON
/// line, exit 0; a load or resolution problem as `{"ok": false,
/// "errors"}`, exit 2.
fn plan_body(root: &Path, explicit: Option<&str>) -> i32 {
    let json = |value: Value| println!("{value}");
    match load_factory(root) {
        Ok((factory, _, version)) => {
            let models = &factory.models;
            match spiral_core::model_fallback::plan(
                &models.chain,
                explicit,
                &models.routes,
                &models.aliases,
            ) {
                Ok(plan) => {
                    let entries: Vec<Value> = plan
                        .iter()
                        .map(|entry| {
                            json!({
                                "model": entry.model,
                                "route": entry.route.as_str(),
                                "origin": entry.origin.as_str(),
                            })
                        })
                        .collect();
                    json(json!({
                        "ok": true,
                        "version": version,
                        "explicit": explicit,
                        "plan": entries,
                    }));
                    0
                }
                Err(e) => {
                    json(json!({"ok": false, "errors": vec![e.to_string()]}));
                    2
                }
            }
        }
        Err(e) => {
            json(json!({"ok": false, "errors": e.errors}));
            2
        }
    }
}
