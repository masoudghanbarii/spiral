//! `spiral intake` - the relay intake of the factory (ADR-0001 D1, issue
//! #40, ADR-0001 Phase 5). Subscribes to the smee.io relay of the GitHub
//! webhook, verifies every event's `X-Hub-Signature-256` against the
//! hook secret, and runs the eleven-gate pipeline of the Python daemon
//! (see [`spiral_core::intake`]): a signed event is deduplicated, kept
//! from the loop guard's identities and run-count ceiling (issue #139),
//! allowed through the author and anti-loop gates, rate-checked against
//! the cooldown and the hourly cap, and queued as a run - every
//! judgement it makes is appended as a span (`event_seen`, `queued`,
//! `skipped`, `notify_only`, `queue_full_drop`, `loop_guard_rejection`,
//! `unmatched_webhook`; the connection lifecycle as fleet-level
//! `stream_*` spans).
//!
//! The capability is off unless `[modes] intake = "on"` in
//! `factory/factory.toml` under the current directory: any other mode
//! exits 2 before the relay is touched (issue #40). The relay URL and
//! the hook secret come from `$SPIRAL_HOME`/`local.toml` (`[intake]
//! relay_url`, `hook_secret`) and live at the edge: neither is ever
//! printed or put in a span - an event's failure is a named reason, a
//! stream's break is an exit-code class, nothing more.
//!
//! The loop runs until it is interrupted. Queued jobs are handed to the
//! runner (issue #41): `run_with` builds the shared [`RunnerWiring`] -
//! the queue, the queued-ack comment's facts and the runner thread -
//! when the runner home and the builder prompt both read; a process
//! without them still judges and queues (the spans), it just runs
//! nothing, and says so on stderr once. The tests drive `stream_loop`
//! with or without a wiring: with one, every admitted job takes its run
//! id at enqueue and the ack comment lands (warn-only) through the
//! wiring's GitHub edge.
//!
//! The definition is hot-reloadable (issue #155): the daemon never
//! restarts to pick up a `factory/` change. A [`FactoryWatch`] polls
//! the definition per judged frame (and per reconnect), a cleanly
//! loading change becomes a candidate, and the cycle of
//! [`reload_cycle`] drains the runner - the in-flight run finishes,
//! the waiting jobs are re-queued onto the fresh queue with fresh run
//! ids - before the new definition, its owner resolutions and its
//! runner wiring go live. A change that does not load is a
//! `factory_reload_rejected` diagnostic named in full, and the daemon
//! keeps working on its current wiring.

use spiral_core::admission::{
    admission_key, admission_key_from_job, admission_retention, orphaned, AdmissionRecord,
    Disposition,
};
use spiral_core::error_classification::classify_transport;
use spiral_core::factory::{ContentionPolicy, Factory, Mode};
use spiral_core::intake::{
    admit, claimed_elsewhere_span, contention_span, drain_cleanup_span, drain_started_span,
    event_seen_span, factory_reload_rejected_span, factory_reloaded_span, fast_path_span,
    loop_guard_rejection_span, notify_only_span, parse_sse, plugin_check_span, plugin_denied_span,
    queue_full_drop_span, queued_span, run_requeued_span, skipped_span, stream_loss_span,
    stream_open_span, stream_recovered_span, stream_state_span, unmatched_webhook_span,
    verify_signature_relayed, Admit, IntakeJob, IntakeState, SkipReason, SseEvent, WebhookEvent,
    HOUR_WINDOW,
};
use spiral_core::intake_registry::{
    intake_event_key, overlap_warnings, ClaimOutcome, IntakeDefinition,
};
use spiral_core::lifecycle::iso;
use spiral_core::loop_guard::GuardReason;
use spiral_core::owners::{AccountDirectory as OwnerAccountDirectory, TargetOwners};
use spiral_core::provenance::{creating_run, RunFlight};
use spiral_core::runner_resolve::{RunnerSelection, RunnerSelector};
use spiral_core::serde_json::json;
use spiral_core::span::Span;
use spiral_core::sync::{
    event_kind_of, sync_enqueued_span, AttemptFence, InboxEventKind, SourceRowInput,
};
use spiral_exec::agent::OpenCodeRunner;
use spiral_exec::github::{GhCli, GitHub};
use spiral_exec::runner as builder_runner;
use spiral_exec::stream::{CurlEventSourceFactory, Reconnect, ReconnectPolicy, SseOpener};
use spiral_exec::stream_supervisor::{
    is_blocked, Output, Supervisor, PARK_AFTER_REFUSALS, PARK_RETRY_S,
};
use spiral_store::factory_files::{load_builder_prompt, load_factory, load_skillset};
use spiral_store::intake_admissions::{AdmissionOutcome, IntakeAdmissionStore};
use spiral_store::intake_claims::IntakeClaimStore;
use spiral_store::owner_directory::OwnerDirectory;
use spiral_store::provenance::ProvenanceIndex;
use spiral_store::sync::SyncStore;
use spiral_store::trace::{spiral_home, TraceStore};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::serve;

/// Run the intake command; returns the process exit code.
///
/// Factory and invariants are read under the current directory, the
/// trace store under `$SPIRAL_HOME` (`~/.spiral` by default): the same
/// resolution `spiral run`, `spiral ingest` and `spiral score` walk. An
/// unloadable factory is an unrunnable intake - exit 2, like the run.
pub fn run(flags: &[String]) -> i32 {
    run_with(&spiral_home(), Path::new("."), flags)
}

/// [`run`] with the edges spelled out (the tests' in-process entry).
/// The gates spawn nothing: mode and configuration are decided before
/// any process exists or any connection is made.
///
/// `spiral intake claims [<key>]` inspects the cross-definition intake
/// registry (issue #127) over the store home alone: no factory, no
/// relay, no runner.
pub fn run_with(home: &Path, repo_root: &Path, flags: &[String]) -> i32 {
    if let Some(first) = flags.first() {
        if first == "claims" {
            return run_claims(home, &flags[1..]);
        }
        eprintln!("spiral: unrecognized flag: {first}");
        return 2;
    }

    // The factory under the checkout: targets, trusted authors, budgets
    // and the capability's mode. Nothing runs without it.
    let (factory, version) = match load_factory(repo_root) {
        Ok((factory, _, version)) => (factory, version),
        Err(e) => {
            eprintln!("spiral intake: factory files could not be loaded: {e:?}");
            return 2;
        }
    };
    // The capability gate (issue #40): the intake only runs when it is
    // turned on.
    if factory.modes.intake != Mode::On {
        eprintln!(
            "spiral intake: the intake capability is off; \
             set [modes] intake = \"on\" in factory.toml to turn it on"
        );
        return 2;
    }
    // One intake per data folder (issue #5304): two would queue the same
    // event side by side.
    let _owner = match spiral_store::owner_lock::claim(home, "intake") {
        Ok(owner) => owner,
        Err(why) => {
            eprintln!("spiral intake: {why}");
            return 1;
        }
    };
    // The load-time intake routing validation (issue #127): this
    // checkout's definition against every other definition's the local
    // home knows, every overlap a warning - the registry keeps each
    // event single-claimed either way, but drift never passes silently.
    for warning in cross_definition_warnings(home, repo_root, &factory) {
        eprintln!("spiral intake: {warning}");
    }
    // The relay configuration, from the local home only (issue #40).
    let (relay_url, hook_secret) = match intake_from_local_toml(&home.join(LOCAL_TOML)) {
        Some(config) => config,
        None => {
            eprintln!(
                "spiral intake: the relay configuration is missing; \
                 set [intake] relay_url and hook_secret in {} under the spiral home",
                LOCAL_TOML
            );
            return 2;
        }
    };

    // The owner identity resolution (issue #126): every target `owner`
    // must resolve at load time against the account directory - active
    // membership, a human account, a connected subscription, each
    // failure named on stderr. One target's failure never blocks its
    // neighbours: the intake runs, and rejects the unresolved targets'
    // events with the named reason. A directory that does not read at
    // all is fail-closed, and only when the factory carries an owner.
    let owners = match load_owner_resolutions(home, &factory) {
        Ok(owners) => owners,
        Err(exit) => return exit,
    };

    // The plugin references (issue #293): the load-time external
    // validation. A factory without references opens nothing (the
    // pre-#293 posture, byte for byte); one with references reads the
    // spiral home's plugin catalog - a store that reads not is
    // fail-closed, the intake refuses to run (exit 2). References
    // that resolve not are not a load refusal: the queue-time gate
    // denies their events with the full spans, the same posture the
    // owner resolution's per-target failures keep - but they are
    // named here once, and the `plugin_check` span records the
    // verdict the daemon started under.
    let plugin_load = match plugin_load_verdict(home, &factory) {
        Ok(verdict) => verdict,
        Err(message) => {
            eprintln!("spiral intake: cannot read the plugin catalog: {message}");
            return 2;
        }
    };

    let store = match TraceStore::open(home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral intake: could not open the trace store: {e}");
            return 1;
        }
    };

    // Restart reconciliation (issue #841): bounded pass over the durable
    // dispatch roster BEFORE the runner queue accepts any new job or intake
    // stream. Resurrects only verified live exact-bound child runs, defers on
    // retryable metadata read failures, never resurrects explicit kills, and
    // applies pending drained spans once after reconciliation.
    match spiral_store::inflight_roster::run_reconciliation(
        &store,
        &version,
        serve::system_now_f64(),
    ) {
        Ok(report)
            if report.resurrected_count() > 0
                || report.parked_unknown > 0
                || report.deferred > 0
                || report.refused_killed > 0 =>
        {
            eprintln!(
                "spiral intake: restart reconciliation resumed {} run(s), deferred {}, unknown-parked {}, refused killed {}",
                report.resurrected_count(),
                report.deferred,
                report.parked_unknown,
                report.refused_killed
            );
        }
        Ok(_) => {}
        Err(e) => eprintln!("spiral intake: restart reconciliation failed: {e}"),
    }

    // The load's plugin verdict (issue #293), recorded only for a
    // definition that carries references: the checked count and every
    // error whole on the attrs (the same whole-detail posture every
    // plugin span keeps), plus the list on stderr - the operator sees
    // the daemon's starting posture in the trail it can already read.
    if let Some(errors) = &plugin_load {
        let epoch = serve::system_now_f64();
        append(
            &store,
            &plugin_check_span(
                factory
                    .target
                    .iter()
                    .map(|target| target.plugins.len())
                    .sum::<usize>(),
                errors,
                &stamp(epoch),
                &version,
            ),
        );
        for error in errors {
            eprintln!("spiral intake: {error}");
        }
    }

    // The cross-definition intake claim registry (issue #127): the
    // append-only file side, under the same home. Unopenable, the
    // intake cannot claim - and queuing without a claimable registry
    // would bypass the single source of truth - so exit 1 like the
    // trace store above.
    let claims = match IntakeClaimStore::open(home) {
        Ok(claims) => claims,
        Err(e) => {
            eprintln!("spiral intake: could not open the intake claim registry: {e}");
            return 1;
        }
    };

    // The event-admission ledger (issue #249): the append-only file
    // side, under the same home. Unopenable, the intake cannot admit -
    // queuing without the ledger would bypass the durable dedupe - so
    // exit 1 like the trace store and the claim registry above.
    let admissions = match IntakeAdmissionStore::open(home) {
        Ok(admissions) => admissions,
        Err(e) => {
            eprintln!("spiral intake: could not open the admission ledger: {e}");
            return 1;
        }
    };

    // The ledger's startup (issue #249, pitfalls 3 and 4): compact
    // inside the retention window - at least fourteen days and twice
    // the configured cooldown, so every record outlives the 7-day
    // delivery prune and every cooldown window - then reconcile: the
    // run-less admitted entries older than an hour are WARNED, never
    // acted on. Consumed either way: the ledger refuses their event
    // forever, so no re-admission can resurrect the work.
    let startup_now = serve::system_now_f64();
    match admissions.compact(admission_retention(factory.budgets.cooldown_seconds), startup_now)
    {
        Ok(0) => {}
        Ok(removed) => eprintln!(
            "spiral intake: the admission ledger compacted away {removed} record(s) past the retention window"
        ),
        Err(e) => eprintln!("spiral intake: could not compact the admission ledger: {e}"),
    }
    match admissions.entries() {
        Ok(entries) => {
            let orphans = orphaned(&entries, startup_now, HOUR_WINDOW);
            if !orphans.is_empty() {
                eprintln!(
                    "spiral intake: the admission ledger holds {} run-less admitted event(s) (consumed, never queued; the intake may have died between admission and enqueue): {}",
                    orphans.len(),
                    orphans.join(", ")
                );
            }
        }
        Err(e) => eprintln!("spiral intake: could not read the admission ledger: {e}"),
    }

    // The sync store (issue #182): the `sync/` artifact's presence turns
    // the durable enqueue on. Absent - the artifact was never stood up -
    // the intake behaves exactly as before (the observe-first plane;
    // `spiral sync up` is its activation, the reload cycle re-reads it).
    let sync_store = SyncStore::open(home);
    let sync: Option<&SyncStore> = sync_store.present().then_some(&sync_store);

    // The shipped connection: one `curl` per (re)connect, until the
    // interrupt. Neither the URL nor the secret is named past this
    // point - the loop's spans and messages carry classes only. The
    // relay stays the one the daemon started with: the reload cycle
    // adopts definition files, not the local.toml plumbing.
    let opener = CurlEventSourceFactory::new(&relay_url);
    let mut now_fn = serve::system_now_f64;
    let mut sleep_fn = |seconds: u64| std::thread::sleep(std::time::Duration::from_secs(seconds));
    let mut stop_fn = || false;
    // The definition watcher (issue #155): every judged frame and every
    // (re)connect asks the watcher whether the checkout's definition has
    // changed - a clean change ends the stream for a reload cycle, a
    // dirty one never leaves the current wiring.
    let mut watch = FactoryWatch::new(
        home,
        repo_root,
        &version,
        &store,
        Box::new(serve::system_now_f64),
    );
    let gh = GhCli::new();
    let mut factory = factory;
    let mut version = version;
    let mut owners = owners;
    // The drain hand-off (issue #155): the jobs held back from the last
    // cycle, pushed onto the next cycle's fresh queue with fresh run
    // ids (the run id counter is process-global, so ids never repeat).
    let mut waiting: Vec<(IntakeJob, u64)> = Vec::new();
    loop {
        // The runner side per cycle (issue #41, re-homed by #155): the
        // wiring of the definition the daemon currently runs - built
        // when the runner home and the builder prompt both read;
        // otherwise the intake still judges and queues (the spans), it
        // just runs nothing, and the reason names itself on stderr once.
        let wiring = build_runner_wiring(
            home,
            repo_root,
            &factory,
            &version,
            &gh,
            &store,
            !waiting.is_empty(),
        );
        // The last cycle's drained jobs (issue #155): re-queued here,
        // onto this cycle's fresh queue - a fresh run id per job,
        // recorded as `run_requeued` spans. First cycle: nothing waits.
        if let Some(wire) = &wiring {
            requeue_pending(wire, &waiting, &version, &store, &admissions);
            waiting.clear();
        } else if !waiting.is_empty() {
            eprintln!(
                "spiral intake: the runner is unwired after the reload - \
                 {} waiting job(s) held until a wiring reads",
                waiting.len()
            );
        }
        // The queue-time plugin resolution's store (issue #293), opened
        // per cycle against the current definition: a definition that
        // carries no references never touches the home's layout (the
        // pre-#293 posture); one that does fail-closes per cycle on a
        // store that cannot open - the queue-time gate then denies by
        // reference, with the full spans, never queues past the gate.
        let plugin_catalog = match plugin_load_verdict(home, &factory) {
            Ok(None) => None,
            Ok(Some(_)) => Some(
                spiral_store::plugin_catalog::PluginCatalog::open(home)
                    .expect("the store opened under plugin_load_verdict a moment ago"),
            ),
            Err(message) => {
                eprintln!("spiral intake: cannot read the plugin catalog: {message}");
                return 2;
            }
        };
        let frame = LoopFrame {
            store: &store,
            claims: &claims,
            admissions: &admissions,
            factory: &factory,
            version: &version,
            owners: &owners,
            definition: &definition_id(repo_root),
            sync,
            plugins: plugin_catalog.as_ref(),
        };
        // The hooks are rebuilt per cycle: the watcher is borrowed by
        // the hook only while the stream runs, so the cycle's adoption
        // below can update its baseline between cycles. The block ends
        // the borrow - the same release `drop` would give, without the
        // lint the borrow-ending drop draws (issue #155).
        let _state = {
            let mut hooks = LoopHooks {
                now: &mut now_fn,
                sleep: &mut sleep_fn,
                stop: &mut stop_fn,
                factory_changed: Some(&mut || watch.poll()),
            };
            stream_loop(&opener, &hook_secret, &frame, &mut hooks, wiring.as_ref())
        };
        // The shipped stop edge never fires, so the stream only ends
        // on a definition change the watcher offered; any other ending
        // (a real stop edge) leaves the daemon as it came.
        let Some((new_factory, new_version)) = watch.take_candidate() else {
            return 0;
        };
        // The drain (issue #155): the old wiring's runner stops between
        // runs, its waiting jobs come back for the fresh wiring.
        let drained = match wiring {
            Some(wire) => drain_wiring(wire, &version, &store),
            None => Vec::new(),
        };
        // The cycle's cleanup sweep: dead worktree stubs pruned, said
        // in a span.
        let pruned = prune_worktrees(repo_root);
        let epoch = serve::system_now_f64();
        append(&store, &drain_cleanup_span(pruned, &stamp(epoch), &version));
        if new_factory.modes.intake != Mode::On {
            // The reload turns the intake off (issue #155): the stream
            // is over, and the daemon stops - after the drained jobs
            // run on the final wiring (they were admitted while the
            // capability was on), so nothing acknowledged is dropped.
            if !drained.is_empty() {
                let final_wiring = build_runner_wiring(
                    home,
                    repo_root,
                    &new_factory,
                    &new_version,
                    &gh,
                    &store,
                    true,
                );
                if let Some(wire) = final_wiring {
                    requeue_pending(&wire, &drained, &version, &store, &admissions);
                    // Run to empty: wait for the queue, then for the
                    // last in-flight job to record, then stop the
                    // runner and join it.
                    while !wire.queue.is_empty() {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                    while wire.queue.current().is_some() {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                    wire.queue.begin_drain();
                    if let Some(runner) = wire.runner {
                        if let Err(e) = runner.join() {
                            eprintln!(
                                "spiral intake: the final runner thread ended with a panic: {e:?}"
                            );
                        }
                    }
                }
            }
            eprintln!("spiral intake: modes.intake is off after the reload - the daemon stops");
            return 0;
        }
        // The load-time drift warnings (issue #127) run per reload
        // boundary too: a new definition against the other definitions
        // the home knows.
        for warning in cross_definition_warnings(home, repo_root, &new_factory) {
            eprintln!("spiral intake: {warning}");
        }
        // The new definition's owner resolutions: the watcher checked
        // them before offering the candidate; here they are loaded for
        // the frame. A directory that fails closed in the seconds
        // between polls still fails closed.
        owners = match load_owner_resolutions(home, &new_factory) {
            Ok(owners) => owners,
            Err(exit) => return exit,
        };
        // The adoption: everything the next cycle reads is the new
        // definition's, and the watcher's baseline moves with it - one
        // `factory_reloaded` span names the change.
        watch.adopt(&new_version);
        factory = new_factory;
        version = new_version;
        // The drained jobs join the hand-off - pushed onto the next
        // cycle's fresh queue at its top.
        waiting.extend(drained);
        let epoch = serve::system_now_f64();
        append(
            &store,
            &factory_reloaded_span(&version, &stamp(epoch), &version),
        );
    }
}

/// The owner resolutions of the factory's targets (issue #126), loaded
/// once at intake start: the account directory read from the spiral
/// home, the pure resolution over it. A factory without owners never
/// touches the directory (the empty resolutions are final). A factory
/// with owners but an unreadable or foreign-schema directory, or a
/// duplicate-carrying one, fails closed: the intake refuses to run -
/// exit 2 - because accepting events for targets it cannot identify an
/// accountable human for is exactly the silent substitution the feature
/// exists to prevent.
fn load_owner_resolutions(home: &Path, factory: &Factory) -> Result<TargetOwners, i32> {
    if !factory.target.iter().any(|target| target.owner.is_some()) {
        return Ok(TargetOwners::default());
    }
    let directory = match OwnerDirectory::open(home) {
        Ok(directory) => directory,
        Err(e) => {
            eprintln!("spiral intake: cannot open the account directory: {e}");
            return Err(2);
        }
    };
    let accounts = match directory.accounts() {
        Ok(accounts) => accounts,
        Err(e) => {
            eprintln!("spiral intake: cannot read the account directory: {e}");
            return Err(2);
        }
    };
    let resolutions = match OwnerAccountDirectory::build(accounts) {
        Ok(directory) => directory.resolve_targets(factory),
        Err(message) => {
            eprintln!("spiral intake: {message}");
            return Err(2);
        }
    };
    for (repo, error) in &resolutions.failures {
        eprintln!("spiral intake: the owner of {repo} is unresolved: {error}");
    }
    Ok(resolutions)
}

/// The plugin half of a definition's load-time validation (issue #293):
/// every `[[target]]` plugin reference must resolve against the spiral
/// home's plugin catalog before the daemon adopts the definition (and
/// before the intake's first cycle runs), the same load-time posture
/// the owner resolutions keep. The grammar and schema half rode the
/// parse itself ([`spiral_core::plugins::definition_errors`] runs
/// inside `Factory::validate`); this is the external half.
///
/// - `Ok(None)`: the definition carries no references - the store is
///   never opened, the home's layout untouched, exactly the pre-#293
///   posture.
/// - `Ok(Some(errors))`: the load's verdict, empty when every
///   reference resolved.
/// - `Err(message)`: the store itself reads not - fail-closed.
fn plugin_load_verdict(home: &Path, factory: &Factory) -> Result<Option<Vec<String>>, String> {
    if !factory
        .target
        .iter()
        .any(|target| !target.plugins.is_empty())
    {
        return Ok(None);
    }
    let catalog =
        spiral_store::plugin_catalog::PluginCatalog::open(home).map_err(|e| e.to_string())?;
    match catalog.snapshot() {
        Ok(snapshot) => Ok(Some(spiral_core::plugins::load_time_errors(
            factory, &snapshot,
        ))),
        Err(e) => Err(e.to_string()),
    }
}

/// Assemble the runner side (issue #41): the runner home out of `$SPIRAL_HOME`'s
/// `local.toml` (`[repos]` and friends), the builder prompt out of the
/// checkout's factory, and the thread that eats the queue. `None` (with
/// a stderr note) when a piece does not read - the wiring is all or
/// nothing, because an ack comment that promises a run with nobody to
/// run it would lie.
fn build_runner_wiring<'a>(
    home: &Path,
    repo_root: &Path,
    factory: &Factory,
    version: &str,
    github: &'a dyn GitHub,
    store: &TraceStore,
    handoff: bool,
) -> Option<RunnerWiring<'a>> {
    // The identity gate (issue #291, step 5): the daemon validates its
    // git commit identity before anything queues. The settings store's
    // entry is read off the one settings file - the same
    // `spiral_core::app::Settings` deserialization the desktop wrote,
    // the same `GitIdentity` struct this wiring rides. A line whose
    // resolution refuses - `fallback = "error"` over an identity the
    // configuration cannot produce - unwires the runner fail-closed:
    // the runs queue nowhere, because the demand was never met. The
    // per-block defects without the demand are named on stderr and
    // queueing rides on - the run-time resolver degrades them per
    // each block's own fallback.
    let settings_identity = match spiral_store::settings_file::read(home) {
        Ok(fields) => {
            let (settings, defaulted) =
                spiral_core::app::Settings::from_fields(fields.unwrap_or_default());
            if !defaulted.is_empty() {
                eprintln!(
                    "spiral intake: settings.json: invalid {}, using the default",
                    defaulted.join(", ")
                );
            }
            settings.identity
        }
        Err(error) => {
            eprintln!("spiral intake: settings.json is not read: {error}");
            None
        }
    };
    let identity_errors = spiral_core::git_identity::startup_errors(
        factory.identity.as_ref(),
        &factory
            .target
            .iter()
            .filter_map(|target| {
                target
                    .identity
                    .as_ref()
                    .map(|identity| (target.repo.as_str(), identity))
            })
            .collect::<Vec<_>>(),
        settings_identity.as_ref(),
    );
    match spiral_core::git_identity::startup_block_reason(
        factory.identity.as_ref(),
        settings_identity.as_ref(),
    ) {
        Some(reason) => {
            for error in &identity_errors {
                eprintln!("spiral intake: the runner is unwired: identity: {error}");
            }
            eprintln!("spiral intake: the runner is unwired: identity: {reason}");
            return None;
        }
        None => {
            for error in &identity_errors {
                eprintln!("spiral intake: identity: {error}");
            }
        }
    }
    let home_file = home.join(LOCAL_TOML);
    let Ok(home_text) = std::fs::read_to_string(&home_file) else {
        eprintln!(
            "spiral intake: the runner is unwired: {} reads not",
            home_file.display()
        );
        return None;
    };
    let Some(runner_home) = spiral_core::runner::runner_home_config(&home_text) else {
        eprintln!(
            "spiral intake: the runner is unwired: {} parses not as a \
             runner home ([repos] and friends)",
            home_file.display()
        );
        return None;
    };
    if runner_home.repos.is_empty() {
        eprintln!(
            "spiral intake: the runner is unwired: {} names no checkout \
             under [repos]",
            home_file.display()
        );
        return None;
    }
    let template = match load_builder_prompt(repo_root) {
        Ok(template) => template,
        Err(e) => {
            eprintln!(
                "spiral intake: the runner is unwired: the builder prompt \
                 reads not: {e}"
            );
            return None;
        }
    };
    // The skill and principle registries (issue #153), loaded at startup:
    // both optional (the directories absent is an empty registry, runs
    // proceed unskilled), but a registry file that does not validate
    // unwires the runner - the same fail-closed shape as the builder
    // prompt, and `spiral factory check` catches the file in CI.
    let skillset = match load_skillset(repo_root) {
        Ok(skillset) => skillset,
        Err(e) => {
            eprintln!(
                "spiral intake: the runner is unwired: the skill registry \
                 validates not: {e}"
            );
            return None;
        }
    };
    // The dispatch resolution (issue #254): the runner walks the chain
    // resolved at dispatch time - priorities deduplicated, legacy aliases
    // resolved, every entry route-stamped - never the raw declaration. A
    // chain that resolves to nothing unwires the runner like any other
    // unread piece: an ack comment promising runs that dispatch nowhere
    // would lie. (`factory check` already validates the same resolution,
    // so this is the fail-closed belt, not the only brace.)
    let chain = match spiral_core::model_fallback::dispatch(&factory.models) {
        Ok(plan) => spiral_core::model_fallback::models_of_plan(&plan),
        Err(e) => {
            eprintln!("spiral intake: the runner is unwired: the model chain dispatches not: {e}");
            return None;
        }
    };
    // The runner resolution's factory half (issue #208): built once,
    // the runner config and the wiring's selector both share it.
    let selection = spiral_core::runner_resolve::RunnerSelection::from_factory(factory);
    // The agent backend (issue #284): the factory's `[backend]` table
    // built on process-shared handles (the gate and the ledger live the
    // wiring's whole life, every run and every serve loop iteration
    // dispatch through the same budget). The table absent is the plain
    // single backend - `None` here, no gate, no spans; a misconfigured
    // name (validate already refused it, this is the belt) unwires
    // fail-soft with a stderr note to the same shape.
    let backend = spiral_exec::backend::BackendOptions::from_factory(&factory.backend);
    let config = builder_runner::RunnerConfig {
        home: runner_home,
        chain,
        paused_models: factory.models.paused.clone(),
        run_minutes: factory.budgets.run_minutes,
        // The one-command deadline (issue #285): the factory's guard
        // budget, the runner clamps it to the attempt ceiling in use.
        command_deadline_seconds: factory.budgets.command_deadline_seconds,
        // The quota pause's retry budget (issue #158): the factory's
        // `[budgets] retries_per_item` - the same line the delivery
        // retry budget reads - the hard maximum of quota waits one
        // work item's lineage may take.
        quota_retries: factory.budgets.retries_per_item,
        // Held child results' resume policy (issue #4686).
        hold_resume: factory.holds.resume,
        relay: factory.relay,
        template,
        instructions: factory.instructions.clone(),
        factory_version: version.to_string(),
        proxy: None,
        // The fleet scheduler's configuration (issue #242): the
        // factory's `[scheduling]` table as the operator wrote it -
        // absent is the default, the queue plans in arrival order and
        // nothing is deferred, capped or parked.
        scheduling: factory.scheduling.clone(),
        // The permission manifest (issue #157): the factory's
        // `[permissions]` table as the operator wrote it - absent is
        // the default, the gate resolves inert, the runs are exactly
        // as before.
        permissions: factory.permissions.clone(),
        // The merge manifest (issue #246): the factory's `[merge]`
        // table as the operator wrote it - absent is the default, the
        // merge-scope gate runs nowhere, the runs are exactly as
        // before.
        merge_manifest: factory.merge.clone(),
        // The capability catalog (issue #105): the file-backed cache
        // under the Spiral home; an unreadable store is a cold cache -
        // the runs validate against what the catalog can prove, and a
        // configured level the empty catalog cannot prove downgrades
        // to level-free, never a broken intake.
        catalog: spiral_store::catalog_store::CatalogStore::default_store()
            .and_then(|store| store.load())
            .ok(),
        // The factory's requested efforts (issue #105), parsed to the
        // level vocabulary; unparseable names are gone at the factory
        // validation, the runner's parse here is belt and braces.
        efforts: factory
            .models
            .efforts
            .iter()
            .filter_map(|(model, effort)| {
                spiral_core::capabilities::EffortLevel::parse_name(effort)
                    .map(|level| (model.clone(), level))
            })
            .collect(),
        // The pipeline-level tuning (issue #213): the default effort
        // parsed to the level vocabulary (the same belt and braces as
        // `efforts` - validation already rejected unparseable names)
        // and the advisor ladder as written - the pipeline default and
        // the per-step overrides keyed by the chain-entry text.
        effort: factory
            .models
            .effort
            .as_deref()
            .and_then(spiral_core::capabilities::EffortLevel::parse_name),
        advisor: factory.models.advisor.clone(),
        advisors: factory.models.advisors.clone(),
        // The agent-assignment rotation (issue #107): the runner pins
        // every dequeued run to the rotation's next eligible agent and
        // leases that agent's credential. An unconfigured (member-less)
        // rotation dispatches exactly as before - unpinned - so the
        // wiring is always-on and operators opt in per member with
        // `spiral assignment add`.
        assignment: Some(builder_runner::AssignmentConfig {
            home: home.join("assignment"),
        }),
        // The scoped token rotation (issue #114): off until a token
        // authority and its delivery directory are configured - a run
        // without one is issued no token and works exactly as before.
        rotation: None,
        // The context propagation (issue #136): the factory's frozen
        // paths and capability modes ride every attempt's envelope,
        // and the `[builder]` override - when the factory names one -
        // augments (the default spelling) or replaces it. A factory
        // without `[builder]` dispatches the full default envelope,
        // zero configuration.
        context: spiral_core::context::ContextPropagationConfig {
            override_spec: factory
                .builder
                .context_expression
                .as_deref()
                .filter(|expression| !expression.trim().is_empty())
                .map(|expression| spiral_core::context::ContextOverrideSpec {
                    mode: factory
                        .builder
                        .context_mode
                        .as_deref()
                        .and_then(spiral_core::context::ContextOverrideMode::parse)
                        .unwrap_or(spiral_core::context::ContextOverrideMode::Augment),
                    expression: expression.to_string(),
                }),
            frozen_paths: factory.frozen.paths.clone(),
            capability_modes: spiral_core::context::modes_map(&factory.modes),
            runbook_scheduled: factory
                .runbook
                .as_ref()
                .and_then(|book| book.scheduled.as_ref())
                .and_then(spiral_core::runbook::scheduled_note),
        },
        // The image variant (issue #341): the factory's declared
        // variant name (when present) rides every run's span. The
        // compressed size is unknown at intake - it is measured by
        // the build pipeline, not the factory definition.
        image_variant_name: factory.image_variants.first().map(|v| v.name.clone()),
        image_compressed_size_bytes: None,
        // The skill and principle registries (issue #153): loaded above,
        // the router's input; every attempt selects and injects.
        skills: skillset,
        // The diff-size guardrail (issue #243): the factory's
        // `[diff_guard]` table plus every target's `max_diff_lines`
        // override, as the operator wrote it - absent is the default
        // (2000 lines, the module's lock/snapshot exclusions), the
        // runs guarded exactly the default posture.
        diff_guard: spiral_core::diff_guard::GuardConfig::from_factory(factory),
        // The delivery playbook (issue #231): the build-time steps a
        // successful run executes and records - a factory without
        // `[runbook.delivery]` builds exactly as before.
        runbook: factory
            .runbook
            .as_ref()
            .and_then(|runbook| runbook.delivery.clone()),
        // The dequeue-time owner re-validation (issue #208): the
        // spiral home's account directory, the same store the intake's
        // owner resolutions read - a revoked account denies at the
        // dequeue itself, before any credential is leased.
        owner_directory: Some(home.join("owner_directory")),
        // The factory half of the runner resolution (issue #208): the
        // targets' explicit selections, their owners and the declared
        // fleets - the manual-run reconcile resolves through it, with
        // the workspace half on `self.home`.
        runner_selection: Some(selection.clone()),
        // The commit authorship policy (issue #203): the factory's
        // `[commit_attribution]` table as the operator wrote it -
        // absent is the feature off, the runs authored exactly as
        // before (the machine git config, no verification).
        commit_attribution: factory.commit_attribution.clone(),
        // The worker delivery's bounds (issue #175): the factory's
        // `[delivery_limits]` table resolved - the ceiling the
        // admission gate judged the payload against, re-read here for
        // the runner's context delivery and the refusal threshold.
        delivery: spiral_core::delivery_limits::DeliveryLimits::from_factory(factory),
        // The agent backend (issue #284): the factory's `[backend]`
        // selection on the shared handles built above - the table
        // absent is `None`, the plain single backend.
        backend,
        // The dependency-vulnerability scanner (issue #287): the
        // factory's `[modes] scan` - off by default, an old definition
        // never queries the advisory database.
        scan_mode: factory.modes.scan,
        // The run's git identity (issue #291): the factory's
        // `[identity]` tables (the definition-wide one plus each
        // target's own override, keyed by `owner/repo`) as the
        // operator wrote them, and the settings store's entry read off
        // the one settings file (the gate above read it). The
        // resolution and the worktree write happen per run in
        // `run_one` - this wiring carries the raw halves.
        identity_factory: factory.identity.clone(),
        identity_targets: factory
            .target
            .iter()
            .filter_map(|target| {
                target
                    .identity
                    .as_ref()
                    .map(|identity| (target.repo.clone(), identity.clone()))
            })
            .collect(),
        identity_settings: settings_identity,
        // The queue-time and dequeue-time plugin validation (issue
        // #293): the spiral home's plugin catalog, plus each target's
        // references keyed by `owner/repo` the same map
        // `identity_targets` keys by. A factory without references
        // carries empty maps - the runners gate nothing (exactly the
        // pre-#293 dispatches); one with references re-resolves at the
        // dequeue itself.
        plugin_catalog: Some(home.join("plugins")),
        plugin_refs: factory
            .target
            .iter()
            .filter(|target| !target.plugins.is_empty())
            .map(|target| (target.repo.clone(), target.plugins.clone()))
            .collect(),
        // The credential bindings (issue #357): each target's resolved
        // agent settings' `credential_binding` - the identifier the
        // run's definition pins by name, keyed by `owner/repo` the same
        // map `identity_targets` keys by. A factory whose targets name
        // no binding carries an empty map - the run's resolution then
        // walks the remaining sources (the saved secret, the connected
        // account, the environment default), exactly the pre-#357
        // dispatches.
        credential_binding: factory
            .target
            .iter()
            .filter_map(|target| {
                factory
                    .agent_settings(&target.repo)
                    .credential_binding
                    .as_deref()
                    .map(|binding| (target.repo.clone(), binding.to_string()))
            })
            .collect(),
        min_cli_versions: factory
            .target
            .iter()
            .filter_map(|target| {
                factory
                    .agent_settings(&target.repo)
                    .min_cli_version
                    .map(|version| (target.repo.clone(), version))
            })
            .collect(),
        // The credit ledger's home (issue #1866): the spiral home's
        // `credits/` directory, where usage-credit records live. The
        // runner gates dequeued jobs on window-valid credits before
        // they start - an unwired ledger (None) dispatches every run
        // exactly as before.
        credit_ledger_home: Some(home.join("credits")),
        // The factory's declared usage windows (issue #1866): the
        // window IDs credits may be scoped to. Empty means all credits
        // are all-scope by default.
        usage_windows: factory.usage_windows.iter().map(|w| w.id.clone()).collect(),
    };
    let queue = builder_runner::JobQueue::new();
    if handoff {
        queue.expect_handoff();
    }
    let loop_queue = queue.clone();
    let loop_store = store.clone();
    let loop_agent = OpenCodeRunner::from_home(home);
    let loop_config = config.clone();
    // The fleet sandbox runtime (issue #122): built off the `[fleet]`
    // table when one is configured - and only then. A configured fleet
    // whose credential environment variable reads not is a stderr note
    // and a pool-less runner: the runs never depend on the pool.
    let fleet_configured = spiral_core::runner::fleet_config(&home_text);
    // The host log export's offer (issue #194): the `[log_export]`
    // table of the runner host's local.toml, validated once at the
    // wiring. A valid offer names the log scope every lease stamps;
    // an invalid one is a stderr refusal and no scope - the fleet
    // runs on either way (the export is strictly best-effort, pitfall
    // 1: the wiring never blocks or slows on it).
    let log_offer = spiral_core::runner_log::prepared_log_export(&home_text, |env| {
        std::env::var(env)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    });
    let log_scope = match log_offer {
        Ok(Some(export)) => {
            eprintln!("spiral intake: host log export on - scope {}", export.scope);
            Some(export.scope)
        }
        Ok(None) => None,
        Err(problem) => {
            eprintln!("spiral intake: log export refused: {problem}");
            None
        }
    };
    let fleet_runtime = fleet_configured.as_ref().and_then(|fleet| {
        match builder_runner::runtime_from_fleet(
            fleet,
            store.clone(),
            version,
            spiral_exec::audit::fleet_audit_config(home),
            log_scope.clone(),
        ) {
            Some(manager) => {
                // The pull coordinator rides the manager (issue #205):
                // the resilient layer between the serve loop and the
                // fleet - the rate-limited window, its escalating
                // backoff, the burst budget - so one burst of N runs
                // pulls like one well-mannered fleet client. The
                // manager below it answers exactly as shipped.
                let policy = spiral_exec::sandbox_manager::PullPolicy::from_fleet(fleet);
                let coordinator = spiral_exec::sandbox_pull::PullCoordinator::new(manager, policy);
                Some(Box::new(coordinator) as Box<dyn builder_runner::SandboxRuntime>)
            }
            None => {
                eprintln!(
                    "spiral intake: fleet sandbox configured but ${} reads not - \
                     running without the pool",
                    fleet.token_env
                );
                None
            }
        }
    });
    // The runner thread's handle (issue #155): kept on the wiring so
    // the reload cycle can join it after the drain - the join is the
    // proof the in-flight run recorded before the wiring is dropped.
    let dispatch_root = repo_root.to_path_buf();
    let current_factory = std::cell::RefCell::new(factory.clone());
    let spinned = std::thread::Builder::new()
        .name("spiral-runner".into())
        .spawn(move || {
            let gh = GhCli::new();
            let mut stop = || false;
            let mut now = serve::system_now_f64;
            // The dispatch-boundary second look (issue #6191): the SAME
            // `sender_admission` predicate as enqueue, evaluated against
            // the current factory definition on disk right before the
            // job would spawn work. Read-only wrt budgets (no
            // `IntakeState`, no `record_queued`, no rate/cap writes).
            let revalidate = move |job: &spiral_core::intake::IntakeJob| -> Option<String> {
                // Single-threaded interior mutability (`RefCell`), NOT a
                // lock: no mutex is acquired here or held across any queue
                // or store call. The borrow lives only inside this call.
                let mut current_factory = current_factory.borrow_mut();
                // Re-read `factory/factory.toml` at each dispatch so a
                // sender removed from `trusted_authors`, added to
                // `paused_senders`, a removed target or a paused
                // `[modes] intake` applies without restarting the daemon.
                // A half-written/unparseable file mid-edit keeps the last
                // good definition rather than cancelling on a write race.
                if let Ok((fresh, _, _)) = load_factory(&dispatch_root) {
                    *current_factory = fresh;
                }
                // The ONE shared second-look policy, built around the
                // same `sender_admission` predicate enqueue calls (also
                // handles force-starts, the rollout gate, capability
                // pause and target removal).
                spiral_core::intake::dispatch_revalidation_reason(job, &current_factory)
            };
            builder_runner::serve(
                &loop_queue,
                &gh,
                &loop_agent,
                &loop_store,
                &loop_config,
                fleet_runtime.as_deref(),
                &mut stop,
                &mut now,
                true,
                Some(&revalidate),
            );
        });
    let Ok(runner) = spinned else {
        eprintln!("spiral intake: the runner thread would not start");
        return None;
    };
    // The base-branch watch (issue #224): a quiet thread beside the
    // runner - each tick reads the current branch of every checkout a
    // queued or in-flight run works from, and a branch that moved while
    // the daemon stayed up lands as a `base_branch_changed` span on the
    // affected item's trail. Fail-soft on both ends: a checkout that
    // reads not and a store that writes not leave the watch silent -
    // reported context, never a run blocker. The first sight of a repo
    // is its baseline, not a change.
    {
        let watch_queue = queue.clone();
        let watch_store = store.clone();
        let watch_home = config.home.clone();
        let watch_version = config.factory_version.clone();
        let _ = std::thread::Builder::new()
            .name("spiral-branch-watch".into())
            .spawn(move || base_branch_watch(watch_queue, watch_store, watch_home, watch_version));
    }
    Some(RunnerWiring {
        queue,
        chain: config.chain.clone(),
        marker: config.home.marker.clone(),
        provenance: ProvenanceIndex::new(),
        github: Some(github),
        runner: Some(runner),
        // The runner resolution (issue #208): the factory half was
        // built for the runner config already; the workspace half
        // rides the runner home's own maps, both read once here.
        selection: selection.clone(),
        workspace_runners: config.home.workspace_runners.clone(),
        runner_default: config.home.runner_default.clone(),
        selector: {
            let fleets = selection.fleets.clone();
            let lookup: FleetLookup = Box::new(move |name: &str| fleets.get(name).cloned());
            RefCell::new(RunnerSelector::new(lookup))
        },
    })
}

/// The base-branch watch's tick interval (issue #224): the same steady
/// cadence the runner's reconcile pass beats at (issue #141).
const BASE_BRANCH_WATCH_INTERVAL_S: u64 = 30;

/// The base-branch watch loop (issue #224): [`base_branch_tick`] every
/// [`BASE_BRANCH_WATCH_INTERVAL_S`] seconds, for the daemon's life - the
/// runner's thread keeps the same posture (it does not outlive the
/// process; nothing signals it either).
fn base_branch_watch(
    queue: builder_runner::JobQueue,
    store: TraceStore,
    home: spiral_core::runner::RunnerHome,
    version: String,
) {
    let mut known: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    loop {
        let _ = base_branch_tick(&queue, &store, &home, &version, &mut known);
        std::thread::sleep(std::time::Duration::from_secs(BASE_BRANCH_WATCH_INTERVAL_S));
    }
}

/// One tick of the base-branch watch (issue #224): every repo a queued
/// or in-flight run works from gets its checkout's current branch read
/// (`git -C ... symbolic-ref HEAD`, the run-start path's own
/// read) and compared against the last-known one -
///
///   - first sight is the baseline: remembered, never spanned,
///   - unchanged is silence,
///   - changed is one `base_branch_changed` span on the affected
///     item's trail (the in-flight run's number on it, when one runs),
///     the old and new branch named. A store write that fails keeps the
///     old memory so the next tick retries the same change.
///
/// Returns the number of changes spanned. In-memory bookkeeping only:
/// the map dies with the thread, and the next daemon re-baselines.
pub fn base_branch_tick(
    queue: &builder_runner::JobQueue,
    store: &TraceStore,
    home: &spiral_core::runner::RunnerHome,
    version: &str,
    known: &mut std::collections::HashMap<String, String>,
) -> usize {
    // Repo → (the item to route the span to, the in-flight run or
    // None): the current run anchors its repo when one runs, else the
    // first waiting job.
    let mut anchors: std::collections::BTreeMap<String, (spiral_core::span::ItemRef, Option<u64>)> =
        std::collections::BTreeMap::new();
    if let Some(current) = queue.current() {
        let repo = current.repo.clone();
        if let Some((owner, name)) = repo.split_once('/') {
            let item = spiral_core::span::ItemRef {
                owner: owner.to_string(),
                repo: name.to_string(),
                issue: current.issue,
            };
            anchors.insert(repo, (item, Some(current.run)));
        }
    }
    for item_text in queue.waiting_items() {
        let Ok(item) = spiral_core::span::ItemRef::parse(&item_text) else {
            continue;
        };
        let repo = format!("{}/{}", item.owner, item.repo);
        anchors.entry(repo).or_insert((item, None));
    }
    let mut changes = 0;
    for (repo, (item, run)) in anchors {
        let Some(dir) = home.repos.get(&repo) else {
            continue;
        };
        let Some(branch) = builder_runner::checkout_base_branch(dir) else {
            continue;
        };
        match known.get(&repo) {
            None => {
                known.insert(repo, branch);
            }
            Some(prev) if *prev == branch => {}
            Some(prev) => {
                let ts = stamp(serve::system_now_f64());
                let span = spiral_core::runner::base_branch_changed_span(
                    &item, run, &repo, prev, &branch, &ts, version,
                );
                match store.append(&span) {
                    Ok(_) => {
                        known.insert(repo, branch);
                        changes += 1;
                    }
                    Err(e) => {
                        // The memory stays: the next tick retries this
                        // same change, so it is never lost, never
                        // doubled either (the store dedupes by span id).
                        eprintln!("spiral intake: the base-branch change span writes not: {e}");
                    }
                }
            }
        }
    }
    changes
}

/// The definition watcher (issue #155): polls `factory/` under the
/// checkout, compares [`spiral_core::factory::factory_version`] hashes
/// and reports whether the daemon should leave the stream for a reload
/// cycle. The shipped detection is a hash poll per judged frame and per
/// (re)connect - a cheap FNV-1a walk of a handful of files (ADR-0001
/// D13: no `notify`, no dependency; the same mechanism `spiral run`'s
/// per-pass reload already uses), not a push.
///
/// A poll answers `true` (the stream should end; [`FactoryWatch::take_candidate`]
/// hands back the loaded definition) only when a changed definition
/// **loads cleanly** - and its targets' owners resolve. Anything else
/// keeps the daemon on its current wiring, said once per distinct
/// failing state: a rejection (a `factory_reload_rejected` span in the
/// trail, the full message list on stderr, paths first, a concrete
/// example next) or - silently, because nothing changed in the hash -
/// the unchanged definition at rest. A mid-edit broken state is
/// therefore never a false positive, and a stuck one never spams.
pub struct FactoryWatch {
    /// The checkout root; the definition files live under `factory/`.
    root: PathBuf,
    /// The spiral home: the owner resolutions re-resolve against its
    /// account directory before a candidate is offered.
    home: PathBuf,
    /// The version the daemon currently runs (the adoption target).
    current: String,
    /// The loaded clean candidate, if the last poll saw a change.
    candidate: Option<(Factory, String)>,
    /// The text of the last rejected load - the once-per-distinct-state
    /// guard: an unchanged failing state is never re-announced, and a
    /// recovered (`current` again) or a changed-again state re-arms it.
    last_rejected: Option<String>,
    /// The version whose cross-field warnings were last announced -
    /// the same once-per-version guard for the dead-section diagnostics.
    told_warnings: Option<String>,
    /// The store the `factory_reload_rejected` spans land in.
    store: TraceStore,
    /// The span clock, the daemon's own (the tests' scripted clock).
    now: Box<dyn FnMut() -> f64>,
}

impl FactoryWatch {
    /// A watcher over `root`, seeded with the version the daemon just
    /// loaded - nothing is announced for the definition already running.
    pub fn new(
        home: &Path,
        root: &Path,
        current: &str,
        store: &TraceStore,
        now: Box<dyn FnMut() -> f64>,
    ) -> FactoryWatch {
        FactoryWatch {
            root: root.to_path_buf(),
            home: home.to_path_buf(),
            current: current.to_string(),
            candidate: None,
            last_rejected: None,
            told_warnings: None,
            store: store.clone(),
            now,
        }
    }

    /// Poll once. `false` means "carry on": the definition is unchanged,
    /// or it changed but does not load - the daemon keeps its current
    /// wiring either way. `true` means a clean changed definition is
    /// waiting in [`FactoryWatch::take_candidate`].
    pub fn poll(&mut self) -> bool {
        match load_factory(&self.root) {
            Err(e) => {
                let key = format!("{e:?}");
                if self.last_rejected.as_deref() != Some(key.as_str()) {
                    self.last_rejected = Some(key);
                    // Rejected, said once per distinct failing state
                    // (issue #155): every problem named, the span in
                    // the trail, the daemon never off its wiring.
                    eprintln!(
                        "spiral intake: the changed factory/ files load not, \
                         keeping the current wiring: {e}"
                    );
                    let epoch = (self.now)();
                    append(
                        &self.store,
                        &factory_reload_rejected_span(&e.errors, &stamp(epoch), &self.current),
                    );
                }
                false
            }
            Ok((factory, _, version)) => {
                if version == self.current {
                    // The definition is unchanged (or a broken mid-edit
                    // state recovered): the rejection guard re-arms.
                    self.last_rejected = None;
                    return false;
                }
                self.announce(&factory, &version);
                // The owner resolutions (issue #126) are load-time rules
                // on the new definition: a directory that fails closed
                // (unreadable, foreign schema, duplicates) is a rejected
                // reload - the daemon never adopts a definition it
                // cannot hold accountable. A resolution the directory
                // merely lacks is not this: the events of that target
                // are rejected with the named reason, exactly as the
                // daemon's first load behaves.
                if load_owner_resolutions(&self.home, &factory).is_err() {
                    self.last_rejected = Some(version);
                    let epoch = (self.now)();
                    append(
                        &self.store,
                        &factory_reload_rejected_span(
                            &[
                                "the account directory reads not or carries a foreign schema - \
                              the reload fails closed (see the daemon's stderr)"
                                    .to_owned(),
                            ],
                            &stamp(epoch),
                            &self.current,
                        ),
                    );
                    return false;
                }
                // The plugin references (issue #293): the external half
                // of the load-time validation on the candidate
                // definition - every declared source must resolve
                // against the plugin catalog before the daemon adopts
                // it. A catalog that reads not, or a reference that
                // resolves not, rejects the reload: the full list on
                // the `factory_reload_rejected` span, the daemon never
                // off its wiring. A definition without references
                // validates nothing - exactly the pre-#293 posture.
                match plugin_load_verdict(&self.home, &factory) {
                    Ok(None) => {}
                    Ok(Some(errors)) if errors.is_empty() => {}
                    verdict => {
                        self.last_rejected = Some(version);
                        let epoch = (self.now)();
                        let errors = match verdict {
                            Err(message) => {
                                vec![format!(
                                    "plugin catalog: the store reads not - the reload fails \
                                     closed: {message}"
                                )]
                            }
                            Ok(Some(errors)) => errors,
                            _ => Vec::new(),
                        };
                        for error in &errors {
                            eprintln!("spiral intake: {error}");
                        }
                        let checked = factory
                            .target
                            .iter()
                            .map(|target| target.plugins.len())
                            .sum::<usize>();
                        append(
                            &self.store,
                            &plugin_check_span(checked, &errors, &stamp(epoch), &self.current),
                        );
                        append(
                            &self.store,
                            &factory_reload_rejected_span(&errors, &stamp(epoch), &self.current),
                        );
                        return false;
                    }
                }
                self.candidate = Some((factory, version));
                true
            }
        }
    }

    /// The cross-field warnings (issue #155) of a candidate definition,
    /// announced once per version on stderr: a sub-table set while the
    /// mode that reads it sits off is a diagnostic, never a rejection -
    /// an operator whose factory works today keeps it working.
    fn announce(&mut self, factory: &Factory, version: &str) {
        if self.told_warnings.as_deref() == Some(version) {
            return;
        }
        self.told_warnings = Some(version.to_string());
        for warning in spiral_core::factory::warnings(factory) {
            eprintln!("spiral intake: {warning}");
        }
    }

    /// The clean candidate the last `true` poll loaded. One take: the
    /// cycle that adopts it is the only consumer.
    pub fn take_candidate(&mut self) -> Option<(Factory, String)> {
        self.candidate.take()
    }

    /// Adopt the adopted: the watcher's baseline becomes the new
    /// version, so the next poll compares against it.
    pub fn adopt(&mut self, version: &str) {
        self.current = version.to_string();
        self.last_rejected = None;
        self.told_warnings = None;
        self.candidate = None;
    }
}

/// One reload cycle's drain (issue #155): stop the old wiring's runner
/// between runs and hand back its waiting jobs. The span says what was
/// there when the drain began (the waiting count, the in-flight run);
/// the join is the proof the in-flight run finished recording before
/// anything moves - a healthy run is never marked failed by a drain.
fn drain_wiring(
    wire: RunnerWiring<'_>,
    version: &str,
    store: &TraceStore,
) -> Vec<(IntakeJob, u64)> {
    let pending = wire.queue.len();
    let in_flight = wire.queue.current().map(|current| current.run);
    let epoch = serve::system_now_f64();
    append(
        store,
        &drain_started_span(pending, in_flight, &stamp(epoch), version),
    );
    wire.queue.begin_drain();
    // The join blocks until `serve` returns - after the in-flight run
    // (bounded by the run's own budget), never in the middle of one.
    if let Some(runner) = wire.runner {
        if let Err(e) = runner.join() {
            eprintln!("spiral intake: the runner thread ended with a panic: {e:?}");
        }
    }
    let waiting = wire.queue.drain_pending();
    if !waiting.is_empty() {
        eprintln!(
            "spiral intake: drain done; {} waiting job(s) re-queued with fresh run ids",
            waiting.len()
        );
    }
    waiting
}

/// The re-queue half of the cycle (issue #155): every drained job is
/// pushed onto the fresh wiring's queue - a fresh run id per job, from
/// the queue's own counter - and one `run_requeued` span records the
/// hand-over (`from_run` old, `run` new). The requeue is a hand-off, not
/// a new admission: it never re-enters the gates, and the queued-ack
/// comment of the first admission stands. The admission ledger (issue
/// #249) learns the fresh run id the enqueue answers - the requeued
/// job's entry is the requeue's, so a startup reconcile never mistakes
/// a drained job for a run-less one.
fn requeue_pending(
    wire: &RunnerWiring<'_>,
    waiting: &[(IntakeJob, u64)],
    version: &str,
    store: &TraceStore,
    admissions: &IntakeAdmissionStore,
) {
    for (job, from_run) in waiting {
        let (run, _) = wire.queue.push(job.clone());
        let epoch = serve::system_now_f64();
        append(
            store,
            &run_requeued_span(job, *from_run, run, &stamp(epoch), version),
        );
        if let Some(key) = admission_key_from_job(job) {
            let note = AdmissionRecord {
                event_key: key,
                at: epoch,
                delivery: None,
                item: None,
                run: Some(run),
                disposition: None,
                ts: stamp(epoch),
                tag: String::new(),
            };
            if let Err(e) = admissions.note(&note) {
                eprintln!(
                    "spiral intake: the admission ledger notes the requeue's run id not: {e}"
                );
            }
        }
    }
}

/// The cycle's cleanup sweep (issue #155): best-effort `git worktree
/// prune` under the checkout - the drained cycle's chance to drop the
/// worktree stubs of any run that ended without its own cleanup. The
/// count is what `prune -v` reports; a missing git or a read-only
/// checkout prunes nothing and says nothing - fail-open, never a
/// reload blocker.
fn prune_worktrees(repo_root: &Path) -> usize {
    let Ok(output) = std::process::Command::new("git")
        .arg("worktree")
        .arg("prune")
        .arg("-v")
        .current_dir(repo_root)
        .output()
    else {
        return 0;
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with("Removing"))
        .count()
}

/// The `local.toml` name of the relay configuration (issue #40), under
/// the spiral home: the file `opencode_path` lives in too.
const LOCAL_TOML: &str = "local.toml";

/// Read `[intake] relay_url` and `hook_secret` out of a `local.toml` -
/// the pure read [`intake_config`] makes. `None` is no relay configured
/// and the caller refuses to run (issue #40).
fn intake_from_local_toml(path: &Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(path).ok()?;
    let config = spiral_core::intake::intake_config(&text)?;
    Some((config.relay_url, config.hook_secret))
}

/// The claiming definition's identifier (issue #127): the canonical
/// checkout root when the file system canonicalizes it, the path as
/// named otherwise. Stable across a daemon's restarts, and a checkout
/// moved elsewhere is a new definition - honest for claiming.
pub fn definition_id(repo_root: &Path) -> String {
    match std::fs::canonicalize(repo_root) {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(_) => repo_root.to_string_lossy().into_owned(),
    }
}

/// `~` at the path's front to the process's `HOME`; an empty `HOME`
/// leaves the path untouched.
fn expand_home(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(stripped) = text.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home).join(stripped);
            }
        }
    }
    path.to_path_buf()
}

/// The load-time intake routing validation (issue #127): this checkout's
/// definition, first, then every other definition's factory the local
/// home's `[repos]` table names - a sibling checkout with a
/// `factory/factory.toml` that parses. One warning per overlapping
/// (pair, repository); a sibling whose factory is present but does not
/// parse warns about itself. A sibling without a factory directory is
/// no definition and no warning.
pub fn cross_definition_warnings(home: &Path, repo_root: &Path, factory: &Factory) -> Vec<String> {
    let own = IntakeDefinition {
        id: definition_id(repo_root),
        targets: factory.target.iter().map(|t| t.repo.clone()).collect(),
        routing: factory.intake_routing.clone(),
    };
    let local_toml = match std::fs::read_to_string(home.join(LOCAL_TOML)) {
        Ok(text) => text,
        Err(_) => return Vec::new(),
    };
    let Some(runner_home) = spiral_core::runner::runner_home_config(&local_toml) else {
        return Vec::new();
    };
    let mut definitions = vec![own];
    let mut warnings = Vec::new();
    for path in runner_home.repos.into_values() {
        let path = expand_home(Path::new(&path));
        if std::fs::canonicalize(&path)
            .is_ok_and(|canonical| canonical.to_string_lossy() == definitions[0].id.as_str())
        {
            continue;
        }
        if !path.join("factory").join("factory.toml").is_file() {
            continue;
        }
        match load_factory(&path) {
            Ok((sibling, _, _)) => definitions.push(IntakeDefinition {
                id: path.to_string_lossy().into_owned(),
                targets: sibling.target.iter().map(|t| t.repo.clone()).collect(),
                routing: sibling.intake_routing.clone(),
            }),
            Err(e) => warnings.push(format!(
                "sibling definition {}: the factory reads not: {e}",
                path.display()
            )),
        }
    }
    warnings.extend(overlap_warnings(&definitions));
    warnings
}

/// `spiral intake claims [<key>]` (issue #127): the cross-definition
/// intake registry's inspection. Without a key, every current claim one
/// line each, in claim order with the count; with a key, the claimant
/// of one event, or that the event is unclaimed. The exit reflects the
/// answer's presence for the one-key form (0 claimed, 1 unclaimed) so
/// a script can act on it; the listing's exit is 0 with or without
/// claims.
pub fn run_claims(home: &Path, args: &[String]) -> i32 {
    match args {
        [] => {
            let claims = match IntakeClaimStore::open(home).and_then(|store| store.claims()) {
                Ok(claims) => claims,
                Err(e) => {
                    eprintln!("spiral intake claims: the intake claim registry reads not: {e}");
                    return 1;
                }
            };
            if claims.is_empty() {
                println!("spiral intake claims: no intake claims");
                return 0;
            }
            for claim in &claims {
                println!(
                    "{} claimed by {} at {}",
                    claim.key, claim.definition, claim.ts
                );
            }
            println!(
                "{} intake claim(s) in {}",
                claims.len(),
                home.join("intake").join("claims.jsonl").display()
            );
            0
        }
        [key] => {
            let claims = match IntakeClaimStore::open(home).and_then(|store| store.claims()) {
                Ok(claims) => claims,
                Err(e) => {
                    eprintln!("spiral intake claims: the intake claim registry reads not: {e}");
                    return 1;
                }
            };
            let registry = spiral_core::intake_registry::IntakeRegistry::from_claims(claims);
            match registry.claimant(key) {
                Some(definition) => {
                    println!("{key} claimed by {definition}");
                    0
                }
                None => {
                    println!("{key} unclaimed");
                    1
                }
            }
        }
        [..] => {
            eprintln!("spiral: usage: spiral intake claims [<event-key>]");
            2
        }
    }
}

/// The reconnector loop's injectable edges (the tests call the loop
/// with a scripted opener and a scripted clock; the shipped command
/// uses the real clock, a real sleep and a run that never stops):
/// `now` is the epoch source, `sleep` the backoff waiter, `stop` the
/// loop's only exit.
pub struct LoopHooks<'a> {
    /// The epoch seconds of the moment (the core takes the clock as a
    /// parameter; ADR-0001 D2).
    pub now: &'a mut dyn FnMut() -> f64,
    /// Sleep at least `seconds` - the reconnect backoff's number.
    pub sleep: &'a mut dyn FnMut(u64),
    /// Whether the loop should return (the tests' end; the shipped
    /// command never stops on its own).
    pub stop: &'a mut dyn FnMut() -> bool,
    /// The definition watcher (issue #155): polled after every judged
    /// frame and again before each (re)connect. A `true` ends the loop
    /// cleanly (no `stream_error` - the connection was healthy) so the
    /// daemon's cycle can drain the runner and adopt the change. The
    /// shipped poll is a [`FactoryWatch`]: only a poll that loads,
    /// validates and resolves cleanly can say true, so a mid-edit
    /// broken state never turns a healthy stream off. `None` never
    /// changes: the loop only stops through `stop`.
    pub factory_changed: Option<&'a mut dyn FnMut() -> bool>,
}

/// The `factory_changed` read ([`LoopHooks`]): `None` is never changed.
fn factory_changed(hooks: &mut LoopHooks<'_>) -> bool {
    match hooks.factory_changed.as_mut() {
        Some(watch) => watch(),
        None => false,
    }
}

/// The runner wiring (issue #41): what a queued job hands over. Built
/// per cycle by [`run_with`] when the runner's pieces all read; a
/// process without one judges and queues as before - spans only,
/// nothing runs.
pub struct RunnerWiring<'a> {
    /// The shared queue: a push assigns the run id (the daemon's id
    /// fix) and the runner thread eats the job.
    pub queue: builder_runner::JobQueue,
    /// The factory's model chain - the queued-ack comment's model field
    /// shows its first entry.
    pub chain: Vec<String>,
    /// The reporter marker (the runner home's).
    pub marker: String,
    /// The task-to-run provenance index (issue #113): an entry is
    /// written the moment a creation stamp lands on a span, and a
    /// lookup that misses reads the store (the spans stay the truth).
    pub provenance: ProvenanceIndex,
    /// The comment edge of the queued-ack comment - warn-only, like
    /// every GitHub touch in the runner: a failed ack never unqueues a
    /// job. The tests' fakes and `gh` both speak [`GitHub`].
    pub github: Option<&'a dyn GitHub>,
    /// The runner resolution (issue #208): the factory half - the
    /// targets' explicit `[target].runner` selections, their owners,
    /// the declared `[[runner_fleets]]` - every event's job resolves
    /// and is authorized through these (with the workspace half below)
    /// at the admit edge, and an event the fleet refuses queues not.
    pub selection: RunnerSelection,
    /// The workspace's per-repo runner overrides - the `local.toml`
    /// `[workspace_runners]` map, the resolution's step 2.
    pub workspace_runners: BTreeMap<String, String>,
    /// The workspace-wide default runner - the `local.toml`
    /// `runner_default`, the resolution's step 2 flat spelling.
    pub runner_default: String,
    /// The memoizing fleet selector (issue #208): built once for the
    /// loop's lifetime, so automations sharing a fleet cost one
    /// underlying read per process, not one per event.
    pub selector: RefCell<RunnerSelector<FleetLookup>>,
    /// The runner thread's handle (issue #155): the reload cycle joins
    /// it after `begin_drain` - join can only return once `serve` has
    /// returned, which is only between synchronous runs, so a joined
    /// runner's in-flight run is verifiably complete. `None` when the
    /// wiring is hand-built (the tests' fakes), the thread was never
    /// spawned.
    pub runner: Option<std::thread::JoinHandle<()>>,
}

/// The fleet lookup the wiring's selector memoizes (issue #208): a
/// boxed closure over the factory's declared fleet map.
type FleetLookup = Box<dyn Fn(&str) -> Option<spiral_core::factory::RunnerFleet>>;

/// The judged frame's context (issues #40 and #127): everything a
/// frame's events are judged against - the trace store the spans land
/// in, the cross-definition claim registry the queueing claims against,
/// and the pipeline definition (the parsed factory, the version string
/// the factory carries, and the claiming definition's id, the canonical
/// checkout root). One struct, so the loop's signature stays narrow.
pub struct LoopFrame<'a> {
    /// The trace store.
    pub store: &'a TraceStore,
    /// The intake claim registry (`spiral intake claims` inspects it).
    pub claims: &'a IntakeClaimStore,
    /// The event-admission ledger (issue #249): the cross-restart,
    /// cross-relay, cross-lifecycle dedupe authority, consulted before
    /// the claim registry, appended by every admission, noted with the
    /// enqueue's run id and the acknowledgement's disposition, and
    /// compacted at startup inside its retention window.
    pub admissions: &'a IntakeAdmissionStore,
    /// The parsed pipeline definition.
    pub factory: &'a Factory,
    /// The factory version over the definition's files.
    pub version: &'a str,
    /// The owner resolutions of the factory's targets (issue #126).
    pub owners: &'a TargetOwners,
    /// The claiming definition's id (the canonical checkout root).
    pub definition: &'a str,
    /// The sync store (issue #182), when the `sync/` artifact is present
    /// under the home: the durable enqueue's edge. `None` keeps the
    /// intake exactly as before (the observe-first activation).
    pub sync: Option<&'a SyncStore>,
    /// The plugin catalog the queue-time validation resolves against
    /// (issue #293), when the definition carries references - `None`
    /// never opens, exactly the pre-#293 posture: a definition with no
    /// plugin entries queues exactly as before. A definition with
    /// references and a `None` catalog (the tests' simplest shape)
    /// fail-closes per reference at the same gate - the span names the
    /// unwired store.
    pub plugins: Option<&'a spiral_store::plugin_catalog::PluginCatalog>,
}

/// The intake loop (issue #40). Until `stop`: open the stream, emit
/// `stream_open` (the first connect) or `stream_recovered` (a reopen
/// after a break, with the gap in seconds), frame the lines into events
/// and judge each through the gates, then the cross-definition claim
/// (issue #127) before anything is queued. A break or a failed open is
/// a `stream_error` span with a safe class, the wait and the streak; the
/// [`ReconnectPolicy`] decides the wait - none after the first loss, then
/// doubling to 60, until a session stays up (issue #4674). A relay that
/// keeps refusing us parks at [`PARK_RETRY_S`]; a silent connection is replaced
/// by the [`Supervisor`] without a break (issue #4681). The loop
/// returns the intake state it ended with (the tests' evidence; the
/// shipped command lets it go with the process).
pub fn stream_loop<O: SseOpener>(
    opener: &O,
    secret: &str,
    frame: &LoopFrame<'_>,
    hooks: &mut LoopHooks<'_>,
    runner: Option<&RunnerWiring<'_>>,
) -> IntakeState {
    // The loop itself spans and stamps with the store and the version
    // only; the frame's whole judging surface rides into judge_frame.
    let LoopFrame { store, version, .. } = frame;
    let mut state = IntakeState::default();
    // Issue #249: the durable admission ledger's folded view, seeded
    // once from the file - the file is the authority; the pure gates
    // read this cache, and every consult re-folds the file's truth
    // over it. A ledger that reads not keeps the cache empty and names
    // the failure: the per-admission consult still sees the file.
    match frame.admissions.entries() {
        Ok(entries) => {
            for entry in entries {
                state.record_durable_entry(entry);
            }
        }
        Err(e) => eprintln!("spiral intake: could not seed the admission ledger's view: {e}"),
    }
    let mut policy = ReconnectPolicy::default();
    let mut ever_opened = false;
    let mut broken_at: Option<f64> = None;
    // Whether this relay has shown a keepalive, and how many times in a
    // row it has refused us.
    let mut armed = false;
    let mut refusals = 0u64;

    // The durable inbox's recovery (issue #182): the pending rows of an
    // interrupted attempt replay exactly once at the start - the durable
    // seen-ledger preloaded first, so an already-judged delivery meets
    // the duplicate gate and never re-queues its run.
    if let Some(sync) = frame.sync {
        preload_durable_seen(store, &mut state);
        replay_inbox(sync, frame, &mut state, hooks, runner);
    }

    loop {
        // The hot-reload check (issue #155): the outer loop top, before
        // each (re)connect - detection latency here is the reconnect
        // cadence (the shipped stream only reconnects after a break);
        // a change seen now ends the cycle without a `stream_error`
        // span, this is a deliberate drain, not a transport break.
        if factory_changed(hooks) {
            return state;
        }
        let reconnect: Reconnect = match opener.open() {
            Some(source) => {
                let epoch = (hooks.now)();
                if !ever_opened {
                    // The first connect of the process: `broken_at` can
                    // only be set after a first open, so None is given.
                    append_stream(store, stream_open_span(&stamp(epoch), version));
                    ever_opened = true;
                } else if let Some(since) = broken_at.take() {
                    // A reopen after a break: the gap since it broke.
                    append_stream(
                        store,
                        stream_recovered_span(epoch - since, &stamp(epoch), version),
                    );
                }

                // The supervisor reads the lines into frames and replaces
                // a silent connection (issue #4681).
                let clock = || opener.clock_s();
                let mut link = Supervisor::new(source, opener.timing(), armed, clock());
                let mut session_from = epoch;

                loop {
                    match link.next(opener, &clock) {
                        Output::Frame(lines) => {
                            judge_frame(
                                &parse_sse(&lines),
                                secret,
                                frame,
                                &mut state,
                                hooks,
                                runner,
                            );
                            // A change seen at a judged frame boundary
                            // (issue #155): the frame is judged, the
                            // cycle returns and drains - no
                            // `stream_error` span, the connection was
                            // healthy.
                            if factory_changed(hooks) {
                                return state;
                            }
                        }
                        // A silent or parked stream sends no frame to
                        // look for a definition change at.
                        Output::Idle => {
                            if factory_changed(hooks) {
                                return state;
                            }
                        }
                        Output::State(change) => {
                            let at = (hooks.now)();
                            if change.swapped {
                                session_from = at;
                            }
                            append(
                                store,
                                &stream_state_span(
                                    change.state.word(),
                                    change.error.as_deref(),
                                    change.silent_s,
                                    next_stream_seq(),
                                    &stamp(at),
                                    version,
                                ),
                            );
                        }
                        Output::Closed(error) => {
                            // Whether the relay sent anything at all:
                            // `open` only starts the transport, so a
                            // connect that hangs and times out is no
                            // session however long it took.
                            armed = link.armed();
                            let lost_at = (hooks.now)();
                            broken_at = Some(lost_at);
                            let class = error.unwrap_or_else(|| "stream_closed".into());
                            let session_s = if link.heard() {
                                lost_at - session_from
                            } else {
                                0.0
                            };
                            let mut reconnect = policy.session_lost(session_s);
                            let parked = park(&mut refusals, &class, &mut reconnect);
                            append_stream_loss(store, &class, &reconnect, parked, lost_at, version);
                            break reconnect;
                        }
                    }
                }
            }
            None => {
                // The open failed before any stream existed. It takes a
                // ladder step and is recorded with its wait like a loss.
                let mut reconnect = policy.open_failed();
                let failed_at = (hooks.now)();
                let error = opener.open_error().unwrap_or_else(|| "open_failed".into());
                let parked = park(&mut refusals, &error, &mut reconnect);
                append_stream_loss(store, &error, &reconnect, parked, failed_at, version);
                reconnect
            }
        };

        // The wait between (re)connects, and the loop's only exit. A
        // parked wait is taken in slices, so it holds back neither a
        // definition change nor a stop.
        let mut left = reconnect.retry_in_s;
        loop {
            let slice = if refusals >= PARK_AFTER_REFUSALS {
                left.min(PARK_SLICE_S)
            } else {
                left
            };
            (hooks.sleep)(slice);
            left -= slice;
            if (hooks.stop)() {
                return state;
            }
            if left == 0 {
                break;
            }
            if factory_changed(hooks) {
                return state;
            }
        }
    }
}

/// The longest single sleep of a parked wait, in seconds.
const PARK_SLICE_S: u64 = 5;

/// Count the refusals in a row; from [`PARK_AFTER_REFUSALS`] on, the
/// wait is the parked one and the answer is true.
fn park(refusals: &mut u64, error: &str, reconnect: &mut Reconnect) -> bool {
    *refusals = if is_blocked(error) {
        refusals.saturating_add(1)
    } else {
        0
    };
    let parked = *refusals >= PARK_AFTER_REFUSALS;
    if parked {
        reconnect.retry_in_s = PARK_RETRY_S;
    }
    parked
}

/// The order of this process's stream spans within one second.
fn next_stream_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Append a stream span with its place in that order.
fn append_stream(store: &TraceStore, mut span: Span) {
    span.attrs.insert("seq".into(), json!(next_stream_seq()));
    append(store, &span);
}

/// Record one loss or failed open. The break is classified (issue #123):
/// the transport class stays in `error`; the structured
/// class/status/message name why it broke - never the relay URL, never a
/// body.
fn append_stream_loss(
    store: &TraceStore,
    error: &str,
    reconnect: &Reconnect,
    parked: bool,
    epoch: f64,
    version: &str,
) {
    let classified = classify_transport(error, None);
    let mut span = stream_loss_span(
        error,
        &classified,
        reconnect.retry_in_s,
        reconnect.streak,
        reconnect.ladder_step,
        &stamp(epoch),
        version,
    );
    if parked {
        span.attrs.insert("parked".into(), json!(true));
    }
    append_stream(store, span);
}

/// Judge every event of one SSE frame (issue #40; the gates run in the
/// order the issue gives): the transport's signature gate first, the
/// delivery's being-seen bookkeeping, the commit-hash normalisation
/// against the store's known commits (issue #139), then the eleven-gate
/// [`admit`], then the cross-definition claim (issue #127) before
/// anything is queued - every verdict with its own span. One event's
/// problems are never the loop's: an append that fails is a stderr line,
/// and the stream goes on.
///
/// The durable enqueue (issue #182) rides the frame's head: the **signed
/// events of a bound repository go into the durable inbox first - one
/// batched flush per binding** (the burst window's one write commitment,
/// never a per-event write) - then the attempt anchors, then the push
/// coalescing, then this judging, then the boundary's completion (the
/// consumed seqs leave the record in one commit). A kill mid-frame
/// leaves the rows in the record: the next start replays them (the
/// durable seen-ledger keeps an already-judged delivery from
/// re-queuing its run).
fn judge_frame(
    events: &[SseEvent],
    secret: &str,
    frame: &LoopFrame<'_>,
    state: &mut IntakeState,
    hooks: &mut LoopHooks<'_>,
    runner: Option<&RunnerWiring<'_>>,
) {
    let LoopFrame {
        store,
        claims: _,
        admissions: _,
        factory,
        version,
        definition,
        sync,
        ..
    } = frame;

    // -- the pre-pass: parse + verify (the transport gate) ------------------
    // Identical with and without the sync store: the signed events
    // continue to `judge_signed`, the bad-signature events carry their
    // span and stop here exactly as before.
    let mut signed: Vec<WebhookEvent> = Vec::new();
    for sse in events {
        let webhook = WebhookEvent::parse(sse);
        // The transport gate (snapshot §1): fail-closed. A missing
        // header is as good as a wrong signature.
        let header = webhook.signature.as_deref().unwrap_or("");
        if !verify_signature_relayed(secret, &sse.data, webhook.body.as_ref(), header) {
            let epoch = (hooks.now)();
            append(
                store,
                &skipped_span(
                    &webhook,
                    SkipReason::BadSignature,
                    None,
                    &stamp(epoch),
                    version,
                ),
            );
            continue;
        }
        signed.push(webhook);
    }

    // -- the durable enqueue + attempt anchor + coalescing (issue #182) ----
    // The frame's rows per binding, ONE batched flush per repo (the
    // burst window's one write), the coalescing collapsing superseded
    // pushes (the rows an already-started attempt anchors stand), and
    // the claim the boundary completion reads.
    let mut consumed: Vec<(String, AttemptFence, Vec<u64>)> = Vec::new();
    let coalesced_away: &mut std::collections::HashSet<(String, String)> =
        &mut std::collections::HashSet::new();
    if let Some(sync) = sync {
        let epoch_frame = (hooks.now)();
        let mut by_repo: std::collections::BTreeMap<String, Vec<SourceRowInput>> =
            std::collections::BTreeMap::new();
        for webhook in &signed {
            if let Some(source) = webhook.repo() {
                if factory.target(source).is_some() && !webhook.delivery.is_empty() {
                    by_repo
                        .entry(source.to_string())
                        .or_default()
                        .push(durable_row(webhook));
                }
            }
        }
        for (repo, rows) in by_repo {
            // The enqueue: one committed write for the whole batch; a
            // failed commit leaves the record exactly as before (the
            // rollback) and this frame degrades to judging as before -
            // the stderr note names the gap.
            let enqueued = match sync.enqueue_batch(&repo, &rows, epoch_frame, None) {
                Ok(enqueued) => enqueued,
                Err(e) => {
                    eprintln!("spiral intake: the durable enqueue failed for {repo}: {e}");
                    continue;
                }
            };
            if !enqueued.is_empty() {
                append(
                    store,
                    &sync_enqueued_span(
                        &repo,
                        enqueued.len(),
                        Some((
                            enqueued.first().expect("non-empty").seq,
                            enqueued.last().expect("non-empty").seq,
                        )),
                        &stamp(epoch_frame),
                        version,
                    ),
                );
            }
            // The coalescing at the processing boundary, before the
            // anchor claim: the unanchored superseded pushes collapse to
            // the latest head, the rows of a live attempt stand. The
            // coalesced deliveries' events leave the frame's judging -
            // the record's rows are the truth they were superseded by.
            let seqs_before: std::collections::HashSet<u64> =
                enqueued.iter().map(|row| row.seq).collect();
            if sync.coalesce(&repo).unwrap_or(0) > 0 {
                if let Some(record) = sync.source(&repo) {
                    let surviving: std::collections::HashSet<u64> =
                        record.rows.iter().map(|row| row.seq).collect();
                    for row in &enqueued {
                        if !surviving.contains(&row.seq) {
                            coalesced_away.insert((repo.clone(), row.delivery.clone()));
                        }
                    }
                }
            }
            // The attempt: the frame's claim under its own generation -
            // the anchor the coalescing preserved the positions under,
            // the fence the boundary completion revalidates.
            let seqs: Vec<u64> = {
                let after: std::collections::HashSet<u64> = sync
                    .source(&repo)
                    .map(|record| record.rows.iter().map(|row| row.seq).collect())
                    .unwrap_or_default();
                let mut seqs: Vec<u64> = seqs_before
                    .into_iter()
                    .filter(|seq| after.contains(seq))
                    .collect();
                seqs.sort_unstable();
                seqs
            };
            match sync.begin_attempt(&repo, definition, (hooks.now)()) {
                Ok(fence) => consumed.push((repo, fence, seqs)),
                Err(e) => {
                    // A fresh foreign claim holds the record (another
                    // worker, another replica): the frame judges, and
                    // the rows the winner's attempt then consumes read
                    // back what this frame's spans already say.
                    let _ = e;
                }
            }
        }
    }

    // -- the judging (unchanged semantics, per signed event) ---------------
    for webhook in &signed {
        if let Some(source) = webhook.repo() {
            if coalesced_away.contains(&(source.to_string(), webhook.delivery.clone())) {
                // Coalesced to a newer head before the attempt claimed
                // it: no judgement of a superseded push.
                continue;
            }
        }
        judge_signed(webhook, frame, state, hooks, runner);
    }

    // -- the boundary completion (issue #182) ------------------------------
    // One commit per binding: the consumed rows leave the record, the
    // cursor advances, the claim drops. A stale fence refuses - the
    // winner consumed them - and nothing is written.
    for (repo, fence, seqs) in consumed {
        let Some(sync) = sync else {
            continue;
        };
        // A stale fence (the winner consumed the rows) writes nothing;
        // this frame's spans stand either way.
        let _ = sync.complete_attempt(&repo, &seqs, &fence, (hooks.now)());
    }
}

/// One signed event's judging - the pre-existing per-event body the
/// frame loop ran for every verified delivery (`event_seen` through the
/// [`admit`] match, the owner gate and the cross-definition claim
/// included), unchanged in every verdict.
fn judge_signed(
    webhook: &WebhookEvent,
    frame: &LoopFrame<'_>,
    state: &mut IntakeState,
    hooks: &mut LoopHooks<'_>,
    runner: Option<&RunnerWiring<'_>>,
) {
    let LoopFrame {
        store,
        claims,
        admissions,
        factory,
        version,
        owners,
        definition,
        sync: _sync,
        plugins,
    } = frame;
    {
        // A signed delivery is seen, whatever the gates then say - the
        // event's arrival span, before the read-only [`admit`].
        let epoch = (hooks.now)();
        // Task-to-run provenance (issue #113): a self-identified
        // creation - an `issues.opened` body carrying the runner's
        // marker, judged while a run is in flight - is stamped with the
        // creating run before any other processing of the new task, so
        // the very first span carries the link and it cannot be lost
        // retroactively. Everything else - no runner, nothing in
        // flight, no marker - stamps nothing.
        let provenance = match runner {
            Some(wiring) => wiring.queue.current().and_then(|current| {
                creating_run(
                    webhook,
                    &wiring.marker,
                    Some(RunFlight {
                        run: current.run,
                        agent: current.agent,
                    }),
                )
            }),
            None => None,
        };
        let mut seen = event_seen_span(webhook, &stamp(epoch), version);
        if let Some(found) = &provenance {
            found.apply_to(&mut seen);
        }
        append(store, &seen);
        // The index sees the stamp the moment it lands (issue #113);
        // the spans stay the source of truth.
        if let Some(wiring) = runner {
            wiring.provenance.observe(&seen);
        }
        // The delivery touches the source repository's managed hook
        // (issue #108): the readiness freshness input. Best-effort - a
        // repository the hook ledger does not manage, or a ledger write
        // that fails, changes nothing here: the stream's gates go on.
        if let Some(source) = webhook.repo() {
            let _ = spiral_store::hooks::record_delivery_for(store.home(), source, epoch);
        }

        // The loop guard's commit hashing (issue #139): a payload that
        // names a commit is normalised against the store's known
        // commits *before any gate* - a short form that exactly one
        // known commit explains is its full form, and one nothing
        // explains is an `unmatched_webhook` span (a warning on stderr
        // besides), so correlation never happens silently and the
        // mismatch is on the record. Observed, not rejected: the gates
        // beneath still judge the event as themselves.
        if let Some(seed) = spiral_core::loop_guard::webhook_commit_sha(webhook) {
            let known = known_commits(store);
            if spiral_core::loop_guard::normalize_commit_sha(seed, &known).is_none() {
                eprintln!(
                    "spiral intake: the webhook names a commit no known commit explains (unmatched_webhook)"
                );
                append(
                    store,
                    &unmatched_webhook_span(webhook, seed, &stamp(epoch), version),
                );
            }
        }

        // The count ledger (issue #139) holds each item's enqueues
        // windowed; what slid out of the window is dropped before the
        // read-only judge counts it.
        state.prune_runs_by_item(epoch, factory.loop_guard.count_window_seconds);

        // Capacity is judged on the jobs that still wait (issue #4694).
        // The runner takes jobs from its own queue, so without this read
        // the state would count every job this process ever admitted.
        if let Some(wiring) = runner {
            state.queue = wiring.queue.waiting_jobs().into();
        }

        match admit(webhook, state, factory, epoch) {
            Admit::Queue(mut job) => {
                // The owner gate (issue #126): a target that names an
                // owner queues only a resolved one - the resolved email
                // rides the job and its queued span; an unresolved owner
                // rejects this target's event with the named reason (its
                // own `skipped` span, detail in `owner_reason`) and no
                // other target ever feels it. No silent substitution:
                // the event never queues owner-less.
                let repo_full = format!("{}/{}", job.item.owner, job.item.repo);
                if let Some(configured) = factory
                    .target(&repo_full)
                    .and_then(|target| target.owner.as_deref())
                {
                    match owners.identity_for(&repo_full) {
                        Some(identity) => job.owner = Some(identity.email.clone()),
                        None => {
                            state.record_seen(&webhook.delivery, epoch);
                            let mut span = skipped_span(
                                webhook,
                                SkipReason::OwnerUnresolved,
                                None,
                                &stamp(epoch),
                                version,
                            );
                            span.attrs.insert("owner".into(), json!(configured));
                            if let Some(error) = owners.failure_for(&repo_full) {
                                span.attrs
                                    .insert("owner_reason".into(), json!(error.code()));
                            }
                            append(store, &span);
                            return;
                        }
                    }
                }
                // The cross-definition claim (issue #127): the gates -
                // The cross-definition claim (issue #127): the gates -
                // `admit` and the owner gate - passed, so the registry
                // decides before anything is queued - the single source
                // of truth across every definition of the local home. An
                // event the payload does not fix an identity for cannot
                // be claimed, so it cannot be queued either; a held key
                // is another definition's run to make; a registry that
                // reads or writes not is a bypass waiting, so the event
                // drops.
                let key = match intake_event_key(webhook) {
                    Some(key) => key,
                    None => {
                        state.record_seen(&webhook.delivery, epoch);
                        append(
                            store,
                            &skipped_span(
                                webhook,
                                SkipReason::RegistryUnavailable,
                                None,
                                &stamp(epoch),
                                version,
                            ),
                        );
                        return;
                    }
                };
                let claim_ts = stamp(epoch);
                match claims.claim(&key, definition, &claim_ts) {
                    Ok(ClaimOutcome::Held {
                        definition: claimant,
                    }) => {
                        state.record_seen(&webhook.delivery, epoch);
                        append(
                            store,
                            &claimed_elsewhere_span(webhook, &claimant, &claim_ts, version),
                        );
                        return;
                    }
                    Ok(ClaimOutcome::Won) => {}
                    Err(e) => {
                        state.record_seen(&webhook.delivery, epoch);
                        eprintln!("spiral intake: the intake claim registry writes not: {e}");
                        append(
                            store,
                            &skipped_span(
                                webhook,
                                SkipReason::RegistryUnavailable,
                                None,
                                &stamp(epoch),
                                version,
                            ),
                        );
                        return;
                    }
                }
                // The contention guard (issue #224): a rerun or reply
                // event for an item whose run is already queued or
                // in flight is a contention, resolved by the factory's
                // `[contention]` `policy` - `reject`, `defer` or
                // `replace`. Nothing guards where no runner exists
                // (with nothing to run the queue, nothing can contend),
                // and the verdict lands as its own `contention` span
                // whatever the policy: under the default `defer` the
                // behavior is exactly the pre-#224 queueing, its
                // contention visible now.
                let contention = runner.and_then(|wiring| {
                    // The in-flight slot first: the run the runner is
                    // making right now, same item. Otherwise the
                    // waiting line: the job the item already holds.
                    let in_flight = wiring
                        .queue
                        .current()
                        .filter(|current| {
                            current.repo == repo_full && current.issue == job.item.issue
                        })
                        .map(|current| (current.run, "in_flight"));
                    let waiting = if in_flight.is_some() {
                        None
                    } else {
                        wiring
                            .queue
                            .waiting_run(&job.item)
                            .map(|run| (run, "queued"))
                    };
                    in_flight.or(waiting)
                });
                let mut elevated = false;
                if let Some((existing_run, existing_state)) = contention {
                    let policy = factory.contention.policy;
                    // `replace` upgrades to the newest event: the
                    // waiting run retires (the promise its queue-ack
                    // made dies, named in the span's `retired_run`) and
                    // the new job takes the queue's head. An in-flight
                    // run is never torn down mid-flight - the queue is
                    // the runner's waiting line, not a preemption - so
                    // there replace means the new job is elevated to
                    // start the moment the active one exits.
                    let retired = match policy {
                        ContentionPolicy::Replace => {
                            runner.and_then(|wiring| wiring.queue.remove_item(&job.item))
                        }
                        _ => None,
                    };
                    let resolution = match (policy, retired) {
                        (ContentionPolicy::Reject, _) => "rejected",
                        (ContentionPolicy::Defer, _) => "deferred",
                        (ContentionPolicy::Replace, Some(_)) => "replaced",
                        (ContentionPolicy::Replace, None) => "elevated",
                    };
                    append(
                        store,
                        &contention_span(
                            webhook,
                            &spiral_core::intake::ContentionVerdict {
                                policy: policy.as_str(),
                                resolution,
                                existing_run,
                                existing_state,
                                retired_run: retired,
                            },
                            &stamp(epoch),
                            version,
                        ),
                    );
                    match policy {
                        // The contender carries on alone; the new event
                        // is seen, spanned and gone.
                        ContentionPolicy::Reject => {
                            state.record_seen(&webhook.delivery, epoch);
                            return;
                        }
                        ContentionPolicy::Replace => elevated = true,
                        ContentionPolicy::Defer => {}
                    }
                }
                // The event-admission ledger (issue #249): the claim is
                // this definition's and it is WON, so the event is about
                // to run - the ledger decides before anything is queued.
                // The consult sits after the claim's Won so a
                // claim-HELD event (another definition's run to make)
                // never touches the ledger - an event queued nowhere
                // must burn no admission. The event's admission key is
                // its delivery-independent identity with the body's own
                // occurrence fixed onto it, and the ledger's
                // consult-append-re-read answers for exactly one racing
                // writer. An entry under the key - every disposition
                // counts, and whatever happened to the job it queued -
                // refuses the event (pitfalls 1 and 2); a ledger that
                // reads or writes not is a bypass waiting, so the event
                // drops, fail-closed like the claim registry's refusal
                // above.
                let akey = match admission_key(webhook) {
                    Some(key) => key,
                    None => {
                        state.record_seen(&webhook.delivery, epoch);
                        append(
                            store,
                            &skipped_span(
                                webhook,
                                SkipReason::AdmissionUnavailable,
                                None,
                                &stamp(epoch),
                                version,
                            ),
                        );
                        return;
                    }
                };
                let lead = AdmissionRecord {
                    event_key: akey.clone(),
                    at: epoch,
                    delivery: Some(webhook.delivery.clone()),
                    item: Some(job.item.to_string()),
                    run: None,
                    disposition: Some(Disposition::Admitted),
                    ts: stamp(epoch),
                    tag: admission_tag(&webhook.delivery, epoch),
                };
                match admissions.admit(&lead) {
                    Err(e) => {
                        state.record_seen(&webhook.delivery, epoch);
                        eprintln!("spiral intake: the admission ledger writes not: {e}");
                        append(
                            store,
                            &skipped_span(
                                webhook,
                                SkipReason::AdmissionUnavailable,
                                None,
                                &stamp(epoch),
                                version,
                            ),
                        );
                        return;
                    }
                    Ok(AdmissionOutcome::Held { entry }) => {
                        // Already admitted - every disposition counts
                        // (pitfall 2). The skip names the consumed
                        // truth: the entry's run and disposition.
                        state.record_durable_entry(entry.clone());
                        let mut span = skipped_span(
                            webhook,
                            SkipReason::AlreadyAdmitted,
                            None,
                            &stamp(epoch),
                            version,
                        );
                        if let Some(run) = entry.run {
                            span.attrs.insert("admitted_run".into(), json!(run));
                        }
                        span.attrs
                            .insert("disposition".into(), json!(entry.disposition.as_str()));
                        append(store, &span);
                        return;
                    }
                    Ok(AdmissionOutcome::Won) => {
                        // The consult's append leads the key: fold the
                        // admission into the pure side's view as the
                        // file's authority answered it.
                        state.record_durable_entry(lead.as_entry());
                    }
                }
                // The runner resolution (issue #208): the job's own
                // workspace decides its fleet at the enqueue edge -
                // the target's explicit selection, then the workspace's
                // own configuration (the `local.toml` maps), then the
                // labeled fallback - with the fleet's access check
                // against the run's owner (the resolved email, issue
                // #126). A refused resolution rejects this event
                // deterministically - one `skipped` span carrying the
                // fleet and the stable reason, never a sibling member,
                // never another fleet - and no other target ever feels
                // it.
                let mut runner_via: Option<&'static str> = None;
                if let Some(wiring) = runner {
                    let repo_full = format!("{}/{}", job.item.owner, job.item.repo);
                    let mut selector = wiring.selector.borrow_mut();
                    match wiring.selection.resolve_and_authorize(
                        &mut selector,
                        &wiring.workspace_runners,
                        &wiring.runner_default,
                        &repo_full,
                        job.owner.as_deref(),
                    ) {
                        Ok(resolution) => {
                            // The subscription-runner flag gate
                            // (issue #162): when the resolved fleet
                            // dispatches through the owner's
                            // subscription, the enqueue path refuses
                            // the event here - before the job is ever
                            // queued - with the one named `flag_off`
                            // denial every layer returns. A non-
                            // subscription fleet (the pre-#162
                            // posture, `subscription: false`) walks
                            // on unchanged.
                            let resolved_fleet = wiring.selection.fleets.get(&resolution.runner);
                            let subscription_fleet = resolved_fleet
                                .map(|fleet| fleet.subscription)
                                .unwrap_or(false);
                            if subscription_fleet {
                                if let Err(denial) =
                                    spiral_core::subscription_runner::require_flag_env()
                                {
                                    state.record_seen(&webhook.delivery, epoch);
                                    let mut span = skipped_span(
                                        webhook,
                                        SkipReason::SubscriptionRunnerFlagOff,
                                        None,
                                        &stamp(epoch),
                                        version,
                                    );
                                    span.attrs.insert("fleet".into(), json!(resolution.runner));
                                    span.attrs
                                        .insert("access_reason".into(), json!(denial.code()));
                                    append(store, &span);
                                    return;
                                }
                            }
                            job.runner = Some(resolution.runner.clone());
                            runner_via = Some(resolution.source.as_str());
                        }
                        Err((_, error)) => {
                            state.record_seen(&webhook.delivery, epoch);
                            let mut span = skipped_span(
                                webhook,
                                SkipReason::FleetUnauthorized,
                                None,
                                &stamp(epoch),
                                version,
                            );
                            span.attrs.insert("fleet".into(), json!(error.fleet()));
                            span.attrs
                                .insert("access_reason".into(), json!(error.code()));
                            append(store, &span);
                            // Master's split (the per-webhook
                            // `judge_signed`, issue #249): no loop
                            // remains to `continue` - the function
                            // owns exactly one webhook, and a refused
                            // resolution ends it here.
                            return;
                        }
                    }
                }
                // The task-intent fast path (issue #169): an admitted
                // item that asks for no code work - a health-check
                // ping, an informational question - resolves here and
                // now. One response span, one marked comment and the
                // ledger's disposition: the item closes Answered
                // without ever seeing the queue - no build job, no run
                // id, no fleet lease, no fake in-flight work. The
                // classifier reads exactly the queued material; a
                // CodeChange (and an unreadable payload, which
                // classifies to CodeChange) walks on unchanged.
                let fast_intent = spiral_core::intent::classify_payload(
                    job.payload
                        .as_ref()
                        .unwrap_or(&spiral_core::serde_json::Value::Null),
                );
                if fast_intent.is_fast_path() {
                    // The same bookkeeping the queue feeds (the seen
                    // record, the cooldown anchor, the hourly cap, the
                    // per-item count) - a resolved ping costs the
                    // ledger exactly what a queued run would, minus
                    // the queue itself.
                    state.record_fast_path(&job.delivery, &job.item, epoch);
                    let mut span = fast_path_span(&job, fast_intent, &stamp(epoch), version);
                    if let Some(found) = &provenance {
                        found.apply_to(&mut span);
                    }
                    append(store, &span);
                    if let Some(wiring) = runner {
                        if let Some(github) = wiring.github {
                            let repo_full = format!("{}/{}", job.item.owner, job.item.repo);
                            // Issue #249 (pitfall 2): the disposition
                            // is noted whatever came of the comment -
                            // the event is consumed either way.
                            let acked = github
                                .comment(
                                    &repo_full,
                                    job.item.issue,
                                    &builder_runner::fast_path_ack_comment(
                                        fast_intent,
                                        &wiring.marker,
                                    ),
                                )
                                .is_ok();
                            let disposition = if acked {
                                Disposition::Acknowledged
                            } else {
                                Disposition::FailedAcknowledgement
                            };
                            state.record_durable_disposition(&akey, disposition, epoch);
                            let disposition_note = AdmissionRecord {
                                event_key: akey.clone(),
                                at: epoch,
                                delivery: None,
                                item: None,
                                run: None,
                                disposition: Some(disposition),
                                ts: stamp(epoch),
                                tag: String::new(),
                            };
                            if let Err(e) = admissions.note(&disposition_note) {
                                eprintln!(
                                    "spiral intake: the admission ledger notes \
                                     the disposition not: {e}"
                                );
                            }
                        }
                    }
                    return;
                }
                // The queue-time plugin validation (issue #293), the last
                // gate before anything is inserted: the job's target's
                // references must resolve against the current plugin
                // catalog - a source gone, a revision off the resolved
                // state, an unreachable transport, a failed
                // authentication or an unexpanded secret denies the
                // insertion. The event is seen and its spans are on the
                // trail; nothing queues. One span per failed reference,
                // the stable `error_class` code, the failing
                // reference's every field and the whole detail on the
                // attrs. No lazy fetch: the snapshot is the server's
                // resolution, and a snapshot that reads not resolves
                // nothing - fail-closed. A target with no references
                // reads nothing: exactly the pre-#293 queue.
                if let Some(refs) = factory
                    .target(&repo_full)
                    .map(|target| target.plugins.as_slice())
                    .filter(|refs| !refs.is_empty())
                {
                    let attempted = match plugins.map(|catalog| catalog.snapshot()) {
                        Some(Ok(snapshot)) => Ok(snapshot),
                        other => Err(match other {
                            Some(Err(e)) => spiral_core::plugins::CatalogSnapshot::unresolved(
                                refs,
                                &e.to_string(),
                            ),
                            _ => spiral_core::plugins::CatalogSnapshot::unresolved(
                                refs,
                                "the plugin catalog reads not - no store wired or the store                                  cannot open",
                            ),
                        }),
                    };
                    let failures = match attempted {
                        Ok(snapshot) => {
                            spiral_core::plugins::validate_at_queue(refs, &snapshot).err()
                        }
                        Err(errors) => Some(errors),
                    };
                    if let Some(failures) = failures {
                        state.record_seen(&webhook.delivery, epoch);
                        for error in &failures {
                            append(
                                store,
                                &plugin_denied_span(&job.item, error, &stamp(epoch), version),
                            );
                        }
                        return;
                    }
                }
                // The queue carries the bookkeeping with it (the seen
                // record, the item's last-enqueue time, the hourly cap
                // window).
                state.record_queued(job.clone(), epoch);
                let mut queued = queued_span(&job, &stamp(epoch), version);
                if let Some(found) = &provenance {
                    found.apply_to(&mut queued);
                }
                // The resolution's step (issue #208): the queued span
                // names where the job's fleet came from - a changed
                // workspace default (and especially a changed fallback)
                // is a visible event, never a silent reassignment.
                if let Some(via) = runner_via {
                    queued.attrs.insert("runner_via".into(), json!(via));
                }
                append(store, &queued);
                if let Some(wiring) = runner {
                    wiring.provenance.observe(&queued);
                }
                // The runner side (issue #41): the job takes its run id
                // now - assigned at enqueue time, the daemon's id fix -
                // and the ack comment names its position and the
                // current run. Warn-only: a failed comment never
                // unqueues a job. The contention guard's `replace`
                // resolution (issue #224) takes the queue's head: the
                // newest event is the run the runner dequeues first.
                if let Some(wiring) = runner {
                    let (run, position) = if elevated {
                        wiring.queue.push_elevated(job.clone())
                    } else {
                        wiring.queue.push(job.clone())
                    };
                    // Issue #249: the admission learns its job's run id,
                    // recorded the moment the enqueue answered it. The
                    // note is warn-only - the run ran either way, and
                    // the pure side's view folds it regardless.
                    state.record_durable_run(&akey, run, epoch);
                    let run_note = AdmissionRecord {
                        event_key: akey.clone(),
                        at: epoch,
                        delivery: None,
                        item: None,
                        run: Some(run),
                        disposition: None,
                        ts: stamp(epoch),
                        tag: String::new(),
                    };
                    if let Err(e) = admissions.note(&run_note) {
                        eprintln!("spiral intake: the admission ledger notes the run id not: {e}");
                    }
                    if let Some(github) = wiring.github {
                        let current = wiring.queue.current();
                        let message = builder_runner::queue_ack_message(
                            &job,
                            position,
                            current.as_ref(),
                            epoch,
                        );
                        let repo_full = format!("{}/{}", job.item.owner, job.item.repo);
                        // Issue #249 (pitfall 2): the queued-ack comment's
                        // outcome is noted on the ledger - acknowledged,
                        // or failed-acknowledgement with the entry kept:
                        // the event is consumed whatever came of the
                        // comment, and nothing re-admits it. Warn-only
                        // either way: a failed comment never unqueues a
                        // job.
                        let acked = github
                            .comment(
                                &repo_full,
                                job.item.issue,
                                &builder_runner::queued_ack_comment(
                                    run,
                                    &spiral_core::model_pin::chain_for(
                                        &wiring.chain,
                                        &store.read_item(&job.item).spans,
                                    ),
                                    &message,
                                    &wiring.marker,
                                ),
                            )
                            .is_ok();
                        let disposition = if acked {
                            Disposition::Acknowledged
                        } else {
                            Disposition::FailedAcknowledgement
                        };
                        state.record_durable_disposition(&akey, disposition, epoch);
                        let disposition_note = AdmissionRecord {
                            event_key: akey.clone(),
                            at: epoch,
                            delivery: None,
                            item: None,
                            run: None,
                            disposition: Some(disposition),
                            ts: stamp(epoch),
                            tag: String::new(),
                        };
                        if let Err(e) = admissions.note(&disposition_note) {
                            eprintln!(
                                "spiral intake: the admission ledger notes the disposition not: {e}"
                            );
                        }
                    }
                }
            }
            // Full is a drop, not a skip (snapshot §9): its own kind.
            Admit::Skip(SkipReason::QueueFull) => {
                state.record_seen(&webhook.delivery, epoch);
                append(
                    store,
                    &queue_full_drop_span(webhook, &stamp(epoch), version),
                );
            }
            Admit::Skip(reason) => {
                state.record_seen(&webhook.delivery, epoch);
                // The loop guard's verdicts (issue #139) are their own
                // span kind: the reason and the author's stable identity
                // named, the per-item ceiling carrying its counts.
                if let Some(guard_reason) = reason.loop_guard_reason() {
                    let span =
                        loop_guard_span(webhook, guard_reason, state, factory, epoch, version);
                    append(store, &span);
                    return;
                }
                // The cooldown carries the remaining seconds it holds
                // (snapshot §7); the other reasons carry nothing.
                let remaining = match reason {
                    SkipReason::Cooldown => webhook.item().and_then(|item| {
                        state.cooldown_remaining(&item, epoch, factory.budgets.cooldown_seconds)
                    }),
                    _ => None,
                };
                // The refusing entry's evidence (issue #249): a
                // re-arrival the pure gate refused names the run and
                // disposition it was already admitted under.
                let mut span = skipped_span(webhook, reason, remaining, &stamp(epoch), version);
                if reason == SkipReason::AlreadyAdmitted {
                    if let Some(key) = admission_key(webhook) {
                        if let Some(entry) = state.durable_admissions.get(&key) {
                            if let Some(run) = entry.run {
                                span.attrs.insert("admitted_run".into(), json!(run));
                            }
                            span.attrs
                                .insert("disposition".into(), json!(entry.disposition.as_str()));
                        }
                    }
                }
                // The delivery bound's refusal (issue #175): the size
                // it measured and the bound it crossed - the skipped
                // span carries both, so an over-bound payload is
                // attributable at the intake, in bytes.
                if reason == SkipReason::PayloadTooLarge {
                    let limits =
                        spiral_core::delivery_limits::DeliveryLimits::from_factory(factory);
                    let bytes = spiral_core::delivery_limits::DeliveryLimits::payload_bytes(
                        webhook.body.as_ref(),
                    );
                    span.attrs.insert("payload_bytes".into(), json!(bytes));
                    span.attrs
                        .insert("max_payload_bytes".into(), json!(limits.max_payload_bytes));
                }
                append(store, &span);
            }
            Admit::NotifyOnly => {
                state.record_seen(&webhook.delivery, epoch);
                append(store, &notify_only_span(webhook, &stamp(epoch), version));
            }
        }
    }
    let _ = claims;
}

/// The crash recovery's replay (issue #182): every binding's pending
/// rows re-judge exactly once, under a fresh attempt - the coalescing
/// at the boundary first (superseded pushes collapse), then the rows in
/// seq order through the usual judging, then one consumption commit.
/// A row whose delivery the durable seen-ledger holds (already judged
/// before the kill) meets its duplicate gate: the replay never
/// re-queues its run.
fn replay_inbox(
    sync: &SyncStore,
    frame: &LoopFrame<'_>,
    state: &mut IntakeState,
    hooks: &mut LoopHooks<'_>,
    runner: Option<&RunnerWiring<'_>>,
) {
    for binding in sync.bindings() {
        let repo = binding.repo.clone();
        let Ok(_first) = sync.begin_attempt(&repo, frame.definition, (hooks.now)()) else {
            // Someone else holds the record: their attempt owns the rows.
            continue;
        };
        let _dropped = sync.coalesce(&repo);
        let Some(record) = sync.source(&repo) else {
            continue;
        };
        for row in &record.rows {
            // The row is the transport's durably received event: the
            // synthetic webhook carries its event type, delivery and
            // body - the signature gate is NOT re-run (the row exists
            // because the gate passed at receipt), the gates judge.
            let webhook = WebhookEvent {
                event: row.event_name().to_string(),
                delivery: row.delivery.clone(),
                signature: None,
                body: row.body_json(),
            };
            judge_signed(&webhook, frame, state, hooks, runner);
        }
        let seqs: Vec<u64> = record.rows.iter().map(|row| row.seq).collect();
        let _ = sync.complete_attempt(&repo, &seqs, &_first, (hooks.now)());
    }
}

/// One webhook event's durable row shape (the burst window's input):
/// the delivery id, the event type and action, the row kind, the push
/// head and the raw body - never a secret, never a signature header.
fn durable_row(webhook: &WebhookEvent) -> SourceRowInput {
    let event = webhook.event.clone();
    let kind = event_kind_of(&event);
    let mut row = SourceRowInput::new(webhook.delivery.clone(), event, kind)
        .with_action(webhook.action().map(|a: &str| a.to_string()));
    if kind == InboxEventKind::Push {
        // The head the coalescing collapses to (the loop guard's sha
        // read is the same fact).
        row.head = spiral_core::loop_guard::webhook_commit_sha(webhook).map(String::from);
    }
    if let Some(body) = &webhook.body {
        row.body = Some(body.to_string());
    }
    row
}

/// The durable seen-ledger's preload (issue #182): the `event_seen`
/// spans' delivery ids - the batch fetch's one pass and the fleet file's
/// so a replayed row meets its already-judged delivery in this state
/// and the duplicate gate skips it. `record_seen`'s 7-day retention
/// keeps the map bounded.
fn preload_durable_seen(store: &TraceStore, state: &mut IntakeState) {
    let mut spans = store.fleet_spans();
    if let Ok(batch) = store.read_all_items() {
        spans.extend(batch.into_spans().0.into_values().flatten());
    }
    for span in spans {
        if span.kind != "event_seen" {
            continue;
        }
        let delivery = span
            .attrs
            .get("delivery")
            .and_then(serde_json::Value::as_str)
            .map(String::from);
        let Some(delivery) = delivery else {
            continue;
        };
        if let Some(epoch) = spiral_core::watch::ts_epoch(&span.ts) {
            state.record_seen(&delivery, epoch as f64);
        }
    }
}

/// The loop guard's verdict span (issue #139): the identity rejections
/// name nothing beyond their reason and the author's stable identity;
/// the count ceiling adds the counts it judged - the item's enqueues
/// inside the window, the ceiling, and the window itself.
fn loop_guard_span(
    event: &WebhookEvent,
    guard_reason: GuardReason,
    state: &IntakeState,
    factory: &Factory,
    epoch: f64,
    version: &str,
) -> Span {
    let mut span = loop_guard_rejection_span(event, guard_reason, &stamp(epoch), version);
    if guard_reason == GuardReason::RunsPerItem {
        let runs_in_window = event.item().map_or(0, |item| {
            state.runs_by_item_in_window(&item, epoch, factory.loop_guard.count_window_seconds)
        });
        span.attrs
            .insert("runs_in_window".into(), json!(runs_in_window));
        span.attrs.insert(
            "ceiling".into(),
            json!(factory.loop_guard.max_runs_per_item),
        );
        span.attrs.insert(
            "count_window_seconds".into(),
            json!(factory.loop_guard.count_window_seconds),
        );
    }
    span
}

/// The trace store's known commit hashes (issue #139): every 40-hex
/// `sha` attribute across the items' and the fleet's spans - the exact
/// match currency the store already keeps. A store that reads not knows
/// nothing: the guard's `unmatched_webhook` then names every sha it
/// meets, which is the honest reading of an unreadable record.
fn known_commits(store: &TraceStore) -> std::collections::BTreeSet<String> {
    let mut spans = store.fleet_spans();
    // The batch fetch's one pass (issue #179); a store that cannot be
    // listed knows nothing about the items - the per-item scan degraded
    // the same way.
    if let Ok(batch) = store.read_all_items() {
        spans.extend(batch.into_spans().0.into_values().flatten());
    }
    spiral_core::loop_guard::known_commit_shas(&spans)
}

/// One span into the store; an append problem is a stderr line and
/// nothing more - a store hiccup may not stop the stream.
fn append(store: &TraceStore, span: &Span) {
    if let Err(e) = store.append(span) {
        eprintln!(
            "spiral intake: could not append the {} span: {e}",
            span.kind
        );
    }
}

/// The span timestamp of an epoch (RFC 3339 UTC); an unreadable clock
/// leaves it empty - the store's validation logs that span, and the
/// stream goes on.
fn stamp(epoch: f64) -> String {
    iso(Some(epoch)).unwrap_or_default()
}

/// The lead admission record's per-attempt tag (issue #249, pitfall 5):
/// unique to one writer's attempt - the delivery, the event's epoch,
/// the process, and the attempt's sequence - so of any number of
/// racing writers of one event (fresh relays, a redelivery burst)
/// exactly one finds its own tag leading the key's records and answers
/// admitted, and the rest read the winner's entry.
fn admission_tag(delivery: &str, epoch: f64) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{delivery};{epoch};{};{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    )
}
