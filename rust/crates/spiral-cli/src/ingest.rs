//! `spiral ingest` — one ingest pass of the daemon logs and ledger into
//! the trace store (ADR-0001 F3, issue #13). Prints the report as one JSON
//! line with the keys `read`, `appended`, `duplicates`, `parse_errors`.
//! The daemon directory is resolved the same way `spiral serve` resolves
//! it; a missing directory is a healthy, all-zero pass (exit 0), not an
//! error.
//!
//! With `--github` (ADR-0001 F6, issue #16) the pass continues after the
//! daemon ingest: the items are folded, and the pull requests, CI results,
//! merges, closed issues and releases of the still-moving items are read
//! through the `gh` CLI and appended as `github` spans — a second JSON
//! line with the keys `considered`, `appended`, `duplicates`, `errors`.
//! Without the flag the behaviour is unchanged.
//!
//! Spans are stamped with the factory version of the checkout the command
//! runs in (ADR-0001 D9, issue #15): `factory/` under the current
//! directory. When those files cannot be loaded, spans are stamped
//! "unversioned" and a warning goes to stderr; the pass itself still runs.

use serde_json::json;
use spiral_store::factory_files::load_factory;
use spiral_store::ingest::ingest_daemon;
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::PathBuf;

use crate::serve;
use spiral_exec::github::GhCli;
use spiral_exec::ingest_github::{ingest_github, views_from_store};

/// The factory version stamped when `factory/` cannot be loaded
/// (issue #15, ADR-0001 D9: every span carries a factory version).
pub const UNVERSIONED: &str = "unversioned";

/// Run one ingest pass; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    let mut daemon_dir = None;
    let mut github_pass = false;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--daemon-dir" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => daemon_dir = Some(value.clone()),
                    None => {
                        eprintln!("spiral: --daemon-dir requires a value");
                        return 2;
                    }
                }
            }
            "--github" => github_pass = true,
            other => match other.strip_prefix("--daemon-dir=") {
                Some(value) => daemon_dir = Some(value.to_string()),
                None => {
                    eprintln!("spiral: unrecognized flag: {other}");
                    return 2;
                }
            },
        }
        i += 1;
    }

    // Flag wins; otherwise the same chain `spiral serve` walks. Nothing
    // found (or the flag pointing nowhere): ingest a directory that does
    // not exist — the pass sees zero files and prints an all-zero report.
    let dir = match daemon_dir {
        Some(dir) => PathBuf::from(dir),
        None => match serve::resolve_daemon_dir("") {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from("no-daemon-directory-found"),
        },
    };

    let store = match TraceStore::open(spiral_home()) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral ingest: could not open the trace store: {e}");
            return 1;
        }
    };

    // The trace store's initialization (issue #3913): pending schema
    // migrations run once, before the pass reads or appends. Fail-open,
    // the same posture the pass keeps: the reads tolerate legacy shapes,
    // the next start retries the move.
    match spiral_store::migrate::initialize(&store.home().to_path_buf()) {
        Ok(report) => {
            for step in &report.applied {
                eprintln!(
                    "spiral ingest: trace store migrated {} -> {} ({}): {} span(s), \
                     {} line(s) changed",
                    step.from, step.to, step.name, step.report.spans, step.report.changed
                );
            }
        }
        Err(e) => {
            eprintln!("spiral ingest: trace store initialization failed (continuing): {e}");
        }
    }

    // The factory version of the checkout the command runs in and the
    // factory's targets, which feed the deploy-run ingest (issue #34); a
    // home without a loadable factory still ingests — the spans are
    // stamped "unversioned" instead (issue #15, ADR-0001 D9) and no
    // target is watched.
    let (factory, factory_version) = match load_factory(std::path::Path::new(".")) {
        Ok((factory, _, version)) => (Some(factory), version),
        Err(e) => {
            eprintln!(
                "spiral ingest: warning: factory files could not be loaded ({}); \
                 stamping spans as {UNVERSIONED:?}",
                e
            );
            (None, UNVERSIONED.to_string())
        }
    };
    let no_targets: Vec<spiral_core::factory::Target> = Vec::new();
    let targets = factory
        .as_ref()
        .map(|factory| factory.target.as_slice())
        .unwrap_or(&no_targets);
    // The review gate's write set (issue #129): empty when no factory is
    // loadable — the gate then cannot validate any reviewer, which is the
    // safe direction for it to fail in.
    let no_authors: Vec<String> = Vec::new();
    let trusted_authors = factory
        .as_ref()
        .map(|factory| factory.trusted_authors.as_slice())
        .unwrap_or(&no_authors);

    match ingest_daemon(&store, &dir, &factory_version, None) {
        Ok(report) => {
            println!(
                "{}",
                json!({
                    "read": report.read,
                    "appended": report.appended,
                    "duplicates": report.duplicates,
                    "parse_errors": report.parse_errors,
                })
            );
        }
        Err(e) => {
            eprintln!("spiral ingest: {e}");
            return 1;
        }
    }

    if !github_pass {
        trigger_line(&store);
        return 0;
    }

    // -- the GitHub pass (ADR-0001 F6, issue #16) ---------------------------
    // The items are folded after the daemon ingest, then read through the
    // gh CLI: pull requests, CI results, merges, closed issues and releases
    // become `github` spans. Per-item errors are counted, not fatal; the
    // report is the pass's second JSON line.
    let views = match views_from_store(&store) {
        Ok(views) => views,
        Err(e) => {
            eprintln!("spiral ingest: could not fold work items: {e}");
            return 1;
        }
    };
    let github_report = ingest_github(
        &store,
        &GhCli::new(),
        targets,
        trusted_authors,
        &views,
        &factory_version,
        factory.as_ref().and_then(|factory| factory.flags.as_ref()),
        factory
            .as_ref()
            .and_then(|factory| factory.confidence_gate.as_ref()),
        &now_utc(),
    );
    println!(
        "{}",
        json!({
            "considered": github_report.considered,
            "appended": github_report.appended,
            "duplicates": github_report.duplicates,
            "errors": github_report.errors,
        })
    );
    trigger_line(&store);
    0
}

/// The trigger engine's event pass (issue #131): after the ingest has
/// appended its spans, the store — when the trigger artifact is present
/// — folds the new vocabulary spans through the enabled rules, records
/// the merge handoffs, moves the stages and appends the dispatches,
/// and one `{"triggers": …}` line joins the report's JSON lines. The
/// pass is strictly opt-in: without the artifact no line is added at
/// all — the ingest's output is exactly what it was before — and a
/// pass failure is reported on stderr while the ingest itself still
/// succeeds.
fn trigger_line(store: &TraceStore) {
    match spiral_store::trigger_state::evaluate_pass(store) {
        Ok(spiral_store::trigger_state::PassOutcome::Absent) => {}
        Ok(spiral_store::trigger_state::PassOutcome::Done(report)) => {
            println!(
                "{}",
                json!({
                    "triggers": {
                        "items_scanned": report.items_scanned,
                        "events": report.events,
                        "dispatches": report.dispatches,
                        "fired": report.fired,
                        "skipped_stale": report.skipped_stale,
                        "handoffs": report.handoffs,
                        "stage_moves": report.stage_moves,
                        "duplicates": report.duplicates,
                    }
                })
            );
        }
        Err(e) => eprintln!("spiral ingest: trigger pass failed: {e}"),
    }
}

/// The ingest time as an RFC 3339 UTC timestamp (the `lifecycle::iso` form);
/// empty when the clock cannot be read — the release window then simply has
/// no upper bound, and the spans keep their GitHub timestamps regardless
/// (issue #16: `ts` is the fact's, not the ingest's).
fn now_utc() -> String {
    spiral_core::lifecycle::iso(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs_f64()),
    )
    .unwrap_or_default()
}
