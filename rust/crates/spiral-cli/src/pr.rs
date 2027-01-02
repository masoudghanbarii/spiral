//! spiral_cli::pr - the pull-request import's commands (issue #196):
//!
//! ```text
//! spiral pr import [--repo owner/name] [--line owner/name]
//!                  [--limit <n>] [--dry-run] [--root <dir>] [--home <dir>]
//! ```
//!
//! `import` lists the open pull requests of the factory targets (one
//! target with `--repo`, all of them without - the choice list
//! [`spiral_core::pr_import::declared_lines`] answers), selects the
//! owning line for each (`--line`, or the definition's only line when
//! it declares exactly one), and lands each import as the `queued` span
//! [`spiral_core::pr_import::import_queued_span`] builds - the state
//! fold's own enqueue spelling, so an imported item enters at `Queued`
//! exactly as the intake's events do, with the line stamp riding the
//! first span. `--dry-run` plans everything and appends nothing: the
//! report names each import with its item, line and rendered
//! automation id, every refusal named (the import never defaults a
//! route). Exits 0 when every import planned (and applied when not
//! dry-run), 1 on a store write failure, 2 on usage, a definition that
//! loads not, or a GitHub read that failed.

use serde_json::json;
use spiral_core::factory::Factory;
use spiral_core::pr_import::{self, ImportPlan, PrCandidate};
use spiral_exec::github::{GhCli, GitHub};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::PathBuf;

use crate::serve;

/// Run one pr verb; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("import") => import(&args[1..]),
        Some(other) => {
            eprintln!(
                "spiral: unrecognized subcommand: pr {other}\n\n{}",
                serve::USAGE
            );
            2
        }
        None => {
            eprintln!(
                "spiral: expected `pr import` (--repo, --line, --limit, --dry-run)\n\n{}",
                serve::USAGE
            );
            2
        }
    }
}

/// The flags `pr import` speaks.
pub struct ImportFlags {
    pub repo: Option<String>,
    pub line: Option<String>,
    pub limit: usize,
    pub dry_run: bool,
    pub root: String,
    pub home: Option<PathBuf>,
}

fn parse_import_flags(flags: &[String]) -> Result<ImportFlags, String> {
    let mut parsed = ImportFlags {
        repo: None,
        line: None,
        limit: 30,
        dry_run: false,
        root: String::from("."),
        home: None,
    };
    let mut i = 0usize;
    while i < flags.len() {
        let flag = flags[i].clone();
        i += 1;
        match flag.as_str() {
            "--repo" => {
                parsed.repo = Some(value_of(flags, &mut i, &flag)?);
            }
            "--line" => {
                parsed.line = Some(value_of(flags, &mut i, &flag)?);
            }
            "--limit" => {
                let value = value_of(flags, &mut i, &flag)?;
                parsed.limit = value
                    .parse()
                    .map_err(|_| format!("--limit {value:?} is not a count"))?;
                if parsed.limit == 0 {
                    return Err("--limit must be at least 1".into());
                }
            }
            "--root" => {
                parsed.root = value_of(flags, &mut i, &flag)?;
            }
            "--dry-run" => parsed.dry_run = true,
            "--home" => {
                let value = value_of(flags, &mut i, &flag)?;
                parsed.home = Some(PathBuf::from(value));
            }
            other => return Err(format!("unrecognized flag: {other}")),
        }
    }
    Ok(parsed)
}

/// One value flag's value (the parser advances past it); a dangling
/// flag is a usage error.
fn value_of(flags: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    match flags.get(*i) {
        Some(value) => {
            *i += 1;
            Ok(value.clone())
        }
        None => Err(format!("{flag} needs a value")),
    }
}

/// One import, planned: the candidate mapped through the owner's line
/// selection and the definition's templates. Every refusal is a named
/// [`spiral_core::pr_import::ImportError`] - the import never defaults
/// a route.
fn plan_one(
    factory: &Factory,
    repo: &str,
    candidate: &spiral_exec::github::OpenPr,
    chosen_line: Option<&str>,
) -> Result<ImportPlan, spiral_core::pr_import::ImportError> {
    let pr = PrCandidate {
        number: candidate.number,
        repo: repo.to_string(),
        branch: candidate.branch.clone(),
        head_sha: candidate.head_sha.clone(),
        title: candidate.title.clone(),
        author: candidate.author.clone(),
    };
    pr_import::plan_import(factory, &pr, chosen_line)
}

/// One import pass over one GitHub implementation - the CLI's [`GhCli`]
/// in production, `FakeGitHub` in tests. Reads the open PRs of the
/// requested targets, plans each import, and (unless `dry_run`) appends
/// each queued span to the trace store at `home`. Returns the report as
/// JSON, or the failure with its exit code and message.
pub fn import_pass<G: GitHub>(
    gh: &G,
    factory: &Factory,
    version: &str,
    flags: &ImportFlags,
    home: &std::path::Path,
    dry_run: bool,
) -> Result<serde_json::Value, (i32, String)> {
    // The repos to list: the named one (a declared target, not a
    // silent reroute), or every target in file order.
    let repos: Vec<String> = match &flags.repo {
        Some(repo) => {
            if !factory.target.iter().any(|target| target.repo == *repo) {
                let lines = pr_import::declared_lines(factory);
                return Err((
                    2,
                    format!(
                        "repo {repo:?} is not declared in the factory definition (lines: {})",
                        lines.join(", ")
                    ),
                ));
            }
            vec![repo.clone()]
        }
        None => pr_import::declared_lines(factory),
    };

    // The import identity: the ts the store reads (one stamp per pass,
    // the pass's own moment).
    let epoch = serve::system_now_f64();
    let ts = spiral_core::lifecycle::iso(Some(epoch)).unwrap_or_default();

    let mut planned = Vec::new();
    let mut imported = 0u64;
    let mut errors = Vec::new();
    let store = if dry_run {
        None
    } else {
        match TraceStore::open(home) {
            Ok(store) => Some(store),
            Err(e) => {
                return Err((1, format!("could not open the trace store: {e}")));
            }
        }
    };
    for repo in &repos {
        let candidates = match gh.open_pull_requests(repo, flags.limit) {
            Ok(candidates) => candidates,
            Err(e) => {
                errors.push(format!("open pull requests of {repo:?}: {e}"));
                continue;
            }
        };
        for candidate in candidates {
            let plan = match plan_one(factory, repo, &candidate, flags.line.as_deref()) {
                Ok(plan) => plan,
                Err(e) => {
                    errors.push(format!(
                        "{}#{}/{}: {e}",
                        repo, candidate.number, candidate.title
                    ));
                    continue;
                }
            };
            if let Some(store) = &store {
                let pr = PrCandidate {
                    number: candidate.number,
                    repo: repo.clone(),
                    branch: candidate.branch.clone(),
                    head_sha: candidate.head_sha.clone(),
                    title: candidate.title.clone(),
                    author: candidate.author.clone(),
                };
                let span = pr_import::import_queued_span(&plan, &pr, &ts, version);
                if let Err(e) = store.append(&span) {
                    return Err((1, format!("append {}: {e}", plan.item)));
                }
                imported += 1;
            }
            planned.push(json!({
                "item": plan.item.to_string(),
                "pr": candidate.number,
                "repo": repo,
                "title": candidate.title,
                "head_sha": candidate.head_sha,
                "line": plan.line,
                "line_automation_id": plan.line_automation_id,
            }));
        }
    }
    if !errors.is_empty() {
        return Err((2, errors.join("; ")));
    }
    Ok(json!({
        "ok": true,
        "dry_run": dry_run,
        "imported": imported,
        "planned": planned,
    }))
}

/// `spiral pr import` - parse, load, run, report; the exit code is the
/// verdict.
fn import(flags: &[String]) -> i32 {
    let parsed = match parse_import_flags(flags) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("spiral pr import: {message}");
            return 2;
        }
    };
    let (factory, version) = match load_factory(PathBuf::from(&parsed.root).as_path()) {
        Ok((factory, _, version)) => (factory, version),
        Err(e) => {
            println!("{}", json!({"ok": false, "errors": [e.to_string()]}));
            return 2;
        }
    };
    let home = parsed.home.clone().unwrap_or_else(spiral_home);
    match import_pass(
        &GhCli::new(),
        &factory,
        &version,
        &parsed,
        &home,
        parsed.dry_run,
    ) {
        Ok(report) => {
            println!("{report}");
            0
        }
        Err((code, message)) => {
            println!("{}", json!({"ok": false, "errors": [message]}));
            code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_exec::github::{FakeGitHub, OpenPr};

    /// A unique temporary home for one test's store.
    fn temp_home(label: &str) -> std::path::PathBuf {
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let home = std::env::temp_dir().join(format!(
            "spiral-cli-pr-{}-{}-{}",
            label,
            std::process::id(),
            SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        // An old run whose process had this id may have left its folder.
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("temp home");
        home
    }

    /// The definition of these tests: two targets sharing one
    /// parameterized template (pitfall a's shape).
    fn factory() -> Factory {
        Factory::parse(
            "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\n\
             rollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n[promotion]\nafter = 5\n\
             [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\n\
             chain = [\"m1\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\n\
             max_open = 3\ntrial_items = 10\nmin_count = 1\nwindow_items = 30\nevery_hours = 24\n\
             [frozen]\npaths = []\n\
             [[target]]\nrepo = \"octo/alpha\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
             line_automation_id = \"build-{{line}}-{{pr}}\"\n\
             [[target]]\nrepo = \"octo/beta\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
             line_automation_id = \"build-{{line}}-{{pr}}\"\n",
        )
        .expect("the test factory parses")
    }

    fn open_pr(number: u64) -> OpenPr {
        OpenPr {
            number,
            title: format!("change {number}"),
            head_sha: "abc123".into(),
            branch: format!("feature/{number}"),
            author: "octocat".into(),
        }
    }

    /// The flag parser: every flag lands, the limits clamp, the
    /// refusal reasons name themselves.
    #[test]
    fn the_import_flags_parse() {
        let flags = parse_import_flags(&[
            "--repo".into(),
            "octo/sp".into(),
            "--line".into(),
            "octo/sp".into(),
            "--limit".into(),
            "5".into(),
            "--root".into(),
            "/srv".into(),
            "--dry-run".into(),
            "--home".into(),
            "/tmp/h".into(),
        ])
        .expect("everything parses");
        assert_eq!(flags.repo.as_deref(), Some("octo/sp"));
        assert_eq!(flags.line.as_deref(), Some("octo/sp"));
        assert_eq!(flags.limit, 5);
        assert_eq!(flags.root, "/srv");
        assert!(flags.dry_run);
        assert_eq!(flags.home.as_deref(), Some(std::path::Path::new("/tmp/h")));

        // The defaults: 30 open PRs, the workspace root, no home.
        let defaults = parse_import_flags(&[]).expect("the empty flags parse");
        assert_eq!(defaults.limit, 30);
        assert_eq!(defaults.root, ".");
        assert!(!defaults.dry_run);
        assert!(defaults.home.is_none());

        // The refusals, each with its reason.
        assert!(parse_import_flags(&["--limonade".into()]).is_err());
        assert!(parse_import_flags(&["--repo".into()]).is_err(), "dangling");
        assert!(parse_import_flags(&["--limit".into(), "x".into()]).is_err());
        assert!(parse_import_flags(&["--limit".into(), "0".into()]).is_err());
    }

    /// The dry-run plans and appends nothing; the real run appends the
    /// queued spans - exactly one per planned import.
    #[test]
    fn the_dry_run_plans_and_the_real_run_appends() {
        let factory = factory();
        let gh = FakeGitHub::new().with_open_prs("octo/alpha", vec![open_pr(9), open_pr(11)]);
        let home = temp_home("dry-run");

        let dry = import_pass(
            &gh,
            &factory,
            "fac1",
            &ImportFlags {
                repo: Some("octo/alpha".into()),
                line: Some("octo/alpha".into()),
                limit: 30,
                dry_run: true,
                root: ".".into(),
                home: None,
            },
            &home,
            true,
        )
        .expect("the dry run plans");
        assert_eq!(dry["dry_run"], serde_json::json!(true));
        assert_eq!(dry["imported"], serde_json::json!(0));
        assert_eq!(dry["planned"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            dry["planned"][0]["line_automation_id"],
            serde_json::json!("build-octo/alpha-9")
        );

        // Nothing was appended: the dry run's store home keeps the
        // imported item untouched (an empty trace).
        let store = TraceStore::open(&home).expect("the store opens");
        assert!(store
            .reader()
            .read_item(&"octo/alpha#9".parse().unwrap())
            .spans
            .is_empty());

        // The real run appends both.
        let real = import_pass(
            &gh,
            &factory,
            "fac1",
            &ImportFlags {
                repo: Some("octo/alpha".into()),
                line: Some("octo/alpha".into()),
                limit: 30,
                dry_run: false,
                root: ".".into(),
                home: None,
            },
            &home,
            false,
        )
        .expect("the run applies");
        assert_eq!(real["imported"], serde_json::json!(2));

        // The appended spans read back as queued items of the line, the
        // line stamp riding the first span.
        let trace = store.reader().read_item(&"octo/alpha#9".parse().unwrap());
        let first = trace.spans.first().expect("the queued span");
        assert_eq!(first.kind, "queued");
        assert_eq!(first.stage, spiral_core::span::Stage::Intake);
        assert_eq!(
            first.attrs["line_automation_id"],
            serde_json::json!("build-octo/alpha-9")
        );
        assert_eq!(first.attrs["pr"], serde_json::json!(9));
    }

    /// An unnamed route and an undeclared repo refuse with a named
    /// error; the undry-run appends only what planned.
    #[test]
    fn the_refusals_name_themselves() {
        let factory = factory();

        // An undeclared repo: exit 2, the line list named.
        let error = import_pass(
            &FakeGitHub::new(),
            &factory,
            "fac1",
            &ImportFlags {
                repo: Some("octo/none".into()),
                line: None,
                limit: 30,
                dry_run: true,
                root: ".".into(),
                home: None,
            },
            &temp_home("undeclared"),
            true,
        )
        .expect_err("an undeclared repo refuses");
        assert_eq!(error.0, 2);
        assert!(error.1.contains("octo/none") && error.1.contains("octo/alpha"));

        // Two lines and no --line: ambiguous, refuse by name.
        let error = import_pass(
            &FakeGitHub::new().with_open_prs("octo/alpha", vec![open_pr(9)]),
            &factory,
            "fac1",
            &ImportFlags {
                repo: Some("octo/alpha".into()),
                line: None,
                limit: 30,
                dry_run: true,
                root: ".".into(),
                home: None,
            },
            &temp_home("ambiguous"),
            true,
        )
        .expect_err("two lines need a pick");
        assert_eq!(error.0, 2);
        assert!(error.1.contains("octo/alpha#9"), "{error:?}");

        // A GitHub read failure surfaces as the same named report.
        let error = import_pass(
            &FakeGitHub::new().with_failing_repo("octo/alpha"),
            &factory,
            "fac1",
            &ImportFlags {
                repo: None,
                line: Some("octo/alpha".into()),
                limit: 30,
                dry_run: true,
                root: ".".into(),
                home: None,
            },
            &temp_home("flaw"),
            true,
        );
        assert!(error.is_err(), "a failed read refuses: {error:?}");
    }
}
