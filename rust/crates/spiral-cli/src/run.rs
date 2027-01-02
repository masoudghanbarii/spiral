//! `spiral run` - the reactor loop (ADR-0001 D5, issue #26, V2). The loop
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
//! capability's own effective mode - its rehearsal is no part of the
//! pass's done/shadow/failed counts. After it the experiment ledger runs
//! (issue #38): merged improvements start their trial, filled trials get
//! their verdict, and a revert emits its issue - the ledger's own spans
//! ride outside the done/shadow/failed counts like the analysis's.
//!
//! An error while handling one item is logged and does not end the loop
//! (per-item isolation); whole-pass errors - the store cannot be opened,
//! or the items cannot even be listed - do end it.

use serde_json::{json, Value};
use spiral_core::action_catalog::RunContext;
use spiral_core::decide::{self, Action, Capability};
use spiral_core::defects::{escaped_defect_span, issue_body, link_defects, merged_sha};
use spiral_core::experiment::{self, Decision, Experiment, ExperimentStatus, EXPERIMENT_STARTED};
use spiral_core::factory::{Factory, Mode, WatchdogConfig};
use spiral_core::release::ReleaseDecision;
use spiral_core::run_control;
use spiral_core::scorecard::{scorecards, Scorecard};
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::ItemView;
use spiral_core::verify::parse_criteria;
use spiral_core::watch::watch_actions;
use spiral_exec::agent::{AgentRunner, OpenCodeRunner};
use spiral_exec::executor::{self, Outcome};
use spiral_exec::github::{GhCli, GitHub};
use spiral_exec::ingest_github::{ingest_github, views_from_store};
use spiral_exec::prober::{CurlProber, Prober};
use spiral_store::factory_files::{load_factory, load_verifier_prompt};
use spiral_store::health::health_urls_from_home;
use spiral_store::ingest::ingest_daemon;
use spiral_store::regressions::{append_regression, RegressionLine};
use spiral_store::trace::{spiral_home, AppendStatus, TraceStore};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The chain a pass dispatches: [`switched_chain`] without the paused
/// entries (issue #5115).
pub(crate) fn effective_chain(factory: &Factory) -> Vec<String> {
    spiral_core::model_fallback::active_chain(&switched_chain(factory), &factory.models.paused)
}

/// The workspace's effective model chain (issue #199): when the
/// workspace is enrolled and the canonical flag is on, the committed
/// switch source takes the head slot of the factory chain; any gate
/// closed - flag off, unenrolled, no committed source, or a store that
/// cannot be opened or read - leaves the factory chain exactly as it
/// was, so a flag-off worker dispatches byte-identically however the
/// state file was edited, and the factory chain is always the floor.
/// The switch store is only opened (its directory may be created) on
/// the flag-on enrolled path - a closed gate touches nothing.
fn switched_chain(factory: &Factory) -> Vec<String> {
    let flag = spiral_core::switches::flag_enabled_env();
    if !flag || !factory.switch.enrolled {
        return factory.models.chain.clone();
    }
    spiral_store::switch_store::SwitchStore::open(spiral_home())
        .ok()
        .and_then(|store| store.state().ok())
        .map(|state| {
            spiral_core::switches::effective_chain(
                &factory.models.chain,
                factory.switch.enrolled,
                state.source.as_deref(),
                flag,
            )
        })
        .unwrap_or_else(|| factory.models.chain.clone())
}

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
    // One reactor per data folder (issue #5304).
    let _owner = match spiral_store::owner_lock::claim(&home, "run") {
        Ok(owner) => owner,
        Err(why) => {
            eprintln!("spiral run: {why}");
            return 1;
        }
    };
    let agent = OpenCodeRunner::from_home(&home);
    let prober = CurlProber::new();
    // The required-check readiness warning of issue #237: once per
    // process, on the first pass that has in-flight work.
    let mut required_check_warned = false;

    // Main-process hang watchdog (issue #4420): sample progress age on a
    // dedicated thread for the lifetime of the scheduler loop. Detection
    // keys on progress age, never on liveness of this process.
    let (watchdog_cfg, watchdog_version) = load_factory(std::path::Path::new("."))
        .map(|(f, _, v)| (f.watchdog, v))
        .unwrap_or_else(|_| (WatchdogConfig::default(), "unloaded".to_string()));
    spiral_store::progress::global().touch_loop();
    let watchdog_store = match TraceStore::open(spiral_home()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("spiral run: could not open the trace store: {e}");
            return 1;
        }
    };
    let _watchdog = crate::watchdog::spawn(watchdog_store, watchdog_cfg, watchdog_version);

    loop {
        // Progress heartbeat: every scheduler iteration touches it.
        spiral_store::progress::global().touch_loop();
        spiral_store::progress::persist_global_progress();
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
        // Harden the secrets directory before the reactor can dispatch
        // runs that receive credentials (issue #3154). A missing native
        // ACL binding or failed DACL hardening aborts startup (exit 2),
        // never falling back to unprotected secret storage. Volumes
        // without ACL support record the distinct WarningNoAcl state and
        // refuse secret writes.
        let secrets_hardening = match spiral_store::factory_files::validate_secrets_startup(
            &home,
            spiral_store::secrets::default_backend(),
        ) {
            Ok(hardening) => hardening,
            Err(e) => {
                eprintln!("spiral run: {e}");
                return 2;
            }
        };
        let hardening_ts = now_utc();
        let hardening_span = spiral_core::secrets::hardening_span(
            None,
            None,
            &hardening_ts,
            &factory_version,
            &secrets_hardening,
        );
        if let Err(e) = store.append(&hardening_span) {
            eprintln!("spiral run: could not record secrets hardening span: {e}");
        }
        eprintln!(
            "spiral run: secrets directory hardening: {}",
            secrets_hardening.label()
        );
        // The workspace's effective model chain (issue #199): the
        // committed switch source takes the head slot on the enrolled
        // flag-on path; every closed gate leaves the factory chain
        // byte-identical. One computation per pass, passed to every
        // dispatch site.
        let chain = effective_chain(&factory);
        let now = now_utc();
        // The watch's health URLs, from the home's `local.toml` (issue
        // #34): read per pass, so a config change lands without a restart.
        let health = health_urls_from_home(&home);

        // 2. Ingest the daemon log and GitHub. A daemon-log hiccup is
        // logged and the pass carries on - the store may still act, and
        // the action-key idempotency keeps any repeat effect from
        // happening twice.
        let dir = match crate::serve::resolve_daemon_dir("") {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from("no-daemon-directory-found"),
        };
        if let Err(e) = ingest_daemon(&store, &dir, &factory_version, None) {
            eprintln!("spiral run: daemon ingest: {e}");
        }

        // The trace store's maintenance (issue #4680): the scheduler's
        // pass runs on the store's own recorded cadence, right after the
        // ingest tail it compacts, before the fold reads. A hiccup is
        // logged and the pass carries on - the ingest's own contract.
        if let Err(e) = crate::maintain::tick(&store) {
            eprintln!("spiral run: trace maintenance: {e}");
        }

        let gh = GhCli::new();
        if let Ok(views) = views_from_store(&store) {
            let report = ingest_github(
                &store,
                &gh,
                &factory.target,
                &factory.trusted_authors,
                &views,
                &factory_version,
                factory.flags.as_ref(),
                factory.confidence_gate.as_ref(),
                &now,
            );
            // The required-check readiness warning (issue #237): the
            // verifier's verdict holds a merge only while branch
            // protection requires the `spiral/verify` status check. Once
            // per process, when in-flight work exists (an empty store's
            // pass reads nothing and calls nothing), each target with
            // in-flight work is read; a missing or unreadable required
            // check warns - the operator's factory-definition duty, the
            // run never fails on it.
            if !views.is_empty() && !required_check_warned {
                required_check_warned = true;
                warn_required_checks(&gh, &factory, &views);
            }
            if report.errors > 0 {
                eprintln!(
                    "spiral run: GitHub ingest had {}",
                    spiral_core::plural::count_phrase(report.errors, "item error", "item errors")
                );
            }
        }

        // 2c. The Git sync plane's reconciliation (issue #182): the
        // bounded pass over the open PR rows, due-gated by the reconcile
        // state's own gap and backoff. The `sync/` artifact's absence is
        // silence (the observe-first activation, `spiral sync up`); a
        // replica holding the coordination lock skips the pass and the
        // next one takes it.
        let sync_store = spiral_store::sync::SyncStore::open(&home);
        if sync_store.present() {
            // The sync store's fold: the same one-pass read the ingest
            // ran above (the batch layer's query), now for the reconcile
            // decisions of this pass.
            if let Ok(views) = views_from_store(&store) {
                match spiral_exec::sync_reconcile::run_reconcile_pass(
                    spiral_exec::sync_reconcile::ReconcilePass {
                        store: &store,
                        sync_store: &sync_store,
                        gh: &gh,
                        targets: &factory.target,
                        views: &views,
                        bounds: spiral_core::sync::ReconcileBounds::default(),
                        force: false,
                        now: spiral_core::scorecard::rfc3339_utc_to_epoch(&now).unwrap_or_default(),
                        now_utc: &now,
                        factory_version: &factory_version,
                    },
                ) {
                    Ok(report) if report.has_errors() => {
                        eprintln!(
                            "spiral run: reconcile surfaced {} sync error row(s)",
                            report.errors.len()
                        );
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("spiral run: reconcile: {e}"),
                }
            }
        }

        // 3. Fold every item - fresh, so this pass's own GitHub facts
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
        // 4b. The delivery playbook's gate (issue #231): every folded
        // item the gate currently refuses - a blocking step without a
        // passing outcome for its head SHA - gets its refusal span in
        // the store, deduped by id, so the evidence of the later passes
        // carries the hold whatever the parked decision did. Recorded
        // before the actions execute, exactly like the decisions above.
        if let Some(playbook) = factory
            .runbook
            .as_ref()
            .and_then(|book| book.delivery.as_ref())
        {
            for (item, view) in &views {
                let Some(sha) = view.head_sha.as_deref().filter(|sha| !sha.is_empty()) else {
                    continue;
                };
                let gate = spiral_core::runbook::check_delivery_gate(
                    playbook,
                    &spiral_core::runbook::item_spans(&evidence, item),
                    sha,
                );
                let span = match spiral_core::runbook::gate_blocked_span(
                    &gate,
                    item,
                    sha,
                    &now,
                    &factory_version,
                ) {
                    Some(span) => span,
                    None => continue,
                };
                match store.append(&span) {
                    Ok(AppendStatus::Appended) => eprintln!(
                        "spiral run: runbook gate refused {}: {}",
                        item,
                        span.attrs
                            .get("reason")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or(""),
                    ),
                    Ok(AppendStatus::Duplicate) => {}
                    Ok(AppendStatus::Superseded) => {}
                    Err(e) => eprintln!("spiral run: runbook gate span: {e}"),
                }
            }
        }
        // 4b. The post-release watch (issue #34, ADR-0001 D7): probes,
        // rollbacks, healthy confirmations and rollback issues per
        // watched target, decided from the same span history - its
        // item-less fleet spans included - and executed under the
        // rollback capability's effective mode like any other action.
        actions.extend(watch_actions(
            &evidence, &factory, &health, &now, &done_keys,
        ));

        // 5. Execute each decision under the effective mode of its
        // capability (ADR-0001 D10): the factory's base mode, promoted or
        // demoted by the capability's evidence. The verifier's prompt
        // template is the factory's `prompts/verifier.md` - a missing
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
        let scope = factory_scope(&factory);
        // The desktop lifecycle (issue #1561): the daemon's provider is
        // the only way a run gets an isolated Linux desktop, and the
        // capability mode gates it - off provisions nothing, shadow runs
        // the detection and the budget validation but starts no VM, and
        // on provisions before the agent run that asks and tears down
        // after it, whatever the outcome. The manager is per pass (the
        // factory can change between passes); its detection ran at
        // startup and its `desktop.json` reaping rides on first use.
        let desktop_mode = factory.modes.desktop;
        let desktop_manager = if desktop_mode == Mode::Off {
            None
        } else {
            Some(build_desktop_manager(
                &factory,
                &factory_version,
                &store,
                &home,
            ))
        };
        for action in &actions {
            let capability = action.capability();
            let mode = effective_mode(&factory, capability, &evidence);
            // The lifecycle ledger (issue #339): the item's trail's
            // newest lifecycle command steers this dispatch - a cancel
            // denies the action through the catalog's cancellation flag
            // (the refusal is recorded on the trail, never an effect),
            // and a pause holds the item at the boundary: its actions
            // are not dispatched this pass, and the next pass runs
            // them once the resume lands. The read is fresh per action
            // - the same seam the executor's idempotency check rides -
            // so a pause or cancel takes effect at the next boundary,
            // not the next pass.
            // A trail that cannot be read holds the item like a pause: a
            // lost cancel must not let the action run (issue #4679).
            let lifecycle_command = match action.item() {
                Some(item) => match lifecycle_command_of(&store, item) {
                    Ok(command) => command,
                    Err(e) => {
                        eprintln!("spiral run: {item}: trail unreadable, held: {e}");
                        continue;
                    }
                },
                None => None,
            };
            if lifecycle_command == Some(run_control::RunCommand::Pause) {
                continue;
            }
            // The dispatch context (issue #207): the factory's targets
            // in scope, the merge gate closed - no merge-class action
            // is decided into this loop, and the catalog seals one if
            // it ever is.
            let mut run_ctx = RunContext::guarded(mode, scope.iter().cloned())
                .with_verifier_models(factory.models.pinned_verifiers());
            if lifecycle_command == Some(run_control::RunCommand::Cancel) {
                run_ctx = run_ctx.cancelled();
            }
            // The desktop lifecycle (issue #1561): the agent run that
            // gets a desktop asks for one through the factory's desktop
            // mode, before its dispatch - provision, boot, spans - and
            // the desktop is torn down after the dispatch, whatever the
            // outcome. Shadow runs the detection and the budget
            // validation (the manager's `provision` refuses on both) but
            // starts no VM; off never gets here. A refusal is reported
            // and the action still dispatches - the desktop is a
            // resource, never a gate.
            let desktop_handle = if desktop_mode == Mode::Shadow {
                shadow_desktop_check(&desktop_manager, action.item());
                None
            } else if matches!(action, Action::RunVerifier { .. }) {
                provision_for_action(&desktop_manager, action.item())
            } else {
                None
            };
            let outcome = executor::execute(
                action,
                &run_ctx,
                &store,
                &gh,
                &agent,
                &prober,
                &template,
                &chain,
                &now,
                &factory_version,
                None,
            );
            if let Some(handle) = &desktop_handle {
                if let Some(manager) = &desktop_manager {
                    let _ = manager.teardown(handle);
                }
            }
            // The delivery playbook's review outcomes (issue #231): a
            // verifier pass that judged is the verify stage's fresh,
            // distinct-agent review the playbook's independent-review
            // steps ask for. Its verdict - read off the trail the
            // executor just wrote - records one passing (or failing)
            // outcome per blocking review step, head SHA stamped, so
            // the gate either holds on an honest failure or releases
            // on the next fold. A factory without a playbook records
            // nothing.
            if let (Action::RunVerifier { item, sha, .. }, executor::Outcome::Done) =
                (action, &outcome)
            {
                record_review_outcomes(&factory, &store, item, sha, &now, &factory_version);
            }
            match outcome {
                Outcome::Done => done += 1,
                Outcome::Shadow => shadow += 1,
                Outcome::Failed => failed += 1,
                Outcome::Skipped => {}
            }
        }

        // 5b. The release decisions (issue #33, ADR-0001 D7): one per
        // target, evaluated fresh each pass through the same
        // gather-and-decide step the release-check command prints,
        // executed - or shadowed - under the release capability's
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
            // abandoned) is not re-executed - the same rule the decided
            // actions above went through in `decide`; the executor
            // re-checks the store either way.
            if done_keys.contains(&action.key()) {
                continue;
            }
            let mode = effective_mode(&factory, Capability::Release, &evidence);
            // The dispatch context (issue #207): the factory's targets
            // in scope, and the merge gate attested - the
            // `ReleaseDecision::Ship` above is the guarded routine's
            // verdict that the full D7 gate sequence (the merge, the
            // soak, the review, the quiet window) is behind the publish.
            let run_ctx = RunContext::guarded(mode, scope.iter().cloned()).with_gate_open();
            match executor::execute(
                &action,
                &run_ctx,
                &store,
                &gh,
                &agent,
                &prober,
                &template,
                &chain,
                &now,
                &factory_version,
                None,
            ) {
                Outcome::Done => done += 1,
                Outcome::Shadow => shadow += 1,
                Outcome::Failed => failed += 1,
                Outcome::Skipped => {}
            }
        }

        // 5c. Escaped-defect linking (issue #35, ADR-0001 D8): the pass's
        // own facts count, so this runs after the fold below is read -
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
        // pass's own `analysis_run` span only. The RSI runbook's
        // circuit breakers (issue #231) read the pass first: a tripped
        // breaker parks the loop with its reason span and starts
        // nothing, until the state folds back under the thresholds.
        if spiral_core::signatures::analysis_due(&evidence, &now, factory.improve.every_hours) {
            let mut rsi_reason = None;
            if let Some(rsi) = factory.runbook.as_ref().and_then(|book| book.rsi.as_ref()) {
                let state = spiral_core::runbook::rsi_state_from_spans(&evidence);
                if let spiral_core::runbook::CircuitGate::Tripped { reason } =
                    spiral_core::runbook::check_rsi_runbook(rsi, &state)
                {
                    rsi_reason = Some(reason);
                }
            }
            match rsi_reason {
                Some(reason) => {
                    let span =
                        spiral_core::runbook::rsi_parked_span(&reason, &now, &factory_version);
                    match store.append(&span) {
                        Ok(AppendStatus::Appended) => {
                            eprintln!("spiral run: rsi loop parked: {reason}")
                        }
                        Ok(AppendStatus::Duplicate) | Ok(AppendStatus::Superseded) => {}
                        Err(e) => eprintln!("spiral run: rsi parked span: {e}"),
                    }
                }
                None => {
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
            }
        }

        // 5e. The experiment ledger (issue #38, ADR-0001 D8 H3): merged
        // improvements start their trial, trials past their window get
        // their verdict - and a revert emits its issue through the usual
        // action executor, under the improve capability's effective mode.
        experiment_pass(
            &store,
            &gh,
            &agent,
            &prober,
            &template,
            &factory,
            &chain,
            &evidence,
            &done_keys,
            &factory_version,
            &now,
        );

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
        // Sleeping between passes is expected quiet time: touch progress
        // each second so a long `--interval` is never mistaken for a stall,
        // while a wedged pass body stops touching and trips the watchdog.
        let mut remaining = interval;
        while remaining > 0 {
            let slice = remaining.min(1);
            std::thread::sleep(Duration::from_secs(slice));
            spiral_store::progress::global().touch_loop();
            spiral_store::progress::persist_global_progress();
            remaining -= slice;
        }
    }
}

/// The item's newest lifecycle command, read strictly with a bounded
/// retry.
fn lifecycle_command_of(
    store: &TraceStore,
    item: &ItemRef,
) -> std::io::Result<Option<run_control::RunCommand>> {
    spiral_exec::run_recheck::retried(|| store.read_item_strict(item))
        .map(|trace| run_control::latest_command(&trace.spans))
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

/// The run's tracker scope (issue #207): the factory's target repos -
/// the only trackers a pass's dispatches may act on. The [`RunContext`]
/// the call sites build carries this set, so the catalog's scope check
/// refuses any action naming an undeclared tracker before any effect.
pub(crate) fn factory_scope(factory: &Factory) -> BTreeSet<String> {
    factory.target.iter().map(|t| t.repo.clone()).collect()
}

/// The action history of the store: every span (sorted by `ts`, then `id`,
/// the store reader's order) and the action keys already settled with an
/// `action_done`, `action_shadow` or `action_abandoned` span ([`decide`]
/// skips them). A store that cannot be listed has no history - the pass
/// decides from the fold alone, and the executor's own key guard keeps a
/// repeat effect from happening. The release decisions read the span
/// history too, for the soaked items and the last rollback (issue #33).
pub(crate) fn action_history(store: &TraceStore) -> (HashSet<String>, Vec<Span>) {
    let mut spans = match store.read_all_items() {
        Ok(batch) => batch
            .into_spans()
            .0
            .into_values()
            .flatten()
            .collect::<Vec<Span>>(),
        Err(e) => {
            eprintln!("spiral run: could not list work items: {e}");
            Vec::new()
        }
    };
    // The fleet file holds the item-less spans - the watch's probes and
    // deploy facts, and the watch actions' own key-guarding spans
    // (issue #34) - and they decide like any other span.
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

// ------------------------------------------------- desktop lifecycle

/// Build the pass's desktop manager (issue #1561): the daemon's
/// backend through the same trait seam, the factory's budgets, the
/// store and home the pass already holds. The detection is the
/// provider's `host_support` - a fresh probe per process, the run
/// loop's own daemon start - and the reaping of a prior pass's
/// mid-provision VMs rides on the first `provision` (or the shadow
/// check), which calls `reap_orphans` through the gate.
fn build_desktop_manager(
    factory: &Factory,
    factory_version: &str,
    store: &TraceStore,
    home: &std::path::Path,
) -> std::sync::Arc<crate::desktop::DesktopManager> {
    std::sync::Arc::new(crate::desktop::DesktopManager::new(
        crate::desktop::DesktopManager::budgets_from(factory),
        home.to_path_buf(),
        store.clone(),
        factory_version.to_string(),
    ))
}

/// The shadow-mode check (issue #1561): the detection and the budget
/// validation, no VM. `Mode::Shadow` on the desktop capability runs
/// `detect()` - the host_support probe, whose structured
/// `UnsupportedReason` is what the daemon log and the JSON API carry
/// verbatim - and validates the request against the budgets the
/// factory asks for; `validate_request` refuses exactly what the real
/// provision would refuse on, without a boot. A refusal here is
/// reported, never fatal.
fn shadow_desktop_check(
    manager: &Option<std::sync::Arc<crate::desktop::DesktopManager>>,
    item: Option<&ItemRef>,
) {
    let Some(manager) = manager else { return };
    // The detection: the startup probe, read back. The reason is
    // reported verbatim when the host has nothing.
    let support = manager.detect();
    if let spiral_core::desktop::HostSupport::Unsupported { reason } = &support {
        eprintln!(
            "spiral run: desktop shadow: host unsupported: [{}] {reason}",
            reason.tag()
        );
    }
    // The budget validation: the same refusal the real provision hits,
    // without the boot. A refusal is a factory misconfiguration or a
    // busy host; it is reported, never fatal.
    let spec = spiral_core::desktop::DesktopSpec {
        workspace_id: format!(
            "shadow-{}",
            item.map(ToString::to_string)
                .unwrap_or_else(|| "none".to_string())
        ),
        cpu: 0,
        memory_mib: 0,
        disk_bytes: 0,
        image: None,
        idempotency_key: format!(
            "shadow-{}-{}",
            item.map(ToString::to_string)
                .unwrap_or_else(|| "none".to_string()),
            now_utc()
        ),
        boot_deadline: std::time::Duration::from_secs(manager.budgets().boot_deadline_seconds),
    };
    if let Err(refusal) = manager.validate_request(&spec) {
        eprintln!("spiral run: desktop shadow: refused: {refusal}");
    }
}

/// Provision the desktop an agent run asks for (issue #1561): the
/// spec the run's own budgets shape, the factory's boot deadline as
/// the ceiling. The handle is returned for the caller to tear down
/// after the dispatch - every desktop this pass started is torn down,
/// whatever the outcome. A refusal (unsupported host, over-ceiling
/// budget, provider failure) is reported and the action proceeds
/// without a desktop: the desktop is a resource, never a gate.
fn provision_for_action(
    manager: &Option<std::sync::Arc<crate::desktop::DesktopManager>>,
    item: Option<&ItemRef>,
) -> Option<spiral_core::desktop::DesktopHandle> {
    let manager = manager.as_ref()?;
    let item = item?;
    let spec = spiral_core::desktop::DesktopSpec {
        workspace_id: item.to_string(),
        cpu: 2,
        memory_mib: 4096,
        disk_bytes: manager.budgets().disk_ceiling_bytes,
        image: None,
        idempotency_key: format!("desktop:{item}:{}", now_utc()),
        boot_deadline: std::time::Duration::from_secs(manager.budgets().boot_deadline_seconds),
    };
    match manager.provision(&spec, Some(spiral_exec::runner::next_run_id())) {
        Ok(handle) => Some(handle),
        Err(refusal) => {
            eprintln!("spiral run: desktop: refused for {item}: {refusal}");
            None
        }
    }
}

/// The delivery playbook's review outcomes (issue #231): read the
/// verdict the just-finished verifier pass wrote for the item's head
/// SHA off the trace, and record one `runbook_step` outcome per
/// blocking independent-review step the factory's playbook declares -
/// passed when the verdict judged in the item's favor, failed when it
/// did not - head SHA stamped, deduplicated by the span id. A factory
/// without a playbook (or a pass the store could not re-read) records
/// nothing: a step outcome exists only when a step was actually
/// judged.
fn record_review_outcomes(
    factory: &Factory,
    store: &TraceStore,
    item: &ItemRef,
    sha: &str,
    now: &str,
    factory_version: &str,
) {
    let Some(playbook) = factory
        .runbook
        .as_ref()
        .and_then(|runbook| runbook.delivery.as_ref())
        .filter(|playbook| {
            playbook.steps.iter().any(|step| {
                step.step_type == spiral_core::runbook::StepType::IndependentReview
                    && step.gate == spiral_core::runbook::GatePolicy::Block
            })
        })
    else {
        return;
    };
    let spans = store.read_item(item).spans;
    let passed = spiral_core::runbook::item_spans(&spans, item)
        .iter()
        .filter(|span| span.attrs.get("sha").and_then(Value::as_str) == Some(sha))
        .filter_map(spiral_core::verify::verdict_from_span)
        .next_back()
        .map(|verdict| {
            matches!(
                verdict.overall,
                spiral_core::verify::Overall::Pass | spiral_core::verify::Overall::Skipped
            )
        });
    let Some(passed) = passed else {
        return;
    };
    for span in spiral_core::runbook::review_outcome_spans(
        playbook,
        passed,
        item,
        sha,
        now,
        factory_version,
    ) {
        match store.append(&span) {
            Ok(AppendStatus::Appended)
            | Ok(AppendStatus::Duplicate)
            | Ok(AppendStatus::Superseded) => {}
            Err(e) => eprintln!("spiral run: runbook review outcome span: {e}"),
        }
    }
}

/// The required-check readiness warning of issue #237: for each factory
/// target, the branch protection's required status checks are read (once
/// per process, from the run pass, with in-flight work on the store) and
/// a target whose protection does not require the `spiral/verify` check -
/// or whose protection cannot be read - warns on stderr. A warning only:
/// the run pass carries on; the check is the operator side of
/// ADR-0001 D6.4's verdict-as-commit-status, documented in
/// `factory/factory.toml`.
fn warn_required_checks(gh: &dyn GitHub, factory: &Factory, views: &[(ItemRef, ItemView)]) {
    for target in &factory.target {
        // A target with no in-flight work (no item of its own in the
        // pass's views) is not being verified right now; its warning
        // waits for the first pass where work exists.
        let busy = views
            .iter()
            .any(|(item, _)| format!("{}/{}", item.owner, item.repo) == target.repo);
        if !busy {
            continue;
        }
        match gh.required_status_checks(&target.repo, &target.default_branch) {
            Ok(contexts) => {
                if !contexts
                    .iter()
                    .any(|context| context == decide::VERIFY_CONTEXT)
                {
                    eprintln!(
                        "spiral run: warning: branch protection on {}/{} does not require \
                         the {} status check (requires {:?}): the verifier's verdict does \
                         not hold a merge - see factory/factory.toml (issue #237)",
                        target.repo,
                        target.default_branch,
                        decide::VERIFY_CONTEXT,
                        contexts,
                    );
                }
            }
            Err(e) => eprintln!(
                "spiral run: warning: could not read branch protection for {}/{} ({}): \
                 configure it to require the {} status check (issue #237)",
                target.repo,
                target.default_branch,
                e,
                decide::VERIFY_CONTEXT,
            ),
        }
    }
}

/// One escaped-defect linking pass (issue #35, ADR-0001 D8): the store's
/// span history feeds the pure `link_defects`, and every link becomes an
/// `escaped_defect` span on its cause item (the store drops repeats - a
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
    // reader's order (`ts`, then `id`) - the batch fetch's one pass
    // (issue #179).
    let spans_by_item: BTreeMap<ItemRef, Vec<Span>> = match store.read_all_items() {
        Ok(batch) => batch.into_spans().0,
        Err(e) => {
            eprintln!("spiral run: escaped-defect linking: could not list work items: {e}");
            return (0, 0);
        }
    };
    let links = link_defects(views, &spans_by_item, &store.fleet_spans());
    let (mut linked, mut recorded) = (0usize, 0usize);
    for link in links {
        let spans = spans_by_item.get(&link.cause).cloned().unwrap_or_default();
        let span = escaped_defect_span(&link, now, factory_version);
        match store.append(&span) {
            Ok(AppendStatus::Appended) => linked += 1,
            Ok(AppendStatus::Duplicate) | Ok(AppendStatus::Superseded) => {} // linked on an earlier pass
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

/// One experiment pass (issue #38, ADR-0001 D8 H3), the hill-climbing
/// loop's ledger over the store:
///
///   - a merged improvement issue (its `pr_merged` span in the item's
///     trace, its signature marker in the recorded issue bodies) starts
///     an experiment when the gate is open - one trial at a time, the
///     earliest-merged improvement first; the `experiment_started` span
///     carries the baseline;
///   - every trial past its `improve.trial_items` window gets its
///     verdict as one `experiment_kept` or `experiment_reverted` span;
///   - a revert additionally opens the revert issue - the usual action
///     executor, whose key guard (`improve:<repo>:revert:<id>`) keeps a
///     repeat issue from happening and whose mode is the improve
///     capability's effective mode, so an off capability acts on
///     nothing and a shadowed one rehearses.
///
/// The facts are spans with an id per experiment and kind - the store's
/// dedup makes re-passes append nothing. Errors of one read or one
/// append are logged and do not stop the pass (per-item isolation,
/// ADR-0001 D5).
#[allow(clippy::too_many_arguments)]
fn experiment_pass(
    store: &TraceStore,
    gh: &dyn GitHub,
    agent: &dyn AgentRunner,
    prober: &dyn Prober,
    template: &str,
    factory: &Factory,
    chain: &[String],
    evidence: &[Span],
    done_keys: &HashSet<String>,
    factory_version: &str,
    now: &str,
) {
    // The item traces, the scorecards they fold into, and the ledger -
    // the batch fetch's one pass (issue #179).
    let spans_by_item: BTreeMap<ItemRef, Vec<Span>> = match store.read_all_items() {
        Ok(batch) => batch.into_spans().0,
        Err(e) => {
            eprintln!("spiral run: experiment ledger: could not list work items: {e}");
            return;
        }
    };
    let all_scorecards: Vec<Scorecard> = spans_by_item
        .values()
        .flat_map(|spans| scorecards(spans))
        .collect();
    let ledger = experiment::experiments_from_spans(&spans_by_item);
    let trial_items = factory.improve.trial_items as usize;

    // The starts: at most one trial at a time, so the metrics judge one
    // change at a time; the earliest-merged improvement without a
    // ledger entry starts. A later pass reads the trial (and its pending
    // verdict) from the appended fact.
    if experiment::can_start(&ledger) {
        let mut unstarted: Vec<Experiment> = spans_by_item
            .iter()
            .filter(|(_item, spans)| !spans.iter().any(|span| span.kind == EXPERIMENT_STARTED))
            .filter_map(|(_item, spans)| {
                experiment::experiment_start(spans, &all_scorecards, trial_items)
            })
            .collect();
        unstarted.sort_by(experiment::experiments_started_order);
        if let Some(starting) = unstarted.first() {
            match store.append(&experiment::experiment_started_span(
                starting,
                now,
                factory_version,
            )) {
                Ok(AppendStatus::Appended) => eprintln!(
                    "spiral run: experiment {} started (baseline runs_per_shipped_item {:?})",
                    starting.id, starting.baseline.runs_per_shipped_item
                ),
                Ok(AppendStatus::Duplicate) | Ok(AppendStatus::Superseded) => {} // started on an earlier pass
                Err(e) => eprintln!("spiral run: experiment start for {}: {e}", starting.id),
            }
        }
    }

    // The trials: every ledger entry still in `Trial`, judged by the
    // metrics once its window has filled.
    for entry in &ledger {
        if entry.status != ExperimentStatus::Trial {
            continue; // the verdict landed on an earlier pass
        }
        match experiment::experiment_decision(entry, &all_scorecards, trial_items, &factory.improve)
        {
            Decision::Pending => {}
            Decision::Keep { delta } => {
                match store.append(&experiment::experiment_kept_span(
                    entry,
                    delta,
                    now,
                    factory_version,
                )) {
                    Ok(AppendStatus::Appended) => eprintln!(
                        "spiral run: experiment {} kept (delta {:?})",
                        entry.id, delta
                    ),
                    Ok(AppendStatus::Duplicate) | Ok(AppendStatus::Superseded) => {} // the verdict landed already
                    Err(e) => eprintln!("spiral run: experiment keep for {}: {e}", entry.id),
                }
            }
            Decision::Revert { reasons } => {
                // The fact first, then the effect: the trial's metrics
                // and reasons ride in the `experiment_reverted` span;
                // the issue (if the mode lets it) follows.
                let trial =
                    experiment::experiment_trial_metrics(entry, &all_scorecards, trial_items);
                match store.append(&experiment::experiment_reverted_span(
                    entry,
                    &trial,
                    &reasons,
                    now,
                    factory_version,
                )) {
                    Ok(AppendStatus::Appended) => eprintln!(
                        "spiral run: experiment {} reverted ({})",
                        entry.id,
                        reasons.join("; ")
                    ),
                    Ok(AppendStatus::Duplicate) | Ok(AppendStatus::Superseded) => {} // the verdict landed already
                    Err(e) => eprintln!("spiral run: experiment revert for {}: {e}", entry.id),
                }
                // The revert issue: one per experiment - a key settled
                // by an earlier pass is not re-executed, the same rule
                // the release decisions go through; the executor
                // re-checks the store either way.
                let repo = format!("{}/{}", entry.id.owner, entry.id.repo);
                let action = Action::OpenImprovementIssue {
                    repo,
                    title: experiment::revert_issue_title(entry),
                    body: experiment::revert_issue_body(entry, &reasons),
                    dedupe: format!("revert:{}", entry.id),
                };
                if done_keys.contains(&action.key()) {
                    continue;
                }
                let mode = effective_mode(factory, Capability::Improve, evidence);
                // The dispatch context (issue #207): the factory's
                // targets in scope, the merge gate closed.
                let run_ctx = RunContext::guarded(mode, factory_scope(factory));
                match executor::execute(
                    &action,
                    &run_ctx,
                    store,
                    gh,
                    agent,
                    prober,
                    template,
                    chain,
                    now,
                    factory_version,
                    None,
                ) {
                    Outcome::Done => {}
                    Outcome::Shadow => {} // rehearsed; the promotion evidence counts
                    Outcome::Failed | Outcome::Skipped => {}
                }
            }
        }
    }
}

/// One pass's timestamp, RFC 3339 UTC (`lifecycle::iso`); empty when the
/// clock cannot be read - an action span with an empty `ts` is a rejected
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

#[cfg(test)]
mod experiments {
    //! The experiment ledge of `spiral run` (issue #38): a merged
    //! improvement starts its trial, a filled trial gets its verdict as
    //! a span, and a revert's issue goes through the action executor
    //! under the improve capability's effective mode.

    use super::*;
    use spiral_core::experiment::{
        experiment_started_span, Experiment, ExperimentStatus, EXPERIMENT_KEPT,
        EXPERIMENT_REVERTED, EXPERIMENT_STARTED,
    };
    use spiral_core::metrics::fleet_metrics;
    use spiral_core::span::{span_id, Stage};
    use spiral_exec::agent::FakeAgentRunner;
    use spiral_exec::github::FakeGitHub;
    use spiral_exec::prober::FakeProber;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SERIAL: AtomicU64 = AtomicU64::new(0);

    /// A unique temporary home for one test's store.
    fn temp_store(label: &str) -> TraceStore {
        let home = std::env::temp_dir().join(format!(
            "spiral-run-exp-{}-{}-{}",
            label,
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed),
        ));
        // An old run whose process had this id may have left its folder.
        let _ = std::fs::remove_dir_all(&home);
        TraceStore::open(&home).expect("a fresh store")
    }

    /// The factory of these tests: one target, the improve capability's
    /// mode as given, `trial_items = 2` (and the default guard delta -
    /// the file carries `guard_delta` nowhere).
    fn factory(mode: Mode) -> Factory {
        let mode = match mode {
            Mode::On => "on",
            Mode::Shadow => "shadow",
            Mode::Off => "off",
        };
        Factory::parse(&format!(
            "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"{mode}\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m1\", \"m2\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 2\nmin_count = 1\nwindow_items = 30\nevery_hours = 24\n[frozen]\npaths = [\"scripts/ci.sh\"]\n[[target]]\nrepo = \"octo/sp\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n"
        ))
        .expect("the test factory parses")
    }

    fn ref_of(item: &str) -> ItemRef {
        item.parse::<ItemRef>().expect("a valid item ref")
    }

    /// One GitHub fact of one item's trace.
    fn fact(item: &str, ts: &str, kind: &str, stage: Stage, attrs: serde_json::Value) -> Span {
        Span::new(
            span_id("github", &format!("{kind}:{item}:{ts}")),
            ts.to_string(),
            Some(ref_of(item)),
            None,
            stage,
            kind,
            "github",
            "fac0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    /// One scored run of one item: `run_started`, optionally the merge,
    /// `run_finished` - a shipped run when `merged`, a failed run's
    /// shape otherwise.
    fn scored_run(item: &str, run: u64, start: &str, finish: &str, merged: bool) -> Vec<Span> {
        let mut spans = vec![Span::new(
            span_id("daemon", &format!("run_started:{item}:{run}")),
            start.to_string(),
            Some(ref_of(item)),
            Some(run),
            Stage::Run,
            "run_started",
            "daemon",
            "fac0",
            serde_json::Map::new(),
        )];
        if merged {
            spans.push(fact(
                item,
                finish,
                "pr_merged",
                Stage::Merge,
                serde_json::json!({"pr": run}),
            ));
        }
        spans.push(Span::new(
            span_id("daemon", &format!("run_finished:{item}:{run}")),
            finish.to_string(),
            Some(ref_of(item)),
            Some(run),
            Stage::Run,
            "run_finished",
            "daemon",
            "fac0",
            serde_json::json!({"status": "success"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        ));
        spans
    }

    /// The improvement issue's body with the signature marker last.
    fn improvement_body() -> String {
        "## Context\n\nA better probe retry.\n\n<!-- spiral:signature:abcd1234abcdef01 -->"
            .to_string()
    }

    /// One marked, merged improvement: `issue_seen` (the recorded body)
    /// then `pr_merged` at `merged_ts`.
    fn improvement(item: &str, merged_ts: &str) -> Vec<Span> {
        vec![
            fact(
                item,
                "2026-12-01T09:00:00Z",
                "issue_seen",
                Stage::Intake,
                serde_json::json!({"title": "Improve", "body": improvement_body()}),
            ),
            fact(
                item,
                merged_ts,
                "pr_merged",
                Stage::Merge,
                serde_json::json!({"sha": "0123456789abcdef"}),
            ),
        ]
    }

    /// Seed the trial item's scorecards: the baseline item #1's one
    /// shipped run before the merge, and `per_item` shipped runs for
    /// each of `items` after it.
    fn seed_trial_scorecards(store: &TraceStore, per_item: u64, items: &[&str]) {
        for span in scored_run(
            "octo/sp#1",
            1,
            "2026-12-04T09:00:00Z",
            "2026-12-04T10:00:00Z",
            true,
        ) {
            store.append(&span).unwrap();
        }
        for item in items {
            for run in 1..=per_item {
                for span in scored_run(
                    item,
                    run,
                    "2026-12-06T09:00:00Z",
                    "2026-12-06T10:00:00Z",
                    true,
                ) {
                    store.append(&span).unwrap();
                }
            }
        }
    }

    /// The in-trial experiment of item `octo/sp#7`: its span appended
    /// (started at 12-05T12:00 by `experiments_from_spans`' read), the
    /// Experiment handed back. The baseline is item #1's folded
    /// scorecards - what `experiment_start` would have read at the
    /// merge.
    fn start_trial(store: &TraceStore) -> Experiment {
        let baseline_cards = scorecards(&store.read_item(&ref_of("octo/sp#1")).spans);
        let experiment = Experiment {
            id: ref_of("octo/sp#7"),
            issue: 7,
            signature_hash: "abcd1234abcdef01".to_string(),
            started_ts: "2026-12-05T12:00:00Z".to_string(),
            baseline: fleet_metrics(&baseline_cards),
            status: ExperimentStatus::Trial,
        };
        let span = experiment_started_span(&experiment, "2026-12-05T13:00:00Z", "fac0");
        store.append(&span).expect("the started span appends");
        experiment
    }

    /// One pass over the store, with the fakes riding along.
    fn pass(store: &TraceStore, factory: &Factory) -> (FakeGitHub, FakeAgentRunner) {
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new();
        let prober = FakeProber::healthy();
        let (done_keys, evidence) = action_history(store);
        experiment_pass(
            store,
            &gh,
            &agent,
            &prober,
            "",
            factory,
            &factory.models.chain,
            &evidence,
            &done_keys,
            "fac0",
            "2026-12-08T12:00:00Z",
        );
        (gh, agent)
    }

    fn item_spans(store: &TraceStore, item: &str) -> Vec<Span> {
        store.read_item(&ref_of(item)).spans
    }

    fn kinds(spans: &[Span]) -> Vec<String> {
        spans.iter().map(|span| span.kind.clone()).collect()
    }

    #[test]
    fn a_paused_entry_is_left_out_of_the_pass_chain() {
        let mut factory = factory(Mode::Off);
        factory.models.chain = vec!["a/x".into(), "b/y".into()];
        factory.models.paused = vec!["a/x".into()];
        assert_eq!(effective_chain(&factory), vec!["b/y".to_string()]);
    }

    #[test]
    fn an_unreadable_trail_is_not_read_as_no_cancel() {
        let store = temp_store("lifecycle-unreadable");
        let item = ref_of("octo/sp#1");
        assert!(matches!(lifecycle_command_of(&store, &item), Ok(None)));
        // A directory where the trail belongs: every read fails.
        std::fs::create_dir_all(store.item_file_path(&item)).expect("dir");
        assert!(lifecycle_command_of(&store, &item).is_err());
    }

    #[test]
    fn the_earliest_merged_improvement_starts_its_trial_once() {
        let store = temp_store("start");
        // Two marked, merged improvements, no trial running: the
        // earliest merge starts.
        for span in improvement("octo/sp#6", "2026-12-04T12:00:00Z") {
            store.append(&span).unwrap();
        }
        for span in improvement("octo/sp#7", "2026-12-05T12:00:00Z") {
            store.append(&span).unwrap();
        }
        // One unmarked merged item starts nothing.
        store
            .append(&fact(
                "octo/sp#5",
                "2026-12-03T12:00:00Z",
                "issue_seen",
                Stage::Intake,
                serde_json::json!({"title": "No marker", "body": "no signature here"}),
            ))
            .unwrap();
        store
            .append(&fact(
                "octo/sp#5",
                "2026-12-04T18:00:00Z",
                "pr_merged",
                Stage::Merge,
                serde_json::json!({"sha": "merged"}),
            ))
            .unwrap();
        pass(&store, &factory(Mode::On));
        assert_eq!(
            kinds(&item_spans(&store, "octo/sp#6"))
                .iter()
                .filter(|kind| **kind == EXPERIMENT_STARTED)
                .count(),
            1,
            "the earliest merge started"
        );
        assert!(
            !kinds(&item_spans(&store, "octo/sp#7")).contains(&EXPERIMENT_STARTED.to_string()),
            "one trial at a time: the later merge waits"
        );
        assert!(
            !kinds(&item_spans(&store, "octo/sp#5")).contains(&EXPERIMENT_STARTED.to_string()),
            "an unmarked merge starts nothing"
        );
        // The started span says who and when.
        let trace = item_spans(&store, "octo/sp#6");
        let started = &trace
            .iter()
            .find(|span| span.kind == EXPERIMENT_STARTED)
            .expect("the started span");
        assert_eq!(started.stage, Stage::Improve);
        assert_eq!(started.source, "spiral");
        assert_eq!(started.ts, "2026-12-08T12:00:00Z");
        assert_eq!(
            started.attrs.get("started_ts"),
            Some(&serde_json::json!("2026-12-04T12:00:00Z"))
        );
        assert_eq!(started.attrs.get("issue"), Some(&serde_json::json!(6u64)));
        // The re-pass appends nothing: the store's dedup keeps the fact
        // at most once.
        pass(&store, &factory(Mode::On));
        assert_eq!(
            kinds(&item_spans(&store, "octo/sp#6"))
                .iter()
                .filter(|kind| **kind == EXPERIMENT_STARTED)
                .count(),
            1,
            "the second pass appends nothing"
        );
    }

    #[test]
    fn a_pending_trial_records_no_verdict_yet() {
        let store = temp_store("pending");
        // One distinct trial item: the window (`trial_items = 2`) has
        // not filled.
        seed_trial_scorecards(&store, 1, &["octo/sp#8"]);
        start_trial(&store);
        pass(&store, &factory(Mode::On));
        let trace = kinds(&item_spans(&store, "octo/sp#7"));
        assert!(
            !trace.contains(&EXPERIMENT_KEPT.to_string())
                && !trace.contains(&EXPERIMENT_REVERTED.to_string()),
            "the window is short: no verdict, {trace:?}"
        );
    }

    #[test]
    fn an_equal_trial_keeps_and_opens_nothing() {
        let store = temp_store("keep");
        seed_trial_scorecards(&store, 1, &["octo/sp#8", "octo/sp#9"]);
        start_trial(&store);
        let (gh, _agent) = pass(&store, &factory(Mode::On));
        let trace = item_spans(&store, "octo/sp#7");
        assert!(
            kinds(&trace).contains(&EXPERIMENT_KEPT.to_string()),
            "the equal primary keeps, {:?}",
            kinds(&trace)
        );
        let kept = trace
            .iter()
            .find(|span| span.kind == EXPERIMENT_KEPT)
            .expect("the kept span");
        assert_eq!(kept.stage, Stage::Improve);
        assert_eq!(kept.source, "spiral");
        assert_eq!(kept.attrs.get("delta"), Some(&serde_json::json!(0.0)));
        assert!(gh.issues_created().is_empty(), "a keep opens no issue");
        // The verdict repeats nothing: the folded ledger is `Kept`.
        pass(&store, &factory(Mode::On));
        assert_eq!(
            kinds(&item_spans(&store, "octo/sp#7"))
                .iter()
                .filter(|kind| **kind == EXPERIMENT_KEPT)
                .count(),
            1
        );
        assert!(gh.issues_created().is_empty());
    }

    #[test]
    fn a_worse_trial_reverts_and_opens_the_issue_once() {
        let store = temp_store("revert-on");
        // Two shipped runs per trial item: 4 runs over 2 items is 2.0,
        // twice the baseline's 1.0.
        seed_trial_scorecards(&store, 2, &["octo/sp#8", "octo/sp#9"]);
        start_trial(&store);
        let (gh, _agent) = pass(&store, &factory(Mode::On));
        let trace = item_spans(&store, "octo/sp#7");
        let reverted = trace
            .iter()
            .find(|span| span.kind == EXPERIMENT_REVERTED)
            .expect("the reverted span");
        assert_eq!(reverted.stage, Stage::Improve);
        assert!(reverted.attrs.get("trial").is_some(), "the trial metrics");
        assert!(
            reverted
                .attrs
                .get("reasons")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|reasons| reasons.iter().any(|reason| reason
                    .as_str()
                    .is_some_and(|text| text.contains("runs_per_shipped_item")))),
            "the primary's reason: {:?}",
            reverted.attrs
        );
        // The revert issue: one, labelled, with the marker.
        let issues = gh.issues_created();
        assert_eq!(issues.len(), 1, "one revert issue");
        assert_eq!(issues[0].repo, "octo/sp");
        assert_eq!(issues[0].title, "Revert factory improvement octo/sp#7");
        assert_eq!(issues[0].labels, vec!["factory-improvement"]);
        let last = issues[0].body.lines().next_back().unwrap_or_default();
        assert_eq!(last, "<!-- spiral:revert:octo/sp#7 -->");
        // The key settled on the store.
        let fleet = store.fleet_spans();
        assert!(fleet.iter().any(|span| span.kind == "action_done"
            && span.attrs.get("key").and_then(serde_json::Value::as_str)
                == Some("improve:octo/sp:revert:octo/sp#7")));
        // The re-pass neither re-verdicts nor re-opens.
        let (gh, _agent) = pass(&store, &factory(Mode::On));
        assert_eq!(gh.issues_created().len(), 0, "the key is settled");
        assert_eq!(
            kinds(&item_spans(&store, "octo/sp#7"))
                .iter()
                .filter(|kind| **kind == EXPERIMENT_REVERTED)
                .count(),
            1
        );
    }

    #[test]
    fn a_shadowed_capability_rehearses_the_revert() {
        let store = temp_store("revert-shadow");
        seed_trial_scorecards(&store, 2, &["octo/sp#8", "octo/sp#9"]);
        start_trial(&store);
        let (gh, _agent) = pass(&store, &factory(Mode::Shadow));
        assert!(gh.issues_created().is_empty(), "shadow opens nothing");
        // The fact landed anyway, the action rehearsed.
        assert!(
            kinds(&item_spans(&store, "octo/sp#7")).contains(&EXPERIMENT_REVERTED.to_string()),
            "the ledger fact is unconditional"
        );
        let fleet = store.fleet_spans();
        let shadow = fleet
            .iter()
            .find(|span| span.kind == "action_shadow")
            .expect("the rehearsal span");
        assert_eq!(
            shadow
                .attrs
                .get("capability")
                .and_then(serde_json::Value::as_str),
            Some("improve")
        );
        assert_eq!(
            shadow.attrs.get("key").and_then(serde_json::Value::as_str),
            Some("improve:octo/sp:revert:octo/sp#7")
        );
    }

    #[test]
    fn an_off_capability_records_the_fact_and_acts_on_nothing() {
        let store = temp_store("revert-off");
        seed_trial_scorecards(&store, 2, &["octo/sp#8", "octo/sp#9"]);
        start_trial(&store);
        let (gh, _agent) = pass(&store, &factory(Mode::Off));
        assert!(gh.issues_created().is_empty(), "off opens nothing");
        assert!(
            kinds(&item_spans(&store, "octo/sp#7")).contains(&EXPERIMENT_REVERTED.to_string()),
            "the ledger fact is unconditional"
        );
        assert!(
            !store
                .fleet_spans()
                .iter()
                .any(|span| span.kind == "action_done" || span.kind == "action_shadow"),
            "off appends no action span"
        );
    }
}

#[cfg(test)]
mod required_checks {
    //! The run pass's startup warning: a target with in-flight work has
    //! its branch protection read once per process, and a protection
    //! that does not require the `spiral/verify` check (or cannot be
    //! read) warns - a warning only, never a run error.

    use super::*;
    use spiral_exec::github::FakeGitHub;

    /// One read for the busy target, none for a quiet one: the warning
    /// waits for the first pass where work exists (an empty store's pass
    /// reads nothing, and no test touches the network - ADR-0001 D2).
    #[test]
    fn the_warning_reads_protected_branches_only_where_work_exists() {
        let factory = test_factory(); // its one target is `octo/sp`
        let busy_views = vec![("octo/sp#7".parse::<ItemRef>().unwrap(), ItemView::default())];

        let gh = FakeGitHub::new().with_required_checks(
            "octo/sp",
            "master",
            vec!["spiral/verify".into(), "ci/full".into()],
        );
        warn_required_checks(&gh, &factory, &busy_views);
        assert_eq!(gh.calls(), 1, "one protected-branch read for the target");

        let quiet = FakeGitHub::new().with_required_checks(
            "octo/sp",
            "master",
            vec!["spiral/verify".into()],
        );
        warn_required_checks(&quiet, &factory, &[]);
        assert_eq!(
            quiet.calls(),
            0,
            "no in-flight work, no protection read, no warning"
        );

        // An unprotected (unreadable) branch warns too - the error path
        // is a warning, and the run carries on either way.
        let unprotected = FakeGitHub::new();
        warn_required_checks(&unprotected, &factory, &busy_views);
        assert_eq!(unprotected.calls(), 1);
    }
}
