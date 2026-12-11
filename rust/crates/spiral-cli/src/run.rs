//! `spiral run` — the reactor loop (ADR-0001 D5, issue #26, V2). The loop
//! that turns spiral from an observer into an actor, one pass at a time:
//!
//!   1. load the factory (both files, validated, versioned); a load error
//!      is printed and exits 2,
//!   2. ingest the daemon log and GitHub,
//!   3. fold every item,
//!   4. collect the keys with `action_done`, `action_shadow` or
//!      `action_abandoned` spans, then call `spiral_core::decide`,
//!   5. execute each action under its capability's effective mode
//!      (ADR-0001 D10),
//!   6. print one JSON pass line to stderr
//!      (`ts`, `items`, `actions`, `done`, `shadow`, `failed`),
//!   7. sleep `--interval` seconds and repeat; `--once` exits after one
//!      pass.
//!
//! Between the execute and report steps the engine analysis starts (issue
//! #37), at most once per `improve.every_hours`, under the improve
//! capability's own effective mode — its rehearsal is no part of the
//! pass's done/shadow/failed counts.
//!
//! An error while handling one item is logged and does not end the loop
//! (per-item isolation); whole-pass errors — the store cannot be opened,
//! or the items cannot even be listed — do end it.

use serde_json::{json, Value};
use spiral_core::decide::{self, Action, Capability};
use spiral_core::defects::{escaped_defect_span, issue_body, link_defects, merged_sha};
use spiral_core::factory::{Factory, Mode};
use spiral_core::release::ReleaseDecision;
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::ItemView;
use spiral_core::verify::parse_criteria;
use spiral_core::watch::watch_actions;
use spiral_exec::agent::OpenCodeRunner;
use spiral_exec::executor::{self, Outcome};
use spiral_exec::github::GhCli;
use spiral_exec::ingest_github::{ingest_github, views_from_store};
use spiral_exec::prober::CurlProber;
use spiral_store::factory_files::{load_factory, load_verifier_prompt};
use spiral_store::health::health_urls_from_home;
use spiral_store::ingest::ingest_daemon;
use spiral_store::regressions::{append_regression, RegressionLine};
use spiral_store::trace::{spiral_home, AppendStatus, TraceStore};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The default seconds between passes (issue #26).
pub const DEFAULT_INTERVAL_SECS: u64 = 30;

/// Run the reactor loop; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    // -- the flags -----------------------------------------------------------
    let mut once = false;
    let mut interval = DEFAULT_INTERVAL_SECS;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--once" => {
                once = true;
                i += 1;
                continue;
            }
            "--interval" => match flags.get(i + 1).and_then(|value| value.parse::<u64>().ok()) {
                Some(seconds) => {
                    interval = seconds;
                    i += 2;
                    continue;
                }
                None => {
                    eprintln!("spiral: --interval requires a number of seconds");
                    return 2;
                }
            },
            other => {
                if let Some(seconds) = other.strip_prefix("--interval=") {
                    match seconds.parse::<u64>() {
                        Ok(parsed) => {
                            interval = parsed;
                            i += 1;
                            continue;
                        }
                        Err(_) => {
                            eprintln!("spiral: --interval {seconds:?} is not a number of seconds");
                            return 2;
                        }
                    }
                }
                eprintln!("spiral: unrecognized flag: {other}");
                return 2;
            }
        }
    }

    // -- the loop ------------------------------------------------------------
    // The verifier's agent runner: built once, from the home's local.toml
    // (`opencode_path`, default `opencode`; issue #29). The health prober
    // of the post-release watch, built once too (issue #34).
    let home = spiral_home();
    let agent = OpenCodeRunner::from_home(&home);
    let prober = CurlProber::new();
    loop {
        // 1. Load the factory. An invalid factory is a configuration
        // problem, not a retry: print it and exit 2 (issue #26).
        let (factory, factory_version) = match load_factory(std::path::Path::new(".")) {
            Ok((factory, _invariants, version)) => (factory, version),
            Err(e) => {
                eprintln!("spiral run: {e}");
                return 2;
            }
        };

        let store = match TraceStore::open(spiral_home()) {
            Ok(store) => store,
            Err(e) => {
                eprintln!("spiral run: could not open the trace store: {e}");
                return 1;
            }
        };
        let now = now_utc();
        // The watch's health URLs, from the home's `local.toml` (issue
        // #34): read per pass, so a config change lands without a restart.
        let health = health_urls_from_home(&home);

        // 2. Ingest the daemon log and GitHub. A daemon-log hiccup is
        // logged and the pass carries on — the store may still act, and
        // the action-key idempotency keeps any repeat effect from
        // happening twice.
        let dir = match crate::serve::resolve_daemon_dir("") {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from("no-daemon-directory-found"),
        };
        if let Err(e) = ingest_daemon(&store, &dir, &factory_version) {
            eprintln!("spiral run: daemon ingest: {e}");
        }

        let gh = GhCli::new();
        if let Ok(views) = views_from_store(&store) {
            let report =
                ingest_github(&store, &gh, &factory.target, &views, &factory_version, &now);
            if report.errors > 0 {
                eprintln!(
                    "spiral run: GitHub ingest had {} item error(s)",
                    report.errors
                );
            }
        }

        // 3. Fold every item — fresh, so this pass's own GitHub facts
        // (`pr_opened` with its head SHA) count in the decision.
        let views = match views_from_store(&store) {
            Ok(views) => views,
            Err(e) => {
                eprintln!("spiral run: could not fold work items: {e}");
                return 1;
            }
        };

        // 4. The settled keys and the capability evidence, then decide:
        // the pass's span history feeds the verdict rules (issue #29).
        let (done_keys, evidence) = action_history(&store);
        let mut actions = decide::decide(&views, &done_keys, &evidence, &factory);
        // 4b. The post-release watch (issue #34, ADR-0001 D7): probes,
        // rollbacks, healthy confirmations and rollback issues per
        // watched target, decided from the same span history — its
        // item-less fleet spans included — and executed under the
        // rollback capability's effective mode like any other action.
        actions.extend(watch_actions(
            &evidence, &factory, &health, &now, &done_keys,
        ));

        // 5. Execute each decision under the effective mode of its
        // capability (ADR-0001 D10): the factory's base mode, promoted or
        // demoted by the capability's evidence. The verifier's prompt
        // template is the factory's `prompts/verifier.md` — a missing
        // file renders the empty template and the run of it fails once
        // per pass until it is restored (issue #29).
        let template = match load_verifier_prompt(Path::new(".")) {
            Ok(text) => text,
            Err(e) => {
                eprintln!("spiral run: could not read factory/prompts/verifier.md: {e}");
                String::new()
            }
        };
        let (mut done, mut shadow, mut failed) = (0u64, 0u64, 0u64);
        for action in &actions {
            let capability = action.capability();
            let mode = effective_mode(&factory, capability, &evidence);
            match executor::execute(
                action,
                mode,
                &store,
                &gh,
                &agent,
                &prober,
                &template,
                &factory.models.chain,
                &now,
                &factory_version,
            ) {
                Outcome::Done => done += 1,
                Outcome::Shadow => shadow += 1,
                Outcome::Failed => failed += 1,
                Outcome::Skipped => {}
            }
        }

        // 5b. The release decisions (issue #33, ADR-0001 D7): one per
        // target, evaluated fresh each pass through the same
        // gather-and-decide step the release-check command prints,
        // executed — or shadowed — under the release capability's
        // effective mode. Their outcomes count in the pass report like
        // any other action's; a Hold performs nothing.
        for target in &factory.target {
            let (decision, target_sha) = crate::release_check::decision_of_target(
                &factory, target, &gh, &views, &evidence, &now,
            );
            let ReleaseDecision::Ship { tag, items, notes } = decision else {
                continue;
            };
            let action = Action::PublishRelease {
                repo: target.repo.clone(),
                tag,
                target_sha,
                notes,
                items,
            };
            // A key settled by an earlier pass (a shadow, a done, an
            // abandoned) is not re-executed — the same rule the decided
            // actions above went through in `decide`; the executor
            // re-checks the store either way.
            if done_keys.contains(&action.key()) {
                continue;
            }
            let mode = effective_mode(&factory, Capability::Release, &evidence);
            match executor::execute(
                &action,
                mode,
                &store,
                &gh,
                &agent,
                &prober,
                &template,
                &factory.models.chain,
                &now,
                &factory_version,
            ) {
                Outcome::Done => done += 1,
                Outcome::Shadow => shadow += 1,
                Outcome::Failed => failed += 1,
                Outcome::Skipped => {}
            }
        }

        // 5c. Escaped-defect linking (issue #35, ADR-0001 D8): the pass's
        // own facts count, so this runs after the fold below is read —
        // the same fresh `views` the decisions above used.
        let (linked, recorded) = link_defect_pass(&store, &views, &factory_version, &now);
        if linked > 0 {
            eprintln!(
                "spiral run: {linked} escaped defect(s) linked, {recorded} ledger line(s) written"
            );
        }

        // 5d. The engine analysis (issue #37): at most once per
        // `improve.every_hours`, read from the newest `analysis_run`
        // span. The pass reuses the analyze command's flow, under the
        // improve capability's effective mode; its counts ride in the
        // pass's own `analysis_run` span only.
        if spiral_core::signatures::analysis_due(&evidence, &now, factory.improve.every_hours) {
            let counts = crate::analyze::analyze_pass(
                &store,
                &gh,
                &agent,
                &factory,
                &factory_version,
                &now,
                false,
            );
            if counts.opened > 0 || counts.shadow > 0 || counts.failed > 0 {
                eprintln!(
                    "spiral run: analysis opened {}, shadowed {}, failed {} (unusable {}, rejected {})",
                    counts.opened, counts.shadow, counts.failed, counts.unusable, counts.rejected
                );
            }
        }

        // 6. One JSON pass line, to stderr (the loop's stdout stays free).
        eprintln!(
            "{}",
            json!({
                "ts": now,
                "items": views.len(),
                "actions": actions.len(),
                "done": done,
                "shadow": shadow,
                "failed": failed,
            })
        );

        // 7. Bounded polling: the interval between passes (ADR-0001 D5);
        // `--once` exits after the first pass.
        if once {
            return 0;
        }
        std::thread::sleep(Duration::from_secs(interval));
    }
}

/// The capability's effective mode for this pass: its
/// [`decide::base_mode`] in `factory`, reconciled with the evidence spans
/// of the whole item history ([`decide::effective_mode`]). The analyze
/// command reads the improve capability's with it (issue #37).
pub(crate) fn effective_mode(factory: &Factory, capability: Capability, evidence: &[Span]) -> Mode {
    decide::effective_mode(
        decide::base_mode(factory, capability),
        capability,
        evidence,
        factory.promotion.after,
    )
}

/// The action history of the store: every span (sorted by `ts`, then `id`,
/// the store reader's order) and the action keys already settled with an
/// `action_done`, `action_shadow` or `action_abandoned` span ([`decide`]
/// skips them). A store that cannot be listed has no history — the pass
/// decides from the fold alone, and the executor's own key guard keeps a
/// repeat effect from happening. The release decisions read the span
/// history too, for the soaked items and the last rollback (issue #33).
pub(crate) fn action_history(store: &TraceStore) -> (HashSet<String>, Vec<Span>) {
    let mut spans = Vec::new();
    match store.list_items() {
        Ok(items) => {
            for item in items {
                spans.extend(store.read_item(&item).spans);
            }
        }
        Err(e) => eprintln!("spiral run: could not list work items: {e}"),
    }
    // The fleet file holds the item-less spans — the watch's probes and
    // deploy facts, and the watch actions' own key-guarding spans
    // (issue #34) — and they decide like any other span.
    spans.extend(store.fleet_spans());
    spans.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));

    let mut done_keys: HashSet<String> = HashSet::new();
    for span in &spans {
        if decide::is_settled_kind(&span.kind) {
            if let Some(key) = span.attrs.get("key").and_then(Value::as_str) {
                done_keys.insert(key.to_string());
            }
        }
    }
    (done_keys, spans)
}

/// One escaped-defect linking pass (issue #35, ADR-0001 D8): the store's
/// span history feeds the pure `link_defects`, and every link becomes an
/// `escaped_defect` span on its cause item (the store drops repeats — a
/// linked defect appends nothing on a later pass) and earns one line in
/// the repo's regression ledger, carrying the cause issue's
/// acceptance-criteria text and the merged SHA; the ledger records a
/// `(cause, kind, evidence)` once, so offering the same link again
/// appends nothing. Returns `(linked, recorded)`: how many spans and
/// ledger lines this pass appended. An error for one link is logged and
/// does not stop the pass (per-item isolation, ADR-0001 D5).
fn link_defect_pass(
    store: &TraceStore,
    views: &[(ItemRef, ItemView)],
    factory_version: &str,
    now: &str,
) -> (usize, usize) {
    // The store's item spans, as the linker reads them: per item, in the
    // reader's order (`ts`, then `id`).
    let mut spans_by_item: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    let items = match store.list_items() {
        Ok(items) => items,
        Err(e) => {
            eprintln!("spiral run: escaped-defect linking: could not list work items: {e}");
            return (0, 0);
        }
    };
    for item in items {
        spans_by_item.insert(item.clone(), store.read_item(&item).spans);
    }
    let links = link_defects(views, &spans_by_item, &store.fleet_spans());
    let (mut linked, mut recorded) = (0usize, 0usize);
    for link in links {
        let spans = spans_by_item.get(&link.cause).cloned().unwrap_or_default();
        let span = escaped_defect_span(&link, now, factory_version);
        match store.append(&span) {
            Ok(AppendStatus::Appended) => linked += 1,
            Ok(AppendStatus::Duplicate) => {} // linked on an earlier pass
            Err(e) => {
                eprintln!("spiral run: escaped-defect linking: {}: {e}", link.cause);
                continue; // the ledger rides on the trace; no span, no line
            }
        }
        // The cause issue's acceptance-criteria text: the criteria
        // parsed from the issue's recorded body, joined in order; the
        // ledger line carries it for the replay to check against later.
        let criteria = issue_body(&spans)
            .map(|body| {
                parse_criteria(&body)
                    .into_iter()
                    .map(|criterion| criterion.text)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        let line = RegressionLine {
            cause: link.cause.to_string(),
            kind: link.kind.as_str().to_string(),
            evidence: link.evidence,
            criteria,
            sha: merged_sha(&spans),
        };
        match append_regression(store.home(), &link.cause, &line) {
            Ok(true) => recorded += 1,
            Ok(false) => {} // recorded on an earlier pass
            Err(e) => {
                eprintln!("spiral run: regression ledger for {}: {e}", link.cause);
            }
        }
    }
    (linked, recorded)
}

/// One pass's timestamp, RFC 3339 UTC (`lifecycle::iso`); empty when the
/// clock cannot be read — an action span with an empty `ts` is a rejected
/// span, but that only happens on a broken clock, and the store logs it.
/// The release-check command stamps its gather with it too (issue #33).
pub(crate) fn now_utc() -> String {
    spiral_core::lifecycle::iso(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs_f64()),
    )
    .unwrap_or_default()
}

/// A minimal factory for the release-decision tests (issue #33): one
/// target with a soak path, `release = "tag"`, the D7 quiet window of
/// 5 minutes. Parsed with [`Factory::parse`], so the test also proves
/// `soak_paths` is accepted on `[[target]]`.
#[cfg(test)]
pub(crate) fn test_factory() -> Factory {
    let text = r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10

[improve]
max_open = 5
trial_items = 2

[frozen]
paths = ["scripts/ci.sh"]

[[target]]
repo = "octo/sp"
default_branch = "master"
release = "tag"
cd = false
soak_paths = ["nyx-agent/**"]
"#;
    Factory::parse(text).expect("the test factory parses")
}
