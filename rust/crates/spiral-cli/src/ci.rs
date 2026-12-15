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
use spiral_core::ci_poll::{self, CheckReport, CheckStatus};
use spiral_core::factory::{Factory, Mode};
use spiral_core::span::ItemRef;
use spiral_exec::github::{GhCli, GitHub};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, AppendStatus, TraceStore};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::ingest::UNVERSIONED;
use crate::run;

/// The usage block for the three `spiral ci` subcommands.
pub const USAGE: &str = "usage: spiral ci plan --paths <p1,p2,...> [--item owner/repo#issue] [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nclassify a pull request's changed file paths with the committed [ci]\nrules and print one JSON line: {\"classification\", \"full_ci\",\n\"selected\", \"skipped\", \"post_merge_manifest_validation\",\n\"allowlist_hits\", \"mode\", \"spans_recorded\"}; with --item and --record\nthe ci_classified and ci_jobs_selected spans are appended to the trace\nstore (only under [modes] optimize != off)\n\nusage: spiral ci manifest [--item owner/repo#issue] [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nvalidate the tree's declared check identifiers (rust/Cargo.toml\nworkspace members and the factory definition's frozen paths) against\nthe files that exist; prints one JSON line: {\"ok\", \"declared\",\n\"unresolved\", \"mode\"} with exit 0/1, and with --item and --record\nappends the ci_postmerge_verified or ci_postmerge_failed span (only\nunder [modes] optimize != off)\n\nusage: spiral ci poll --repo <owner/repo> --pr <n> [--expected <name,...>]\n           [--grace-s <s>] [--elapsed-s <s>] [--interval-s <s>]\n           [--item owner/repo#issue] [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nthe CI check poll (issue #233), the CI-wait step the daemon calls\nevery interval after opening the pull request: one bounded gh read of\nthe PR's status rollup folded into the grace-rule verdict and one JSON\nline printed ({\"verdict\", \"grace_budget_s\", \"grace_elapsed_s\",\n\"expected\", \"missing\", \"running\", \"checks\", \"spans_recorded\"}). While\na prerequisite check is pending or in progress the grace clock is\nreset to zero (held), so an aggregator check whose prerequisite jobs\nare still running can never expire the window; the clock only burns\nonce everything registered is terminal, and an expiry marks the run\nfailed with the reason \"grace period expired while waiting for\ndependent check registration\". --expected names the aggregator or\ndependent checks the merge waits on (comma-separated, repeatable);\n--grace-s is the window (default 300), --elapsed-s the clock the\ncaller carries back in (default 0), --interval-s the interval this\ncall waited (default 30). Exits 0 when every check is ready to merge,\n1 when the run is marked failed (a concluded check failure, or the\ngrace expiry), 3 while the caller should keep polling (held, waiting,\nin_grace), 2 on a usage error or a failed gh read\n";

/// The `spiral ci` entry point; `args` is everything after `ci`.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("plan") => plan(&args[1..]),
        Some("manifest") => manifest(&args[1..]),
        Some("poll") => poll(&args[1..]),
        _ => {
            eprintln!("spiral ci: expected 'plan', 'manifest' or 'poll'\n\n{USAGE}");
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

// ------------------------------------------------------------- #233: poll

/// One parsed `spiral ci poll` flag set: the PR to poll, the expected
/// dependent checks and the grace parameters, plus the shared record
/// flags the other two subcommands parse.
struct PollFlags {
    repo: String,
    pr: u64,
    expected: Vec<String>,
    grace_s: u64,
    elapsed_s: u64,
    interval_s: u64,
    item: Option<ItemRef>,
    record: bool,
    run: Option<u64>,
    root: PathBuf,
    store: Option<PathBuf>,
}

fn parse_u64(raw: &str, name: &str) -> Option<u64> {
    match raw.parse::<u64>() {
        Ok(value) => Some(value),
        Err(_) => {
            eprintln!("spiral ci: {name} must be a number, got {raw}");
            None
        }
    }
}

/// Parse the poll's flags; an unrecognized flag (or a missing value)
/// prints and returns `None`.
fn poll_flags(input: &[String]) -> Option<PollFlags> {
    let mut flags = PollFlags {
        repo: String::new(),
        pr: 0,
        expected: Vec::new(),
        grace_s: 300,
        elapsed_s: 0,
        interval_s: 30,
        item: None,
        record: false,
        run: None,
        root: PathBuf::from("."),
        store: None,
    };
    let mut i = 0;
    while i < input.len() {
        match input[i].as_str() {
            "--repo" => {
                i += 1;
                match input.get(i) {
                    Some(repo) => flags.repo = repo.clone(),
                    None => {
                        eprintln!("spiral: --repo requires a value");
                        return None;
                    }
                }
            }
            "--pr" => {
                let value = next_value(input, &mut i, "--pr")?;
                flags.pr = parse_u64(&value, "--pr")?;
            }
            "--grace-s" | "--grace" => {
                let value = next_value(input, &mut i, "--grace-s")?;
                flags.grace_s = parse_u64(&value, "--grace-s")?;
            }
            "--elapsed-s" | "--elapsed" => {
                let value = next_value(input, &mut i, "--elapsed-s")?;
                flags.elapsed_s = parse_u64(&value, "--elapsed-s")?;
            }
            "--interval-s" | "--interval" => {
                let value = next_value(input, &mut i, "--interval-s")?;
                flags.interval_s = parse_u64(&value, "--interval-s")?;
            }
            "--expected" | "--expect" => {
                let value = next_value(input, &mut i, "--expected")?;
                flags.expected.extend(split_paths(&value));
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
            other => {
                if let Some(expected) = other.strip_prefix("--expected=") {
                    flags.expected.extend(split_paths(expected));
                } else if let Some(repo) = other.strip_prefix("--repo=") {
                    flags.repo = repo.to_string();
                } else {
                    eprintln!("spiral ci: unrecognized flag {other}");
                    return None;
                }
            }
        }
        i += 1;
    }
    if !spiral_core::repo_slug::is_valid(&flags.repo) {
        eprintln!("spiral ci: --repo must be owner/name, got {}", flags.repo);
        return None;
    }
    if flags.pr == 0 {
        eprintln!("spiral ci: --pr <number> is required");
        return None;
    }
    Some(flags)
}

/// The rollup read (issue #233 handoff 4: "the daemon enters a CI-wait
/// state that invokes the poller at a configurable interval" — the edge
/// owns the one bounded gh read, the core owns the verdict): each gh
/// check folded to the poll report, its dependency flag set from the
/// expected names.
fn checks_of(repo: &str, pr: u64, expected: &[String]) -> Result<Vec<CheckReport>, String> {
    let github = GhCli::new();
    let checks = github
        .checks(repo, pr)
        .map_err(|e| format!("the status rollup could not be read: {e}"))?;
    Ok(checks
        .iter()
        .map(|check| CheckReport {
            name: check.name.clone(),
            status: CheckStatus::from_gh(&check.status, check.conclusion.as_deref()),
            dependent: expected.contains(&check.name),
        })
        .collect())
}

/// `spiral ci poll` — the CI-wait step (issue #233): read the PR's
/// status rollup through gh, evaluate the grace rule, print one JSON
/// line, and return the exit code the daemon's loop acts on.
fn poll(input: &[String]) -> i32 {
    let Some(flags) = poll_flags(input) else {
        return 2;
    };
    if flags.record && flags.item.is_none() {
        eprintln!("spiral ci: --record requires --item owner/repo#issue");
        return 2;
    }

    let reports = match checks_of(&flags.repo, flags.pr, &flags.expected) {
        Ok(reports) => reports,
        Err(e) => {
            eprintln!("spiral ci: {e}");
            return 2;
        }
    };
    let rolled = ci_poll::poll(&reports, &flags.expected);
    let grace = ci_poll::Grace::new(flags.grace_s);
    let verdict = ci_poll::evaluate(&grace, flags.elapsed_s, flags.interval_s, &rolled);

    let mut spans_recorded = false;
    if flags.record {
        let ts = run::now_utc();
        let version = version_stamped(&flags.root);
        let store = match store_of(flags.store.clone()) {
            Ok(store) => store,
            Err(e) => {
                eprintln!("spiral ci: {e}");
                return 1;
            }
        };
        let span = ci_poll::poll_span(
            flags.item.clone(),
            flags.run,
            &ts,
            &version,
            &grace,
            &rolled,
            &verdict,
        );
        if let Err(e) = store.append(&span) {
            eprintln!("spiral ci: could not append the poll span: {e}");
            return 1;
        }
        if let ci_poll::Verdict::Expired { missing, .. } = &verdict {
            let span = ci_poll::expired_span(flags.item, flags.run, &ts, &version, missing);
            if let Err(e) = store.append(&span) {
                eprintln!("spiral ci: could not append the grace span: {e}");
                return 1;
            }
        }
        spans_recorded = true;
    }

    println!(
        "{}",
        serde_json::json!({
            "verdict": verdict.name(),
            "repo": flags.repo,
            "pr": flags.pr,
            "grace_budget_s": flags.grace_s,
            "grace_elapsed_s": verdict.grace_elapsed_s(),
            "grace_interval_s": flags.interval_s,
            "expected": flags.expected,
            "missing": rolled.missing,
            "running": rolled.running,
            "checks": rolled
                .checks
                .iter()
                .map(|check| serde_json::json!({
                    "name": check.name,
                    "status": check.status.as_str(),
                    "dependent": check.dependent,
                }))
                .collect::<Vec<_>>(),
            "spans_recorded": spans_recorded,
        })
    );

    match &verdict {
        ci_poll::Verdict::Ready => 0,
        _ if verdict.is_failed() => 1,
        _ => 3,
    }
}
