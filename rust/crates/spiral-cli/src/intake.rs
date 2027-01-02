//! `spiral intake` — the relay intake of the factory (ADR-0001 D1, issue
//! #40, ADR-0001 Phase 5). Subscribes to the smee.io relay of the GitHub
//! webhook, verifies every event's `X-Hub-Signature-256` against the
//! hook secret, and runs the eleven-gate pipeline of the Python daemon
//! (see [`spiral_core::intake`]): a signed event is deduplicated, kept
//! from the loop guard's identities and run-count ceiling (issue #139),
//! allowed through the author and anti-loop gates, rate-checked against
//! the cooldown and the hourly cap, and queued as a run — every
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
//! printed or put in a span — an event's failure is a named reason, a
//! stream's break is an exit-code class, nothing more.
//!
//! The loop runs until it is interrupted. Queued jobs are handed to the
//! runner (issue #41): `run_with` builds the shared [`RunnerWiring`] —
//! the queue, the queued-ack comment's facts and the runner thread —
//! when the runner home and the builder prompt both read; a process
//! without them still judges and queues (the spans), it just runs
//! nothing, and says so on stderr once. The tests drive `stream_loop`
//! with or without a wiring: with one, every admitted job takes its run
//! id at enqueue and the ack comment lands (warn-only) through the
//! wiring's GitHub edge.

use spiral_core::error_classification::classify_transport;
use spiral_core::factory::{Factory, Mode};
use spiral_core::intake::{
    admit, claimed_elsewhere_span, event_seen_span, loop_guard_rejection_span, notify_only_span,
    parse_sse, queue_full_drop_span, queued_span, skipped_span, stream_error_classified_span,
    stream_open_span, stream_recovered_span, unmatched_webhook_span, verify_signature_relayed,
    Admit, IntakeState, SkipReason, SseEvent, WebhookEvent,
};
use spiral_core::intake_registry::{
    intake_event_key, overlap_warnings, ClaimOutcome, IntakeDefinition,
};
use spiral_core::lifecycle::iso;
use spiral_core::loop_guard::GuardReason;
use spiral_core::owners::{AccountDirectory as OwnerAccountDirectory, TargetOwners};
use spiral_core::provenance::{creating_run, RunFlight};
use spiral_core::serde_json::json;
use spiral_core::span::Span;
use spiral_exec::agent::OpenCodeRunner;
use spiral_exec::github::{GhCli, GitHub};
use spiral_exec::runner as builder_runner;
use spiral_exec::stream::{reconnect_backoff_s, CurlEventSourceFactory, EventSource, SseOpener};
use spiral_store::factory_files::{load_builder_prompt, load_factory};
use spiral_store::intake_claims::IntakeClaimStore;
use spiral_store::owner_directory::OwnerDirectory;
use spiral_store::provenance::ProvenanceIndex;
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::{Path, PathBuf};

use crate::serve;

/// Run the intake command; returns the process exit code.
///
/// Factory and invariants are read under the current directory, the
/// trace store under `$SPIRAL_HOME` (`~/.spiral` by default): the same
/// resolution `spiral run`, `spiral ingest` and `spiral score` walk. An
/// unloadable factory is an unrunnable intake — exit 2, like the run.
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
    // The load-time intake routing validation (issue #127): this
    // checkout's definition against every other definition's the local
    // home knows, every overlap a warning — the registry keeps each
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
    // must resolve at load time against the account directory — active
    // membership, a human account, a connected subscription, each
    // failure named on stderr. One target's failure never blocks its
    // neighbours: the intake runs, and rejects the unresolved targets'
    // events with the named reason. A directory that does not read at
    // all is fail-closed, and only when the factory carries an owner.
    let owners = match load_owner_resolutions(home, &factory) {
        Ok(owners) => owners,
        Err(exit) => return exit,
    };

    let store = match TraceStore::open(home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral intake: could not open the trace store: {e}");
            return 1;
        }
    };

    // The cross-definition intake claim registry (issue #127): the
    // append-only file side, under the same home. Unopenable, the
    // intake cannot claim — and queuing without a claimable registry
    // would bypass the single source of truth — so exit 1 like the
    // trace store above.
    let claims = match IntakeClaimStore::open(home) {
        Ok(claims) => claims,
        Err(e) => {
            eprintln!("spiral intake: could not open the intake claim registry: {e}");
            return 1;
        }
    };

    // The shipped connection: one `curl` per (re)connect, until the
    // interrupt. Neither the URL nor the secret is named past this
    // point — the loop's spans and messages carry classes only.
    let opener = CurlEventSourceFactory::new(&relay_url);
    let mut now_fn = serve::system_now_f64;
    let mut sleep_fn = |seconds: u64| std::thread::sleep(std::time::Duration::from_secs(seconds));
    let mut stop_fn = || false;
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
    };
    // The runner side (issue #41): built only when the runner home and
    // the builder prompt both read — otherwise the intake still judges
    // and queues (the spans), it just runs nothing, and the reason
    // names itself on stderr once.
    let gh = GhCli::new();
    let wiring = build_runner_wiring(home, repo_root, &factory, &version, &gh, &store);
    // The claiming definition's identifier (issue #127): the canonical
    // checkout root, stable across restarts of the same daemon.
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        factory: &factory,
        version: &version,
        owners: &owners,
        definition: &definition_id(repo_root),
    };
    stream_loop(&opener, &hook_secret, &frame, &mut hooks, wiring.as_ref());
    0
}

/// The owner resolutions of the factory's targets (issue #126), loaded
/// once at intake start: the account directory read from the spiral
/// home, the pure resolution over it. A factory without owners never
/// touches the directory (the empty resolutions are final). A factory
/// with owners but an unreadable or foreign-schema directory, or a
/// duplicate-carrying one, fails closed: the intake refuses to run —
/// exit 2 — because accepting events for targets it cannot identify an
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

/// Assemble the runner side (issue #41): the runner home out of `$SPIRAL_HOME`'s
/// `local.toml` (`[repos]` and friends), the builder prompt out of the
/// checkout's factory, and the thread that eats the queue. `None` (with
/// a stderr note) when a piece does not read — the wiring is all or
/// nothing, because an ack comment that promises a run with nobody to
/// run it would lie.
fn build_runner_wiring<'a>(
    home: &Path,
    repo_root: &Path,
    factory: &Factory,
    version: &str,
    github: &'a dyn GitHub,
    store: &TraceStore,
) -> Option<RunnerWiring<'a>> {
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
    let config = builder_runner::RunnerConfig {
        home: runner_home,
        chain: factory.models.chain.clone(),
        run_minutes: factory.budgets.run_minutes,
        template,
        factory_version: version.to_string(),
        proxy: None,
        // The capability catalog (issue #105): the file-backed cache
        // under the Spiral home; an unreadable store is a cold cache —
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
        // The agent-assignment rotation (issue #107): the runner pins
        // every dequeued run to the rotation's next eligible agent and
        // leases that agent's credential. An unconfigured (member-less)
        // rotation dispatches exactly as before — unpinned — so the
        // wiring is always-on and operators opt in per member with
        // `spiral assignment add`.
        assignment: Some(builder_runner::AssignmentConfig {
            home: home.join("assignment"),
        }),
        // The scoped token rotation (issue #114): off until a token
        // authority and its delivery directory are configured — a run
        // without one is issued no token and works exactly as before.
        rotation: None,
        // The context propagation (issue #136): the factory's frozen
        // paths and capability modes ride every attempt's envelope,
        // and the `[builder]` override — when the factory names one —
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
        },
    };
    let queue = builder_runner::JobQueue::new();
    let loop_queue = queue.clone();
    let loop_store = store.clone();
    let loop_agent = OpenCodeRunner::from_home(home);
    let loop_config = config.clone();
    // The fleet sandbox runtime (issue #122): built off the `[fleet]`
    // table when one is configured — and only then. A configured fleet
    // whose credential environment variable reads not is a stderr note
    // and a pool-less runner: the runs never depend on the pool.
    let fleet_configured = spiral_core::runner::fleet_config(&home_text);
    let fleet_runtime = fleet_configured.as_ref().and_then(|fleet| {
        match builder_runner::runtime_from_fleet(
            fleet,
            store.clone(),
            version,
            spiral_exec::audit::fleet_audit_config(home),
        ) {
            Some(manager) => Some(Box::new(manager) as Box<dyn builder_runner::SandboxRuntime>),
            None => {
                eprintln!(
                    "spiral intake: fleet sandbox configured but ${} reads not — \
                     running without the pool",
                    fleet.token_env
                );
                None
            }
        }
    });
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
            builder_runner::serve_with_revalidation(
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
        })
        .is_ok();
    if !spinned {
        eprintln!("spiral intake: the runner thread would not start");
        return None;
    }
    Some(RunnerWiring {
        queue,
        chain: config.chain.clone(),
        marker: config.home.marker.clone(),
        provenance: ProvenanceIndex::new(),
        github: Some(github),
    })
}

/// The `local.toml` name of the relay configuration (issue #40), under
/// the spiral home: the file `opencode_path` lives in too.
const LOCAL_TOML: &str = "local.toml";

/// Read `[intake] relay_url` and `hook_secret` out of a `local.toml` —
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
/// moved elsewhere is a new definition — honest for claiming.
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
/// home's `[repos]` table names — a sibling checkout with a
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
    /// Sleep at least `seconds` — the reconnect backoff's number.
    pub sleep: &'a mut dyn FnMut(u64),
    /// Whether the loop should return (the tests' end; the shipped
    /// command never stops on its own).
    pub stop: &'a mut dyn FnMut() -> bool,
}

/// The runner wiring (issue #41): what a queued job hands over. Built
/// once by [`run_with`] when the runner's pieces all read; a process
/// without one judges and queues as before — spans only, nothing runs.
pub struct RunnerWiring<'a> {
    /// The shared queue: a push assigns the run id (the daemon's id
    /// fix) and the runner thread eats the job.
    pub queue: builder_runner::JobQueue,
    /// The factory's model chain — the queued-ack comment's model field
    /// shows its first entry.
    pub chain: Vec<String>,
    /// The reporter marker (the runner home's).
    pub marker: String,
    /// The task-to-run provenance index (issue #113): an entry is
    /// written the moment a creation stamp lands on a span, and a
    /// lookup that misses reads the store (the spans stay the truth).
    pub provenance: ProvenanceIndex,
    /// The comment edge of the queued-ack comment — warn-only, like
    /// every GitHub touch in the runner: a failed ack never unqueues a
    /// job. The tests' fakes and `gh` both speak [`GitHub`].
    pub github: Option<&'a dyn GitHub>,
}

/// The judged frame's context (issues #40 and #127): everything a
/// frame's events are judged against — the trace store the spans land
/// in, the cross-definition claim registry the queueing claims against,
/// and the pipeline definition (the parsed factory, the version string
/// the factory carries, and the claiming definition's id, the canonical
/// checkout root). One struct, so the loop's signature stays narrow.
pub struct LoopFrame<'a> {
    /// The trace store.
    pub store: &'a TraceStore,
    /// The intake claim registry (`spiral intake claims` inspects it).
    pub claims: &'a IntakeClaimStore,
    /// The parsed pipeline definition.
    pub factory: &'a Factory,
    /// The factory version over the definition's files.
    pub version: &'a str,
    /// The owner resolutions of the factory's targets (issue #126).
    pub owners: &'a TargetOwners,
    /// The claiming definition's id (the canonical checkout root).
    pub definition: &'a str,
}

/// The intake loop (issue #40). Until `stop`: open the stream, emit
/// `stream_open` (the first connect) or `stream_recovered` (a reopen
/// after a break, with the gap in seconds), frame the lines into events
/// and judge each through the gates, then the cross-definition claim
/// (issue #127) before anything is queued. A break or a failed open is
/// a `stream_error` span with a safe class; the next attempt waits
/// [`reconnect_backoff_s`] seconds — 1 after the first break, doubling
/// to 60. The loop returns the intake state it ended with (the tests'
/// evidence; the shipped command lets it go with the process).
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
    let mut attempt: u64 = 0;
    let mut ever_opened = false;
    let mut broken_at: Option<f64> = None;
    let mut pending: Vec<String> = Vec::new();

    loop {
        match opener.open() {
            Some(mut source) => {
                let epoch = (hooks.now)();
                if !ever_opened {
                    // The first connect of the process: `broken_at` can
                    // only be set after a first open, so None is given.
                    append(store, &stream_open_span(&stamp(epoch), version));
                    ever_opened = true;
                } else if let Some(since) = broken_at.take() {
                    // A reopen after a break: the gap since it broke.
                    append(
                        store,
                        &stream_recovered_span(epoch - since, &stamp(epoch), version),
                    );
                }
                attempt = 0;

                // The read loop: frame the lines into SSE events.
                loop {
                    match source.next_line() {
                        Some(line) => {
                            let line = line.trim_end_matches('\r').to_string();
                            if line.is_empty() {
                                // A blank line closes a frame — an SSE
                                // frame with nothing in it is no event.
                                if !pending.is_empty() {
                                    let frame_lines = std::mem::take(&mut pending);
                                    judge_frame(
                                        &parse_sse(&frame_lines),
                                        secret,
                                        frame,
                                        &mut state,
                                        hooks,
                                        runner,
                                    );
                                }
                            } else {
                                pending.push(line);
                            }
                        }
                        None => {
                            // A last frame without a trailing blank is
                            // still a frame.
                            if !pending.is_empty() {
                                let frame_lines = std::mem::take(&mut pending);
                                judge_frame(
                                    &parse_sse(&frame_lines),
                                    secret,
                                    frame,
                                    &mut state,
                                    hooks,
                                    runner,
                                );
                            }
                            let epoch = (hooks.now)();
                            broken_at = Some(epoch);
                            let class = source
                                .last_error()
                                .unwrap_or_else(|| "stream_closed".into());
                            // The break, classified (issue #123): the
                            // transport class stays in `error`; the
                            // structured class/status/message name why
                            // it broke — never the relay URL, never a
                            // body.
                            let classified = classify_transport(&class, None);
                            append(
                                store,
                                &stream_error_classified_span(
                                    &class,
                                    &classified,
                                    &stamp(epoch),
                                    version,
                                ),
                            );
                            break;
                        }
                    }
                }
            }
            None => {
                // The open failed before any stream existed; the first
                // failures carry `stream_error` too — classified as
                // well (issue #123).
                if !ever_opened {
                    let epoch = (hooks.now)();
                    let error = opener.open_error().unwrap_or_else(|| "open_failed".into());
                    let classified = classify_transport(&error, None);
                    append(
                        store,
                        &stream_error_classified_span(&error, &classified, &stamp(epoch), version),
                    );
                }
            }
        }

        // The backoff between (re)connects…
        (hooks.sleep)(reconnect_backoff_s(attempt));
        attempt += 1;
        // …and the loop's only exit.
        if (hooks.stop)() {
            return state;
        }
    }
}

/// Judge every event of one SSE frame (issue #40; the gates run in the
/// order the issue gives): the transport's signature gate first, the
/// delivery's being-seen bookkeeping, the commit-hash normalisation
/// against the store's known commits (issue #139), then the eleven-gate
/// [`admit`],
/// then the cross-definition claim (issue #127) before anything is
/// queued — every verdict with its own span. One event's problems are
/// never the loop's: an append that fails is a stderr line, and the
/// stream goes on.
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
        claims,
        factory,
        version,
        owners,
        definition,
    } = frame;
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
        // A signed delivery is seen, whatever the gates then say — the
        // event's arrival span, before the read-only [`admit`].
        let epoch = (hooks.now)();
        // Task-to-run provenance (issue #113): a self-identified
        // creation — an `issues.opened` body carrying the runner's
        // marker, judged while a run is in flight — is stamped with the
        // creating run before any other processing of the new task, so
        // the very first span carries the link and it cannot be lost
        // retroactively. Everything else — no runner, nothing in
        // flight, no marker — stamps nothing.
        let provenance = match runner {
            Some(wiring) => wiring.queue.current().and_then(|current| {
                creating_run(
                    &webhook,
                    &wiring.marker,
                    Some(RunFlight {
                        run: current.run,
                        agent: current.agent,
                    }),
                )
            }),
            None => None,
        };
        let mut seen = event_seen_span(&webhook, &stamp(epoch), version);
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
        // (issue #108): the readiness freshness input. Best-effort — a
        // repository the hook ledger does not manage, or a ledger write
        // that fails, changes nothing here: the stream's gates go on.
        if let Some(source) = webhook.repo() {
            let _ = spiral_store::hooks::record_delivery_for(store.home(), source, epoch);
        }

        // The loop guard's commit hashing (issue #139): a payload that
        // names a commit is normalised against the store's known
        // commits *before any gate* — a short form that exactly one
        // known commit explains is its full form, and one nothing
        // explains is an `unmatched_webhook` span (a warning on stderr
        // besides), so correlation never happens silently and the
        // mismatch is on the record. Observed, not rejected: the gates
        // beneath still judge the event as themselves.
        if let Some(seed) = spiral_core::loop_guard::webhook_commit_sha(&webhook) {
            let known = known_commits(store);
            if spiral_core::loop_guard::normalize_commit_sha(seed, &known).is_none() {
                eprintln!(
                    "spiral intake: the webhook names a commit no known commit explains (unmatched_webhook)"
                );
                append(
                    store,
                    &unmatched_webhook_span(&webhook, seed, &stamp(epoch), version),
                );
            }
        }

        // The count ledger (issue #139) holds each item's enqueues
        // windowed; what slid out of the window is dropped before the
        // read-only judge counts it.
        state.prune_runs_by_item(epoch, factory.loop_guard.count_window_seconds);

        match admit(&webhook, state, factory, epoch) {
            Admit::Queue(mut job) => {
                // The owner gate (issue #126): a target that names an
                // owner queues only a resolved one — the resolved email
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
                                &webhook,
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
                            continue;
                        }
                    }
                }
                // The cross-definition claim (issue #127): the gates —
                // `admit` and the owner gate — passed, so the registry
                // decides before anything is queued — the single source
                // of truth across every definition of the local home. An
                // event the payload does not fix an identity for cannot
                // be claimed, so it cannot be queued either; a held key
                // is another definition's run to make; a registry that
                // reads or writes not is a bypass waiting, so the event
                // drops.
                let key = match intake_event_key(&webhook) {
                    Some(key) => key,
                    None => {
                        state.record_seen(&webhook.delivery, epoch);
                        append(
                            store,
                            &skipped_span(
                                &webhook,
                                SkipReason::RegistryUnavailable,
                                None,
                                &stamp(epoch),
                                version,
                            ),
                        );
                        continue;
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
                            &claimed_elsewhere_span(&webhook, &claimant, &claim_ts, version),
                        );
                        continue;
                    }
                    Ok(ClaimOutcome::Won) => {}
                    Err(e) => {
                        state.record_seen(&webhook.delivery, epoch);
                        eprintln!("spiral intake: the intake claim registry writes not: {e}");
                        append(
                            store,
                            &skipped_span(
                                &webhook,
                                SkipReason::RegistryUnavailable,
                                None,
                                &stamp(epoch),
                                version,
                            ),
                        );
                        continue;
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
                append(store, &queued);
                if let Some(wiring) = runner {
                    wiring.provenance.observe(&queued);
                }
                // The runner side (issue #41): the job takes its run id
                // now — assigned at enqueue time, the daemon's id fix —
                // and the ack comment names its position and the
                // current run. Warn-only: a failed comment never
                // unqueues a job.
                if let Some(wiring) = runner {
                    let (run, position) = wiring.queue.push(job.clone());
                    if let Some(github) = wiring.github {
                        let current = wiring.queue.current();
                        let message = builder_runner::queue_ack_message(
                            &job,
                            position,
                            current.as_ref(),
                            epoch,
                        );
                        let repo_full = format!("{}/{}", job.item.owner, job.item.repo);
                        let _ = github.comment(
                            &repo_full,
                            job.item.issue,
                            &builder_runner::queued_ack_comment(
                                run,
                                &wiring.chain,
                                &message,
                                &wiring.marker,
                            ),
                        );
                    }
                }
            }
            // Full is a drop, not a skip (snapshot §9): its own kind.
            Admit::Skip(SkipReason::QueueFull) => {
                state.record_seen(&webhook.delivery, epoch);
                append(
                    store,
                    &queue_full_drop_span(&webhook, &stamp(epoch), version),
                );
            }
            Admit::Skip(reason) => {
                state.record_seen(&webhook.delivery, epoch);
                // The loop guard's verdicts (issue #139) are their own
                // span kind: the reason and the author's stable identity
                // named, the per-item ceiling carrying its counts.
                if let Some(guard_reason) = reason.loop_guard_reason() {
                    let span =
                        loop_guard_span(&webhook, guard_reason, state, factory, epoch, version);
                    append(store, &span);
                    continue;
                }
                // The cooldown carries the remaining seconds it holds
                // (snapshot §7); the other reasons carry nothing.
                let remaining = match reason {
                    SkipReason::Cooldown => webhook.item().and_then(|item| {
                        state.cooldown_remaining(&item, epoch, factory.budgets.cooldown_seconds)
                    }),
                    _ => None,
                };
                append(
                    store,
                    &skipped_span(&webhook, reason, remaining, &stamp(epoch), version),
                );
            }
            Admit::NotifyOnly => {
                state.record_seen(&webhook.delivery, epoch);
                append(store, &notify_only_span(&webhook, &stamp(epoch), version));
            }
        }
    }
}

/// The loop guard's verdict span (issue #139): the identity rejections
/// name nothing beyond their reason and the author's stable identity;
/// the count ceiling adds the counts it judged — the item's enqueues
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
/// `sha` attribute across the items' and the fleet's spans — the exact
/// match currency the store already keeps. A store that reads not knows
/// nothing: the guard's `unmatched_webhook` then names every sha it
/// meets, which is the honest reading of an unreadable record.
fn known_commits(store: &TraceStore) -> std::collections::BTreeSet<String> {
    let mut spans = store.fleet_spans();
    if let Ok(items) = store.list_items() {
        for item in items {
            spans.extend(store.read_item(&item).spans);
        }
    }
    spiral_core::loop_guard::known_commit_shas(&spans)
}

/// One span into the store; an append problem is a stderr line and
/// nothing more — a store hiccup may not stop the stream.
fn append(store: &TraceStore, span: &Span) {
    if let Err(e) = store.append(span) {
        eprintln!(
            "spiral intake: could not append the {} span: {e}",
            span.kind
        );
    }
}

/// The span timestamp of an epoch (RFC 3339 UTC); an unreadable clock
/// leaves it empty — the store's validation logs that span, and the
/// stream goes on.
fn stamp(epoch: f64) -> String {
    iso(Some(epoch)).unwrap_or_default()
}
