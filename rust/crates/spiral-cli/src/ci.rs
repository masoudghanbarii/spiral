//! `spiral ci` - the CI pipeline optimizer's CLI face (issue #118).
//!
//! `spiral ci plan --paths <p1,p2,…>` classifies a pull request's
//! changed file paths with the committed `[ci]` rules and prints one
//! JSON line - the classification, the selected and skipped CI jobs,
//! and whether the post-merge manifest validation is armed. This is the
//! step the daemon calls between opening the pull request and waiting
//! on CI ([`spiral_core::ci::plan`]); with `--item owner/repo#issue` and
//! `--record` the decision is appended to the trace store as the
//! `ci_classified` and `ci_jobs_selected` spans (issue #118 handoff 6),
//! under `[modes] optimize != "off"` - under `off` the plan is still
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

mod shadow;

use spiral_core::ci as optimizer;
use spiral_core::ci_feedback;
use spiral_core::ci_poll::{self, CheckReport, CheckStatus};
use spiral_core::factory::{Factory, Mode};
use spiral_core::redact::redact;
use spiral_core::review_feedback;
use spiral_core::span::ItemRef;
use spiral_core::untrusted::display_safe;
use spiral_exec::github::{GhCli, GitHub};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, AppendStatus, TraceStore};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::ingest::UNVERSIONED;
use crate::run;

/// The usage block for the three `spiral ci` subcommands.
pub const USAGE: &str = "usage: spiral ci plan --paths <p1,p2,...> [--item owner/repo#issue] [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nclassify a pull request's changed file paths with the committed [ci]\nrules and print one JSON line: {\"classification\", \"full_ci\",\n\"selected\", \"skipped\", \"post_merge_manifest_validation\",\n\"allowlist_hits\", \"mode\", \"spans_recorded\"}; with --item and --record\nthe ci_classified and ci_jobs_selected spans are appended to the trace\nstore (only under [modes] optimize != off)\n\nusage: spiral ci manifest [--item owner/repo#issue] [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nvalidate the tree's declared check identifiers (rust/Cargo.toml\nworkspace members and the factory definition's frozen paths) against\nthe files that exist; prints one JSON line: {\"ok\", \"declared\",\n\"unresolved\", \"mode\"} with exit 0/1, and with --item and --record\nappends the ci_postmerge_verified or ci_postmerge_failed span (only\nunder [modes] optimize != off)\n\nusage: spiral ci poll --repo <owner/repo> --pr <n> [--expected <name,...>]\n           [--grace-s <s>] [--elapsed-s <s>] [--interval-s <s>]\n           [--item owner/repo#issue] [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nthe CI check poll (issue #233), the CI-wait step the daemon calls\nevery interval after opening the pull request: one bounded gh read of\nthe PR's status rollup folded into the grace-rule verdict and one JSON\nline printed ({\"verdict\", \"grace_budget_s\", \"grace_elapsed_s\",\n\"expected\", \"missing\", \"running\", \"checks\", \"spans_recorded\"}). While\na prerequisite check is pending or in progress the grace clock is\nreset to zero (held), so an aggregator check whose prerequisite jobs\nare still running can never expire the window; the clock only burns\nonce everything registered is terminal, and an expiry marks the run\nfailed with the reason \"grace period expired while waiting for\ndependent check registration\". --expected names the aggregator or\ndependent checks the merge waits on (comma-separated, repeatable);\n--grace-s is the window (default 300), --elapsed-s the clock the\ncaller carries back in (default 0), --interval-s the interval this\ncall waited (default 30). Exits 0 when every check is ready to merge,\n1 when the run is marked failed (a concluded check failure, or the\ngrace expiry), 3 while the caller should keep polling (held, waiting,\nin_grace), 2 on a usage error or a failed gh read\n\nusage: spiral ci feedback --item owner/repo#issue [--check] [--log-file <path>]\n           [--record] [--root <dir>] [--store <dir>] [--run <n>]\n           [--max-rounds <n>] [--tail-lines <n>]\n\nthe CI failure feedback loop (issue #212), the step the daemon and the\noperator call when a pull request's checks go red: the item's newest\nfailing ci_completed fact is evaluated against the feedback rounds\nalready spent on its pull request, and one JSON line is printed -\n{\"decision\", \"item\", \"pr\", \"sha\", \"conclusion\", \"round\",\n\"retries_used\", \"max_rounds\", \"tail_lines\", \"retry_in_flight\",\n\"logs\", \"spans_recorded\"} - exit 0 for every decision (the caller\nreads the decision), 2 on a usage error, 1 on a failed store read or\nappend. decisions: \"no_failure\" (the store holds no failing CI fact\nfor the item), \"in_flight\" (a round for this SHA is already queued\nand unanswered - the per-PR lock, never a second round on top),\n\"retried\" (queue a revise round; the plan names the round and the\nbounded log tails), \"exhausted\" (the PR spent its rounds; record the\nexhausted line once, escalate to a human). --check evaluates without\ntouching the store; --record appends the ci_feedback_retried span (or,\nonce, the ci_feedback_exhausted one) - the span-id dedup serializes\nconcurrent requeues per PR (ADR-0001 D4). --log-file names a failing\nlog to cut the tail from (the last tail-lines lines, then a hard\ncharacter ceiling, the most recent lines kept); without it the plan\ncarries no tails. The round limit and tail length come from the\nfactory's [ci_feedback] table; --max-rounds and --tail-lines override\n\nusage: spiral ci repair --repo <owner/name> --branch <name> --head <sha>\n           [--default-branch <name>] [--max-open <n>] [--open-window-s <s>]\n           [--name <check-name>] [--log-file <path>] [--check] [--record]\n           [--root <dir>] [--store <dir>]\n\nthe main-branch CI-failure repair intake (issue #202), the step the\ndaemon calls when the default branch's checks go red - there is no\npull request for the [ci_feedback] loop to follow, so the intake\nrecords the failure as a repair. The store's open intake spans for\nthe repository decide one JSON line ({\"decision\", \"repo\", \"branch\",\n\"head\", \"open_repairs\", \"failed\", \"spans_recorded\"}) - exit 0 for\nevery decision (the caller reads the decision), 2 on a usage error,\n1 on a failed store read or append. decisions: \"nothing_failed\" (no\nfailure named), \"wrong_branch\" (the failure rode a non-default branch\n- the PR path governs those), \"already_tracked\" (the same failing\norigin - one repair per (branch, head), two concurrent intakes dedup\nto one append), \"repo_limit\" (the repository is at its live\nopen-repair ceiling; the failed head is recorded once as its own\naudit line), \"created\" (a new intake span). Only live intakes count:\none older than --open-window-s (default one week) ages out, so old\nrepairs never fill the cap forever; --max-open (default 2) and the\nbranch gate override the defaults. --check evaluates without\nappending; --record appends the repair_intake_created span (or, once\nper head, the repair_intake_capped one) - the span-id dedup\nserializes concurrent intakes per origin (ADR-0001 D4). --log-file\nnames a failing log to cut the bounded tail from; --name labels the\nfailing check\n\nusage: spiral ci review --item owner/repo#issue --pr <n> [--input <file>]\n           [--record] [--gate <file>] [--root <dir>] [--store <dir>]\n\nthe review feedback intake (issue #4973): the pull request's review\nbodies and inline threads become one finding set, and a finding is fix\nwork only when a person on the gate's list mentions the handle on the\npull request or its thread. A push spends earlier mentions. The gate is <spiral home>/review-feedback.toml\n(enabled, mention, authorizers); absent is off. One JSON line is printed:\n{\"decision\", \"findings\", \"awaiting\", \"files\", \"fix_version\", ...}, exit 0\nfor every decision (disabled, no_findings, awaiting_authorization,\nalready_dispatched, authorized), 1 when the gate, the store or GitHub\ncannot be read. --record appends the decision's spans. --input reads\n{\"reviews\", \"inline\", \"conversation\", \"head_at\"} from a file instead of GitHub\n";

/// The `spiral ci` entry point; `args` is everything after `ci`.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("plan") => plan(&args[1..]),
        Some("manifest") => manifest(&args[1..]),
        Some("poll") => poll(&args[1..]),
        Some("feedback") => feedback(&args[1..]),
        Some("review") => review(&args[1..]),
        Some("repair") => repair(&args[1..]),
        _ => {
            eprintln!(
                "spiral ci: expected 'plan', 'manifest', 'poll', 'feedback' or 'repair'\n\n{USAGE}"
            );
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

/// `spiral ci plan` - classify + select, print, and (optionally) record.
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
                Ok(AppendStatus::Superseded) => {}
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
/// workspace members of `rust/Cargo.toml` - the build targets, anchored
/// with `rust/` because the members are declared relative to the
/// workspace crate at `rust/Cargo.toml` - and the frozen paths of the
/// factory definition - the check identifiers.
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
/// separators - the resolvable side of the post-merge validation.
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

/// `spiral ci manifest` - the post-merge check-identifier validation.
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
/// state that invokes the poller at a configurable interval" - the edge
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

/// `spiral ci poll` - the CI-wait step (issue #233): read the PR's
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

// ------------------------------------------------- `ci feedback` (#212)

/// The bytes of a `--log-file` the tail ever reads (`feedback`'s
/// boundedness): the read seeks the file's end minus this window, so a
/// multi-megabyte log is never pulled whole into the plan. One mebibyte
/// is far past every character ceiling the tail keeps.
const TAIL_READ_BYTES: u64 = 1 << 20;

/// One parsed `feedback` flag set (issue #212).
struct FeedbackFlags {
    item: Option<ItemRef>,
    check: bool,
    record: bool,
    log_file: Option<PathBuf>,
    run: Option<u64>,
    root: PathBuf,
    store: Option<PathBuf>,
    max_rounds: Option<u64>,
    tail_lines: Option<usize>,
}

/// Parse the `feedback` flags. An unrecognized flag (or a missing or
/// out-of-range value) prints and returns `None`.
fn feedback_flags(input: &[String]) -> Option<FeedbackFlags> {
    let mut flags = FeedbackFlags {
        item: None,
        check: false,
        record: false,
        log_file: None,
        run: None,
        root: PathBuf::from("."),
        store: None,
        max_rounds: None,
        tail_lines: None,
    };
    let mut i = 0;
    while i < input.len() {
        match input[i].as_str() {
            "--item" => {
                let value = next_value(input, &mut i, "--item")?;
                match ItemRef::parse(&value) {
                    Ok(item) => flags.item = Some(item),
                    Err(e) => {
                        eprintln!("spiral ci: {e}");
                        return None;
                    }
                }
            }
            "--check" => flags.check = true,
            "--record" => flags.record = true,
            "--log-file" => {
                flags.log_file = Some(PathBuf::from(next_value(input, &mut i, "--log-file")?))
            }
            "--root" => flags.root = PathBuf::from(next_value(input, &mut i, "--root")?),
            "--store" => flags.store = Some(PathBuf::from(next_value(input, &mut i, "--store")?)),
            "--run" => {
                let value = next_value(input, &mut i, "--run")?;
                match value.parse::<u64>() {
                    Ok(number) => flags.run = Some(number),
                    Err(_) => {
                        eprintln!("spiral ci: --run must be a run id");
                        return None;
                    }
                }
            }
            "--max-rounds" => match next_value(input, &mut i, "--max-rounds")?.parse::<u64>() {
                Ok(rounds @ 1..=100) => flags.max_rounds = Some(rounds),
                _ => {
                    eprintln!("spiral ci: --max-rounds must be 1..=100");
                    return None;
                }
            },
            "--tail-lines" => match next_value(input, &mut i, "--tail-lines")?.parse::<usize>() {
                Ok(lines @ 0..=100_000) => flags.tail_lines = Some(lines),
                _ => {
                    eprintln!("spiral ci: --tail-lines must be 0..=100000");
                    return None;
                }
            },
            other => {
                eprintln!("spiral ci: unrecognized flag {other}");
                return None;
            }
        }
        i += 1;
    }
    if flags.item.is_none() {
        eprintln!("spiral ci: --item owner/repo#issue is required");
        return None;
    }
    Some(flags)
}

/// The `--log-file` read (issue #212): the log's tail window decoded,
/// or the named per-run error a read failure leaves - surfaced, never
/// silence. The entry the plan carries for one local log source.
fn log_of_file(path: &Path) -> (ci_feedback::FeedbackLog, Option<std::fs::File>) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "log-file".into());
    match log_tail_file(path) {
        Ok((tail, file)) => (
            ci_feedback::FeedbackLog {
                run_id: 0,
                name,
                log_tail: Some(tail),
                error: None,
            },
            Some(file),
        ),
        Err(error) => (
            ci_feedback::FeedbackLog {
                run_id: 0,
                name,
                log_tail: None,
                error: Some(error),
            },
            None,
        ),
    }
}

/// The bounded tail read: the file's last [`TAIL_READ_BYTES`] bytes,
/// decoded lossily, cut back to a line boundary when the head clipped
/// mid-line - a multi-megabyte log never rides the plan whole.
fn log_tail_file(path: &Path) -> Result<(String, std::fs::File), String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("could not open {path:?}: {e}"))?;
    let length = file
        .metadata()
        .map_err(|e| format!("could not size {path:?}: {e}"))?
        .len();
    let skip = length.saturating_sub(TAIL_READ_BYTES);
    file.seek(SeekFrom::Start(skip))
        .map_err(|e| format!("could not seek {path:?}: {e}"))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("could not read {path:?}: {e}"))?;
    let text = String::from_utf8_lossy(&bytes);
    if skip == 0 {
        return Ok((text.to_string(), file));
    }
    Ok((
        match text.find('\n') {
            Some(line_break) => text[line_break + 1..].to_string(),
            None => String::new(),
        },
        file,
    ))
}

/// `spiral ci feedback` (issue #212): the newest failing CI fact of the
/// item read, evaluated against the rounds its SHA already spent, one
/// JSON line printed; with `--record` the round (or the once-only
/// exhausted line) is appended. The evaluation itself never fails the
/// command: every decision reports with exit 0, so a poller can run it
/// on a clock and read `decision`.
fn feedback(input: &[String]) -> i32 {
    let Some(flags) = feedback_flags(input) else {
        return 2;
    };
    let Some(item) = flags.item.clone() else {
        return 2;
    };
    let store = match store_of(flags.store) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral ci: {e}");
            return 1;
        }
    };
    // The strict read (issue #212): a failing store is not an empty item
    // - a decision about requeueing fix rounds must see read errors.
    let trace = match store.read_item_strict(&item) {
        Ok(trace) => trace,
        Err(e) => {
            eprintln!("spiral ci: could not read {item}: {e}");
            return 1;
        }
    };
    // The configuration: the factory's `[ci_feedback]` table when the
    // checkout carries a loadable factory; the flag overrides win.
    let mut cfg = match load_factory(&flags.root) {
        Ok((factory, _, _)) => factory.ci_feedback.unwrap_or_default(),
        Err(_) => ci_feedback::CiFeedbackConfig::default(),
    };
    if let Some(max_rounds) = flags.max_rounds {
        cfg.max_rounds = Some(max_rounds);
    }
    if let Some(tail_lines) = flags.tail_lines {
        cfg.tail_lines = Some(tail_lines);
    }
    let (logs, source) = match flags.log_file.as_deref() {
        Some(path) => {
            let (log, file) = log_of_file(path);
            (Some(vec![log]), file)
        }
        None => (None, None),
    };
    let Some((decision, plan)) = ci_feedback::evaluate(&trace.spans, &cfg, logs) else {
        println!(
            "{}",
            serde_json::json!({
                "decision": "no_failure",
                "item": item.to_string(),
                "logs": [],
                "spans_recorded": false,
            })
        );
        return 0;
    };
    let mut spans_recorded = false;
    if flags.record && !flags.check {
        let ts = run::now_utc();
        let version = version_stamped(&flags.root);
        let span = match decision {
            ci_feedback::Decision::Retried => {
                let mut span = ci_feedback::retried_span(&item, &plan, &version, &ts);
                // A zero tail opts out of storing log text altogether.
                if plan.tail_lines != 0 {
                    if let Some(file) = source {
                        shadow::record(file, &mut span);
                    }
                }
                Some(span)
            }
            ci_feedback::Decision::Exhausted => {
                Some(ci_feedback::exhausted_span(&item, &plan, &version, &ts))
            }
            // The no-op decisions append nothing: nothing happened.
            _ => None,
        };
        if let Some(span) = span {
            match store.append(&span) {
                Err(e) => {
                    eprintln!("spiral ci: could not append the feedback span: {e}");
                    return 1;
                }
                Ok(status) => spans_recorded = status == AppendStatus::Appended,
            }
        }
    }
    println!(
        "{}",
        serde_json::json!({
            "decision": decision.as_str(),
            "item": item.to_string(),
            "pr": plan.pr,
            "sha": plan.sha,
            "conclusion": plan.conclusion,
            "round": plan.round,
            "retries_used": plan.retries_used,
            "max_rounds": plan.max_rounds,
            "tail_lines": plan.tail_lines,
            "retry_in_flight": plan.retry_in_flight,
            "exhausted": plan.exhausted,
            "logs": plan.logs,
            "spans_recorded": spans_recorded,
        })
    );
    0
}

/// The review gate file in the Spiral home.
const REVIEW_GATE_FILE: &str = "review-feedback.toml";

/// The most review text one finding carries into a fix round.
const REVIEW_TEXT_CHARS: usize = 4000;

/// An absent gate is off; one that cannot be read or parsed is an error,
/// never a default.
fn review_gate(path: &Path) -> Result<review_feedback::Gate, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| format!("could not parse {path:?}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(format!("could not read {path:?}: {e}")),
    }
}

/// `spiral ci review` (issue #4973): the mention-gated intake of one pull
/// request's review feedback.
fn review(input: &[String]) -> i32 {
    let (mut item, mut pr, mut file, mut gate_file, mut store, mut record) =
        (None, None, None, None, None, false);
    let mut root = PathBuf::from(".");
    let mut i = 0;
    while i < input.len() {
        let flag = input[i].as_str();
        if flag == "--record" {
            record = true;
            i += 1;
            continue;
        }
        if !matches!(
            flag,
            "--item" | "--pr" | "--input" | "--gate" | "--root" | "--store"
        ) {
            eprintln!("spiral ci: unrecognized flag {flag}");
            return 2;
        }
        let Some(value) = next_value(input, &mut i, flag) else {
            return 2;
        };
        match flag {
            "--item" => item = ItemRef::parse(&value).ok(),
            "--pr" => pr = value.parse::<u64>().ok().filter(|pr| *pr > 0),
            "--input" => file = Some(PathBuf::from(value)),
            "--gate" => gate_file = Some(PathBuf::from(value)),
            "--root" => root = PathBuf::from(value),
            _ => store = Some(PathBuf::from(value)),
        }
        i += 1;
    }
    let (Some(item), Some(pr)) = (item, pr) else {
        eprintln!("spiral ci: --item owner/repo#issue and --pr <n> are required");
        return 2;
    };
    let gate_file = gate_file.unwrap_or_else(|| spiral_home().join(REVIEW_GATE_FILE));
    match review_pass(&item, pr, file.as_deref(), &gate_file, &root, store, record) {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(why) => {
            eprintln!("spiral ci: {why}");
            1
        }
    }
}

fn review_pass(
    item: &ItemRef,
    pr: u64,
    file: Option<&Path>,
    gate_file: &Path,
    root: &Path,
    store: Option<PathBuf>,
    record: bool,
) -> Result<serde_json::Value, String> {
    let gate = review_gate(gate_file)?;
    let store = store_of(store)?;
    let trace = store
        .read_item_strict(item)
        .map_err(|e| format!("could not read {item}: {e}"))?;
    // A disabled gate reads nothing: it only supersedes what was recorded.
    let value = match file {
        _ if !gate.enabled => {
            serde_json::json!({"reviews": [], "inline": [], "conversation": [], "head_at": ""})
        }
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
            .map_err(|e| format!("could not read {path:?}: {e}"))?,
        None => GhCli::new()
            .review_feedback(&format!("{}/{}", item.owner, item.repo), pr)
            .map_err(|e| format!("could not read the review feedback: {e}"))?,
    };
    let feedback = review_feedback::Feedback::parse(&value)?;
    let plan = review_feedback::evaluate(
        item,
        pr,
        &trace.spans,
        &feedback,
        &gate,
        &version_stamped(root),
        &run::now_utc(),
    );
    let mut recorded = 0;
    if record {
        for span in &plan.spans {
            match store.append(span) {
                Ok(status) => recorded += u64::from(status == AppendStatus::Appended),
                Err(e) => return Err(format!("could not append the review span: {e}")),
            }
        }
    }
    // Only authorized text leaves here, cleaned, and named for what it is.
    let findings: Vec<serde_json::Value> = plan
        .round
        .iter()
        .map(|finding| {
            let text: String = redact(&display_safe(&finding.body))
                .chars()
                .take(REVIEW_TEXT_CHARS)
                .collect();
            let mut row = serde_json::json!(finding);
            row["untrusted_text"] = text.into();
            row
        })
        .collect();
    Ok(serde_json::json!({
        "decision": plan.decision.as_str(),
        "item": item.to_string(),
        "pr": pr,
        "findings": findings,
        "awaiting": plan.awaiting,
        "files": plan.files,
        "fix_version": plan.fix_version,
        "spans_recorded": recorded,
    }))
}

/// One parsed repair-intake flag set (issue #202): the failure's origin
/// (repo, branch, head), the default branch and open-repair ceiling
/// overrides, the optional failing log, and the shared store/record
/// flags.
struct RepairFlags {
    repo: Option<String>,
    branch: Option<String>,
    head: Option<String>,
    default_branch: Option<String>,
    max_open: Option<usize>,
    open_window_s: Option<usize>,
    name: Option<String>,
    log_file: Option<PathBuf>,
    record: bool,
    check_only: bool,
    root: PathBuf,
    store: Option<PathBuf>,
}

/// Parse the repair-intake flags. An unrecognized flag (or a missing
/// value) prints and returns `None`.
fn repair_flags(input: &[String]) -> Option<RepairFlags> {
    let mut flags = RepairFlags {
        repo: None,
        branch: None,
        head: None,
        default_branch: None,
        max_open: None,
        open_window_s: None,
        name: None,
        log_file: None,
        record: false,
        check_only: false,
        root: PathBuf::from("."),
        store: None,
    };
    let mut i = 0;
    while i < input.len() {
        match input[i].as_str() {
            "--repo" => flags.repo = Some(next_value(input, &mut i, "--repo")?),
            "--branch" => flags.branch = Some(next_value(input, &mut i, "--branch")?),
            "--head" => flags.head = Some(next_value(input, &mut i, "--head")?),
            "--default-branch" => {
                flags.default_branch = Some(next_value(input, &mut i, "--default-branch")?)
            }
            "--max-open" => {
                let value = next_value(input, &mut i, "--max-open")?;
                match value.parse::<usize>() {
                    Ok(n) if n > 0 => flags.max_open = Some(n),
                    _ => {
                        eprintln!("spiral ci: --max-open must be a positive count");
                        return None;
                    }
                }
            }
            "--open-window-s" => {
                let value = next_value(input, &mut i, "--open-window-s")?;
                match value.parse::<usize>() {
                    Ok(n) => flags.open_window_s = Some(n),
                    _ => {
                        eprintln!("spiral ci: --open-window-s must be seconds");
                        return None;
                    }
                }
            }
            "--name" => flags.name = Some(next_value(input, &mut i, "--name")?),
            "--log-file" => {
                flags.log_file = Some(PathBuf::from(next_value(input, &mut i, "--log-file")?))
            }
            "--check" => flags.check_only = true,
            "--record" => flags.record = true,
            "--root" => flags.root = PathBuf::from(next_value(input, &mut i, "--root")?),
            "--store" => flags.store = Some(PathBuf::from(next_value(input, &mut i, "--store")?)),
            other => {
                eprintln!("spiral ci: unexpected argument {other:?}");
                return None;
            }
        }
        i += 1;
    }
    Some(flags)
}

/// `spiral ci repair` - the main-branch CI-failure repair intake
/// (issue #202). The store's open intake spans (this repo only) decide
/// the verdict: the same (branch, head) origin is already tracked, a
/// repo at its live ceiling reports the cap, and otherwise a new intake
/// span is appended (the span-id dedup keeps one record per failing
/// origin; ADR-0001 D4). Every decision exits 0 - the caller reads the
/// decision like `ci feedback`'s; the capped head is recorded once as
/// its own audit line.
fn repair(input: &[String]) -> i32 {
    let Some(flags) = repair_flags(input) else {
        return 2;
    };
    let Some(repo) = flags.repo.as_deref().filter(|repo| !repo.is_empty()) else {
        eprintln!("spiral ci: repair requires --repo <owner/name>");
        return 2;
    };
    let Some(branch) = flags.branch.as_deref().filter(|branch| !branch.is_empty()) else {
        eprintln!("spiral ci: repair requires --branch <name>");
        return 2;
    };
    let Some(head) = flags.head.as_deref().filter(|head| !head.is_empty()) else {
        eprintln!(
            "spiral ci: repair requires --head <sha> - the origin's identity the dedup keys on"
        );
        return 2;
    };
    let repo = repo.to_string();
    let branch = branch.to_string();
    let head = head.to_string();
    let store = match store_of(flags.store.clone()) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral ci: {e}");
            return 1;
        }
    };
    // The open intakes of this repository off the store's fleet spans
    // (a default-branch failure belongs to no work item, issue #202):
    // the created spans, deduplicated per (branch, head), each stamped
    // with the epoch the store read its ts as - an unparseable stamp
    // rides as `0`, the never-ages-out reading.
    let open: Vec<spiral_core::repair_intake::OpenRepair> = {
        let mut seen = BTreeSet::new();
        store
            .fleet_spans()
            .into_iter()
            .filter(|span| span.kind == spiral_core::repair_intake::KIND_CREATED)
            .filter(|span| {
                span.attrs
                    .get("repo")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|span_repo| span_repo == repo)
            })
            .filter_map(|span| {
                let branch = span.attrs.get("branch")?.as_str()?.to_string();
                let head = span.attrs.get("head")?.as_str()?.to_string();
                if !seen.insert((branch.clone(), head.clone())) {
                    return None;
                }
                Some(spiral_core::repair_intake::OpenRepair {
                    branch,
                    head,
                    at_s: spiral_core::lifecycle::to_epoch(&serde_json::Value::String(
                        span.ts.clone(),
                    ))
                    .unwrap_or(0.0),
                })
            })
            .collect()
    };
    let cfg = match load_factory(&flags.root) {
        Ok((factory, _, _)) => factory.ci_feedback.unwrap_or_default(),
        Err(_) => ci_feedback::CiFeedbackConfig::default(),
    };
    // The failing run's bounded detail: the log's tail (the factory's
    // tail length; the same hard character ceiling `ci feedback` rides)
    // only when the edge passed a log.
    let detail = flags.log_file.as_deref().and_then(|path| {
        std::fs::read_to_string(path).ok().map(|log| {
            ci_feedback::join_tail(
                &ci_feedback::tail_lines(&log, cfg.tail_lines()),
                ci_feedback::MAX_TAIL_CHARS,
            )
        })
    });
    let failed = vec![spiral_core::repair_intake::FailedRun {
        name: flags
            .name
            .clone()
            .unwrap_or_else(|| "github_actions".into()),
        detail,
    }];
    let mut candidate = spiral_core::repair_intake::IntakeInput {
        repo: repo.clone(),
        branch: branch.clone(),
        default_branch: flags
            .default_branch
            .clone()
            .unwrap_or_else(|| "master".into()),
        head: head.clone(),
        failed,
        open: open.clone(),
        max_open: flags.max_open.unwrap_or(0),
        now_s: 0.0,
        open_window_s: flags.open_window_s.unwrap_or(0),
    };
    // The reading moment: the same clock the appended span stamps.
    candidate.now_s =
        spiral_core::lifecycle::to_epoch(&serde_json::Value::String(run::now_utc())).unwrap_or(0.0);
    let decision = spiral_core::repair_intake::evaluate(&candidate);
    // The intake spans: one created (new origin) or one capped (the
    // ceiling's audit line, once per head) - concurrent repeats of this
    // exact call append nothing more (the store drops the duplicate
    // ids).
    let mut spans_recorded = false;
    if flags.record && !flags.check_only {
        let ts = run::now_utc();
        let version = version_stamped(&flags.root);
        let span = match decision {
            spiral_core::repair_intake::RepairDecision::Created => Some(
                spiral_core::repair_intake::created_span(&candidate, &ts, &version),
            ),
            spiral_core::repair_intake::RepairDecision::RepoLimit { .. } => Some(
                spiral_core::repair_intake::capped_span(&candidate, &ts, &version),
            ),
            // The no-op decisions append nothing: nothing happened.
            _ => None,
        };
        if let Some(span) = span {
            match store.append(&span) {
                Err(e) => {
                    eprintln!("spiral ci: could not append the intake span: {e}");
                    return 1;
                }
                Ok(status) => spans_recorded = status == AppendStatus::Appended,
            }
        }
    }
    println!(
        "{}",
        serde_json::json!({
            "decision": decision.as_str(),
            "repo": repo,
            "branch": branch,
            "head": head,
            "open_repairs": open.len(),
            "failed": candidate.failed.iter().map(|run| run.name.as_str()).collect::<Vec<_>>(),
            "spans_recorded": spans_recorded,
        })
    );
    0
}
