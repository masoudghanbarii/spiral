//! `spiral ci` — the CI pipeline optimizer's CLI face (issue #118).
//!
//! `spiral ci plan --paths <p1,p2,…>` classifies a pull request's
//! changed file paths with the committed `[ci]` rules and prints one
//! JSON line — the classification, the selected and skipped CI jobs,
//! and whether the post-merge manifest validation is armed. This is the
//! step the daemon calls between opening the pull request and waiting
//! on CI ([`spiral_core::ci::plan`]); with `--item owner/repo#issue` and
//! `--record` the decision is appended to the trace store as the
//! `ci_classified` and `ci_jobs_selected` spans (issue #118 handoff 6),
//! under `[modes] optimize != "off"` — under `off` the plan is still
//! printed (it is pure) but no span is appended and the caller must not
//! dispatch from it.
//!
//! `spiral ci manifest --item owner/repo#issue` validates the checkout's
//! declared check identifiers against the files that exist (the
//! workspace members of `rust/Cargo.toml` plus every frozen path of the
//! factory definition), and prints one JSON line. It is the lightweight
//! post-merge verification of issue #118 handoff 5: exit 0 with
//! `{"ok": true, "unresolved": []}` when every identifier resolves, exit
//! 1 with the unresolved list otherwise; with `--record` the verdict is
//! appended as the `ci_postmerge_verified` / `ci_postmerge_failed`
//! span. Re-running appends nothing (the store drops the duplicate ids,
//! ADR-0001 D4).

use spiral_core::ci as optimizer;
use spiral_core::factory::{Factory, Mode};
use spiral_core::span::ItemRef;
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, AppendStatus, TraceStore};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::ingest::UNVERSIONED;
use crate::run;

/// The usage block for the two `spiral ci` subcommands.
pub const USAGE: &str = "usage: spiral ci plan --paths <p1,p2,...> [--item owner/repo#issue] [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nclassify a pull request's changed file paths with the committed [ci]\nrules and print one JSON line: {\"classification\", \"full_ci\",\n\"selected\", \"skipped\", \"post_merge_manifest_validation\",\n\"allowlist_hits\", \"mode\", \"spans_recorded\"}; with --item and --record\nthe ci_classified and ci_jobs_selected spans are appended to the trace\nstore (only under [modes] optimize != off)\n\nusage: spiral ci manifest [--item owner/repo#issue] [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nvalidate the tree's declared check identifiers (rust/Cargo.toml\nworkspace members and the factory definition's frozen paths) against\nthe files that exist; prints one JSON line: {\"ok\", \"declared\",\n\"unresolved\", \"mode\"} with exit 0/1, and with --item and --record\nappends the ci_postmerge_verified or ci_postmerge_failed span (only\nunder [modes] optimize != off)\n";

/// The `spiral ci` entry point; `args` is everything after `ci`.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("plan") => plan(&args[1..]),
        Some("manifest") => manifest(&args[1..]),
        _ => {
            eprintln!("spiral ci: expected 'plan' or 'manifest'\n\n{USAGE}");
            2
        }
    }
}

/// One parsed flag set: the paths, the optional item and run, the
/// record flag, the checkout root and the store home.
struct Flags {
    paths: Vec<String>,
    item: Option<ItemRef>,
    record: bool,
    run: Option<u64>,
    root: PathBuf,
    store: Option<PathBuf>,
}

/// Parse the flags the two subcommands share. An unrecognized flag (or a
/// missing value) prints and returns `None`.
fn flags_of(sub: &str, input: &[String]) -> Option<Flags> {
    let mut flags = Flags {
        paths: Vec::new(),
        item: None,
        record: false,
        run: None,
        root: PathBuf::from("."),
        store: None,
    };
    let mut i = 0;
    while i < input.len() {
        match input[i].as_str() {
            "--paths" | "--path" => {
                i += 1;
                match input.get(i) {
                    Some(paths) => flags.paths.extend(split_paths(paths)),
                    None => {
                        eprintln!("spiral: --paths requires a value");
                        return None;
                    }
                }
            }
            "--item" | "--item=" => {
                let value = next_value(input, &mut i, "--item")?;
                match ItemRef::parse(&value) {
                    Ok(item) => flags.item = Some(item),
                    Err(e) => {
                        eprintln!("spiral ci: {e}");
                        return None;
                    }
                }
            }
            "--record" => flags.record = true,
            "--root" => flags.root = PathBuf::from(next_value(input, &mut i, "--root")?),
            "--store" => {
                flags.store = Some(PathBuf::from(next_value(input, &mut i, "--store")?));
            }
            "--run" => {
                let value = next_value(input, &mut i, "--run")?;
                match value.parse::<u64>() {
                    Ok(run_id) => flags.run = Some(run_id),
                    Err(_) => {
                        eprintln!("spiral ci: --run must be a run id");
                        return None;
                    }
                }
            }
            other => match other
                .strip_prefix("--paths=")
                .or_else(|| other.strip_prefix("--path="))
            {
                Some(paths) => flags
                    .paths
                    .extend(split_paths(&PathBuf::from(paths).to_string_lossy())),
                None => match other.strip_prefix("--item=") {
                    Some(value) => match ItemRef::parse(value) {
                        Ok(item) => flags.item = Some(item),
                        Err(e) => {
                            eprintln!("spiral ci: {e}");
                            return None;
                        }
                    },
                    None => match other.strip_prefix("--root=") {
                        Some(value) => flags.root = PathBuf::from(value),
                        None => match other.strip_prefix("--store=") {
                            Some(value) => flags.store = Some(PathBuf::from(value)),
                            None => {
                                eprintln!("spiral ci: unrecognized flag: {other}");
                                return None;
                            }
                        },
                    },
                },
            },
        }
        i += 1;
    }
    let _ = sub;
    Some(flags)
}

/// Consume the value of a flag: `flags[i]` names the flag, `flags[i+1]`
/// is its value. Advances `i` to the value. When the value is missing
/// the caller prints and the run exits 2.
fn next_value(input: &[String], i: &mut usize, name: &str) -> Option<String> {
    match input.get(*i + 1) {
        Some(value) => {
            *i += 1;
            Some(value.clone())
        }
        None => {
            eprintln!("spiral: {name} requires a value");
            None
        }
    }
}

/// `--paths` takes a comma-separated list in one flag; empty entries are
/// dropped (`a,,b` is `a b`).
fn split_paths(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
        .collect()
}

/// The store to append to: `--store <dir>`, or the standard home.
fn store_of(store: Option<PathBuf>) -> Result<TraceStore, String> {
    TraceStore::open(store.unwrap_or_else(spiral_home))
        .map_err(|e| format!("could not open the trace store: {e}"))
}

/// Load the factory definition of a checkout; the problems go to stderr
/// (like `spiral factory check`) and the caller exits 2.
fn factory_of(root: &Path) -> Result<Factory, ()> {
    match load_factory(root) {
        Ok((factory, _, _)) => Ok(factory),
        Err(e) => {
            eprintln!("spiral ci: {}", e.errors.join("; "));
            Err(())
        }
    }
}

/// The factory version stamp for appended spans; "unversioned" with a
/// stderr warning when the checkout has no loadable definition, exactly
/// as `spiral ingest` stamps (issue #15, ADR-0001 D9).
fn version_stamped(root: &Path) -> String {
    match load_factory(root) {
        Ok((_, _, version)) => version,
        Err(e) => {
            eprintln!(
                "spiral ci: warning: factory files could not be loaded ({}); \
                 stamping spans as {UNVERSIONED:?}",
                e
            );
            UNVERSIONED.to_string()
        }
    }
}

/// `spiral ci plan` — classify + select, print, and (optionally) record.
fn plan(input: &[String]) -> i32 {
    let Some(flags) = flags_of("plan", input) else {
        return 2;
    };
    if flags.record && flags.item.is_none() {
        eprintln!("spiral ci: --record requires --item owner/repo#issue");
        return 2;
    }

    let factory = match factory_of(&flags.root) {
        Ok(factory) => factory,
        Err(()) => return 2,
    };
    let mode = factory.modes.optimize;
    let plan = optimizer::plan(&factory.ci, &flags.paths);

    let mut spans_recorded = 0;
    if flags.record && mode != Mode::Off {
        let store = match store_of(flags.store.clone()) {
            Ok(store) => store,
            Err(e) => {
                eprintln!("spiral ci: {e}");
                return 1;
            }
        };
        let ts = run::now_utc();
        for span in optimizer::decision_spans(
            flags.item.clone(),
            flags.run,
            &ts,
            &version_stamped(&flags.root),
            &factory.ci,
            &flags.paths,
        ) {
            match store.append(&span) {
                // A duplicate is the idempotency guarantee, not a failure
                // (ADR-0001 D4): the span is already in the store.
                Ok(AppendStatus::Appended) => spans_recorded += 1,
                Ok(AppendStatus::Duplicate) => {}
                Err(e) => {
                    eprintln!("spiral ci: could not append a decision span: {e}");
                    return 1;
                }
            }
        }
    }

    println!(
        "{}",
        serde_json::json!({
            "classification": plan.classification.as_str(),
            "full_ci": plan.is_full_ci(),
            "selected": plan.selected.iter().map(|job| job.as_str()).collect::<Vec<_>>(),
            "skipped": plan.skipped.iter().map(|job| job.as_str()).collect::<Vec<_>>(),
            "post_merge_manifest_validation": plan.post_merge_manifest_validation,
            "allowlist_hits": optimizer::allowlist_hits(&factory.ci, &flags.paths),
            "mode": mode.to_string(),
            "spans_recorded": spans_recorded,
        })
    );
    0
}

/// The declared check identifiers of the checkout (issue #118): the
/// workspace members of `rust/Cargo.toml` — the build targets, anchored
/// with `rust/` because the members are declared relative to the
/// workspace crate at `rust/Cargo.toml` — and the frozen paths of the
/// factory definition — the check identifiers.
fn declared_checks(factory: &Factory, root: &Path) -> Result<(Vec<String>, usize), String> {
    let mut declared: Vec<String> = Vec::new();
    let manifest = root.join("rust/Cargo.toml");
    let text = std::fs::read_to_string(&manifest)
        .map_err(|e| format!("could not read {}: {e}", manifest.display()))?;
    for member in optimizer::workspace_members(&text) {
        if member.starts_with("rust/") {
            declared.push(member);
        } else if let Some(rest) = member.strip_prefix("./") {
            declared.push(format!("rust/{rest}"));
        } else {
            declared.push(format!("rust/{member}"));
        }
    }
    declared.extend(factory.frozen.paths.iter().cloned());
    let count = declared.len();
    Ok((declared, count))
}

/// Every file and directory of the checkout, relative with `/`
/// separators — the resolvable side of the post-merge validation.
/// Directories resolve workspace members and declared path families
/// (`rust/crates/spiral-core`); files resolve the exact declared paths
/// (`scripts/ci.sh`). `.git`, `target`, `dist` and `node_modules` trees
/// are skipped; the name list of a checkout is small (ADR-0001 D4's
/// cheap-scan stance).
fn files_of(root: &Path) -> Vec<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let relative = if path == root {
                String::new()
            } else {
                match path.strip_prefix(root) {
                    Ok(relative) => relative.to_string_lossy().to_string(),
                    Err(_) => continue,
                }
            };
            if path.is_dir() {
                if matches!(name, ".git" | "target" | "dist" | "node_modules") {
                    continue;
                }
                if !relative.is_empty() {
                    names.insert(relative);
                }
                stack.push(path);
            } else {
                names.insert(relative);
            }
        }
    }
    names.into_iter().collect()
}

/// `spiral ci manifest` — the post-merge check-identifier validation.
fn manifest(input: &[String]) -> i32 {
    let Some(flags) = flags_of("manifest", input) else {
        return 2;
    };
    if flags.record && flags.item.is_none() {
        eprintln!("spiral ci: --record requires --item owner/repo#issue");
        return 2;
    }

    let factory = match factory_of(&flags.root) {
        Ok(factory) => factory,
        Err(()) => return 2,
    };
    let mode = factory.modes.optimize;

    let (declared, count) = match declared_checks(&factory, &flags.root) {
        Ok(declared) => declared,
        Err(e) => {
            eprintln!("spiral ci: {e}");
            return 2;
        }
    };
    let files = files_of(&flags.root);
    let unresolved = optimizer::unresolved_identifiers(&declared, &files);
    let ok = unresolved.is_empty();

    if flags.record && mode != Mode::Off {
        let store = match store_of(flags.store.clone()) {
            Ok(store) => store,
            Err(e) => {
                eprintln!("spiral ci: {e}");
                return 1;
            }
        };
        let span = optimizer::postmerge_span(
            flags.item,
            flags.run,
            &run::now_utc(),
            &version_stamped(&flags.root),
            &unresolved,
        );
        if let Err(e) = store.append(&span) {
            eprintln!("spiral ci: could not append the verdict span: {e}");
            return 1;
        }
    }

    println!(
        "{}",
        serde_json::json!({
            "ok": ok,
            "declared": count,
            "unresolved": unresolved,
            "mode": mode.to_string(),
        })
    );
    if ok {
        0
    } else {
        1
    }
}
