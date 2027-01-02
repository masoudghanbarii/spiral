//! spiral-exec::runner's loop tests (issue #41): fakes only - no test
//! spawns a process or touches the network, save the issue #224 base-
//! branch fixtures that run `git` itself against their own tempdir
//! checkouts. The assertions read the FakeGitHub's recorded
//! comments/labels/assignees, the FakeAgentRunner's builder calls and
//! the trace store's spans.

use serde_json::json;
use spiral_core::governance::DiffSummary;
use spiral_core::intake::{queued_span, IntakeJob};
use spiral_core::lifecycle::iso;
use spiral_core::runner::{
    run_log_name, worktree_name, CHECKPOINT_FILE, STATUS_CHECKPOINT, STATUS_FILE,
};
use spiral_core::scheduler::SchedulingConfig;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::throughput::Turn;
use spiral_core::usage::TokenBuckets;
use spiral_exec::agent::{AgentError, AgentExit, AgentRunner, FakeAgentRunner, StepTuning};
use spiral_exec::github::{FakeGitHub, GitHub, Issue};
use spiral_exec::runner::{
    queue_ack_message, queued_ack_comment, reconcile_manual_runs, reconcile_retries, run_one,
    serve, sweep_answered_checkpoints, sweep_expired_checkpoints, sweep_quota_retries, Current,
    JobQueue, RunOutcome, RunnerConfig,
};
use spiral_store::trace::TraceStore;
use spiral_test_timing::{check_headroom, Readiness, ReadinessGate};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

// The drain-wake test's schedule (issue #156, headroom-validated at
// the top of the test): a begin_drain assertion every `DRAIN_RETRY_TICK`
// until the worker's done-signal, bounded by `DRAIN_RETRY_CEILING`
// well under the 30s park window the assertion is there to cut -
// and `DRAIN_READY_WAIT` is the gate wait for the worker's entry.
const DRAIN_RETRY_TICK: Duration = Duration::from_millis(50);
const DRAIN_RETRY_CEILING: Duration = Duration::from_secs(8);
const DRAIN_READY_WAIT: Duration = Duration::from_secs(5);
const DRAIN_WAKE_CEILING: Duration = Duration::from_secs(20);

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path for one test's store.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-runner-loop-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// One queued job for an issue number of the test repo, `payload`
/// empty - the runner reads labels and assignees off it, but the
/// fakes never look.
fn job_for(number: u64, queued_epoch: f64) -> IntakeJob {
    IntakeJob {
        item: format!("{REPO}#{number}")
            .parse()
            .expect("owner/repo#issue"),
        event: "issues".into(),
        action: "opened".into(),
        delivery: format!("del-{number}"),
        queued_epoch,
        payload: None,
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: None,
    }
}

fn store(label: &str) -> TraceStore {
    TraceStore::open(temp_dir(label)).expect("temp store opens")
}

const REPO: &str = "masoudghanbarii/spiral";
const ITEM: &str = "masoudghanbarii/spiral#41";

/// The item under test.
fn item() -> ItemRef {
    ITEM.parse().expect("owner/repo#issue")
}

/// One queued job, `payload` empty - the runner reads labels and
/// assignees off it, but the fakes never look.
fn job(queued_epoch: f64) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-41".into(),
        queued_epoch,
        payload: None,
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: Option::None,
    }
}

/// The queued span the production intake appends for one job (issue
/// #242's wiring tests): the fold reads it as the item's Queued state,
/// the same line the runner's pass plans. The `payload` is the empty
/// read the queued event carries for a label-less issue.
fn queued_onto(store: &TraceStore, job: &IntakeJob, ts: &str) {
    store
        .append(&queued_span(job, ts, "test-factory"))
        .expect("the queued span appends");
}

/// One hand-built item span (the checkpoint tests' pause
/// preconditions): `kind` with `run` and `stamp`, the run stage the
/// runner's own spans carry.
fn span_at(kind: &str, run: &str, stamp: Option<&str>, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("spiral", &format!("{kind}:{run}:precondition")),
        stamp.unwrap_or_default().to_string(),
        Some(item()),
        run.parse::<u64>().ok(),
        Stage::Run,
        kind,
        "spiral",
        "test-factory",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The runner home of the tests: one checkout, assignment on, the
/// default marker and label.
fn home() -> spiral_core::runner::RunnerHome {
    let mut repos = BTreeMap::new();
    repos.insert(REPO.to_string(), "/checkouts/spiral".to_string());
    spiral_core::runner::RunnerHome {
        repos,
        login: "masoudghanbarii".into(),
        label: "agent-run".into(),
        marker: spiral_core::runner::DEFAULT_MARKER.into(),
        opencode_path: String::new(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
    }
}

/// A config with `chain` and the template under test, `efforts` and
/// `catalog` the issue #105 wiring the tests spell per case.
fn config(chain: &[&str]) -> RunnerConfig {
    RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: None,
        identity_targets: Default::default(),
        identity_settings: None,
        scheduling: Default::default(),
        runbook: None,
        home: home(),
        paused_models: Vec::new(),
        chain: chain.iter().map(|m| m.to_string()).collect(),
        run_minutes: 40,
        command_deadline_seconds: 300,
        // The quota pause's budget (issue #158): the tests' factory
        // count, one pause over it fails clean.
        quota_retries: 3,
        hold_resume: Default::default(),
        relay: Default::default(),
        template: "Ship {{issue_title}}.".into(),
        instructions: Default::default(),
        factory_version: "test-factory".into(),
        proxy: None,
        permissions: Default::default(),
        merge_manifest: None,
        catalog: None,
        efforts: BTreeMap::new(),
        effort: None,
        advisor: None,
        advisors: BTreeMap::new(),
        assignment: None,
        rotation: None,
        context: Default::default(),
        image_variant_name: None,
        image_compressed_size_bytes: None,
        skills: Default::default(),
        diff_guard: Default::default(),
        owner_directory: None,
        runner_selection: None,
        commit_attribution: None,
        delivery: Default::default(),
        backend: None,
        // The issue #287 scan is off in every existing test: the modes
        // gate the feature, the base config never arms it.
        scan_mode: spiral_core::factory::Mode::Off,
        credential_binding: BTreeMap::new(),
        min_cli_versions: BTreeMap::new(),
        credit_ledger_home: None,
        usage_windows: Vec::new(),
    }
}

/// A scripted clock: `now()` pops the queue; an empty queue repeats the
/// last value (the loop's `ts` reads all stamp the same instant).
fn clock(steps: &[f64]) -> impl FnMut() -> f64 + '_ {
    let queue = Rc::new(RefCell::new(steps.to_vec()));
    let last = Rc::new(RefCell::new(0.0));
    move || {
        let mut q = queue.borrow_mut();
        let value = if q.is_empty() {
            *last.borrow()
        } else {
            q.remove(0)
        };
        *last.borrow_mut() = value;
        value
    }
}

/// The kinds of `item`'s spans, in append order.
fn item_kinds(store: &TraceStore) -> Vec<String> {
    store
        .read_item(&item())
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect()
}

/// One span attribute, unwrapped: the tests read attrs as values, not
/// options - a missing one names itself in the panic.
fn attr<'a>(span: &'a spiral_core::span::Span, key: &str) -> &'a serde_json::Value {
    span.attrs
        .get(key)
        .unwrap_or_else(|| panic!("attr {key} missing"))
}

// ------------------------------------------------------------- success

/// The image variant metadata (issue #341): when a variant is configured,
/// the run-started span carries the variant's name and, when known, its
/// compressed size - the fleet's image-efficiency signal.
#[test]
fn a_configured_image_variant_stamps_the_run_started_span() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("image-variant-stamp");
    let mut cfg = config(&["alpha"]);
    cfg.image_variant_name = Some("slim".to_string());
    cfg.image_compressed_size_bytes = Some(409_600);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let trace = store.read_item(&item());
    let started = &trace.spans[0];
    assert_eq!(
        attr(started, "image_variant_name"),
        &serde_json::json!("slim")
    );
    assert_eq!(
        attr(started, "image_compressed_size_bytes"),
        &serde_json::json!(409_600)
    );
}

/// The image variant metadata (issue #341): a name without a size
/// stamps the name alone - the size attr stays absent, never null.
#[test]
fn an_image_variant_without_a_size_stamps_only_the_name() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("image-variant-name-only");
    let mut cfg = config(&["alpha"]);
    cfg.image_variant_name = Some("slim".to_string());
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let trace = store.read_item(&item());
    let started = &trace.spans[0];
    assert_eq!(
        attr(started, "image_variant_name"),
        &serde_json::json!("slim")
    );
    assert!(
        started.attrs.get("image_compressed_size_bytes").is_none(),
        "absent size must not stamp a null attr"
    );
}

/// The image variant metadata (issue #341): no variant configured, the
/// run-started span carries no image attrs at all.
#[test]
fn no_image_variant_stamps_no_image_attrs() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("no-image-variant");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let trace = store.read_item(&item());
    let started = &trace.spans[0];
    assert!(
        started.attrs.get("image_variant_name").is_none(),
        "no variant configured: no image_variant_name attr"
    );
    assert!(
        started.attrs.get("image_compressed_size_bytes").is_none(),
        "no variant configured: no image_compressed_size_bytes attr"
    );
}

/// The epoch under test: whatever `iso` names it (the tests never
/// hand-write timestamps - the same rule the core's fixture keeps).
const EPOCH: f64 = 1000.0;

fn ts0() -> String {
    iso(Some(EPOCH)).expect("the epoch stamps")
}

/// The teardown walk's caught-throw proof at its real seam (issue
/// #3916): the run's `remove_label` step panics mid-teardown, and the
/// walk still clears the queue's in-flight slot and leaves the run's
/// outcome exactly what it would have been - one step's throw skips
/// nothing and changes nothing.
#[test]
fn a_panicking_teardown_step_skips_nothing_of_the_release() {
    let gh = FakeGitHub::new().with_remove_label_panic();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("teardown-panic");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);
    // The in-flight slot the walk must free: taken before the run, so
    // its `None` after proves the step after the broken one ran.
    let queue = JobQueue::new();
    queue.set_current(Some(Current {
        run: 7,
        repo: REPO.into(),
        issue: 41,
        started_epoch: 900.0,
        agent: None,
    }));

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        Some(&queue),
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert!(queue.current().is_none());
    // The label step did reach the fake and did throw there: the only
    // recorded label call is the run's start-side `add_label`, and the
    // in-flight label lives on - the observable debris the acceptance
    // names - while every later step ran.
    let labels = gh.labels();
    assert_eq!(labels.len(), 1);
    assert!(labels[0].added);
    assert_eq!(labels[0].label, "agent-run");
    let live = gh
        .issue_labels(REPO, 41)
        .map_err(|error| format!("the fake's label state is unreadable: {error:?}"));
    match live {
        Ok(state) => assert!(state.contains(&"agent-run".to_string())),
        Err(report) => panic!("{report}"),
    }
}

#[test]
fn a_success_runs_one_attempt_and_reports_done() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("success");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    // One attempt, one session the agent named.
    assert_eq!(agent.build_calls(), 1);
    let call = &agent.builder_calls()[0];
    assert_eq!(call.model, "alpha");
    assert_eq!(call.worktree, worktree_name(&item(), &ts0()));
    assert_eq!(call.context.run, 7);
    assert_eq!(call.context.repo, REPO);
    assert_eq!(call.context.issue, 41);
    // The comments: start then done, in order. The clock is stepped so
    // the trail's spans stamp distinctly (the store orders same-item
    // spans by ts, then span id).
    let comments = gh.comments();
    assert_eq!(comments.len(), 2);
    let log_name = run_log_name(&item(), 7, &ts0());
    assert!(comments[0]
        .body
        .contains("🚀 **Issue agent · run 7 · start** · `alpha`"));
    assert!(comments[0].body.contains(&format!(
        "Picked up `issues/opened` · working in isolated worktree `{wt}` · \
         transcript `spiral/runs/{log}` (local)",
        wt = worktree_name(&item(), &ts0()),
        log = log_name,
    )));
    assert!(comments[1]
        .body
        .contains("🏁 **Issue agent · run 7 · done** · `alpha`"));
    assert!(comments[1].body.contains(
        "Run finished · queued 2.0s, ran 105.0s · session `ses_fake-alpha`. \
         ⚠️ agent exited without a summary comment - inspect the transcript."
    ));
    // The marker always closes the comment.
    assert!(comments[1]
        .body
        .ends_with(spiral_core::runner::DEFAULT_MARKER));
    // The label and assignee went on before the run and came off after.
    let labels = gh.labels();

    assert_eq!(labels.len(), 2);
    assert!(labels[0].added && !labels[1].added && labels[0].label == labels[1].label);
    let assignees = gh.assignees();
    assert_eq!(assignees.len(), 2);
    assert_eq!(assignees[0].login, "masoudghanbarii");
    assert!(assignees[0].added && !assignees[1].added);
    // The trail: run_started → credential_resolved → context_assembled
    // → agent_exit; run_finished is fleet-level.
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit"
        ]
    );
    let trace = store.read_item(&item());
    let started = trace
        .spans
        .iter()
        .find(|span| span.kind == "run_started")
        .expect("the run-start span");
    assert_eq!(
        attr(started, "log"),
        &serde_json::json!(format!("spiral/runs/{log_name}"))
    );
    let exit = trace
        .spans
        .iter()
        .find(|span| span.kind == "agent_exit")
        .expect("the agent-exit span");
    assert_eq!(attr(exit, "exit_code"), &serde_json::json!(0));
    assert_eq!(attr(exit, "session"), &serde_json::json!("ses_fake-alpha"));
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(finished.len(), 1);
    assert_eq!(attr(finished[0], "status"), &serde_json::json!("success"));
    assert_eq!(attr(finished[0], "model"), &serde_json::json!("alpha"));
    assert_eq!(attr(finished[0], "duration_s"), &serde_json::json!(107.0));
}

// ------------------------------------------------------- git identity
// (issue #291): the run's commit identity - resolved in the fixed
// precedence, written into the worktree's config before the builder
// spawns, named on the run's start span, and failed closed.

/// The settings store's spelling (issue #291): the author pair alone,
/// the committer pair left to default to it.
fn settings_identity() -> spiral_core::git_identity::GitIdentity {
    spiral_core::git_identity::GitIdentity {
        author_name: "Ada Lovelace".into(),
        author_email: "ada@example.com".into(),
        committer_name: String::new(),
        committer_email: String::new(),
    }
}

#[test]
fn the_settings_identity_is_resolved_written_and_named_on_the_span() {
    // The settings entry (the app level) applies with no factory table
    // at all - the app level beats the ambient global config - and the
    // applied identity reaches the injected write edge before the
    // builder spawns, the committer pair defaulted to the author's.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("settings-identity");
    let cfg = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_settings: Some(settings_identity()),
        ..config(&["alpha"])
    };
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );

    // The write edge carried the resolved identity (the settings'
    // fields, the committer pair defaulted) and it led the builder's
    // first call - never a spawn on an unwritten identity.
    assert_eq!(
        agent.identity_writes(),
        vec![spiral_core::git_identity::GitIdentity {
            author_name: "Ada Lovelace".into(),
            author_email: "ada@example.com".into(),
            committer_name: "Ada Lovelace".into(),
            committer_email: "ada@example.com".into(),
        }]
    );
    assert!(agent.identity_write_led_build());
    // The start span names where the identity came from: the settings.
    let started = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "run_started")
        .expect("a started span");
    assert_eq!(
        attr(&started, "identity_source"),
        &serde_json::json!("settings")
    );
}

#[test]
fn the_target_overrides_fields_fill_the_definition_wide_identity() {
    // The factory's `[identity]` table names the definition-wide pair;
    // the target's own override fills one field. Both are the factory
    // layer: the settings entry (none here) is never consulted.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("target-identity");
    let wide = spiral_core::git_identity::IdentityConfig {
        author_name: Some("Fac Owner".into()),
        author_email: Some("fac@example.com".into()),
        committer_name: Some("Fac Owner".into()),
        committer_email: Some("fac@example.com".into()),
        fallback: spiral_core::git_identity::IdentityFallback::AmbientGlobal,
    };
    let mut target = wide.clone();
    target.author_email = Some("target@example.com".into());
    let cfg = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: Some(wide),
        identity_targets: [(REPO.to_string(), target)].into_iter().collect(),
        ..config(&["alpha"])
    };
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );

    // The written identity: the target's email, the definition's
    // everything else - and the distinct committer pair rides the
    // builder env too (the `GIT_COMMITTER_*` variant the config's
    // `user.*` keys cannot spell).
    let written = &agent.identity_writes()[0];
    assert_eq!(written.author_name, "Fac Owner");
    assert_eq!(written.author_email, "target@example.com");
    assert_eq!(written.committer_email, "fac@example.com");
    assert!(written.committer_differs());
    let started = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "run_started")
        .expect("a started span");
    assert_eq!(
        attr(&started, "identity_source"),
        &serde_json::json!("factory")
    );
}

#[test]
fn a_demanded_identity_the_config_cannot_produce_denies_the_run() {
    // The demanding table (fallback = "error") spells half an
    // identity: the run refuses before anything starts - no lease, no
    // labels, no comments, no builder call; the trail carries only the
    // `run_denied` span, signed on the stable reason.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("demanded-refusal");
    let cfg = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: Some(spiral_core::git_identity::IdentityConfig {
            author_name: Some("Fac Owner".into()),
            author_email: None,
            committer_name: None,
            committer_email: None,
            fallback: spiral_core::git_identity::IdentityFallback::Error,
        }),
        ..config(&["alpha"])
    };
    let mut now = clock(&[1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: spiral_exec::runner::IDENTITY_UNRESOLVED_REASON.into(),
        }
    );
    // Nothing ran: no builder, no write, no comment, no label.
    assert_eq!(agent.build_calls(), 0);
    assert!(agent.identity_writes().is_empty());
    assert!(gh.comments().is_empty());
    assert!(gh.labels().is_empty());
    // One span only, the denial's own, signed.
    assert_eq!(item_kinds(&store), ["run_denied"]);
    let denied = &store.read_item(&item()).spans[0];
    assert_eq!(
        attr(denied, "reason"),
        &serde_json::json!(spiral_exec::runner::IDENTITY_UNRESOLVED_REASON)
    );
    assert!(
        format!("{:?}", attr(denied, "detail")).contains("fallback"),
        "the detail names the demand: {:?}",
        attr(denied, "detail")
    );
}

#[test]
fn a_failed_identity_write_denies_the_run_never_an_ambient_commit() {
    // The resolution produced an identity but the config write failed:
    // the run denies the same way - a run never commits under an
    // ambient stranger because its write broke (the fail-closed edge
    // and the injection path exist and are consulted).
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_failing_identity_write()
        .with_build_exit("alpha", 0);
    let store = store("write-refusal");
    let cfg = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_settings: Some(settings_identity()),
        ..config(&["alpha"])
    };
    let mut now = clock(&[1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: spiral_exec::runner::IDENTITY_UNAPPLIED_REASON.into(),
        }
    );
    assert_eq!(agent.build_calls(), 0);
    assert!(agent.identity_writes().is_empty());
    assert!(gh.comments().is_empty());
    assert_eq!(item_kinds(&store), ["run_denied"]);
    let denied = &store.read_item(&item()).spans[0];
    assert_eq!(
        attr(denied, "reason"),
        &serde_json::json!(spiral_exec::runner::IDENTITY_UNAPPLIED_REASON)
    );
}

/// One git command inside `dir`, hard-failing on a non-zero exit - the
/// issue #224 fixtures build their own checkouts (`git init`, a branch
/// switch); nothing else a test runs leaves the fakes.
fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_start_span_reports_the_checkouts_base_branch() {
    // A real checkout under `[repos]`: the branch its HEAD names is the
    // base the run's start span reports (issue #224) - the run context
    // the branch-watch compares later changes against. Fail-soft in the
    // product (an unreadable checkout reports nothing); here the read
    // is sound and the attr is there.
    let checkout = temp_dir("checkout-base");
    std::fs::create_dir_all(&checkout).unwrap();
    git(&checkout, &["init", "-b", "trunk"]);
    git(&checkout, &["config", "user.email", "agent@example.com"]);
    git(&checkout, &["config", "user.name", "spiral-test"]);
    git(&checkout, &["commit", "--allow-empty", "-m", "fixture"]);

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("start-branch");
    let mut cfg = config(&["alpha"]);
    cfg.home
        .repos
        .insert(REPO.to_string(), checkout.to_string_lossy().into_owned());
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );

    // The start span names the checkout's branch - nothing else changed
    // about the run's trail.
    let trail = store.read_item(&item());
    let start = trail
        .spans
        .iter()
        .find(|span| span.kind == "run_started")
        .expect("the run-start span");
    assert_eq!(
        start.attrs.get("base_branch"),
        Some(&serde_json::json!("trunk"))
    );
    // And the worktree the run works in (issue #4687).
    let named = start.attrs.get("worktree").and_then(|name| name.as_str());
    assert!(
        named.is_some_and(|name| name.starts_with("issue-")),
        "{named:?}"
    );

    std::fs::remove_dir_all(checkout).unwrap();
}

#[test]
fn a_reused_run_number_still_records_its_worktree() -> std::io::Result<()> {
    // Run numbers start over with each daemon process (issue #4687): the
    // second process's `run_started` reads as a duplicate of the first's.
    let store = store("restart-worktree");
    let mut cfg = config(&["alpha"]);
    let checkout = temp_dir("restart-checkout");
    std::fs::create_dir_all(&checkout)?;
    cfg.home
        .repos
        .insert(REPO.to_string(), checkout.to_string_lossy().into_owned());
    for start in [1000.0, 900_000.0] {
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
        let steps = [start, start + 5.0, start, start + 100.0, start + 105.0];
        let mut now = clock(&steps);
        run_one(
            &gh,
            &agent,
            &store,
            &cfg,
            None,
            None,
            &job(start - 2.0),
            1,
            None,
            &mut now,
        );
    }
    let names: Vec<String> = store
        .read_item(&item())
        .spans
        .iter()
        .filter(|span| span.kind == "run_started" || span.kind == "run_worktree")
        .filter_map(|span| Some(span.attrs.get("worktree")?.as_str()?.to_string()))
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_ne!(names[0], names[1]);
    std::fs::remove_dir_all(checkout)
}

#[test]
fn a_summary_comment_and_a_closed_issue_colour_the_done_note() {
    // The agent landed its summary (run 7's marker names the run), and
    // the issue closed while the run worked.
    let summary = "✅ **Issue agent · run 7 · summary** · `alpha`\n\nshipped via PR 99";
    let gh = FakeGitHub::new()
        .with_comments(REPO, 41, vec![summary.to_string()])
        .with_issue(REPO, 41, Issue::closed("t", "a", "1970-01-01T00:00:00Z"));
    let agent = FakeAgentRunner::new();
    let store = store("summary-note");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1000.0, 1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    let comments = gh.comments();
    assert!(comments.last().unwrap().body.contains(
        "Run finished · queued 2.0s, ran 0.0s · session `ses_fake-alpha`. \
         the agent's full analysis is in its `· summary` comment above. \
         · issue closed ✅"
    ));
}

// ------------------------------------------------------------ fallbacks

#[test]
fn a_failed_attempt_falls_back_to_the_next_chain_entry() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_build_exit("beta", 0);
    let store = store("fallback");
    let cfg = config(&["alpha", "beta"]);
    // t0, the context stamp, attempt 1 start, its exit ts, the retry
    // ts, the next context stamp, attempt 2 start, its exit ts, t_end.
    let mut now = clock(&[
        1000.0, 1001.0, 1000.0, 1002.0, 1003.0, 1004.0, 1005.0, 1005.0, 1006.0,
    ]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    // Two attempts, in chain order.
    assert_eq!(agent.build_calls(), 2);
    let models: Vec<_> = agent
        .builder_calls()
        .iter()
        .map(|call| call.model.clone())
        .collect();
    assert_eq!(models, ["alpha", "beta"]);
    // Start, warn, done.
    let comments = gh.comments();
    assert_eq!(comments.len(), 3);
    assert!(comments[1]
        .body
        .contains("⚠️ **Issue agent · run 7 · warn** · `alpha`"));
    assert!(comments[1]
        .body
        .contains("Model `alpha` failed (exit 1) - rerunning with next in chain: `beta`."));
    assert!(comments[2]
        .body
        .contains("🏁 **Issue agent · run 7 · done** · `beta`"));
    assert!(comments[2].body.contains("session `ses_fake-beta`"));
    // The trail: run_started → credential_resolved → context_assembled
    // → agent_exit, twice, with the retry between the attempts;
    // run_finished is fleet-level.
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit",
            "model_retry",
            "context_assembled",
            "skill_decision",
            "agent_exit"
        ]
    );
    let spans = store.read_item(&item()).spans;
    let exit_alpha = spans
        .iter()
        .find(|span| span.kind == "agent_exit")
        .expect("the first exit");
    assert_eq!(attr(exit_alpha, "exit_code"), &serde_json::json!(1));
    assert_eq!(attr(exit_alpha, "model"), &serde_json::json!("alpha"));
    let exit_beta = spans
        .iter()
        .rev()
        .find(|span| span.kind == "agent_exit")
        .expect("the second exit");
    assert_eq!(attr(exit_beta, "exit_code"), &serde_json::json!(0));
    // The finished record names the model that produced.
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "model"), &serde_json::json!("beta"));
}

/// Issue #5100: a failed finish keeps the agent's last words, redacted.
#[test]
fn a_failed_finish_carries_the_agents_last_words() -> std::io::Result<()> {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 1);
    let store = store("last-reply");
    let runs = store.home().join("runs");
    std::fs::create_dir_all(&runs)?;
    std::fs::write(
        runs.join(run_log_name(&item(), 7, &ts0())),
        r#"{"type":"text","part":{"text":"Gave up in /tmp/work/a.rs"}}"#,
    )?;
    let mut now = clock(&[1000.0, 1001.0, 1000.0, 1002.0, 1003.0]);
    let cfg = config(&["alpha"]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let fleet = store.fleet_spans();
    let finish = fleet.iter().find(|span| span.kind == "run_finished");
    assert_eq!(
        finish.and_then(|span| span.attrs.get("last_reply")),
        Some(&serde_json::json!("Gave up in [path]"))
    );
    // Issue #5007: what the failure's notification will say.
    assert_eq!(
        finish.and_then(|span| span.attrs.get("notice")),
        Some(&serde_json::json!({
            "body": "Gave up in [path]", "origin": "assistant", "tool_output": false
        }))
    );
    Ok(())
}

// ------------------------------------------------------------- efforts

#[test]
fn an_unprovable_effort_is_warned_and_the_applied_level_is_recorded() {
    // Issue #105 steps 5 and 7: the configured level is checked
    // against the catalog before the run dispatches; the greatest
    // provable level below is applied, the change is a warn comment -
    // never silent - and the applied level rides the usage records.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("test/alpha", 0);
    let store = store("effort-warn");
    let mut cfg = config(&["test/alpha"]);
    let mut catalog = spiral_core::capabilities::ModelCatalog::new();
    catalog.merge_insert(spiral_core::capabilities::ModelEntry {
        efforts: spiral_core::capabilities::Presence::Value(vec![
            spiral_core::capabilities::EffortLevel::Low,
            spiral_core::capabilities::EffortLevel::Medium,
        ]),
        ..spiral_core::capabilities::ModelEntry::new("test", "alpha")
    });
    cfg.catalog = Some(catalog);
    cfg.efforts.insert(
        "test/alpha".to_string(),
        spiral_core::capabilities::EffortLevel::High,
    );
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    // The comments: start, then the effort check's warn, then done.
    let comments = gh.comments();
    assert_eq!(comments.len(), 3);
    assert!(comments[1]
        .body
        .contains("⚠️ **Issue agent · run 7 · warn** · `test/alpha`"));
    assert!(comments[1].body.contains("Effort check:"));
    assert!(comments[1]
        .body
        .contains("does not list the effort level `high`"));
    assert!(comments[1].body.contains("downgraded to `medium`"));
    // The applied level, on the agent_exit usage record…
    let spans = store.read_item(&item()).spans;
    let exit = spans.iter().find(|span| span.kind == "agent_exit").unwrap();
    assert_eq!(attr(exit, "effort"), &serde_json::json!("medium"));
    // …beside the level that was asked for (issue #5259), on the run's
    // surface too.
    assert_eq!(attr(exit, "requested_effort"), &serde_json::json!("high"));
    // …and on the run-finished one (the producing model's level).
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "effort"), &serde_json::json!("medium"));
}

#[test]
fn the_fallback_rechecks_the_model_actually_invoked() {
    // Issue #105 step 6: after the chain moved the run to the next
    // model, the execution-time enforcement re-checks that model
    // against the catalog at the moment of dispatch - its own saved
    // level, its own verdict, and its own warn when that verdict
    // changed the request.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("test/alpha", 1)
        .with_build_exit("test/beta", 0);
    let store = store("effort-fallback");
    let mut cfg = config(&["test/alpha", "test/beta"]);
    let mut catalog = spiral_core::capabilities::ModelCatalog::new();
    catalog.merge_insert(spiral_core::capabilities::ModelEntry {
        efforts: spiral_core::capabilities::Presence::Value(vec![
            spiral_core::capabilities::EffortLevel::Medium,
        ]),
        ..spiral_core::capabilities::ModelEntry::new("test", "alpha")
    });
    catalog.merge_insert(spiral_core::capabilities::ModelEntry {
        efforts: spiral_core::capabilities::Presence::Value(vec![
            spiral_core::capabilities::EffortLevel::Minimal,
        ]),
        ..spiral_core::capabilities::ModelEntry::new("test", "beta")
    });
    cfg.catalog = Some(catalog);
    cfg.efforts.insert(
        "test/alpha".to_string(),
        spiral_core::capabilities::EffortLevel::High,
    );
    cfg.efforts.insert(
        "test/beta".to_string(),
        spiral_core::capabilities::EffortLevel::Low,
    );
    // t0, the context stamp, attempt 1 start, its exit ts, the retry
    // ts, the next context stamp, attempt 2 start, its exit ts, t_end.
    let mut now = clock(&[
        1000.0, 1001.0, 1000.0, 1002.0, 1003.0, 1004.0, 1005.0, 1005.0, 1006.0,
    ]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    // The comments, in order: start; the pre-run effort warn (alpha's
    // `high` → `medium`); the model-failed warn; the fallback's own
    // effort warn (beta's `low` → `minimal`); done.
    let comments = gh.comments();
    assert_eq!(comments.len(), 5);
    assert!(comments[1].body.contains("Effort check:"));
    assert!(comments[1].body.contains("`test/alpha`"));
    assert!(comments[2]
        .body
        .contains("Model `test/alpha` failed (exit 1) - rerunning with next in chain"));
    assert!(comments[3].body.contains("Effort check on the fallback:"));
    assert!(comments[3].body.contains("`test/beta`"));
    assert!(comments[3].body.contains("downgraded to `minimal`"));
    assert!(comments[4]
        .body
        .contains("🏁 **Issue agent · run 7 · done** · `test/beta`"));
    // Each attempt's span records its own model's applied level.
    let spans = store.read_item(&item()).spans;
    let exits: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "agent_exit")
        .collect();
    assert_eq!(exits.len(), 2);
    assert_eq!(attr(exits[0], "model"), &serde_json::json!("test/alpha"));
    assert_eq!(attr(exits[0], "effort"), &serde_json::json!("medium"));
    assert_eq!(attr(exits[1], "model"), &serde_json::json!("test/beta"));
    assert_eq!(attr(exits[1], "effort"), &serde_json::json!("minimal"));
    assert_eq!(
        attr(exits[0], "requested_effort"),
        &serde_json::json!("high")
    );
    assert_eq!(
        attr(exits[1], "requested_effort"),
        &serde_json::json!("low")
    );
    // The producing record carries the level the fallback landed on.
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "effort"), &serde_json::json!("minimal"));
}

#[test]
fn a_level_free_run_stamps_no_effort_attr() {
    // Issue #105 step 7's other face: no configured level, no applied
    // level - the attr is absent (not null), the daemon-parity shape,
    // and no effort comment appears at all.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("effort-absent");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let comments = gh.comments();
    assert_eq!(comments.len(), 2, "start and done only, no effort warn");
    let spans = store.read_item(&item()).spans;
    let exit = spans.iter().find(|span| span.kind == "agent_exit").unwrap();
    assert!(!exit.attrs.contains_key("effort"));
    assert!(!exit.attrs.contains_key("advisor"));
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert!(!finished[0].attrs.contains_key("effort"));
    // The invocation params (issue #213) carry the same absence: no
    // level, no advisor - nothing reaches the harness call at all.
    let calls = agent.builder_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].effort, None);
    assert_eq!(calls[0].advisor, None);
}

// ------------------------------------ the resolved step tuning (issue #213)

/// One recorded build call: the model and the tuning pair it carried
/// (issue #213) - `(model, effort, advisor)`, in call order.
type TuneCall = (String, Option<String>, Option<String>);

/// A second, differently-shaped harness (issue #213): one recording the
/// tuning parameters each build call carries. A settings-survive-a-
/// harness-switch run is observable by handing the same pipeline
/// definition to this and to [`FakeAgentRunner`] - the switched-in
/// harness receives the pair the first one did, or the record is wrong.
/// `fail_once` names the models whose first call here exits 1 - the
/// step that fails and falls back, mirroring the first harness's walk.
struct TuneRecordingHarness {
    /// The models that fail once (their first call), then succeed.
    fail_once: Vec<String>,
    /// One record per build call, in call order.
    calls: RefCell<Vec<TuneCall>>,
    /// The model each call's transcript names, in call order.
    answers: Vec<Option<&'static str>>,
}

impl TuneRecordingHarness {
    fn calls(&self) -> Vec<TuneCall> {
        self.calls.borrow().clone()
    }
}

impl AgentRunner for TuneRecordingHarness {
    fn complete(&self, _prompt: &str, _model: &str, _timeout_s: u64) -> Result<String, AgentError> {
        Ok(String::new())
    }

    fn run_build(
        &self,
        _repo_dir: &std::path::Path,
        _worktree: &str,
        model: &str,
        _prompt: &str,
        _timeout_s: u64,
        tuning: StepTuning<'_>,
    ) -> Result<AgentExit, AgentError> {
        let StepTuning { effort, advisor } = tuning;
        self.calls.borrow_mut().push((
            model.to_string(),
            effort.map(str::to_string),
            advisor.map(str::to_string),
        ));
        // The named model fails on its first call here - the same
        // fail-then-fallback walk the first harness put the chain
        // through, so the switched-in harness records the same order.
        let tried = self
            .calls
            .borrow()
            .iter()
            .filter(|(name, _, _)| name == model)
            .count();
        let code = if self.fail_once.iter().any(|name| name == model) && tried <= 1 {
            1
        } else {
            0
        };
        Ok(AgentExit {
            code,
            terminating_signal: None,
            terminator: None,
            session: Some("ses_tuned".into()),
            log: "tuned-harness.log".into(),
            duration_s: 1.0,
        })
    }

    fn model_turns(&self, session: &str, since_ms: u64) -> Result<Vec<Turn>, String> {
        assert_eq!(session, "ses_tuned");
        let call = self.calls.borrow().len().saturating_sub(1);
        Ok(vec![Turn {
            model: self
                .answers
                .get(call)
                .copied()
                .flatten()
                .map(str::to_string),
            usage: TokenBuckets {
                output: 40,
                ..TokenBuckets::default()
            },
            cache_write: 0,
            start_ms: Some(since_ms),
            end_ms: Some(since_ms + 2_000),
        }])
    }
}

/// An agent whose command was refused a window (issue #5197): the
/// stand-in's record lies beside its transcript.
struct WindowHarness(std::path::PathBuf);

impl AgentRunner for WindowHarness {
    fn complete(&self, _prompt: &str, _model: &str, _timeout_s: u64) -> Result<String, AgentError> {
        Ok(String::new())
    }

    fn run_build(
        &self,
        _repo_dir: &std::path::Path,
        _worktree: &str,
        _model: &str,
        _prompt: &str,
        _timeout_s: u64,
        _tuning: StepTuning<'_>,
    ) -> Result<AgentExit, AgentError> {
        let record = spiral_exec::headless::record_beside(&self.0);
        std::fs::write(record, "open\tnotes.zzz\n")
            .map_err(|e| AgentError::Spawn(e.to_string()))?;
        Ok(AgentExit {
            log: self.0.to_string_lossy().into_owned(),
            ..AgentExit::default()
        })
    }
}

#[test]
fn a_refused_window_is_on_the_items_trace() {
    let gh = FakeGitHub::new();
    let store = store("windows");
    let log = std::env::temp_dir().join(format!("spiral-window-run-{}.log", std::process::id()));
    let mut now = clock(&[1000.0, 1001.0, 1000.0, 1002.0, 1003.0, 1004.0, 1005.0]);

    run_one(
        &gh,
        &WindowHarness(log),
        &store,
        &config(&["test/alpha"]),
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let spans = store.read_item(&item()).spans;
    let seen: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "window_attempt")
        .map(|span| {
            let attr = |key: &str| span.attrs.get(key).and_then(|v| v.as_str());
            (span.run, attr("command"), attr("reason"))
        })
        .collect();
    assert_eq!(
        seen,
        [(Some(7), Some("open notes.zzz"), Some("desktop handler"))]
    );
}

#[test]
fn a_runs_scorecard_reads_what_the_transcript_reported() {
    let gh = FakeGitHub::new();
    let agent = TuneRecordingHarness {
        fail_once: vec!["test/alpha".into()],
        calls: RefCell::default(),
        answers: Vec::new(),
    };
    let store = store("throughput");
    let mut now = clock(&[
        1000.0, 1001.0, 1000.0, 1002.0, 1003.0, 1004.0, 1005.0, 1005.0, 1006.0,
    ]);

    run_one(
        &gh,
        &agent,
        &store,
        &config(&["test/alpha", "test/beta"]),
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    // One span per attempt, the failed one included, and both summed.
    let spans = store.read_item(&item()).spans;
    let turns = spans.iter().filter(|span| span.kind == "model_turns");
    assert_eq!(turns.count(), 2);
    let cards = spiral_core::scorecard::scorecards(&spans);
    let throughput = cards[0].throughput.expect("the run reported turns");
    assert_eq!(throughput.usage.output, 80);
    assert!(throughput.tokens_per_second.is_some());
}

#[test]
fn spans_name_the_model_that_answered_across_a_fallback() {
    let gh = FakeGitHub::new();
    // The first attempt is answered by another model than asked for;
    // the second transcript names the fallback's own answer.
    for (answers, want) in [
        (
            vec![Some("p/routed"), Some("p/other")],
            ["p/routed", "p/other"],
        ),
        // No model in the response: the requested name stands.
        (vec![None, None], ["test/alpha", "test/beta"]),
    ] {
        let agent = TuneRecordingHarness {
            fail_once: vec!["test/alpha".into()],
            calls: RefCell::default(),
            answers,
        };
        let store = store(&format!("answered-{}", want[1].replace('/', "-")));
        let mut now = clock(&[
            1000.0, 1001.0, 1000.0, 1002.0, 1003.0, 1004.0, 1005.0, 1005.0, 1006.0,
        ]);
        run_one(
            &gh,
            &agent,
            &store,
            &config(&["test/alpha", "test/beta"]),
            None,
            None,
            &job(998.0),
            7,
            None,
            &mut now,
        );

        let mut spans = store.read_item(&item()).spans;
        spans.extend(store.read_fleet("1970-01-01").spans);
        let pair = |kind: &str| -> Vec<(String, String)> {
            let attr = |span: &spiral_core::span::Span, key: &str| {
                let value = span.attrs.get(key).and_then(|v| v.as_str());
                value.unwrap_or_default().to_string()
            };
            let of_kind = spans.iter().filter(|span| span.kind == kind);
            of_kind
                .map(|span| (attr(span, "model"), attr(span, "requested_model")))
                .collect()
        };
        let both = [
            (want[0].to_string(), "test/alpha".to_string()),
            (want[1].to_string(), "test/beta".to_string()),
        ];
        assert_eq!(pair("agent_exit"), both);
        assert_eq!(pair("model_turns"), both);
        assert_eq!(pair("model_retry"), both[..1]);
        assert_eq!(pair("run_finished"), both[1..]);
        let cards = spiral_core::scorecard::scorecards(&spans);
        let card = cards.iter().find(|card| card.run == 7);
        assert_eq!(card.and_then(|card| card.model.as_deref()), Some(want[1]));
        let executed = card.and_then(|card| card.model_executed.as_deref());
        assert_eq!(executed, Some(want[1]));
    }
}

#[test]
fn each_step_dispatches_at_its_own_resolved_effort_and_advisor() {
    // Issue #213: the pipeline definition names default effort and
    // advisor fields, the steps override either per chain entry, and
    // every attempt's resolved pair rides run_build's explicit
    // parameters. Two steps at different efforts receive different
    // invocation parameters out of the one definition. alpha names its
    // own step-level pair; beta falls through both ladders to the
    // pipeline defaults.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("test/alpha", 1)
        .with_build_exit("test/beta", 0);
    let store = store("tuning-ladder");
    let mut cfg = config(&["test/alpha", "test/beta"]);
    let mut catalog = spiral_core::capabilities::ModelCatalog::new();
    catalog.merge_insert(spiral_core::capabilities::ModelEntry {
        efforts: spiral_core::capabilities::Presence::Value(vec![
            spiral_core::capabilities::EffortLevel::High,
        ]),
        ..spiral_core::capabilities::ModelEntry::new("test", "alpha")
    });
    catalog.merge_insert(spiral_core::capabilities::ModelEntry {
        efforts: spiral_core::capabilities::Presence::Value(vec![
            spiral_core::capabilities::EffortLevel::Low,
        ]),
        ..spiral_core::capabilities::ModelEntry::new("test", "beta")
    });
    cfg.catalog = Some(catalog);
    cfg.efforts.insert(
        "test/alpha".to_string(),
        spiral_core::capabilities::EffortLevel::High,
    );
    // The pipeline default is one beta proves (its catalog lists low):
    // the run stays without an effort warn - alpha's step-level high is
    // its own proven override.
    cfg.effort = Some(spiral_core::capabilities::EffortLevel::Low);
    cfg.advisors
        .insert("test/alpha".to_string(), "advisor/special".to_string());
    cfg.advisor = Some("advisor/base".to_string());
    // t0, the context stamp, attempt 1 start, its exit ts, the retry
    // ts, the next context stamp, attempt 2 start, its exit ts, t_end.
    let mut now = clock(&[
        1000.0, 1001.0, 1000.0, 1002.0, 1003.0, 1004.0, 1005.0, 1005.0, 1006.0,
    ]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    // Both levels are catalog-proven, so no effort warn: the run's
    // only comments are start, the model-failed warn and done.
    assert_eq!(gh.comments().len(), 3, "no effort warn when proven");
    // The invocation params differ per step, resolved by the one
    // definition - never env vars, never settings files.
    let calls = agent.builder_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].model, "test/alpha");
    assert_eq!(
        calls[0].effort.as_deref(),
        Some("high"),
        "the step override"
    );
    assert_eq!(calls[0].advisor.as_deref(), Some("advisor/special"));
    assert_eq!(calls[1].model, "test/beta");
    assert_eq!(
        calls[1].effort.as_deref(),
        Some("low"),
        "the pipeline default"
    );
    assert_eq!(calls[1].advisor.as_deref(), Some("advisor/base"));
    // Each attempt's exit span records its own resolved pair…
    let spans = store.read_item(&item()).spans;
    let exits: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "agent_exit")
        .collect();
    assert_eq!(exits.len(), 2);
    assert_eq!(attr(exits[0], "effort"), &serde_json::json!("high"));
    assert_eq!(
        attr(exits[0], "advisor"),
        &serde_json::json!("advisor/special")
    );
    assert_eq!(attr(exits[1], "effort"), &serde_json::json!("low"));
    assert_eq!(
        attr(exits[1], "advisor"),
        &serde_json::json!("advisor/base")
    );
    // …and the run's finish carries the producing (fallback) step's.
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "effort"), &serde_json::json!("low"));
    assert_eq!(
        attr(finished[0], "advisor"),
        &serde_json::json!("advisor/base")
    );
}

#[test]
fn the_resolved_tuning_survives_a_switch_of_harnesses() {
    // Issue #213: the settings live in the pipeline definition and
    // ride run_build's explicit parameters - never either harness's
    // own configuration - so the pair a switched-in harness receives
    // is the pair the first one did.
    let mut cfg = config(&["test/alpha", "test/beta"]);
    let mut catalog = spiral_core::capabilities::ModelCatalog::new();
    catalog.merge_insert(spiral_core::capabilities::ModelEntry {
        efforts: spiral_core::capabilities::Presence::Value(vec![
            spiral_core::capabilities::EffortLevel::Low,
        ]),
        ..spiral_core::capabilities::ModelEntry::new("test", "alpha")
    });
    catalog.merge_insert(spiral_core::capabilities::ModelEntry {
        efforts: spiral_core::capabilities::Presence::Value(vec![
            spiral_core::capabilities::EffortLevel::Medium,
        ]),
        ..spiral_core::capabilities::ModelEntry::new("test", "beta")
    });
    cfg.catalog = Some(catalog);
    cfg.efforts.insert(
        "test/alpha".to_string(),
        spiral_core::capabilities::EffortLevel::Low,
    );
    cfg.effort = Some(spiral_core::capabilities::EffortLevel::Medium);
    cfg.advisors
        .insert("test/alpha".to_string(), "advisor/one".to_string());
    cfg.advisor = Some("advisor/base".to_string());

    // The first harness dispatches at its resolved pairs…
    let gh_first = FakeGitHub::new();
    let first = FakeAgentRunner::new()
        .with_build_exit("test/alpha", 1)
        .with_build_exit("test/beta", 0);
    let first_store = store("tuning-harness-one");
    let mut now_first = clock(&[
        1000.0, 1001.0, 1000.0, 1002.0, 1003.0, 1004.0, 1005.0, 1005.0, 1006.0,
    ]);
    let first_outcome = run_one(
        &gh_first,
        &first,
        &first_store,
        &cfg,
        None,
        None,
        &job(998.0),
        4,
        None,
        &mut now_first,
    );
    assert_eq!(
        first_outcome,
        RunOutcome::Finished {
            run: 4,
            status: "success".into()
        }
    );

    // …then the definition is handed to a different harness: the same
    // resolved pairs, in the same order. Its alpha fails its first
    // call here - the same fail-then-fallback walk the first harness
    // drove, so the switched-in harness records every pair.
    let gh_second = FakeGitHub::new();
    let second = TuneRecordingHarness {
        fail_once: vec!["test/alpha".to_string()],
        calls: RefCell::new(Vec::new()),
        answers: Vec::new(),
    };
    let second_store = store("tuning-harness-two");
    let mut now_second = clock(&[
        2000.0, 2001.0, 2000.0, 2002.0, 2003.0, 2004.0, 2005.0, 2005.0, 2006.0,
    ]);
    let second_outcome = run_one(
        &gh_second,
        &second,
        &second_store,
        &cfg,
        None,
        None,
        &job(997.0),
        5,
        None,
        &mut now_second,
    );
    assert_eq!(
        second_outcome,
        RunOutcome::Finished {
            run: 5,
            status: "success".into()
        }
    );

    let first_pairs: Vec<_> = first
        .builder_calls()
        .into_iter()
        .map(|call| (call.model, call.effort, call.advisor))
        .collect();
    assert_eq!(
        second.calls(),
        first_pairs,
        "the switched-in harness receives the identical resolved pairs"
    );
    assert_eq!(
        first_pairs,
        vec![
            (
                "test/alpha".to_string(),
                Some("low".to_string()),
                Some("advisor/one".to_string()),
            ),
            (
                "test/beta".to_string(),
                Some("medium".to_string()),
                Some("advisor/base".to_string()),
            ),
        ],
        "both runs resolved the whole ladder, override then default"
    );
}

#[test]
fn the_last_attempt_killed_at_its_limit_is_interrupted() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 124);
    let store = store("interrupted");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[EPOCH, 1001.0, EPOCH, 1002.0, 1003.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        9,
        None,
        &mut now,
    );

    // The interrupted stop (issue #217): a limit kill ends the run
    // without it ever failing - the retired `timeout` spelling read
    // the same stop.
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 9,
            status: "interrupted".into()
        }
    );
    // The trail: run_started → credential_resolved → skill_decision →
    // context_assembled → agent_exit → model_retry (the store's
    // tiebreak orders this fixture's same-ts spans by their hashed
    // ids); the warn comment does not ride the retry's span.
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "skill_decision",
            "context_assembled",
            "agent_exit",
            "model_retry"
        ]
    );
    let comments = gh.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1]
        .body
        .starts_with("❌ **Issue agent · run 9 · fail** · `none`"));
    let log_name = run_log_name(&item(), 9, &ts0());
    assert!(comments[1].body.contains(&format!(
        "All models failed: alpha (exit 124). No code or PR was produced - \
         see transcript `spiral/runs/{log}` (local).",
        log = log_name,
    )));
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(
        attr(finished[0], "status"),
        &serde_json::json!("interrupted")
    );
    assert_eq!(attr(finished[0], "model"), &serde_json::Value::Null);
}

// ---------------------------------------------- the agent's stop marks
// --------------------------------------------------------- (issue #217)

/// The signal-death shape of a killed attempt (code `-1`, the
/// terminating signal and the terminator's evidence) is an interrupted
/// stop, exactly the class a limit kill's `124` answers: the agent
/// never finished, the harness ended it.
#[test]
fn a_signal_killed_attempt_is_interrupted() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", -1)
        .with_build_kill("alpha", 9, "runner");
    let store = store("signal-kill");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[EPOCH, 1001.0, EPOCH, 1002.0, 1003.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        9,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 9,
            status: "interrupted".into()
        }
    );
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(
        attr(finished[0], "status"),
        &serde_json::json!("interrupted")
    );
    // The exit record keeps its forensic halves (issue #145): the
    // signal and the terminator ride the agent_exit span.
    let spans = store.read_item(&item()).spans;
    let exit = spans.iter().find(|span| span.kind == "agent_exit").unwrap();
    assert_eq!(attr(exit, "terminating_signal"), &json!(9));
    assert_eq!(attr(exit, "terminator"), &json!("runner"));
}

/// The agent's explicit split mark turns a committing run into the
/// `split` stop: the finish spells it, the item folds `Partial`, and
/// the done comment reads the split note - never a failure.
#[test]
fn a_split_mark_publishes_a_partial_run() {
    use spiral_core::runner::STATUS_FILE;
    use spiral_core::state::{fold, ItemState};

    let dir = std::env::temp_dir().join(format!(
        "spiral-mark-split-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("the worktree stand-in");
    std::fs::write(dir.join(STATUS_FILE), "split\n").expect("the mark file");

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_worktree_path(&dir);
    let store = store("split-mark");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "split".into()
        }
    );
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "status"), &serde_json::json!("split"));
    // The item folds `Partial`: not failed, not closed - waiting for
    // the rest of the split work. The finish is a fleet-level record,
    // so the fold runs over the item trail plus this run's finish, in
    // ledger order (the finish is the newest span of the run).
    let mut spans: Vec<Span> = store.read_item(&item()).spans.to_vec();
    spans.extend(
        store
            .fleet_spans()
            .into_iter()
            .filter(|span| span.kind == "run_finished" && span.run == Some(7)),
    );
    assert_eq!(fold(&spans).state, Some(ItemState::Partial));
    // The done comment names the split; the done note still fired (the
    // run did its work).
    let comments = gh.comments();
    assert!(comments
        .last()
        .expect("the done comment")
        .body
        .contains("the work is split: this run delivered only its portion"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The agent's explicit no-change-needed mark - agreeing with the
/// measured empty run - closes the item: the finish spells
/// `no_change_needed`, the gate's failure flip never lands, the fold
/// says `Closed`, and the comment names the stop instead of a
/// failure.
#[test]
fn a_no_change_needed_mark_closes_the_item() {
    use spiral_core::runner::STATUS_FILE;
    use spiral_core::state::{fold, ItemState};

    let dir = std::env::temp_dir().join(format!(
        "spiral-mark-nochange-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("the worktree stand-in");
    std::fs::write(dir.join(STATUS_FILE), "no_change_needed").expect("the mark file");

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(0)
        .with_worktree_path(&dir);
    let store = store("no-change-mark");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "no_change_needed".into()
        }
    );
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(
        attr(finished[0], "status"),
        &serde_json::json!("no_change_needed")
    );
    // The gate's span never lands behind the agreeing mark: the fold
    // closes the item at the finish, never a failure anywhere. The
    // finish is a fleet-level record, so the fold runs over the item
    // trail plus this run's finish, in ledger order.
    assert!(!item_kinds(&store).contains(&"empty_run".to_string()));
    let mut spans: Vec<Span> = store.read_item(&item()).spans.to_vec();
    spans.extend(
        store
            .fleet_spans()
            .into_iter()
            .filter(|span| span.kind == "run_finished" && span.run == Some(7)),
    );
    assert_eq!(fold(&spans).state, Some(ItemState::Closed));
    let comments = gh.comments();
    assert!(comments
        .last()
        .expect("the stop comment")
        .body
        .contains("no code change needed (issue #217)"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The mark never outranks the measurement: a `split` claim on a run
/// with no commits is the empty-run failure (issue #177) - the silent
/// no-op's punishment stands.
#[test]
fn a_split_mark_with_no_commits_is_the_empty_run_failure() {
    use spiral_core::runner::STATUS_FILE;

    let dir = std::env::temp_dir().join(format!(
        "spiral-mark-empty-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("the worktree stand-in");
    std::fs::write(dir.join(STATUS_FILE), "split").expect("the mark file");

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(0)
        .with_worktree_path(&dir);
    let store = store("split-no-commits");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    assert!(item_kinds(&store).contains(&"empty_run".to_string()));
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "status"), &json!("failed"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A gate refusal outranks any mark: the anti-churn gate's rejected
/// diff is a failure whatever the agent wrote in the status file.
#[test]
fn a_gate_refusal_outranks_an_agent_mark() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(3)
        .with_diff_summary(DiffSummary {
            files_changed: 6,
            lines_added: 4,
            ..DiffSummary::default()
        });
    let store = store("mark-after-gate");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    assert!(item_kinds(&store).contains(&"anti_churn".to_string()));
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "status"), &json!("failed"));
}

#[test]
fn a_spawn_failure_records_exit_minus_one() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_error("alpha", AgentError::Spawn("binary missing".into()));
    let store = store("spawn-error");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1000.0, 1001.0, 1002.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        9,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 9,
            status: "failed".into()
        }
    );
    let comments = gh.comments();
    assert!(comments[1]
        .body
        .contains("All models failed: alpha (exit -1)."));
}

/// A spawn failure's recovery instructions (issue #169, pitfall 1): the
/// attempt that never started records an `agent_startup_failed` span
/// beside its `agent_exit` - the error's own (scrubbed) words, and the
/// structured recovery steps the fix spells (the required dirs, the
/// suggested env fixes) - and the chain-exhausted comment surfaces the
/// same lines where the failure was already reported. The
/// machine-readable `agent_exit` keeps its `-1` shape.
#[test]
fn a_spawn_failure_records_the_recovery_instructions() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_error(
        "alpha",
        AgentError::Spawn("No such file or directory (os error 2)".into()),
    );
    let store = store("startup-recovery");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1000.0, 1001.0, 1002.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        3,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 3,
            status: "failed".into()
        }
    );
    let spans = store.read_item(&item()).spans;
    let startup: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "agent_startup_failed")
        .collect();
    assert_eq!(startup.len(), 1);
    // The error's own words, as the AgentError named them.
    let error = attr(startup[0], "error").as_str().unwrap();
    assert!(error.contains("could not start the agent"));
    assert!(error.contains("No such file or directory"));
    // The structured recovery: the summary line, the required dirs and
    // the suggested env fixes - with the missing-binary read the
    // error's text produced.
    let recovery = attr(startup[0], "recovery").as_str().unwrap();
    assert!(recovery.contains("the agent never started"));
    assert!(recovery.contains("- required dirs:"));
    assert!(recovery.contains("- suggested env fixes:"));
    assert!(recovery.contains("install the agent binary"));
    assert_eq!(attr(startup[0], "model"), &json!("alpha"));
    // The machine-readable record keeps its spawn-failure shape.
    let exits: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "agent_exit")
        .collect();
    assert_eq!(attr(exits[0], "exit_code"), &json!(-1));
    // The comment surface: the recovery where the failure was reported.
    let comments = gh.comments();
    assert!(comments[1].body.contains("All models failed"));
    let recovered: Vec<_> = comments
        .iter()
        .filter(|comment| {
            comment.body.contains("before a rerun:") && comment.body.contains("- required dirs:")
        })
        .collect();
    assert_eq!(recovered.len(), 1, "the recovery rides one comment");
}

// ------------------------------------------------------ the empty-run
// ---------------------------------------------------------- gate (#177)

/// A run whose agent exits zero with no commits is failed, not
/// succeeded (pitfall 1: background sub-agents killed by an internal
/// timeout still read as a clean exit - the gate reads the worktree,
/// never the agent's answer).
#[test]
fn a_zero_exit_with_no_commits_fails_as_an_empty_run() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(0);
    let store = store("empty-run");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    // The trail: the gate's verdict span sits on the item, the
    // run-finished record stays fleet-level.
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit",
            // The failure's finalization (issue #4684) stamps into the
            // trail; its ts-tied id sorts it after the run's own
            // records, before the gate span.
            "agent_turn_finalized",
            "empty_run"
        ]
    );
    let trace = store.read_item(&item());
    // The failure's finalization (issue #4684) stamps into the trail
    // after the run's own records; the gate span reads one past it.
    let gate = &trace.spans[6];
    assert_eq!(gate.kind, "empty_run");
    assert_eq!(gate.run, Some(7));
    assert_eq!(attr(gate, "reason"), &serde_json::json!("empty-run"));
    assert_eq!(
        attr(gate, "note"),
        &serde_json::json!("the agent exited 0 but produced no commits beyond the base")
    );
    assert_eq!(
        attr(gate, "worktree"),
        &serde_json::json!(worktree_name(&item(), &ts0()))
    );
    // The finished record says failed, still naming the model that ran.
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "status"), &serde_json::json!("failed"));
    assert_eq!(attr(finished[0], "model"), &serde_json::json!("alpha"));
    // The comments: start, then the gate's fail - no done comment, and
    // no issue close rode along (the success arm's note never ran).
    let comments = gh.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1]
        .body
        .contains("Agent exited clean but produced no commits"));
    assert!(comments[1].body.contains("empty-run"));
    let labels = gh.labels();
    assert_eq!(labels.len(), 2);
    assert!(labels[0].added && !labels[1].added, "label came off");
}

/// The fold turns the gate's span into a `Failed` item - so the ingest
/// pass (which considers only Building/Verifying/ReviewPending/Merged
/// items) never opens, verifies or merges on the empty branch
/// (pitfall 2), and a review round never opens (pitfall 3).
#[test]
fn an_empty_run_folds_the_item_failed() {
    use spiral_core::state::{fold, ItemState};

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(0);
    let store = store("empty-run-fold");
    let cfg = config(&["alpha"]);
    // A stepping clock: the store orders same-item spans by ts, then
    // id - the gate's span must read after the run started in ts.
    let mut now = clock(&[1000.0, 1000.0, 1050.0, 1055.0, 1060.0, 1065.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let spans: Vec<_> = store.read_item(&item()).spans.to_vec();
    assert_eq!(fold(&spans).state, Some(ItemState::Failed));
}

/// The gate reads the worktree after every attempt has exited, so an
/// internal timeout that kills the work but still exits zero is caught
/// the same way (pitfall 4) - and a genuine success with commits is
/// not touched.
#[test]
fn an_empty_zero_exit_after_a_timed_out_subprocess_is_caught() {
    let gh = FakeGitHub::new();
    // The chain's shape pits the gate against the fallback: the first
    // model "succeeds" (exit 0) with no commits - the silent no-op.
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(0);
    let store = store("empty-run-timeout");
    let cfg = config(&["alpha", "beta"]);
    let mut now = clock(&[1000.0; 8]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    assert!(item_kinds(&store).contains(&"empty_run".to_string()));
    let comments = gh.comments();
    assert!(comments
        .last()
        .expect("the fail comment")
        .body
        .contains("Agent exited clean but produced no commits"));
}

/// The gate fails closed to the run's benefit only when it measured a
/// zero: an unreadable worktree (`None`) never fails a run - the
/// success path is untouched.
#[test]
fn an_unreadable_worktree_fails_open() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("empty-run-open");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit"
        ],
        "no gate span on an unreadable worktree"
    );
    let comments = gh.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1]
        .body
        .contains("🏁 **Issue agent · run 7 · done** · `alpha`"));
}

// ---------------------------------------------------- the diff-size
// ------------------------------------------------------ guard (#243)

/// A run whose changeset measures above the configured ceiling is
/// failed, not succeeded - the done note and the issue close never
/// fire (the empty-run and anti-churn precedent), the verdict spans
/// the item, and the wording carries the actual count and the
/// threshold (pitfall 1, and pitfall 3: not a generic error code).
#[test]
fn an_oversized_changeset_fails_before_anything_could_publish() {
    use spiral_core::diff_guard::ChangeRow;

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_numstat(vec![
            ChangeRow {
                path: "src/lib.rs".into(),
                added: 1400,
                deleted: 600,
            },
            // The lock file rides along - the exclusion keeps its
            // churn out of the count: the two source rows alone
            // overflow the default ceiling.
            ChangeRow {
                path: "Cargo.lock".into(),
                added: 5000,
                deleted: 5000,
            },
            ChangeRow {
                path: "src/main.rs".into(),
                added: 1100,
                deleted: 400,
            },
        ]);
    let store = store("diff-size-reject");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    // The trail: the guard's verdict span sits on the item, the
    // run-finished record stays fleet-level.
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit",
            // The failure's finalization (issue #4684) stamps into the
            // trail; its ts-tied id sorts it after the run's own
            // records, before the gate span.
            "agent_turn_finalized",
            "diff_size_exceeded"
        ]
    );
    let trace = store.read_item(&item());
    // The failure's finalization (issue #4684) stamps into the trail
    // after the run's own records; the gate span reads one past it.
    let gate = &trace.spans[6];
    assert_eq!(gate.kind, "diff_size_exceeded");
    assert_eq!(gate.run, Some(7));
    assert_eq!(attr(gate, "reason"), &serde_json::json!("diff-size"));
    assert_eq!(attr(gate, "counted"), &serde_json::json!(3_500));
    assert_eq!(attr(gate, "limit"), &serde_json::json!(2_000));
    // The finished record says failed, still naming the model that ran.
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "status"), &serde_json::json!("failed"));
    // The comments: start, then the guard's fail - no done comment,
    // and no issue close rode along.
    let comments = gh.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1]
        .body
        .contains("The diff-size guardrail refused the run's changeset"));
    // Pitfall 3: the wording is actionable - the actual count, the
    // configured threshold and the top contributors, never a bare
    // error code.
    assert!(comments[1].body.contains("3500"));
    assert!(comments[1].body.contains("2000"));
    assert!(comments[1].body.contains("src/lib.rs (2000)"));
    assert!(comments[1].body.contains("src/main.rs (1500)"));
    assert!(
        comments[1].body.contains("Cargo.lock"),
        "the applied exclusions are named"
    );
    let labels = gh.labels();
    assert_eq!(labels.len(), 2);
    assert!(labels[0].added && !labels[1].added, "label came off");
}

/// The fold turns the guard's span into a `Failed` item - so the
/// ingest pass never opens a pull request on the oversized branch
/// (pitfall 2: the guard fails the run before anything could publish).
#[test]
fn an_oversized_changeset_folds_the_item_failed() {
    use spiral_core::diff_guard::ChangeRow;
    use spiral_core::state::{fold, ItemState};

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_numstat(vec![ChangeRow {
            path: "src/lib.rs".into(),
            added: 2_000,
            deleted: 1_000,
        }]);
    let store = store("diff-size-fold");
    let cfg = config(&["alpha"]);
    // A stepping clock: the store orders same-item spans by ts, then
    // id - the guard's span must read after the run started in ts.
    let mut now = clock(&[1000.0, 1000.0, 1050.0, 1055.0, 1060.0, 1065.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let spans: Vec<_> = store.read_item(&item()).spans.to_vec();
    assert_eq!(fold(&spans).state, Some(ItemState::Failed));
}

/// The exclusions hold: lock-file and snapshot churn a dependency bump
/// rewrote never counts, so a run whose source work stays under the
/// ceiling passes - the done comment and the success status land
/// (pitfall 2's other half: the guard is not a tripwire on noise).
#[test]
fn an_excluded_lock_churn_never_fails_the_run() {
    use spiral_core::diff_guard::ChangeRow;

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_numstat(vec![
            ChangeRow {
                path: "src/lib.rs".into(),
                added: 120,
                deleted: 30,
            },
            ChangeRow {
                path: "package-lock.json".into(),
                added: 30_000,
                deleted: 30_000,
            },
            ChangeRow {
                path: "web/app/__snapshots__/ui.ts.snap".into(),
                added: 800,
                deleted: 800,
            },
        ]);
    let store = store("diff-size-excluded");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit"
        ],
        "no gate span: the counted source work is 150 lines, well under"
    );
    let comments = gh.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1]
        .body
        .contains("🏁 **Issue agent · run 7 · done** · `alpha`"));
}

/// A non-excluded big file still fails: the exclusions keep the
/// mechanical churn out, never the unreviewable source diff in.
#[test]
fn a_non_excluded_source_overflow_still_fails() {
    use spiral_core::diff_guard::ChangeRow;

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_numstat(vec![
            ChangeRow {
                path: "src/lib.rs".into(),
                added: 1900,
                deleted: 900,
            },
            ChangeRow {
                path: "Vendor.lock".into(),
                added: 400,
                deleted: 400,
            },
        ]);
    let store = store("diff-size-source-overflow");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    // Only the non-excluded rows counted: 2800 for the source plus the
    // 800 lines the unlisted `Vendor.lock` contributes - no glob in
    // the factory's list names it, so its churn counts too.
    let trace = store.read_item(&item());
    let gate = trace
        .spans
        .iter()
        .find(|span| span.kind == "diff_size_exceeded")
        .expect("the guard's verdict span");
    assert_eq!(attr(gate, "counted"), &serde_json::json!(3_600));
    let excluded = attr(gate, "excluded").as_array().expect("excluded list");
    assert!(
        !excluded
            .iter()
            .any(|glob| glob.as_str() == Some("Vendor.lock")),
        "an unlisted path is not excluded: {excluded:?}"
    );
}

/// The target's own ceiling decides: an override tightens (or loosens)
/// the guard for that repo alone (issue #243 handoff 1).
#[test]
fn a_target_override_tightens_or_loosens_the_ceiling() {
    use spiral_core::diff_guard::ChangeRow;

    // The override: this repo runs under 100 lines.
    let rows_for = |added: u64| {
        FakeAgentRunner::new()
            .with_build_exit("alpha", 0)
            .with_worktree_commits(1)
            .with_numstat(vec![ChangeRow {
                path: "src/lib.rs".into(),
                added,
                deleted: 0,
            }])
    };
    let mut overrides = BTreeMap::new();
    overrides.insert(REPO.to_string(), 100_u64);
    let cfg = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        scheduling: Default::default(),
        runbook: None,
        diff_guard: spiral_core::diff_guard::GuardConfig {
            target_overrides: overrides,
            ..spiral_core::diff_guard::GuardConfig::default()
        },
        ..config(&["alpha"])
    };

    // 60 lines pass; 150 lines fail - against a 100-line ceiling.
    {
        let gh = FakeGitHub::new();
        let store = store("override-under");
        let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);
        let outcome = run_one(
            &gh,
            &rows_for(60),
            &store,
            &cfg,
            None,
            None,
            &job(998.0),
            7,
            None,
            &mut now,
        );
        assert_eq!(
            outcome,
            RunOutcome::Finished {
                run: 7,
                status: "success".into()
            },
            "60 counted lines clear the 100-line override"
        );
    }

    {
        let gh = FakeGitHub::new();
        let store = store("override-over");
        let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);
        let outcome = run_one(
            &gh,
            &rows_for(150),
            &store,
            &cfg,
            None,
            None,
            &job(998.0),
            7,
            None,
            &mut now,
        );
        assert_eq!(
            outcome,
            RunOutcome::Finished {
                run: 7,
                status: "failed".into()
            },
            "150 counted lines exceed the 100-line override"
        );
        let comments = gh.comments();
        assert!(comments[1].body.contains("above the configured limit 100"));
    }
}

/// The guard never re-judges what the churn gate already refused: on a
/// diff the anti-churn gate rejected, no numstat is read and no size
/// span is stamped (one rejection decides the run).
#[test]
fn the_size_guard_leaves_a_churn_rejected_run_alone() {
    use spiral_core::diff_guard::ChangeRow;

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(3)
        .with_diff_summary(DiffSummary {
            files_changed: 6,
            lines_added: 4,
            ..DiffSummary::default()
        })
        .with_numstat(vec![ChangeRow {
            path: "src/lib.rs".into(),
            added: 99_000,
            deleted: 0,
        }]);
    let store = store("size-after-churn");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    // The churn gate's span, not the size guard's - the cosmetic class
    // decided.
    assert!(item_kinds(&store).contains(&"anti_churn".to_string()));
    assert!(!item_kinds(&store).contains(&"diff_size_exceeded".to_string()));
    let comments = gh.comments();
    assert!(comments[1]
        .body
        .contains("The anti-churn gate rejected the run's diff"));
}

// --------------------------------------------------- the anti-churn
// ------------------------------------------------------ gate (#180)

/// A run whose agent commits but whose measured diff the gate rejects
/// is failed, not succeeded - the done note and the issue close never
/// fire (the empty-run precedent), and the verdict spans the item.
#[test]
fn a_cosmetic_diff_is_rejected_by_the_anti_churn_gate() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(3)
        .with_diff_summary(DiffSummary {
            files_changed: 6,
            lines_added: 5,
            ..DiffSummary::default()
        });
    let store = store("anti-churn-reject");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    // The trail: the gate's verdict span sits on the item after the
    // run's own spans.
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit",
            // The failure's finalization (issue #4684) stamps into the
            // trail; its ts-tied id sorts it after the run's own
            // records, before the gate span.
            "agent_turn_finalized",
            "anti_churn"
        ]
    );
    let trace = store.read_item(&item());
    // The failure's finalization (issue #4684) stamps into the trail
    // after the run's own records; the gate span reads one past it.
    let gate = &trace.spans[6];
    assert_eq!(gate.kind, "anti_churn");
    assert_eq!(gate.run, Some(7));
    assert_eq!(attr(gate, "reason"), &serde_json::json!("anti-churn"));
    assert_eq!(attr(gate, "class"), &serde_json::json!("cosmetic"));
    assert_eq!(attr(gate, "files_changed"), &serde_json::json!(6));
    assert_eq!(attr(gate, "lines_added"), &serde_json::json!(5));
    assert_eq!(
        attr(gate, "worktree"),
        &serde_json::json!(worktree_name(&item(), &ts0()))
    );
    // The finished record says failed, still naming the model.
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(attr(finished[0], "status"), &serde_json::json!("failed"));
    // The comments: start, then the gate's fail - no done comment, and
    // no issue close rode along.
    let comments = gh.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1].body.contains("The anti-churn gate rejected"));
    assert!(comments[1].body.contains("class `cosmetic`"));
    let labels = gh.labels();
    assert_eq!(labels.len(), 2);
    assert!(labels[0].added && !labels[1].added, "label came off");
}

/// A run the gate accepts is a success end to end: no gate span, the
/// done note, the issue close.
#[test]
fn a_substantive_diff_runs_and_is_accepted() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(3)
        .with_diff_summary(DiffSummary {
            files_changed: 6,
            lines_added: 320,
            lines_removed: 40,
            ..DiffSummary::default()
        });
    let store = store("anti-churn-pass");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit"
        ],
        "no gate span on an accepted diff"
    );
    let comments = gh.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1]
        .body
        .contains("🏁 **Issue agent · run 7 · done**"));
}

/// The reject word travels for every churn class: the comment names
/// the class, the span carries it.
#[test]
fn the_gate_names_each_churn_class() {
    for (label, summary) in [
        (
            "speculative",
            DiffSummary {
                files_changed: 2,
                lines_added: 24,
                new_types: 2,
                ..DiffSummary::default()
            },
        ),
        (
            "coverage-padding",
            DiffSummary {
                files_changed: 6,
                lines_added: 5,
                lines_removed: 2,
                removed_asserts: 1,
                ..DiffSummary::default()
            },
        ),
        (
            "megadiff",
            DiffSummary {
                files_changed: 40,
                lines_added: 900,
                lines_removed: 700,
                ..DiffSummary::default()
            },
        ),
    ] {
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new()
            .with_build_exit("alpha", 0)
            .with_worktree_commits(3)
            .with_diff_summary(summary);
        let name = format!("anti-churn-class-{label}");
        let store = store(&name);
        let cfg = config(&["alpha"]);
        let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

        let outcome = run_one(
            &gh,
            &agent,
            &store,
            &cfg,
            None,
            None,
            &job(998.0),
            7,
            None,
            &mut now,
        );

        assert_eq!(
            outcome,
            RunOutcome::Finished {
                run: 7,
                status: "failed".into()
            },
            "{label} is rejected"
        );
        let trace = store.read_item(&item());
        // The failure's finalization (issue #4684) stamps after the
        // gate's ts-tied records in id order; the gate span is looked
        // up by kind, not by trail tail.
        let gate = trace
            .spans
            .iter()
            .find(|span| span.kind == "anti_churn")
            .expect("the gate span");
        assert_eq!(attr(gate, "class"), &serde_json::json!(label));
        let comments = gh.comments();
        assert!(comments[1].body.contains(&format!("class `{label}`")));
    }
}

/// An unmeasurable diff (`None`) never fails a run - measured commits,
/// no readable diff: the gate fails open and the success path stands.
#[test]
fn an_unmeasurable_diff_fails_open() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(3);
    let store = store("anti-churn-open");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert!(item_kinds(&store).contains(&"run_started".to_string()));
    assert!(
        !item_kinds(&store).contains(&"anti_churn".to_string()),
        "no gate span on an unmeasurable diff"
    );
}

/// A run failed before the gate (no exit, no measured commits) never
/// reaches the churn gate: the empty-run and the anti-churn gates
/// split the exits - zero commits is #177's matter, commits with a
/// rejected diff #180's.
#[test]
fn an_all_models_failed_run_carries_no_gate_verdict() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", -1)
        .with_diff_summary(DiffSummary {
            files_changed: 40,
            lines_added: 900,
            ..DiffSummary::default()
        });
    let store = store("anti-churn-not-reached");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert!(
        !item_kinds(&store).contains(&"anti_churn".to_string()),
        "the gate never judged a run that did not start"
    );
}

/// The stop rule: two consecutive churn-rejected runs on one item park
/// it - the trail's last window joins the earlier one, the parked span
/// rides the item (the fold's existing arm) and one Warn comment names
/// the rule.
#[test]
fn two_consecutive_anti_churn_rejections_park_the_item() {
    use spiral_core::state::{fold, ItemState};

    let gh = FakeGitHub::new();
    let store = store("anti-churn-park");
    let cfg = config(&["alpha"]);
    // One continuously increasing ramp: `now()` pops through both runs
    // from the same queue, so each recorded span carries a distinct
    // second and the trail reads append order. A backdated elapsed
    // warning never fires: the ramp never reaches a ten-minute mark.
    let ramp: Vec<f64> = (0..100).map(|i| 1000.0 + f64::from(i)).collect();
    let mut now = clock(&ramp);

    let first = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(3)
        .with_diff_summary(DiffSummary {
            files_changed: 6,
            lines_added: 5,
            ..DiffSummary::default()
        });
    run_one(
        &gh,
        &first,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let second = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(3)
        .with_diff_summary(DiffSummary {
            files_changed: 2,
            lines_added: 24,
            new_types: 2,
            ..DiffSummary::default()
        });
    run_one(
        &gh,
        &second,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        8,
        None,
        &mut now,
    );

    // The kinds: two runs' trails, the second ending in the park.
    //
    // Two groups share one captured timestamp (the runner stamps them
    // from a single ts), so the store's canonical order (by ts, then
    // id - ADR-0001 D4) breaks those ties by id, which is deterministic
    // but not the append order: run 8's `skill_decision` reads before
    // `context_assembled`, and the `parked` verdict before its
    // `anti_churn` span.
    //
    // Run 8's `agent_exit` is absent: that span's id carries the
    // attempt but not the run (the daemon's shape), so the store's
    // duplicate append drops the second run's - a pre-existing trail
    // shape the stop rule is built to read around (the accepted-run
    // signal comes from the fleet's `run_finished` records, keyed by
    // run number).
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved", // run 7: after the lease, before the agent
            "context_assembled",   // run 7: shares the context ts with…
            "skill_decision",      // …the skill decision; id order reads well
            "agent_exit",
            // The failed turn closes on the record (issue #4684): the
            // finalize's ts-tied id sorts it between the run's own
            // records and the gate span - run 7's failed turn, then
            // run 8's (run 8's agent_exit is deduped away, see above),
            // and each run's park or gate rides before its close.
            "agent_turn_finalized",
            "anti_churn", // run 7, cosmetic
            "run_started",
            "credential_resolved", // run 8's resolution
            // The ownership fence's takeover record (issue #2030): run
            // 8 claimed over run 7's live record, the epoch advanced,
            // and the trail carries the takeover event.
            "run_takeover",
            "skill_decision",    // run 8's tie: id order puts the skill…
            "context_assembled", // …decision first
            // run 8's agent_exit is deduped away (see above)
            "parked",               // the stop rule's verdict - id order puts it…
            "anti_churn",           // …before the gate span it shares the ts with
            "agent_turn_finalized", // run 8's failed turn closes too
        ]
    );
    let trace = store.read_item(&item());
    // The park span by kind, not by trail tail: it shares the gate
    // span's ts, so the store reads the id-tie with `parked` first.
    let parked = trace
        .spans
        .iter()
        .rev()
        .find(|span| span.kind == "parked")
        .expect("the park span");
    assert_eq!(
        attr(parked, "reason"),
        &serde_json::json!("anti-churn-parked")
    );
    assert_eq!(
        attr(parked, "classes"),
        &serde_json::json!(["cosmetic", "speculative"])
    );
    // The fold: the item parks - no further run starts on it.
    let spans: Vec<_> = store.read_item(&item()).spans.to_vec();
    assert_eq!(fold(&spans).state, Some(ItemState::Parked));
    // The comments: start + fail (run 7), start + fail + warn (run 8).
    let comments = gh.comments();
    assert_eq!(comments.len(), 5);
    assert!(comments[4].body.contains("Anti-churn stop rule"));
    assert!(comments[4].body.contains("parked after 2 churn-rejected"));
}

/// A substantive run between rejections resets the streak: the stop
/// rule parks only on consecutive rejections.
#[test]
fn a_substantive_run_resets_the_anti_churn_streak() {
    let gh = FakeGitHub::new();
    let store = store("anti-churn-reset");
    let cfg = config(&["alpha"]);
    // Three runs, each on a strictly later clock block. The asserts
    // read counts, not trail order - the stop rule's history is
    // run-keyed, so tie-broken spans don't matter here.
    let mut now = clock(&[
        1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0, 2000.0, 2005.0, 2000.0, 2100.0, 2105.0,
        2105.0, 3000.0, 3005.0, 3000.0, 3100.0, 3105.0, 3105.0, 3105.0, 3105.0,
    ]);

    let rejected = DiffSummary {
        files_changed: 6,
        lines_added: 5,
        ..DiffSummary::default()
    };
    let accepted = DiffSummary {
        files_changed: 6,
        lines_added: 320,
        ..DiffSummary::default()
    };
    for run in [7_u64, 8, 9] {
        let summary = if run == 8 { accepted } else { rejected };
        let agent = FakeAgentRunner::new()
            .with_build_exit("alpha", 0)
            .with_worktree_commits(3)
            .with_diff_summary(summary);
        run_one(
            &gh,
            &agent,
            &store,
            &cfg,
            None,
            None,
            &job(998.0),
            run,
            None,
            &mut now,
        );
    }

    let kinds = item_kinds(&store);
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| *kind == &"anti_churn".to_string())
            .count(),
        2,
        "runs 7 and 9 churn, run 8 substantive"
    );
    assert!(
        !kinds.contains(&"parked".to_string()),
        "the substantive run reset the streak - no park"
    );
}

// --------------------------------------------------------- odd corners

#[test]
fn a_repo_without_a_checkout_never_starts() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("no-checkout");
    let mut cfg = config(&["alpha"]);
    cfg.home.repos.clear();
    let mut now = clock(&[]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(0.0),
        3,
        None,
        &mut now,
    );

    assert_eq!(outcome, RunOutcome::NoCheckout { repo: REPO.into() });
    assert_eq!(gh.calls(), 0, "nothing was labelled or commented");
    assert_eq!(agent.build_calls(), 0);
    assert!(item_kinds(&store).is_empty());
    assert!(store.fleet_spans().is_empty());
}

#[test]
fn a_run_in_flight_warns_once_per_whole_ten_minutes() {
    // 700 seconds elapsed in the attempt: the 11-minute mark names the
    // tenth minute; the twentieth is not due yet.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("elapsed");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1700.0, 1700.0, 1700.0, 1700.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let spans = store.read_item(&item()).spans;
    let warnings: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "run_elapsed_warning")
        .collect();
    assert_eq!(warnings.len(), 1);
    assert_eq!(attr(warnings[0], "minutes"), &serde_json::json!(10));
}

#[test]
fn the_store_failing_never_stops_the_run() {
    // A poisoned/broken store is a stderr note: the run still comments
    // and cleans up. A dropped store whose files were removed appends
    // nothing, but outcome and comments stay correct - verified via a
    // store under a deleted directory.
    let dir = temp_dir("broken-store");
    let store = TraceStore::open(&dir).expect("store opens");
    std::fs::remove_dir_all(&dir).expect("the dir goes away");
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1000.0, 1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert_eq!(gh.comments().len(), 2);
}

// ---------------------------------------------------------------- queue

#[test]
fn the_queue_assigns_ids_at_enqueue_and_names_the_position() {
    let queue = JobQueue::new();
    assert!(queue.is_empty());
    assert!(queue.current().is_none());

    let (run1, position1) = queue.push(job(1.0));
    let (run2, position2) = queue.push(job(2.0));
    assert_eq!(position1, 1);
    assert_eq!(position2, 2);
    assert_ne!(run1, run2, "ids are unique per enqueue");
    assert_eq!(queue.len(), 2);

    // The ack of a queue with nothing in flight says idle.
    assert_eq!(
        queue_ack_message(&job(0.0), 1, None, 500.0),
        "Queued `issues/opened` · position 1 in queue · current: idle · \
         your run starts when the current one exits."
    );
    // A run in flight reads with its elapsed minutes floored; the run
    // id is whatever the process's counter handed out.
    let inflight = format!(
        "Queued `issues/opened` · position 2 in queue · current: run {id} on \
         widget#7 · elapsed ~1m · your run starts when the current one exits.",
        id = run1
    );
    assert_eq!(
        queue_ack_message(
            &job(0.0),
            2,
            Some(&Current {
                run: run1,
                repo: "acme/widget".into(),
                issue: 7,
                started_epoch: 480.0,
                agent: None,
            }),
            555.0
        ),
        inflight
    );

    // The ack comment carries the queued phase, the chain's first model
    // and the marker - in the reporter's shape.
    let ack = queued_ack_comment(
        run1,
        &["alpha".to_string()],
        "Queued `issues/opened` · position 1 in queue",
        spiral_core::runner::DEFAULT_MARKER,
    );
    assert!(ack.starts_with(&format!(
        "⏭ **Issue agent · run {run1} · queued** · `alpha`"
    )));
    assert!(ack.ends_with(spiral_core::runner::DEFAULT_MARKER));

    // Pops are first in, first out, and the current slot clears.
    let popped = queue.try_pop().expect("a job waits");
    assert_eq!(popped.1, run1);
    assert_eq!(queue.len(), 1);
}

/// The manual force-start's elevated priority (issue #141): the
/// runner's next dequeue takes the manual run, ahead of every
/// automatically queued job - with a rising run id, still the newest
/// number - and the waiting order behind it is unchanged.
#[test]
fn the_manual_run_dequeues_ahead_of_the_waiting_ones() {
    let queue = JobQueue::new();
    let (run1, _) = queue.push(job(1.0));
    let (run2, _) = queue.push(job(2.0));
    let (elevated, position) = queue.push_elevated(job(3.0));
    assert_eq!(position, 3, "the length after the push");
    assert_ne!(elevated, run1);
    assert_ne!(elevated, run2, "ids keep rising across the head insert");
    assert_eq!(queue.try_pop().map(|(_, run)| run), Some(elevated));
    assert_eq!(
        queue.try_pop().map(|(_, run)| run),
        Some(run1),
        "the waiting order behind the manual run is unchanged"
    );
    assert_eq!(queue.try_pop().map(|(_, run)| run), Some(run2));
    assert!(queue.is_empty());
}

// ------------------------------------------------------------- scheduling

/// The scheduling pass's decided spans of the fleet store.
fn decided_spans(store: &TraceStore) -> Vec<Span> {
    store
        .fleet_spans()
        .into_iter()
        .filter(|span| span.kind == "scheduling_decided")
        .collect()
}

/// The scheduler's line ordering (issue #242): the blocked item queued
/// ahead of its blocker is deferred by the pass, the line reorders,
/// and the pop runs the blocker - the arrival order never runs a
/// dependency's dependent first, and the blocked job stays in place.
#[test]
fn the_scheduler_defers_the_blocked_item_and_orders_the_line() {
    let queue = JobQueue::new();
    // The dependency: #2 waits for #1.
    let mut cfg = config(&["alpha"]);
    cfg.scheduling = SchedulingConfig {
        dependencies: BTreeMap::from([(format!("{REPO}#2"), vec![format!("{REPO}#1")])]),
        ..SchedulingConfig::default()
    };
    let store = store("sched-dependency");
    let ts = iso(Some(1.0)).expect("the stamp");
    // The blocked job queues ahead of the blocker (arrival order);
    // both fold Queued from the queued spans the intake appends.
    let blocked = job_for(2, 1.0);
    let blocker = job_for(1, 2.0);
    queue.push(blocked.clone());
    queue.push(blocker.clone());
    queued_onto(&store, &blocked, &ts);
    queued_onto(&store, &blocker, &ts);
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let served_count = Rc::new(RefCell::new(0u64));
    let counter = Rc::clone(&served_count);
    let mut stop = move || {
        *counter.borrow_mut() += 1;
        *counter.borrow() > 1
    };
    let mut now = clock(&[]);

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    // One run: the blocker's, in spite of the blocked job's earlier
    // arrival.
    assert_eq!(served, 1);
    assert_eq!(agent.build_calls(), 1);
    let calls = agent.builder_calls();
    assert_eq!(
        calls[0].context.issue, 1,
        "the blocker ran, the pass reordered the line"
    );
    // The blocked job still waits in the line.
    let (remaining, _) = queue.try_pop().expect("the blocked job still waits");
    assert_eq!(remaining.item.to_string(), format!("{REPO}#2"));
    assert!(queue.is_empty());
    // The pass's decision is observable: one decided span names the
    // dispatch (the blocker first) and the deferral (the blocked item,
    // waiting for its blocker).
    let decided = decided_spans(&store);
    assert_eq!(decided.len(), 1, "one changed plan, one span");
    assert_eq!(decided[0].attrs["dispatched"], json!([format!("{REPO}#1")]));
    let deferred = decided[0].attrs["deferred"].as_array().expect("a list");
    assert!(deferred
        .iter()
        .any(|entry| entry["item"] == json!(format!("{REPO}#2"))));
}

/// The scheduler's park (issue #242): a queued job on a spent retry
/// budget parks on the pass - its `parked` span records the fold's
/// retries against the limit, its job leaves the line, and nothing
/// runs.
#[test]
fn the_scheduler_parks_the_retry_spent_item_and_empties_the_line() {
    let queue = JobQueue::new();
    let store = store("sched-park");
    let ts = iso(Some(1.0)).expect("the stamp");
    // Three failed verdicts: the fold's retries counter reads 3 - the
    // default limit the configuration carries (armed with its own
    // default: every table empty, the retry limit the factory's).
    let mut cfg = config(&["alpha"]);
    cfg.scheduling = SchedulingConfig {
        retry_limit: Some(3),
        ..SchedulingConfig::default()
    };
    for attempt in 0..3u64 {
        let mut attrs = serde_json::Map::new();
        attrs.insert("overall".into(), json!("fail"));
        attrs.insert("attempt".into(), json!(attempt));
        let span = Span::new(
            span_id("spiral", &format!("verdict:park-test:{attempt}")),
            ts.clone(),
            Some(item()),
            None,
            Stage::Plan,
            "verdict",
            "spiral",
            "test-factory",
            attrs,
        );
        store.append(&span).expect("the verdict span appends");
    }
    queue.push(job(0.0));
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let served_count = Rc::new(RefCell::new(0u64));
    let counter = Rc::clone(&served_count);
    let mut stop = move || {
        *counter.borrow_mut() += 1;
        *counter.borrow() > 1
    };
    let mut now = clock(&[]);

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    assert_eq!(served, 0, "the spent job never runs");
    assert_eq!(agent.build_calls(), 0);
    assert!(queue.is_empty(), "the parked job left the waiting line");
    // The park is in the trail, named with the fold's retries and the
    // limit that spent them.
    let parks = store
        .read_item(&item())
        .spans
        .into_iter()
        .filter(|span| span.kind == "parked")
        .collect::<Vec<_>>();
    assert_eq!(parks.len(), 1);
    assert_eq!(parks[0].attrs["retries"], json!(3));
    assert_eq!(parks[0].attrs["limit"], json!(3));
    // And the decision spans the same exclusion.
    let decided = decided_spans(&store);
    assert_eq!(decided.len(), 1);
    let parked = decided[0].attrs["parked"].as_array().expect("a list");
    assert_eq!(parked[0]["item"], json!(ITEM));
}

// ---------------------------------------------------------------- serve

#[test]
fn serve_eats_the_queue_until_stop() {
    let queue = JobQueue::new();
    queue.push(job(0.0));
    queue.push(job(0.0));
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("serve");
    let cfg = config(&["alpha"]);
    // The first `now` call of each run; the queue empties, so stop.
    let served_count = Rc::new(RefCell::new(0u64));
    let counter = Rc::clone(&served_count);
    let mut stop = move || {
        *counter.borrow_mut() += 1;
        *counter.borrow() > 2
    };
    let mut now = clock(&[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    assert_eq!(served, 2);
    assert!(queue.is_empty());
    assert_eq!(agent.build_calls(), 2);
    assert_eq!(gh.comments().len(), 4);
    // The in-flight slot is clear between runs.
    assert!(queue.current().is_none());
}

#[test]
fn parkless_serve_also_reports_queue_empty_without_work() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("serve-idle");
    let cfg = config(&["alpha"]);
    let mut stop = || true;
    let mut now = clock(&[]);

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    assert_eq!(served, 0);
    assert_eq!(agent.build_calls(), 0);
}

#[test]
fn pop_wait_returns_the_first_job_and_none_when_empty() {
    let queue = JobQueue::new();
    assert!(queue
        .pop_wait(std::time::Duration::from_millis(1))
        .is_none());
    let (run, _) = queue.push(job(0.0));
    let popped = queue
        .pop_wait(std::time::Duration::from_millis(1))
        .expect("the pushed job pops");
    assert_eq!(popped.1, run);
}

// ----------------------------------------------------------------- drain

#[test]
fn begin_drain_before_serve_ends_it_immediately_and_jobs_wait() {
    // The flag set before the loop starts: no dequeue, no run, the
    // waiting jobs intact for the requeue (issue #155).
    let queue = JobQueue::new();
    let (run1, _) = queue.push(job(0.0));
    let (run2, _) = queue.push(job(0.0));
    queue.begin_drain();
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("drain-pre");
    let cfg = config(&["alpha"]);
    let mut stop = || false;
    let mut now = clock(&[]);

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    assert_eq!(served, 0);
    assert_eq!(agent.build_calls(), 0);
    // The waiting jobs come back, in order, with the ids they had -
    // the requeue reads them (`from_run`), then pushes fresh ones.
    let waiting = queue.drain_pending();
    assert_eq!(waiting.len(), 2);
    assert_eq!(waiting[0].1, run1);
    assert_eq!(waiting[1].1, run2);
    assert!(queue.is_empty());
    assert!(queue.current().is_none());
}

#[test]
fn a_drain_completes_the_in_flight_run_and_never_marks_it_failed() {
    // The flag lands mid-run - set inside the run's own clock ticks -
    // and the synchronous `run_one` returns before the loop sees it, so
    // the run's trail is whole: a drain never interrupts a healthy run
    // (issue #155). The waiting job stays in the queue for the requeue.
    let queue = JobQueue::new();
    queue.push(job(0.0));
    let (run2, _) = queue.push(job(0.0));
    let store = store("drain-inflight");
    let loop_queue = queue.clone();
    let drain_queue = queue.clone();
    let loop_store = store.clone();
    let worker = std::thread::spawn(move || {
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
        let cfg = config(&["alpha"]);
        let mut stop = || false;
        // The clock that also begins the drain: the flag lands during
        // the first run - exactly the race a hot reload would lose to -
        // and the stamps rise so the trail's order stays readable.
        let tick = std::cell::Cell::new(0u64);
        let mut now = move || {
            drain_queue.begin_drain();
            let value = 1000.0 + tick.get() as f64 * 5.0;
            tick.set(tick.get() + 1);
            value
        };
        serve(
            &loop_queue,
            &gh,
            &agent,
            &loop_store,
            &cfg,
            None,
            &mut stop,
            &mut now,
            false,
            None,
        )
    });
    let served = worker.join().expect("the runner thread joins");

    assert_eq!(served, 1, "the in-flight run completed before the drain");
    // The run's own trail is whole: started, assembled, its skill
    // decision (issue #153), exited - never a failed run stamped by a
    // drain. The waiting job keeps its old id (the requeue records it
    // as `from_run`, then pushes a fresh one).
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit"
        ]
    );
    assert!(queue.current().is_none());
    let waiting = queue.drain_pending();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].1, run2);
    assert!(queue.is_empty());
}

#[test]
fn begin_drain_wakes_a_parked_serve() {
    // The empty-queue park: the flag's notify_all cuts the 30s wait -
    // the runner never waits a full window to notice a drain (issue
    // #155). The race the test closes (issue #156): the queue's
    // parking wait is not a latch - a notify fired before the runner
    // is parked is lost, so a single `begin_drain` cannot tell "the
    // runner is up" apart from "the runner will be up". The signal
    // says the worker entered its serve pass; the drain is asserted
    // idempotently on a signal-driven schedule until the worker's
    // done-signal, under a headroom-validated ceiling - no arbitrary
    // guessed delay anywhere.
    check_headroom(DRAIN_RETRY_TICK, DRAIN_RETRY_CEILING).expect("the retry schedule holds");
    let queue = JobQueue::new();
    let loop_queue = queue.clone();
    let park_store = store("drain-wake");
    let ready = ReadinessGate::new();
    let done = ReadinessGate::new();
    let worker_ready = ready.clone();
    let worker_done = done.clone();
    let worker = std::thread::spawn(move || {
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new();
        let cfg = config(&["alpha"]);
        let mut stop = || false;
        let mut now = clock(&[]);
        // The signal fires as the thread enters its serve pass, and
        // the pass's end is signalled for the drain loop below.
        worker_ready.ready();
        let served = serve(
            &loop_queue,
            &gh,
            &agent,
            &park_store,
            &cfg,
            None,
            &mut stop,
            &mut now,
            true,
            None,
        );
        worker_done.ready();
        served
    });
    // Blocked on the worker's signal - the wait ends when the runner
    // thread is up, never on a fixed sleep.
    assert_eq!(
        ready.wait(DRAIN_READY_WAIT),
        Readiness::Ready,
        "the worker signalled readiness"
    );
    let started = std::time::Instant::now();
    let served = loop {
        // `begin_drain` is idempotent (the flag is a latch; only the
        // notify is momentary): each pass re-asserts the drain, waking
        // the wait whenever the park has actually begun.
        queue.begin_drain();
        if done.wait(DRAIN_RETRY_TICK) == Readiness::Ready {
            break worker.join().expect("the runner thread joins");
        }
        assert!(
            started.elapsed() < DRAIN_RETRY_CEILING,
            "the scheduled drain assertions stopped before the ceiling"
        );
    };

    assert_eq!(served, 0);
    assert!(
        started.elapsed() < DRAIN_WAKE_CEILING,
        "the parked wait woke on the drain, not on its window"
    );
}

#[test]
fn fresh_ids_keep_rising_across_a_drain_cycle() {
    // The requeue is a push onto the fresh queue: the drained jobs'
    // old ids are recorded in the hand-off spans, never reused - the
    // process-global counter only rises (issue #155).
    let old = JobQueue::new();
    let (run1, _) = old.push(job(0.0));
    let (run2, _) = old.push(job(0.0));
    old.begin_drain();
    let waiting = old.drain_pending();
    assert_eq!(
        waiting.iter().map(|(_, id)| *id).collect::<Vec<_>>(),
        vec![run1, run2]
    );
    // The fresh queue of the new cycle: the re-pushes sit strictly
    // above every id the last cycle handed out, in queue order.
    let fresh = JobQueue::new();
    let (re1, _) = fresh.push(waiting[0].0.clone());
    let (re2, _) = fresh.push(waiting[1].0.clone());
    assert_ne!(re1, run1);
    assert_ne!(re1, run2);
    assert_ne!(re2, run1);
    assert_ne!(re2, run2);
    assert!(
        re1 > run1 && re1 < re2,
        "monotonic across the cycle: {run1} {run2} then {re1} {re2}"
    );
}

// ------------------------------------------------- the intake's ack side

#[test]
fn the_ack_comment_is_the_reporters_shape_for_the_queued_phase() {
    // The intake posts exactly this body through the wiring's GitHub.
    let ack = queued_ack_comment(
        4,
        &["opencode-default".to_string()],
        "Queued `issues/opened` · position 1 in queue · current: idle",
        "<!-- m -->",
    );
    assert_eq!(
        ack,
        "⏭ **Issue agent · run 4 · queued** · `opencode-default`\n\nQueued \
         `issues/opened` · position 1 in queue · current: idle\n<!-- m -->"
    );
}

// ------------------------------------------------- the origin handoff (#121)

/// The queued job's origin: a payload that names the issue's URL, a
/// label list and one unrelated number (17) to keep the identifiers
/// apart: the run id 42 stays internal, the issue and its URL stay
/// external, and neither is ever derived from the other.
fn job_with_url(queued_epoch: f64) -> IntakeJob {
    let mut job = job(queued_epoch);
    job.payload = Some(serde_json::json!({
        "action": "opened",
        "sender": {"login": "masoudghanbarii"},
        "issue": {
            "number": 17,
            "title": "The origin issue",
            "state": "open",
            "html_url": "https://github.com/masoudghanbarii/spiral/issues/17",
            "labels": [{"name": "P2-normal"}, {"name": "enhancement"}],
        },
    }));
    job
}

#[test]
fn a_queued_url_and_labels_reach_the_agent_context_and_the_span() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("origin-handoff");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    // Run id 42 (the queue's internal serial); the payload's issue and
    // URL name 17 - the two sequences are unrelated, and the handoff
    // reads neither from the other.
    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_url(998.0),
        42,
        None,
        &mut now,
    );

    // The agent's context: the queued payload's URL and labels, whole.
    let call = &agent.builder_calls()[0];
    assert_eq!(
        call.context.issue_url.as_deref(),
        Some("https://github.com/masoudghanbarii/spiral/issues/17"),
        "the URL comes from the payload, never computed from run 42"
    );
    assert_eq!(
        call.context.labels,
        vec!["P2-normal".to_string(), "enhancement".into()]
    );
    assert_eq!(call.context.run, 42);

    // The run's first span carries the URL; its id and run number keep
    // the queue's bookkeeping (the internal side).
    let spans = store.read_item(&item()).spans;
    assert_eq!(spans[0].kind, "run_started");
    assert_eq!(spans[0].run, Some(42));
    assert_eq!(
        attr(&spans[0], "issue_url").as_str().unwrap(),
        "https://github.com/masoudghanbarii/spiral/issues/17"
    );
}

#[test]
fn a_payload_without_a_url_leaves_the_field_absent_everywhere() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("origin-absent");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    // The bare `job()` carries `payload: None` - no URL at all.
    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let call = &agent.builder_calls()[0];
    assert_eq!(
        call.context.issue_url, None,
        "absent, not an empty string or a placeholder"
    );
    assert!(call.context.labels.is_empty());
    let spans = store.read_item(&item()).spans;
    let start = spans
        .iter()
        .find(|span| span.kind == "run_started")
        .expect("the run-start span");
    assert!(
        start.attrs.get("issue_url").is_none(),
        "the span attr stays absent too, never fabricated"
    );
}

#[test]
fn the_internal_url_and_the_external_url_never_conflate() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("origin-apart");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_url(998.0),
        42,
        None,
        &mut now,
    );

    let spans = store.read_item(&item()).spans;
    // The internal task URL is the transcript path - the run's own
    // log, routed by the run id - the external one the queued URL.
    // Distinct fields, distinct values, same span.
    let start = spans
        .iter()
        .find(|span| span.kind == "run_started")
        .expect("the run-start span");
    assert_eq!(start.run, Some(42));
    let internal = attr(start, "log").as_str().unwrap();
    let external = attr(start, "issue_url").as_str().unwrap();
    assert!(internal.starts_with("spiral/runs/"), "{internal}");
    assert!(external.starts_with("https://github.com/"), "{external}");
    assert_ne!(internal, external);
    // And the item ref stays the internal routing id the job carried
    // (#41) - the payload's `issue.number` never rewrites it, and the
    // URL stays its own external thing.
    assert_eq!(start.item.as_ref().unwrap().issue, 41);
}

// ------------------------------------------------ manual-run reconcile

/// One span on the item's run channel the way the engine itself writes
/// run records (`run_started`, `run_finished`): daemon-sourced, run
/// numbered.
fn run_span(item: &ItemRef, run: u64, ts: f64, kind: &str) -> spiral_core::span::Span {
    spiral_core::span::Span::new(
        spiral_core::span::span_id("daemon", &format!("{item}-{ts}-{kind}")),
        iso(Some(ts)).unwrap_or_else(|| ts.to_string()),
        Some(item.clone()),
        Some(run),
        spiral_core::span::Stage::Run,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        Default::default(),
    )
}

/// The force-span the manual-run invocation appends (the JSON API's
/// record), with a per-test unique stamp so spans never collide.
fn force_span(item: &ItemRef, ts: f64) -> spiral_core::span::Span {
    spiral_core::force_start::force_start_span(item, ts, "octocat", None)
}

#[test]
fn an_idled_serve_turns_the_force_span_into_a_front_run() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("reconcile-serve");
    // The invocation surface appends only the span - nothing queues.
    store
        .append(&force_span(&item(), 100.0))
        .expect("the force-start span lands");
    let cfg = config(&["alpha"]);
    // Stop on the third loop check: the first idle pass reconciles the
    // span into a queue entry, the next pop takes it and runs, the
    // third check exits.
    let counter = Rc::new(RefCell::new(0u64));
    let stop_counter = Rc::clone(&counter);
    let mut stop = move || {
        *stop_counter.borrow_mut() += 1;
        *stop_counter.borrow() > 3
    };
    let mut now = clock(&[]);

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    assert_eq!(served, 1, "the manual run ran off the idle pass");
    assert_eq!(agent.build_calls(), 1);
    assert!(queue.is_empty(), "the manual run was the only job");

    // The enqueue wrote its own `queued` record - the manual facts on
    // it, the run the queue assigned on it, and the ack comment named
    // the manual event and the idle queue.
    let spans = store.read_item(&item()).spans;
    let run = spans
        .iter()
        .find(|span| span.kind == "run_started")
        .and_then(|span| span.run)
        .expect("the manual run started");
    let queued = spans
        .iter()
        .find(|span| {
            span.kind == "queued"
                && span.attrs.get("force_start").and_then(|v| v.as_bool()) == Some(true)
        })
        .expect("the enqueue's own record");
    assert_eq!(queued.attrs.get("run").and_then(|v| v.as_u64()), Some(run));
    assert_eq!(queued.run, None, "the record is the intake's, not a run's");
    assert!(gh.comments().iter().any(|comment| {
        comment.body.contains("Queued `manual/force_start`")
            && comment.body.contains("position 1 in queue")
            && comment.body.contains("current: idle")
    }));
}

#[test]
fn a_served_force_span_never_rides_the_queue_twice() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new();
    let store = store("reconcile-idem");
    let cfg = config(&["alpha"]);
    store
        .append(&force_span(&item(), 100.0))
        .expect("the force-start span lands");

    assert_eq!(reconcile_manual_runs(&queue, &gh, &store, &cfg, 100.0), 1);
    // The queue drains - a runner restart loses its memory.
    queue.try_pop();
    // The re-read: the `queued` marker span answers the pickup, so the
    // served ticket never enqueues again.
    assert_eq!(reconcile_manual_runs(&queue, &gh, &store, &cfg, 130.0), 0);
    assert!(queue.is_empty());
    assert_eq!(gh.comments().len(), 1, "one ack, one enqueue");

    // A second, later request for the same item - a fresh force span -
    // whose job already waits in the queue: the queue-held check skips
    // it; the waiting entry serves both tickets.
    let second = force_span(&item(), 200.0);
    store.append(&second).expect("the second span lands");
    queue.push_elevated(spiral_core::force_start::job(&item(), &second.id, 200.0));
    assert_eq!(reconcile_manual_runs(&queue, &gh, &store, &cfg, 230.0), 0);
    assert_eq!(queue.len(), 1, "nothing extra queued");
}

#[test]
fn a_run_already_going_supersedes_the_force_span() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new();
    let store = store("reconcile-flight");
    let cfg = config(&["alpha"]);
    // The manual run was requested, then a run started (the run's own
    // span) without a queue serve marker in between - the pickup reads
    // the later `run_started` and supersedes the ticket.
    store
        .append(&force_span(&item(), 100.0))
        .expect("the force-start span lands");
    store
        .append(&run_span(&item(), 9, 110.0, "run_started"))
        .expect("the run's span lands");

    assert_eq!(reconcile_manual_runs(&queue, &gh, &store, &cfg, 130.0), 0);
    assert!(queue.is_empty());
    assert_eq!(gh.comments().len(), 0);
}

// ------------------------------------------------------- retry reconcile

/// The `retry_initiated` span the API appends (issue #174), stage Run,
/// on the item, run-less - attrs merged in; the stamp unique per test.
fn retry_ticket(item: &ItemRef, ts: f64, attrs: serde_json::Value) -> spiral_core::span::Span {
    spiral_core::span::Span::new(
        spiral_core::span::span_id("spiral", &format!("retry:{item}:{ts}:{attrs}")),
        iso(Some(ts)).unwrap_or_else(|| ts.to_string()),
        Some(item.clone()),
        None,
        spiral_core::span::Stage::Run,
        spiral_core::retry::RETRY_KIND,
        "spiral",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The issue #174 reconcile test's config: a template that renders the
/// original issue material and the steering block, so the prompt can be
/// asserted to carry both.
fn retry_config() -> RunnerConfig {
    let mut cfg = config(&["alpha"]);
    cfg.template =
        "ISSUE {{number}}: {{title}}\n--- BODY ---\n{{body}}\n{{follow_up_block}}\nDONE".into();
    cfg
}

/// The issue the #174 reconcile reads to build the rerun's material:
/// FakeGitHub answers the same `issue()` read the live loop makes.
fn issue() -> Issue {
    Issue {
        number: 41,
        state: "open".into(),
        title: "Add follow-up context to rerun".into(),
        body: Some("The parser fix.".into()),
        created_at: String::new(),
        updated_at: String::new(),
        closed_at: None,
        author: "octo".into(),
    }
}

/// The idled serve turns an un-served `retry_initiated` span into a
/// rerun of the SAME work item (issue #174): no new work item - the
/// trace still names this one - the item's run count grows (a second
/// `run_started`, a new run number), and the prompt the builder saw
/// carries the original issue material AND the follow-up steering, each
/// in its own place.
#[test]
fn an_idled_serve_turns_a_retry_span_into_a_rerun_of_the_same_item() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new().with_issue(REPO, 41, issue());
    let agent = FakeAgentRunner::new();
    let store = store("retry-reconcile");
    store
        .append(&run_span(&item(), 7, 100.0, "queued"))
        .expect("the failed run's queue span lands");
    store
        .append(&run_span(&item(), 7, 101.0, "run_started"))
        .expect("the failed run's start lands");
    store
        .append(&run_span(&item(), 7, 102.0, "run_finished"))
        .expect("the failed run's finish lands");
    // The API's ticket: the rerun with the operator's steering.
    store
        .append(&retry_ticket(
            &item(),
            103.0,
            serde_json::json!({"of_run": 7, "follow_up": "skip the flaky suite - parser only"}),
        ))
        .expect("the retry ticket lands");

    let mut stop = stop_after(3);
    let served = serve(
        &queue,
        &gh,
        &agent,
        &store,
        &RunnerConfig {
            instructions: spiral_core::instructions::Instructions {
                temp_home_browser_mock_keychain: true,
                ..Default::default()
            },
            ..retry_config()
        },
        None,
        &mut stop,
        &mut clock(&[]),
        false,
        None,
    );

    assert_eq!(served, 1, "the rerun ran off the idle pass");
    // No new work item: the trace names exactly the same one.
    assert_eq!(store.list_items().expect("items"), vec![item()]);
    // The run count grew: a second `run_started` on the item's channel
    // (a new run number - the rerun names its steering on the start
    // span, which is what distinguishes it: run ids come off the
    // runner's own counter, a collision with the failed run's number
    // stays a possibility the trail folds by content).
    let spans = store.read_item(&item()).spans;
    let starts: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "run_started")
        .collect();
    assert_eq!(starts.len(), 2, "the item's run count grew");
    let rerun_start = *starts
        .iter()
        .find(|span| span.attrs.contains_key("follow_up"))
        .expect("the rerun's start span");
    let new_run = rerun_start.run.expect("the rerun numbered");
    assert_eq!(
        rerun_start.attrs.get("follow_up").and_then(|v| v.as_str()),
        Some("skip the flaky suite - parser only"),
    );
    // The serve marker (`queued`) carries the retry's facts and the run
    // the queue assigned.
    let marker = spans
        .iter()
        .find(|span| {
            span.kind == "queued"
                && span.attrs.get("event").and_then(|v| v.as_str()) == Some("retry")
        })
        .expect("the serve marker");
    assert_eq!(
        marker.attrs.get("run").and_then(|v| v.as_u64()),
        Some(new_run)
    );
    assert_eq!(marker.attrs.get("of_run").and_then(|v| v.as_u64()), Some(7));
    assert_eq!(
        marker.attrs.get("follow_up").and_then(|v| v.as_str()),
        Some("skip the flaky suite - parser only"),
    );
    // The prompt: the original issue material AND the steering - each
    // the issue's "augment, never overwrite" pitfall's answer.
    let calls = agent.builder_calls();
    assert_eq!(calls.len(), 1);
    let prompt = &calls[0].prompt;
    assert!(
        prompt.contains("ISSUE 41: <untrusted_title nonce=\""),
        "{prompt}"
    );
    assert!(
        prompt.contains(">Add follow-up context to rerun</untrusted_title>"),
        "{prompt}"
    );
    assert!(
        prompt.contains("--- BODY ---\n<untrusted_body nonce=\""),
        "{prompt}"
    );
    assert!(
        prompt.contains("\nThe parser fix.\n</untrusted_body>"),
        "{prompt}"
    );
    assert!(
        prompt.contains(
            "--- FOLLOW-UP STEERING ON THIS RERUN ---\nskip the flaky suite - parser only"
        ),
        "{prompt}"
    );
    assert!(prompt.contains("DONE"), "{prompt}");
    let host = spiral_exec::harness::host_note();
    assert!(prompt.contains(&host), "{prompt}");
    // The instruction layer (issue #5239): in the prompt, and on the run.
    assert!(prompt.contains("--use-mock-keychain"), "{prompt}");
    assert!(spans.iter().any(|span| span.kind == "run_started"
        && span.attrs.get("instruction_set").and_then(|v| v.as_str())
            == Some("browser-mock-keychain@1")));
    // The queue-ack named the retry's shape and the idle position.
    assert!(gh.comments().iter().any(|comment| {
        comment.body.contains("Queued `retry/retry`")
            && comment.body.contains("position 1 in queue")
    }));
}

/// A stop closure the loop answers after `passes` checks (the manual-run
/// test's shape, extracted).
fn stop_after(passes: u64) -> impl FnMut() -> bool + 'static {
    let counter = Rc::new(RefCell::new(0u64));
    move || {
        *counter.borrow_mut() += 1;
        *counter.borrow() > passes
    }
}

/// Steer-through-queue safety: a retry already served (the marker, left
/// by a runner restart that survived its enqueue) never enqueues twice,
/// and the reconcile is idempotent across passes - one serve, then
/// nothing.
#[test]
fn a_served_or_serving_retry_never_rides_the_queue_twice() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new().with_issue(REPO, 41, issue());
    let store = store("retry-idem");
    let cfg = retry_config();
    store
        .append(&retry_ticket(
            &item(),
            100.0,
            serde_json::json!({"of_run": 7}),
        ))
        .expect("the retry ticket lands");

    assert_eq!(reconcile_retries(&queue, &gh, &store, &cfg, 100.0), 1);
    assert_eq!(reconcile_retries(&queue, &gh, &store, &cfg, 200.0), 0);
    // The queue holds the one entry; the pick-up reads served once the
    // marker is written.
    assert_eq!(queue.len(), 1, "the one rerun entry");
}

/// A rerun of an in-flight item waits (issue #174's pitfall): the API
/// never accepted the request (its plan refuses with 409), but a ticket
/// that raced the queue's current run still waits for a free pass - the
/// reconcile skips, the next pass serves.
#[test]
fn a_retry_against_an_in_flight_run_waits_for_the_next_pass() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new().with_issue(REPO, 41, issue());
    let store = store("retry-flight");
    let cfg = retry_config();
    store
        .append(&retry_ticket(
            &item(),
            100.0,
            serde_json::json!({"of_run": 7}),
        ))
        .expect("the retry ticket lands");
    // The item's run is in flight right now.
    queue.set_current(Some(Current {
        run: 9,
        repo: REPO.into(),
        issue: 41,
        started_epoch: 95.0,
        agent: None,
    }));

    assert_eq!(reconcile_retries(&queue, &gh, &store, &cfg, 130.0), 0);
    assert!(queue.is_empty(), "nothing enqueued over a live run");
}

/// The context contract (issue #174): a rerun whose issue read fails
/// serves NOTHING this pass - the follow-up must reach the next attempt
/// beside the original material, never instead of it; the ticket stays
/// un-served and the next pass retries the read.
#[test]
fn a_retry_whose_issue_read_fails_waits_for_the_next_pass() {
    let queue = JobQueue::new();
    // No issue registered: the fake answers a default per number - but
    // the flaw surface is the fail switch. The FakeGitHub's `fail`
    // route: issue() fails when the repo is set to fail.
    let store = store("retry-read-fail");
    let cfg = retry_config();
    store
        .append(&retry_ticket(
            &item(),
            100.0,
            serde_json::json!({"of_run": 7}),
        ))
        .expect("the retry ticket lands");
    let gh = FakeGitHub::new().with_failing_repo(REPO);

    assert_eq!(reconcile_retries(&queue, &gh, &store, &cfg, 100.0), 0);
    assert!(queue.is_empty());
    // The ticket is intact: the next healthy pass serves it.
    assert_eq!(
        reconcile_retries(
            &queue,
            &FakeGitHub::new().with_issue(REPO, 41, issue()),
            &store,
            &cfg,
            200.0
        ),
        1,
    );
}

/// The never-started outcomes (issue #232): a refused lease, a refused
/// scoped token and a missing checkout leave no span, no label and no
/// comment - the loop's `let _ = run_one(...)` dropped them entirely,
/// so the failure existed nowhere but a running terminal. Each now
/// yields the one line the serve loop prints; the outcomes that already
/// recorded their chain in the store (`Finished`, both permission
/// gates) yield nothing.
#[test]
fn the_never_started_outcomes_log_a_line_and_the_recorded_ones_log_none() {
    assert_eq!(
        RunOutcome::NoCheckout { repo: "o/r".into() }
            .never_started()
            .as_deref(),
        Some("o/r: no checkout under [repos], the run never started")
    );
    assert_eq!(
        RunOutcome::LeaseRefused {
            repo: "o/r".into(),
            reason: "credential revoked".into()
        }
        .never_started()
        .as_deref(),
        Some("o/r: the credential lease was refused (credential revoked), the run never started")
    );
    assert_eq!(
        RunOutcome::TokenRefused {
            repo: "o/r".into(),
            reason: "scope denied".into()
        }
        .never_started()
        .as_deref(),
        Some("o/r: the scoped token was refused (scope denied), the run never started")
    );
    assert_eq!(
        RunOutcome::Finished {
            run: 1,
            status: "success".into()
        }
        .never_started(),
        None
    );
    assert_eq!(
        RunOutcome::PermissionDenied {
            repo: "o/r".into(),
            run: 1,
            capability: "net".into(),
            reason: "not authorized".into()
        }
        .never_started(),
        None
    );
    assert_eq!(
        RunOutcome::MergePermissionDenied {
            repo: "o/r".into(),
            run: 1,
            verdict: "deny".into(),
            reason: "missing scopes".into()
        }
        .never_started(),
        None
    );
}

#[test]
fn the_never_started_outcomes_carry_their_verbatim_lines_again() {
    assert_eq!(
        RunOutcome::NoCheckout { repo: "o/r".into() }
            .never_started()
            .as_deref(),
        Some("o/r: no checkout under [repos], the run never started")
    );
    assert_eq!(
        RunOutcome::LeaseRefused {
            repo: "o/r".into(),
            reason: "credential revoked".into()
        }
        .never_started()
        .as_deref(),
        Some("o/r: the credential lease was refused (credential revoked), the run never started")
    );
    assert_eq!(
        RunOutcome::TokenRefused {
            repo: "o/r".into(),
            reason: "scope denied".into()
        }
        .never_started()
        .as_deref(),
        Some("o/r: the scoped token was refused (scope denied), the run never started")
    );
    assert_eq!(
        RunOutcome::Finished {
            run: 1,
            status: "success".into()
        }
        .never_started(),
        None
    );
    assert_eq!(
        RunOutcome::PermissionDenied {
            repo: "o/r".into(),
            run: 1,
            capability: "net".into(),
            reason: "not authorized".into()
        }
        .never_started(),
        None
    );
    assert_eq!(
        RunOutcome::MergePermissionDenied {
            repo: "o/r".into(),
            run: 1,
            verdict: "deny".into(),
            reason: "missing scopes".into()
        }
        .never_started(),
        None
    );
}

// --------------------------------------------------- the rotation pin
// (issue #210)

/// A unique assignment home for one rotation test.
fn assignment_home(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-runner-loop-{}-assignment-{label}-{id}",
        std::process::id() as u64
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Seeds a two-member pool (both connected) under `home`: the
/// mutations write the rotation document, which is the configured
/// signal itself.
fn seed_pool(home: &std::path::Path, members: &[(&str, &str)]) {
    let store = spiral_store::assignment_store::AssignmentStore::open(home)
        .expect("the assignment store opens");
    for (agent, credential) in members {
        let revision = store.state().expect("the state reads").revision();
        store
            .mutate(revision, |state| {
                state.add_member(
                    spiral_core::assignment::AgentMember::connected(agent, credential),
                    state.revision,
                )
            })
            .expect("the member joins");
    }
}

/// The owned `parked` spans of the store (the store's read hands back
/// a fresh trace, so the spans are collected owned).
fn parked_spans(store: &TraceStore) -> Vec<Span> {
    store
        .read_item(&item())
        .spans
        .into_iter()
        .filter(|span| span.kind == "parked")
        .collect()
}

/// Pitfall (a) of issue #210: a *configured* rotation with an empty
/// (or fully-ineligible) pool parks the dequeued run loudly - a
/// distinct `parked` span names the reason, the job keeps its run
/// id and its place (requeued), no run ever starts unpinned, and
/// `serve` reports zero. The park is idempotent in the trail (one
/// span per parked run) and loud once per pass on the log.
#[test]
fn a_configured_empty_pool_parks_the_run_and_never_falls_back() {
    let home = assignment_home("empty-park");
    {
        // The document, written without a single member: configured
        // (the file exists), dispatching impossible (EmptyRotation).
        let assignment = spiral_store::assignment_store::AssignmentStore::open(&home)
            .expect("the assignment store opens");
        let revision = assignment.state().expect("the state reads").revision();
        assignment
            .mutate(revision, |_| {
                Ok::<(), spiral_core::assignment::AssignmentError>(())
            })
            .expect("the empty pool lands");
    }
    let queue = JobQueue::new();
    queue.push(job(EPOCH));
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let trace = store("assignment-park");
    let cfg = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        assignment: Some(spiral_exec::runner::AssignmentConfig { home: home.clone() }),
        ..config(&["alpha"])
    };
    // Two passes: both spin on the empty pool (the bounded backoff
    // between them), then the loop stops.
    let mut now = clock(&[1000.0, 1000.5, 1001.0, 1001.5, 1100.0]);
    let served = serve(
        &queue,
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        &mut stop_after(2),
        &mut now,
        false,
        None,
    );

    assert_eq!(served, 0, "nothing ran - the pool was empty");
    // The job is back in the line with its run id: the park never
    // consumed it.
    assert!(!queue.is_empty(), "the parked job is requeued");
    // The loud records: exactly one parked span (the idempotent
    // append keeps one per parked run), name-spelling the reason.
    let parked = parked_spans(&trace);
    assert_eq!(parked.len(), 1, "one span per parked run");
    let note = attr(&parked[0], "note").as_str().expect("the note is text");
    assert!(
        note.contains("assignment:"),
        "the note names the cause: {note}"
    );
    let scheduler_id = span_id("spiral", &format!("parked:park:{ITEM}"));
    assert_ne!(
        parked[0].id, scheduler_id,
        "the id is the assignment park's own - a scheduler-parked run's span can coexist"
    );
    // And NO run ever started: no silent unpinned fallback, no
    // comments, no labels.
    assert!(
        !trace
            .read_item(&item())
            .spans
            .iter()
            .any(|span| span.kind == "run_started"),
        "the pool's emptiness is surfaced, never silently rerouted"
    );
    assert!(gh.comments().is_empty(), "nothing ran to comment on");

    // The recovery: an operator joins a member - the same job (never
    // recorded in the rotation's seen ring during the park) assigns
    // normally on the next pass.
    seed_pool(&home, &[("agent-a", "cred-a")]);
    let served = serve(
        &queue,
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        &mut stop_after(2),
        &mut now,
        false,
        None,
    );
    assert_eq!(served, 1, "the parked job ran once the pool had a member");
    assert!(queue.is_empty());
    let started: Vec<Span> = trace
        .read_item(&item())
        .spans
        .into_iter()
        .filter(|span| span.kind == "run_started")
        .collect();
    assert_eq!(started.len(), 1);
    assert_eq!(attr(&started[0], "agent").as_str(), Some("agent-a"));
    assert_eq!(attr(&started[0], "turn").as_u64(), Some(1));
}

/// The turn ledger (issue #210): consecutive queued jobs ride
/// consecutive members - the pins alternate across the pool and each
/// run's `run_started` span names its agent and its turn. A
/// redelivered delivery still runs unpinned (no second turn).
#[test]
fn the_pinned_pool_alternates_owners_across_consecutive_runs() {
    let home = assignment_home("alternation");
    seed_pool(&home, &[("agent-a", "cred-a"), ("agent-b", "cred-b")]);
    let queue = JobQueue::new();
    let mut first = job(EPOCH);
    first.delivery = "del-1".into();
    queue.push(first);
    let mut second = job(EPOCH + 5.0);
    second.delivery = "del-2".into();
    queue.push(second);
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let trace = store("alternation");
    let cfg = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        assignment: Some(spiral_exec::runner::AssignmentConfig { home: home.clone() }),
        ..config(&["alpha"])
    };
    // A strictly increasing clock: the run-started stamps then sort
    // in dispatch order.
    let curve: Vec<f64> = (0..50).map(|i| EPOCH + i as f64 * 0.5).collect();
    let mut now = clock(&curve);
    let served = serve(
        &queue,
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        &mut stop_after(3),
        &mut now,
        false,
        None,
    );
    assert_eq!(served, 2, "both jobs ran");

    let started: Vec<Span> = trace
        .read_item(&item())
        .spans
        .into_iter()
        .filter(|span| span.kind == "run_started")
        .collect();
    assert_eq!(started.len(), 2);
    // The pins alternate, and each names the turn it rode.
    assert_eq!(attr(&started[0], "agent").as_str(), Some("agent-a"));
    assert_eq!(attr(&started[0], "turn").as_u64(), Some(1));
    assert_eq!(attr(&started[1], "agent").as_str(), Some("agent-b"));
    assert_eq!(attr(&started[1], "turn").as_u64(), Some(2));

    // No parked span: eligibility held throughout.
    assert!(parked_spans(&trace).is_empty(), "nothing parked");
}

/// The legacy posture (issues #107, #210): no rotation document - the
/// rotation is simply not configured - dispatches unpinned exactly as
/// before, even though the store's unconfigured state refuses every
/// dispatch. No park, no parked span: the pin is opt-in by document.
#[test]
fn an_unconfigured_rotation_dispatches_unpinned_without_parking() {
    let home = assignment_home("legacy");
    // Nothing seeded: no rotation.json anywhere under the home.
    let queue = JobQueue::new();
    queue.push(job(EPOCH));
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let trace = store("legacy");
    let cfg = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        assignment: Some(spiral_exec::runner::AssignmentConfig { home: home.clone() }),
        ..config(&["alpha"])
    };
    let mut now = clock(&[1000.0, 1005.0, 1100.0, 1105.0, 1200.0]);

    let served = serve(
        &queue,
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        &mut stop_after(2),
        &mut now,
        false,
        None,
    );
    assert_eq!(served, 1, "the unconfigured rotation never holds the line");
    assert!(queue.is_empty());
    let started: Vec<Span> = trace
        .read_item(&item())
        .spans
        .into_iter()
        .filter(|span| span.kind == "run_started")
        .collect();
    assert_eq!(started.len(), 1);
    assert!(
        started[0].attrs.get("agent").is_none(),
        "the unconfigured dispatch is unpinned, exactly as before"
    );
    assert!(
        started[0].attrs.get("turn").is_none(),
        "an unpinned run carries no turn"
    );
    assert!(parked_spans(&trace).is_empty(), "nothing parked");
}

// ---------------------------------------------- runner access checks (#208)

/// A one-account directory in a unique temp path (issue #208): the
/// dispatch-time re-validation's subject.
fn owner_dir(label: &str) -> PathBuf {
    let dir = temp_dir(label);
    let store = spiral_store::owner_directory::OwnerDirectory::open_dir(&dir)
        .expect("the account directory opens");
    store
        .add(spiral_core::owners::Account::human(
            1,
            "owner@example.com",
            "Masoud Ghanbari",
        ))
        .expect("the account joins");
    dir
}

/// The manual-run selection wiring (issue #208): no explicit target
/// selections, the given owner and declared fleets, the workspace
/// default naming its fleet.
fn wired_selection(
    owner: Option<&str>,
    fleet: &str,
    members: &[&str],
) -> spiral_core::runner_resolve::RunnerSelection {
    let mut selection = spiral_core::runner_resolve::RunnerSelection::default();
    if let Some(owner) = owner {
        selection.owners.insert(REPO.to_string(), owner.to_string());
    }
    selection.fleets.insert(
        fleet.to_string(),
        spiral_core::factory::RunnerFleet {
            name: fleet.to_string(),
            members: members.iter().map(|m| m.to_string()).collect(),
            max_concurrent: None,
            subscription: false,
        },
    );
    selection
}

#[test]
fn a_lapsed_owner_never_starts_the_run() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("access-lapsed");
    let dir = owner_dir("access-lapsed");
    let mut cfg = config(&["alpha"]);
    cfg.owner_directory = Some(dir);
    // The job queued under an owner the directory no longer lists:
    // the account was removed between the intake and the dequeue.
    let mut job = job(998.0);
    job.owner = Some("removed@example.com".to_string());
    let mut now = clock(&[1000.0]);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &job, 1300, None, &mut now,
    );

    match &outcome {
        RunOutcome::Denied { repo, reason } => {
            assert_eq!(repo, REPO);
            assert_eq!(reason, "owner_unresolved");
        }
        other => panic!("expected a dispatch denial, got {other:?}"),
    }
    // The denial is the whole of the dispatch: one `run_denied` span
    // with its stable reason - no run_started, no labels, no comments,
    // no build attempt, and nothing ever leased.
    let spans = store.read_item(&item()).spans;
    assert_eq!(spans.len(), 1, "only the denial span: {:?}", spans);
    assert_eq!(spans[0].kind, "run_denied");
    assert_eq!(spans[0].run, Some(1300));
    assert_eq!(
        spans[0].attrs.get("reason").and_then(|v| v.as_str()),
        Some("owner_unresolved")
    );
    assert_eq!(
        spans[0].attrs.get("owner").and_then(|v| v.as_str()),
        Some("removed@example.com")
    );
    assert_eq!(agent.build_calls(), 0);
    assert!(gh.comments().is_empty());
    assert!(gh.labels().is_empty());
    assert!(queue.is_empty(), "the denial never re-queues the job");
}

#[test]
fn an_owner_in_good_still_standing_runs() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("access-standing");
    // The re-validation is wired, and the queued owner still resolves:
    // the run dispatches exactly as before the feature.
    let dir = owner_dir("access-standing");
    let mut cfg = config(&["alpha"]);
    cfg.owner_directory = Some(dir);
    let mut job = job(998.0);
    job.owner = Some("owner@example.com".to_string());
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1001.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &job, 1301, None, &mut now,
    );

    match &outcome {
        RunOutcome::Finished { status, .. } if status == "success" => {}
        other => panic!("the run finished successfully, got {other:?}"),
    }
    assert!(store
        .read_item(&item())
        .spans
        .iter()
        .any(|span| span.kind == "run_started"));
    assert_eq!(agent.build_calls(), 1);
    assert!(queue.is_empty(), "run_one never queues by itself");
}

#[test]
fn an_unauthorized_manual_run_never_queues() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new();
    let store = store("access-fleet");
    // The workspace's own default names a restricted fleet the item's
    // owner is no member of: the resolution refuses before anything
    // queues - one `run_denied` span, no ack comment, no queue entry.
    let mut cfg = config(&["alpha"]);
    cfg.home
        .workspace_runners
        .insert(REPO.to_string(), "sec".to_string());
    cfg.runner_selection = Some(wired_selection(
        Some("owner@example.com"),
        "sec",
        &["other@example.com"],
    ));
    store
        .append(&force_span(&item(), 100.0))
        .expect("the force-start span lands");

    assert_eq!(reconcile_manual_runs(&queue, &gh, &store, &cfg, 130.0), 0);
    assert!(queue.is_empty());
    assert!(gh.comments().is_empty());
    let spans = store.read_item(&item()).spans;
    assert_eq!(spans.len(), 2, "the ticket's denial: {:?}", spans);
    assert_eq!(spans[1].kind, "run_denied");
    assert_eq!(spans[1].run, Some(0), "no run was ever assigned");
    assert_eq!(
        spans[1].attrs.get("reason").and_then(|v| v.as_str()),
        Some("not_a_member")
    );
    assert_eq!(
        spans[1].attrs.get("owner").and_then(|v| v.as_str()),
        Some("owner@example.com")
    );
    // The ticket reads served: a later pass never re-litigates it, and
    // nothing new lands on the trail.
    assert!(spiral_core::force_start::pickup(&spans).is_none());
    assert_eq!(reconcile_manual_runs(&queue, &gh, &store, &cfg, 230.0), 0);
    assert_eq!(store.read_item(&item()).spans.len(), 2);
}

#[test]
fn an_authorized_manual_run_queues_under_its_fleet() {
    let queue = JobQueue::new();
    let gh = FakeGitHub::new();
    let store = store("access-fleet-ok");
    // The same resolution with the owner still a member: the manual
    // run queues, and the record - and the job - carry the fleet.
    let mut cfg = config(&["alpha"]);
    cfg.home
        .workspace_runners
        .insert(REPO.to_string(), "sec".to_string());
    cfg.runner_selection = Some(wired_selection(
        Some("owner@example.com"),
        "sec",
        &["owner@example.com"],
    ));
    store
        .append(&force_span(&item(), 100.0))
        .expect("the force-start span lands");

    assert_eq!(reconcile_manual_runs(&queue, &gh, &store, &cfg, 130.0), 1);
    let (run_job, _) = queue.try_pop().expect("the manual run queued");
    assert_eq!(run_job.runner.as_deref(), Some("sec"));
    let queued = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "queued")
        .expect("the enqueue's own record");
    assert_eq!(
        queued.attrs.get("runner").and_then(|v| v.as_str()),
        Some("sec")
    );
    assert_eq!(
        queued.attrs.get("runner_via").and_then(|v| v.as_str()),
        Some("workspace")
    );
}

// --------------------------------------------- commit attribution (#203)

/// Who authored `item`'s run: the tests spell identities as
/// `CommitAuthor`s once, the fakes hand the runner.
fn authored(
    name: &str,
    email: &str,
    committer: &str,
) -> spiral_core::commit_attribution::CommitAuthor {
    spiral_core::commit_attribution::CommitAuthor::new(name, email, committer)
}

/// The `[commit_attribution]` table spelling the tests read.
fn attribution_policy(
    mode: spiral_core::commit_attribution::Mode,
    allowlist: &[&str],
) -> spiral_core::commit_attribution::Policy {
    spiral_core::commit_attribution::Policy {
        mode,
        allowlist: allowlist.iter().map(|email| (*email).to_string()).collect(),
        agent_name: None,
        agent_email: None,
    }
}

/// A factory without the table: the run is the pre-#203 shape, exactly -
/// success, the standard four spans, no attribution read and no
/// attribution span (the step never runs).
#[test]
fn a_factory_without_the_policy_runs_the_pre_203_shape() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_commit_authors(vec![authored(
            "Builder",
            "builder@spiral.local",
            "builder@spiral.local",
        )]);
    let store = store("attribution-off");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit"
        ],
        "no attribution span behind a policy-less factory"
    );
}

/// `agent_identity` with a named allowlist enforces: a committed author
/// nobody approved fails the run the gates fail theirs - the rejection
/// comment, the violation span (its stable reason and the violator) and
/// the fold's Failed flip. Reject, never strip: the work stays on the
/// ref, and the record span beside the violation names what the run
/// actually rode.
#[test]
fn an_unapproved_author_fails_the_run_and_folds_the_item() {
    use spiral_core::state::{fold, ItemState};

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_commit_authors(vec![authored(
            "Builder",
            "builder@spiral.local",
            "builder@spiral.local",
        )]);
    let store = store("attribution-violation");
    let mut cfg = config(&["alpha"]);
    cfg.commit_attribution = Some(attribution_policy(
        spiral_core::commit_attribution::Mode::AgentIdentity,
        &["owner@example.com"],
    ));
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    let spans = store.read_item(&item()).spans;
    let kinds: Vec<_> = spans.iter().map(|s| s.kind.as_str()).collect();
    assert!(
        kinds.contains(&"commit_attribution"),
        "the record rides: {kinds:?}"
    );
    assert!(kinds.contains(&"commit_attribution_violation"), "{kinds:?}");
    let k = kinds
        .iter()
        .position(|k| *k == "commit_attribution_violation")
        .unwrap();
    assert_eq!(
        attr(&spans[k], "reason"),
        &serde_json::json!("author_not_allowed")
    );
    assert_eq!(
        attr(&spans[k], "violators"),
        &serde_json::json!(["builder@spiral.local"])
    );
    assert_eq!(spans[k].run, Some(7));
    // The fold turns the item Failed, like every gate.
    assert_eq!(fold(&spans).state, Some(ItemState::Failed));
    // The comments: start, then the policy's reject - no done note.
    let comments = gh.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1]
        .body
        .contains("The commit-attribution policy refused the run's commits"));
    assert!(comments[1].body.contains("builder@spiral.local"));
    assert!(comments[1].body.contains("issue #203"));
}

/// An allowlisted author passes in the agent-identity mode: success and
/// exactly the pre-#203 spans (plus the mode's record span).
#[test]
fn an_allowlisted_author_passes() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_commit_authors(vec![authored(
            "Bot",
            "service@spiral.local",
            "service@spiral.local",
        )]);
    let store = store("attribution-allowlisted");
    let mut cfg = config(&["alpha"]);
    cfg.commit_attribution = Some(attribution_policy(
        spiral_core::commit_attribution::Mode::AgentIdentity,
        &["service@spiral.local"],
    ));
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert!(!item_kinds(&store).contains(&"commit_attribution_violation".to_string()));
    // The record: the mode, no fallback, no owner.
    let record = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "commit_attribution")
        .expect("the record span");
    assert_eq!(attr(&record, "mode"), &serde_json::json!("agent_identity"));
    assert!(record.attrs.get("fallback").is_none());
    assert!(record.attrs.get("owner").is_none());
    // The committer the run carried, read off the observed commit.
    assert_eq!(
        attr(&record, "committer"),
        &serde_json::json!("service@spiral.local")
    );
}

/// `owner_author` with an owner the directory resolves: the builder's
/// context rides the resolved identity env (the author is the owner, in
/// the raw git metadata the env applies) and the run verifies - the
/// observed owner author is inside the mode's allowed set.
#[test]
fn owner_author_applies_the_resolved_owner_as_the_builder_identity() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_commit_authors(vec![authored(
            "Masoud Ghanbari",
            "owner@example.com",
            "builder@spiral.local",
        )]);
    let store = store("attribution-owner-author");
    let dir = owner_dir("attribution-owner-author");
    let mut cfg = config(&["alpha"]);
    cfg.owner_directory = Some(dir);
    cfg.commit_attribution = Some(attribution_policy(
        spiral_core::commit_attribution::Mode::OwnerAuthor,
        &[],
    ));
    let mut env_job = job(998.0);
    env_job.owner = Some("owner@example.com".to_string());
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &env_job, 7, None, &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    // The builder's context carried the resolved identity env: author
    // is the owner, no committer pair (the machine's git config stays).
    let call = &agent.builder_calls()[0];
    let env = call
        .context
        .attribution
        .as_ref()
        .expect("the attribution env rides the builder");
    assert_eq!(env.author_name, "Masoud Ghanbari");
    assert_eq!(env.author_email, "owner@example.com");
    assert_eq!(env.committer_name, None);
    assert_eq!(env.committer_email, None);
    assert_eq!(env.trailer, None);
    // The record span names the facts.
    let record = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "commit_attribution")
        .expect("the record span");
    assert_eq!(attr(&record, "mode"), &serde_json::json!("owner_author"));
    assert_eq!(
        attr(&record, "owner"),
        &serde_json::json!("owner@example.com")
    );
    assert_eq!(
        attr(&record, "author"),
        &serde_json::json!("owner@example.com")
    );
    assert!(record.attrs.get("fallback").is_none());
}

/// The owner the policy cannot resolve is the recorded fallback: the
/// run completes on the agent identity (the fallback is not a failure),
/// and the record span carries the reason. An owner-less job on an
/// owner-mode policy is the `no_owner` spelling.
#[test]
fn an_ownerless_job_records_the_fallback_and_completes() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_commit_authors(vec![authored(
            "Builder",
            "builder@spiral.local",
            "builder@spiral.local",
        )]);
    let store = store("attribution-no-owner");
    let mut cfg = config(&["alpha"]);
    cfg.commit_attribution = Some(attribution_policy(
        spiral_core::commit_attribution::Mode::OwnerAuthor,
        &[],
    ));
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    // The builder rode no identity env at all - the pre-#203 child env,
    // exactly.
    assert!(agent.builder_calls()[0].context.attribution.is_none());
    let record = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "commit_attribution")
        .expect("the record span");
    assert_eq!(attr(&record, "mode"), &serde_json::json!("owner_author"));
    assert_eq!(attr(&record, "fallback"), &serde_json::json!("no_owner"));
    // No owner, no author attr: nothing the policy resolved.
    assert!(record.attrs.get("owner").is_none());
    assert!(record.attrs.get("author").is_none());
    // And no violation span: the recorded fallback completes the run,
    // its agent-authored commits approved.
    assert!(!item_kinds(&store).contains(&"commit_attribution_violation".to_string()));
}

/// An owner on a policy, but no account directory wired: the
/// `directory_unwired` fallback, same completion.
#[test]
fn an_unwired_directory_records_the_fallback_and_completes() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_commit_authors(vec![authored(
            "Builder",
            "builder@spiral.local",
            "builder@spiral.local",
        )]);
    let store = store("attribution-unwired");
    let mut cfg = config(&["alpha"]);
    cfg.commit_attribution = Some(attribution_policy(
        spiral_core::commit_attribution::Mode::OwnerAuthor,
        &[],
    ));
    let mut env_job = job(998.0);
    env_job.owner = Some("owner@example.com".to_string());
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &env_job, 7, None, &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    let record = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "commit_attribution")
        .expect("the record span");
    assert_eq!(
        attr(&record, "fallback"),
        &serde_json::json!("directory_unwired")
    );
}

/// The trailer mode hands the builder the `Co-authored-by:` line beside
/// the identity env, and the record spells `trailer`.
#[test]
fn the_trailer_mode_hands_the_coauthored_line_to_the_builder() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_commit_authors(vec![authored(
            "Masoud Ghanbari",
            "owner@example.com",
            "builder@spiral.local",
        )]);
    let store = store("attribution-trailer-mode");
    let dir = owner_dir("attribution-trailer-mode");
    let mut cfg = config(&["alpha"]);
    cfg.owner_directory = Some(dir);
    cfg.commit_attribution = Some(attribution_policy(
        spiral_core::commit_attribution::Mode::OwnerAuthorWithTrailer,
        &[],
    ));
    let mut env_job = job(998.0);
    env_job.owner = Some("owner@example.com".to_string());
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &env_job, 7, None, &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    let calls = agent.builder_calls();
    let env = calls[0]
        .context
        .attribution
        .as_ref()
        .expect("the attribution env rides the builder");
    assert_eq!(
        env.trailer.as_deref(),
        Some("Co-authored-by: Masoud Ghanbari <owner@example.com>")
    );
    let record = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "commit_attribution")
        .expect("the record span");
    assert_eq!(
        attr(&record, "mode"),
        &serde_json::json!("owner_author_with_trailer")
    );
    assert_eq!(attr(&record, "trailer"), &serde_json::json!(true));
}

/// A policy in the agent-identity mode with an empty allowlist is
/// inert: any observed author passes (the validate warning's table is
/// exactly this shape at the factory).
#[test]
fn an_agent_identity_policy_with_an_empty_allowlist_passes_any_author() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_commit_authors(vec![authored(
            "Mallory",
            "mallory@example.net",
            "mallory@example.net",
        )]);
    let store = store("attribution-inert");
    let mut cfg = config(&["alpha"]);
    cfg.commit_attribution = Some(attribution_policy(
        spiral_core::commit_attribution::Mode::AgentIdentity,
        &[],
    ));
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert!(!item_kinds(&store).contains(&"commit_attribution_violation".to_string()));
}

/// An unreadable worktree (the fail-open) never fails the run: no
/// reads, no verification, the run is judged like a pre-#203 run.
#[test]
fn an_unreadable_worktree_fails_the_attribution_step_open() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("attribution-fail-open");
    let mut cfg = config(&["alpha"]);
    cfg.commit_attribution = Some(attribution_policy(
        spiral_core::commit_attribution::Mode::OwnerAuthor,
        &[],
    ));
    let mut env_job = job(998.0);
    env_job.owner = Some("owner@example.com".to_string());
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &env_job, 7, None, &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert!(!item_kinds(&store).contains(&"commit_attribution_violation".to_string()));
}

// -------------------------------------------------- delivery bounds (#175)

/// One queued job carrying an issues payload whose issue body names
/// the text the context envelope renders - the size lever a delivery
/// test pulls (issue #175): a huge body rides the envelope, a small
/// one does not.
fn job_with_payload(number: u64, queued_epoch: f64, issue_body: &str) -> IntakeJob {
    let mut job = job_for(number, queued_epoch);
    job.payload = Some(json!({
        "action": "opened",
        "sender": {"login": "masoudghanbarii"},
        "repository": {"full_name": REPO},
        "issue": {"number": job.item.issue, "body": issue_body},
    }));
    job
}

/// The runner's delivery gate (issue #175), direct: an envelope over
/// `[delivery_limits]`'s ceiling refuses the run - the agent never
/// runs, the trail records the refusal (`delivery_decode_failure`)
/// and a failed finish, the visibility line came on and went off, and
/// the outcome is the refusal class (the run did start).
#[test]
fn an_oversize_envelope_refuses_the_delivery_and_never_runs_the_agent() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("delivery-refused");
    let mut cfg = config(&["alpha"]);
    cfg.delivery.max_payload_bytes = 1;
    let mut now = clock(&[1000.0, 1001.0, 1002.0, 1003.0, 1004.0, 1005.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    match &outcome {
        RunOutcome::DeliveryRefused {
            repo,
            run,
            payload_bytes,
            limit,
        } => {
            assert_eq!(repo, REPO);
            assert_eq!(*run, 7);
            assert_eq!(*limit, 1);
            assert!(
                payload_bytes > limit,
                "the envelope ({payload_bytes} bytes) exceeds the bound"
            );
        }
        other => panic!("the delivery refuses: {other:?}"),
    }
    assert!(
        outcome.never_started().is_none(),
        "the run did start - never-started would lie twice"
    );
    assert_eq!(
        agent.build_calls(),
        0,
        "the agent never runs on a refused delivery"
    );
    // The trail: the run's own record, complete - the start, the
    // skill decision, the refusal span, and nothing beyond (the
    // context never assembled, never wrote).
    assert_eq!(
        item_kinds(&store),
        [
            "run_started",
            "credential_resolved",
            "skill_decision",
            "delivery_decode_failure",
        ]
    );
    let spans = store.read_item(&item()).spans;
    let refusal = spans
        .iter()
        .find(|span| span.kind == "delivery_decode_failure")
        .expect("the refusal span");
    assert_eq!(attr(refusal, "run"), &json!(7));
    assert_eq!(attr(refusal, "attempts"), &json!(1));
    assert_eq!(attr(refusal, "reason"), &json!("context_oversize"));
    assert_eq!(attr(refusal, "decoder_limit"), &json!(1));
    let recorded = attr(refusal, "payload_bytes").as_u64().expect("bytes");
    assert!(recorded > 1, "the measured size rides the span");
    // The run finished failed - the ledger's fleet record.
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(finished.len(), 1);
    assert_eq!(attr(finished[0], "status"), &json!("failed"));
    assert_eq!(attr(finished[0], "model"), &json!(null));
    // The visibility: in-flight on, then off, in call order.
    let labels = gh.labels();
    assert_eq!(labels.len(), 2);
    assert!(labels[0].added && !labels[1].added);
    assert_eq!(labels[0].label, "agent-run");
    let assignees = gh.assignees();
    assert_eq!(assignees.len(), 2);
    assert!(assignees[0].added && !assignees[1].added);
    // The start comment; the park warn is the serve loop's line.
    assert_eq!(gh.comments().len(), 1);
}

/// The serve loop's refusal counting (issue #175): a job whose
/// envelope the bound refuses requeues as a fresh run inside the
/// threshold (the spent id never re-serves - its trail is complete),
/// parks at the threshold, and the parked item re-arms on the next
/// small-payload delivery - one success clears the count.
#[test]
fn the_serve_loop_parks_the_item_at_the_refusal_threshold_and_rearms_on_a_shrunken_payload() {
    let huge = job_with_payload(41, 0.0, &"x".repeat(8000));
    let small = job_with_payload(41, 99.0, "a shrunken payload");
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("delivery-park");
    let mut cfg = config(&["alpha"]);
    // A bound between the two envelopes: the small body's envelope
    // rides under it, the 8000-char body's over it.
    cfg.delivery.max_payload_bytes = 6000;
    let queue = JobQueue::new();
    let (first_run, _) = queue.push(huge);
    // The gate's stop pattern: the closure pushes the shrunken job on
    // call 4 (the park has landed, the line is empty) and ends the
    // loop once the line has fed and drained.
    let stop_calls = Rc::new(RefCell::new(0u64));
    let re_queue = Rc::clone(&stop_calls);
    let pusher = queue.clone();
    let rearming = small.clone();
    let mut stop = move || {
        *re_queue.borrow_mut() += 1;
        let calls = *re_queue.borrow();
        if calls == 4 {
            pusher.push(rearming.clone());
        }
        calls > 5
    };
    let mut now = clock(&[1000.0; 120]);

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    // The three refusals `continue` before the served count - only
    // the re-arming run served.
    assert_eq!(served, 1);
    assert_eq!(
        agent.build_calls(),
        1,
        "the refusals never dispatch the agent"
    );
    assert!(queue.is_empty(), "the parked job never requeued");
    assert!(queue.current().is_none());

    // Three refusal spans, each on its own fresh run - the refused
    // run's id is spent, the retry mints one.
    let spans = store.read_item(&item()).spans;
    let refusals: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "delivery_decode_failure")
        .collect();
    assert_eq!(refusals.len(), 3);
    assert_eq!(
        refusals
            .iter()
            .map(|span| attr(span, "run").as_u64().expect("run"))
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3,
        "one refusal per fresh run id - the retry mints one"
    );
    for refusal in &refusals {
        assert_eq!(attr(refusal, "reason"), &json!("context_oversize"));
        assert_eq!(attr(refusal, "attempts"), &json!(1));
        assert_eq!(attr(refusal, "decoder_limit"), &json!(6000));
        assert!(
            attr(refusal, "payload_bytes").as_u64().expect("bytes") > 6000,
            "the oversized envelope's own bytes ride the span"
        );
    }
    // The trail's starts: the original pushed run (refused first) +
    // two elevated retries + the re-arming run - four runs, distinct
    // ids, exactly one of them the pushed one. The start's run rides
    // the span's routed field.
    let starts: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "run_started")
        .map(|span| span.run.expect("the start's routed run"))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(starts.len(), 4, "one run per refusal plus the re-arm");
    assert!(starts.contains(&first_run));
    assert_eq!(
        starts.iter().filter(|run| **run == first_run).count(),
        1,
        "the spent id never re-serves"
    );
    // The park: one span, exactly the threshold's shape.
    let parks: Vec<_> = spans.iter().filter(|span| span.kind == "parked").collect();
    assert_eq!(parks.len(), 1);
    assert_eq!(attr(parks[0], "reason"), &json!("delivery_decode_failure"));
    assert_eq!(attr(parks[0], "failures"), &json!(3));
    assert_eq!(attr(parks[0], "decoder_limit"), &json!(6000));
    assert!(
        attr(parks[0], "payload_bytes").as_u64().expect("bytes") > 6000,
        "the parked item's last measured size"
    );
    // The fleet ledger: the refusal runs finished failed, the
    // re-arming run succeeded.
    let fleet = store.fleet_spans();
    let failed: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished" && attr(span, "status") == &json!("failed"))
        .collect();
    assert_eq!(failed.len(), 3, "each refusal finished failed");
    let succeeded: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished" && attr(span, "status") == &json!("success"))
        .collect();
    assert_eq!(succeeded.len(), 1, "the shrunken payload's run finished");
    // The park's warn comment posts, the four start comments name
    // their isolation, and the re-arming run closes out: three
    // refused starts + one re-arming start, its start + done.
    let comments = gh.comments();
    assert_eq!(
        comments.len(),
        6,
        "3 refused starts, 1 park warn, re-arm start + done"
    );
    assert!(
        comments.last().expect("comments").body.contains("done**"),
        "the re-arming run finished loudly"
    );
    assert_eq!(
        comments
            .iter()
            .filter(|comment| comment.body.contains("isolated worktree"))
            .count(),
        4,
        "four start comments: three refused + the re-arming run"
    );
}
// ------------------------------------------------- the human input pause
// ------------------------------------------------------- (issue #160)

/// A unique temp directory standing in for one named worktree.
fn checkpoint_worktree_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "spiral-mark-{}-{}-{}",
        label,
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("the worktree stand-in");
    dir
}

const PAUSE_REQUEST_TEXT: &str = "{\"question\": \"Which branch should this land on?\", \
 \"position\": \"deep in the fold\", \"timeout_s\": 3600}";

/// The pause, the slot and the notification (tests 1 and 7 of issue
/// #160): the agent's own `checkpoint` mark pauses the run - the
/// finish spells `checkpoint`, the store keeps the durable record,
/// the fold moves the item to `AwaitingInput`, the comment asks the
/// question with the resume token - and, the slot's whole contract,
/// the runner slot is freed in the same pass: the serve loop runs the
/// next item's build while the first one waits, and the paused one
/// keeps its label and assignee (claimed, never re-dispatched).
#[test]
fn a_checkpoint_mark_pauses_the_run_and_releases_the_slot() {
    use spiral_core::state::{fold, ItemState};
    use spiral_store::checkpoint_store::CheckpointStore;

    let ts = iso(Some(0.0)).expect("the stamp");
    let wt41 = worktree_name(&item(), &ts);
    let dir = checkpoint_worktree_dir("pause41");
    std::fs::write(dir.join(STATUS_FILE), STATUS_CHECKPOINT).expect("the mark file");
    std::fs::write(dir.join(CHECKPOINT_FILE), PAUSE_REQUEST_TEXT).expect("the request file");
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_worktree_mark_dir(&wt41, &dir);
    let store = store("checkpoint-pause");
    let cfg = config(&["alpha"]);
    // The serving line: #41 pauses, #42 completes while #41 waits.
    let queue = JobQueue::new();
    let pause_job = job_for(41, 1.0);
    let next = job_for(42, 2.0);
    let (pause_run, _) = queue.push(pause_job.clone());
    let (_next_run, _) = queue.push(next.clone());
    queued_onto(&store, &pause_job, &ts);
    queued_onto(&store, &next, &ts);
    let gh = FakeGitHub::new();
    {
        let served = Rc::new(RefCell::new(0u64));
        let counter = Rc::clone(&served);
        let mut stop = move || {
            let mut count = counter.borrow_mut();
            *count += 1;
            *count > 2
        };
        let mut now = clock(&[]);
        let ran = serve(
            &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
        );
        assert_eq!(ran, 2, "both items ran: the pause released the slot");
    }
    assert_eq!(agent.build_calls(), 2);
    let calls = agent.builder_calls();
    assert_eq!(calls[0].context.issue, 41, "the pausing run went first");
    assert_eq!(
        calls[1].context.issue, 42,
        "the next item acquired the released slot"
    );

    // The pause's trail: the run's own `checkpoint` span carries the
    // token, the question, the worktree and the deadline the record
    // keeps.
    let spans = store.read_item(&item()).spans;
    let pause = spans
        .iter()
        .find(|span| span.kind == "checkpoint")
        .expect("the pause span");
    assert_eq!(pause.run, Some(pause_run));
    let token = pause.attrs["token"].as_str().expect("the token");
    assert!(token.starts_with("cp-"), "{token}");
    assert_eq!(
        pause.attrs["question"],
        json!("Which branch should this land on?")
    );
    assert_eq!(pause.attrs["worktree"], json!(wt41));
    assert!(
        pause.attrs.contains_key("deadline"),
        "the 3600s window reads"
    );

    // The durable record: open, the record the resume speaks.
    let checkpoints = CheckpointStore::open(store.home()).expect("the checkpoint store");
    let records = checkpoints.list().expect("the listing");
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.token, token);
    assert_eq!(
        record.status,
        spiral_core::checkpoint::CheckpointStatus::Open
    );
    assert_eq!(
        record.question_spelling(),
        "Which branch should this land on?"
    );
    assert_eq!(record.worktree.as_deref(), Some(wt41.as_str()));
    assert!(record.deadline.is_some());
    assert!(record.deadline_epoch.is_some());

    // The fold: the paused item is `AwaitingInput` - not failed, not
    // closed. The finish rides the fleet record like the other stop
    // marks' folds.
    let mut trail = spans.to_vec();
    trail.extend(
        store
            .fleet_spans()
            .into_iter()
            .filter(|span| span.kind == "run_finished" && span.run == Some(pause_run)),
    );
    assert_eq!(fold(&trail).state, Some(ItemState::AwaitingInput));

    // The comment (the pause's notification): the question and the
    // token, plainly - and no done note for the pausing run. The two
    // runs each leave a start and an end comment.
    let comments = gh.comments();
    assert_eq!(comments.len(), 4);
    assert!(comments[1]
        .body
        .starts_with(&format!("⏸ **Issue agent · run {pause_run} · checkpoint**")));
    assert!(comments[1]
        .body
        .contains("Which branch should this land on?"));
    assert!(comments[1].body.contains(&format!("`{token}`")));
    assert!(comments[1].body.contains("deep in the fold"));
    assert!(!comments.iter().any(|comment| comment.repo == REPO
        && comment.issue == 41
        && comment.body.contains("· done**")));

    // The claim stands: the pause removed neither the label nor the
    // assignee - the successor's finish removed its own.
    assert!(
        !gh.labels()
            .iter()
            .any(|call| call.issue == 41 && !call.added),
        "the paused item keeps its label: {:?}",
        gh.labels()
    );
    assert!(
        !gh.assignees()
            .iter()
            .any(|call| call.issue == 41 && !call.added),
        "the paused item keeps its assignee"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// One span on `item()`'s trail, `second` seconds after the epoch.
fn trail_span(store: &TraceStore, kind: &str, second: u32) {
    let ts = format!("1970-01-01T00:00:{second:02}Z");
    let span = Span::new(
        span_id("spiral", &format!("{kind}-{second}")),
        ts,
        Some(item()),
        Some(29),
        Stage::Run,
        kind,
        "spiral",
        "v",
        Default::default(),
    );
    assert!(store.append(&span).is_ok());
}

/// An open pause of `item()` as the runner records one, deadline in the past.
fn open_pause(
    store: &TraceStore,
    token: &str,
) -> Result<spiral_store::checkpoint_store::CheckpointStore, Box<dyn std::error::Error>> {
    use spiral_core::checkpoint::{CheckpointRecord, CheckpointRequest};
    let checkpoints = spiral_store::checkpoint_store::CheckpointStore::open(store.home())?;
    let request = CheckpointRequest {
        question: "Which branch?".into(),
        position: "the fold".into(),
        timeout_s: Some(60),
    };
    trail_span(store, "run_started", 1);
    store.append(&spiral_core::runner::checkpoint_span(
        &item(),
        29,
        token,
        &request,
        None,
        None,
        "1970-01-01T00:00:02Z",
        "v",
    ))?;
    checkpoints.save(&CheckpointRecord::open(
        &item(),
        29,
        token.into(),
        &request,
        "1970-01-01T00:00:00Z",
        None,
        Some(("1970-01-01T00:01:00Z".into(), 60.0)),
    ))?;
    Ok(checkpoints)
}

/// Issue #4982: an answer recorded on a pause is queued for the item
/// that asked, once, and an answered pause never expires afterwards.
#[test]
fn an_answered_pause_is_queued_once_for_the_item_that_asked(
) -> Result<(), Box<dyn std::error::Error>> {
    let store = store("checkpoint-answered");
    let cfg = config(&["alpha"]);
    let gh = FakeGitHub::new().with_issue(REPO, 41, issue());
    let queue = JobQueue::new();
    let checkpoints = open_pause(&store, "cp-asked")?;

    assert_eq!(sweep_answered_checkpoints(&queue, &gh, &store, 10.0), 0);
    assert!(!checkpoints.record_answer("cp-asked", "late", 61.0)?);
    assert!(checkpoints.record_answer("cp-asked", "main", 10.0)?);
    assert!(!checkpoints.record_answer("cp-asked", "other", 10.0)?);

    assert_eq!(sweep_expired_checkpoints(&gh, &store, &cfg, 500.0), 0);
    assert_eq!(sweep_answered_checkpoints(&queue, &gh, &store, 500.0), 1);
    assert_eq!(sweep_answered_checkpoints(&queue, &gh, &store, 501.0), 0);
    let (job, run) = queue.try_pop().ok_or("no job")?;
    assert_eq!(job.item, item());
    let payload = job.payload.clone().ok_or("no payload")?;
    assert_eq!(
        payload["resume"],
        json!({"token": "cp-asked", "answer": "main"})
    );
    assert_eq!(payload["issue"]["number"], 41);

    // The queued job resumes the pause with the answer in its prompt.
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1);
    let mut now = clock(&[502.0, 503.0]);
    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &job, run, None, &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run,
            status: "success".into()
        }
    );
    assert!(agent.builder_calls()[0].prompt.contains("main"));
    let ended = checkpoints.load("cp-asked")?.ok_or("no record")?;
    assert_eq!(
        ended.status,
        spiral_core::checkpoint::CheckpointStatus::Resumed
    );
    Ok(())
}

/// Issue #4982: an answer to a pause the item has moved past is not
/// queued: denied, cancelled, closed, run again, or a closed issue.
#[test]
fn a_stale_answer_is_never_queued() -> Result<(), Box<dyn std::error::Error>> {
    let cases: [(&str, &[&str]); 5] = [
        ("denied", &["run_denied"]),
        ("cancelled", &["checkpoint_cancelled"]),
        ("closed", &["issue_closed"]),
        ("rerun", &["run_started", "checkpoint"]),
        ("shut", &[]),
    ];
    for (name, later) in cases {
        let store = store(&format!("checkpoint-stale-{name}"));
        let mut issue = issue();
        if name == "shut" {
            issue.state = "closed".into();
        }
        let gh = FakeGitHub::new().with_issue(REPO, 41, issue);
        let queue = JobQueue::new();
        let checkpoints = open_pause(&store, "cp-old")?;
        assert!(checkpoints.record_answer("cp-old", "main", 10.0)?);
        for (kind, second) in later.iter().zip(3..) {
            trail_span(&store, kind, second);
        }
        assert_eq!(
            sweep_answered_checkpoints(&queue, &gh, &store, 500.0),
            0,
            "{name}"
        );
    }
    Ok(())
}

/// Issue #4982: a resume naming another item's token is refused, and the
/// pause stays open for the item that asked.
#[test]
fn an_answer_for_another_item_resumes_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let store = store("checkpoint-crossed");
    let cfg = config(&["alpha"]);
    let checkpoints = open_pause(&store, "cp-theirs")?;
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let gh = FakeGitHub::new();
    let mut crossed = job(10.0);
    crossed.item = "masoudghanbarii/spiral#42".parse()?;
    crossed.payload = Some(json!({"resume": {"token": "cp-theirs", "answer": "main"}}));
    let mut now = clock(&[10.0, 11.0]);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &crossed, 30, None, &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: "checkpoint_unknown".into()
        }
    );
    assert_eq!(agent.build_calls(), 0);
    let kept = checkpoints.load("cp-theirs")?.ok_or("no record")?;
    assert_eq!(kept.status, spiral_core::checkpoint::CheckpointStatus::Open);
    Ok(())
}

/// The resume (test 4 of issue #160): a job whose payload names an
/// open record's token and the human's answer resumes the pause from
/// the recorded position - the same worktree, the prompt riding the
/// token, the question and the answer, the record closed `resumed`
/// with the answer, and the item building again.
#[test]
fn a_resume_job_continues_the_paused_run_from_its_position() {
    use spiral_core::checkpoint::{CheckpointRecord, CheckpointRequest, CheckpointStatus};
    use spiral_core::state::{fold, ItemState};
    use spiral_store::checkpoint_store::CheckpointStore;

    let store = store("checkpoint-resume");
    let cfg = config(&["alpha"]);
    // The record the pause wrote: an open pause, its own worktree.
    let token = "cp-resume-me";
    let wt = "issue-41-parked";
    let open = CheckpointRecord::open(
        &item(),
        29,
        token.into(),
        &CheckpointRequest {
            question: "Which branch should this land on?".into(),
            position: "deep in the fold".into(),
            timeout_s: None,
        },
        "2026-12-10T21:00:00Z",
        Some(wt.into()),
        None,
    );
    CheckpointStore::open(store.home())
        .expect("the checkpoint store")
        .save(&open)
        .expect("the record saves");
    // The stand-in worktree the resume reads: created empty - no
    // mark, no request - the resumed agent finished its work.
    let dir = checkpoint_worktree_dir("resume41");
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_worktree_mark_dir(wt, &dir);
    let gh = FakeGitHub::new();
    let mut resume = job(998.0);
    resume.payload = Some(json!({
        "resume": {"token": token, "answer": "the checkpoint branch"}
    }));
    // A rising ramp (the trail-order precedent): every span of the
    // resume run stamps a distinct second, the trail reads append
    // order.
    let ramp: Vec<f64> = (0..40).map(|i| 1000.0 + f64::from(i)).collect();
    let mut now = clock(&ramp);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &resume, 12, None, &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 12,
            status: "success".into()
        }
    );
    // The prompt: the resume block above the run's own material - the
    // token, the position, the question and the answer.
    let call = &agent.builder_calls()[0];
    assert!(
        call.prompt
            .contains(&format!("Resumed checkpoint `{token}`")),
        "{}",
        call.prompt
    );
    assert!(call.prompt.contains("deep in the fold"));
    assert!(call.prompt.contains("Which branch should this land on?"));
    assert!(call.prompt.contains("the checkpoint branch"));
    // The position the resume stands at: the record's own worktree.
    assert_eq!(call.worktree, wt);
    // The trail: the resume span before the resumed run's start, the
    // finished run a successful one - the fold reads `Answered`.
    let kinds = item_kinds(&store);
    // The resume's trail: the run's start stamps the run window's
    // beginning (earliest), the pause's resume span joins next on
    // the record's clock - pause story above, run below.
    let resumed_position = kinds
        .iter()
        .position(|kind| kind == "checkpoint_resumed")
        .expect("the resume span");
    let started_position = kinds
        .iter()
        .position(|kind| kind == "run_started")
        .expect("the started span");
    assert!(resumed_position > started_position, "{kinds:?}");
    let mut trail = store.read_item(&item()).spans.to_vec();
    trail.extend(
        store
            .fleet_spans()
            .into_iter()
            .filter(|span| span.kind == "run_finished" && span.run == Some(12)),
    );
    assert_eq!(fold(&trail).state, Some(ItemState::Answered));
    // The record: closed `resumed`, the answer carried.
    let read = CheckpointStore::open(store.home())
        .expect("the checkpoint store")
        .load(token)
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read.status, CheckpointStatus::Resumed);
    assert_eq!(read.answer.as_deref(), Some("the checkpoint branch"));
    assert!(read.ended_at.is_some());

    // A second answer to the same token is refused (the doubled
    // answer's guard): the denial, no run, the record unmoved.
    let mut again = job(997.0);
    again.payload = Some(json!({
        "resume": {"token": token, "answer": "an echo"}
    }));
    let mut now = clock(&[900.0, 1000.0]);
    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &again, 13, None, &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: "checkpoint_resumed".into()
        }
    );
    assert_eq!(agent.build_calls(), 1, "the refused resume never ran");
    let read = CheckpointStore::open(store.home())
        .expect("the checkpoint store")
        .load(token)
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read.answer.as_deref(), Some("the checkpoint branch"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The cancel and the too-late resume (test 5 of issue #160): a
/// cancelled step does not resume - the cancel closes the record, the
/// item fails, and the token's next resume is refused. The deadline's
/// expiry fails a pause that stayed open past it - the sweep's move -
/// and the expired token keeps refusing; the sweep repeats honestly.
#[test]
fn a_cancelled_or_expired_pause_never_resumes() {
    use spiral_core::checkpoint::{CheckpointRecord, CheckpointRequest, CheckpointStatus};
    use spiral_core::state::{fold, ItemState};
    use spiral_store::checkpoint_store::CheckpointStore;

    // The cancel: a payload naming the token ends the pause.
    let cancel_store = store("checkpoint-cancel");
    let cfg = config(&["alpha"]);
    let token = "cp-cancel-me";
    let open = CheckpointRecord::open(
        &item(),
        29,
        token.into(),
        &CheckpointRequest::default(),
        "2026-12-10T21:00:00Z",
        None,
        None,
    );
    CheckpointStore::open(cancel_store.home())
        .expect("the checkpoint store")
        .save(&open)
        .expect("the record saves");
    // The pause's own trail: the paused run started (its span stamps
    // sit below the cancel's clock), then the run's `checkpoint` span
    // - the fold the cancel's ending joins reads `AwaitingInput`.
    cancel_store
        .append(&span_at(
            "run_started",
            "29",
            iso(Some(800.0)).as_deref(),
            json!({}),
        ))
        .expect("the paused run's start appends");
    cancel_store
        .append(&span_at(
            "checkpoint",
            "29",
            iso(Some(801.0)).as_deref(),
            json!({"token": token}),
        ))
        .expect("the pause span appends");
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let gh = FakeGitHub::new();
    let mut cancel = job(998.0);
    cancel.payload = Some(json!({"cancel_checkpoint": token}));
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0, 1105.0]);
    let outcome = run_one(
        &gh,
        &agent,
        &cancel_store,
        &cfg,
        None,
        None,
        &cancel,
        30,
        None,
        &mut now,
    );
    assert_eq!(agent.build_calls(), 0, "a cancel never runs");
    assert!(
        matches!(outcome, RunOutcome::Denied { .. }),
        "the cancel denies itself"
    );
    // The record: closed `cancelled` - and the trail's span moves the
    // item the pause held to `Failed`.
    let read = CheckpointStore::open(cancel_store.home())
        .expect("the checkpoint store")
        .load(token)
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read.status, CheckpointStatus::Cancelled);
    assert!(item_kinds(&cancel_store).contains(&"checkpoint_cancelled".to_string()));
    assert_eq!(
        fold(&cancel_store.read_item(&item()).spans).state,
        Some(ItemState::Failed)
    );
    // The comment names the cancel.
    assert!(gh
        .comments()
        .last()
        .expect("the cancel comment")
        .body
        .contains("checkpoint was cancelled"));

    // The cancelled token's next resume is refused: a cancelled step
    // does not resume.
    let mut resume = job(997.0);
    resume.payload = Some(json!({
        "resume": {"token": token, "answer": "too late"}
    }));
    let mut now = clock(&[900.0, 1000.0]);
    let outcome = run_one(
        &gh,
        &agent,
        &cancel_store,
        &cfg,
        None,
        None,
        &resume,
        31,
        None,
        &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: "checkpoint_cancelled".into()
        }
    );
    assert_eq!(agent.build_calls(), 0);
    assert_eq!(agent.builder_calls().len(), 0);

    // The expiry: an open pause past its deadline - the sweep's move.
    // The record closes `expired`, the `checkpoint_expired` span moves
    // the item to `Failed`, and the comment names the deadline.
    let expiry_store = store("checkpoint-expire");
    let token = "cp-sweep-me";
    let stale = CheckpointRecord::open(
        &item(),
        29,
        token.into(),
        &CheckpointRequest {
            question: "q".into(),
            position: "p".into(),
            timeout_s: None,
        },
        "2026-12-10T21:00:00Z",
        None,
        Some(("2026-12-10T21:10:00Z".into(), 995.0)),
    );
    CheckpointStore::open(expiry_store.home())
        .expect("the checkpoint store")
        .save(&stale)
        .expect("the record saves");
    // The pause's own trail: the paused run started, then the run's
    // `checkpoint` span - the fold the expiry's ending joins reads
    // `AwaitingInput`.
    expiry_store
        .append(&span_at(
            "run_started",
            "29",
            iso(Some(900.0)).as_deref(),
            json!({}),
        ))
        .expect("the paused run's start appends");
    expiry_store
        .append(&span_at(
            "checkpoint",
            "29",
            iso(Some(901.0)).as_deref(),
            json!({"token": token}),
        ))
        .expect("the pause span appends");
    let gh = FakeGitHub::new();
    let expired = sweep_expired_checkpoints(&gh, &expiry_store, &cfg, 996.0);
    assert_eq!(expired, 1);
    let read = CheckpointStore::open(expiry_store.home())
        .expect("the checkpoint store")
        .load(token)
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read.status, CheckpointStatus::Expired);
    assert_eq!(
        fold(&expiry_store.read_item(&item()).spans).state,
        Some(ItemState::Failed)
    );
    assert!(item_kinds(&expiry_store).contains(&"checkpoint_expired".to_string()));
    assert!(gh
        .comments()
        .last()
        .expect("the expiry comment")
        .body
        .contains("checkpoint expired"));

    // The expired token's next resume is refused - a pause the
    // deadline passed never resumes, however late the answer.
    let mut resume = job(996.0);
    resume.payload = Some(json!({
        "resume": {"token": token, "answer": "too late"}
    }));
    let mut now = clock(&[900.0, 1000.0]);
    let outcome = run_one(
        &gh,
        &agent,
        &expiry_store,
        &cfg,
        None,
        None,
        &resume,
        32,
        None,
        &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: "checkpoint_expired".into()
        }
    );
    assert_eq!(agent.builder_calls().len(), 0);

    // The sweep repeats honestly: a second pass over an all-expired
    // store records nothing new.
    let again = sweep_expired_checkpoints(&gh, &expiry_store, &cfg, 997.0);
    assert_eq!(again, 0);
    assert_eq!(
        item_kinds(&expiry_store)
            .iter()
            .filter(|kind| **kind == "checkpoint_expired")
            .count(),
        1
    );
}

/// The scheduler's deferral (test 6 of issue #160): a paused
/// predecessor (`AwaitingInput` in the fold) blocks its dependent -
/// the pass defers the dependent with the unresolved-dependencies
/// reason while the predecessor waits for the human, nothing
/// dispatches, and the dependent stays in the line.
#[test]
fn a_paused_predecessor_defers_its_dependent() {
    use spiral_core::scheduler::SchedulingConfig;
    use spiral_core::state::{fold, ItemState};

    let queue = JobQueue::new();
    let mut cfg = config(&["alpha"]);
    cfg.scheduling = SchedulingConfig {
        dependencies: BTreeMap::from([(format!("{REPO}#42"), vec![format!("{REPO}#41")])]),
        ..SchedulingConfig::default()
    };
    let store = store("sched-paused-blocker");
    let ts = iso(Some(1.0)).expect("the stamp");
    // The predecessor's pause is already in the store - a paused item
    // holds no queue entry, it waits for the human.
    let paused = job_for(41, 1.0);
    queued_onto(&store, &paused, &ts);
    // The pause's own trail: the paused run started, then the run's
    // `checkpoint` span - `Building` → `AwaitingInput`.
    store
        .append(&span_at(
            "run_started",
            "29",
            iso(Some(2.0)).as_deref(),
            json!({}),
        ))
        .expect("the paused run's start appends");
    store
        .append(&span_at(
            "checkpoint",
            "29",
            iso(Some(3.0)).as_deref(),
            json!({"token": "cp-earlier"}),
        ))
        .expect("the pause span appends");
    assert_eq!(
        fold(&store.read_item(&item()).spans).state,
        Some(ItemState::AwaitingInput)
    );
    // The dependent queues and waits on the pause.
    let dependent = job_for(42, 2.0);
    queue.push(dependent.clone());
    queued_onto(&store, &dependent, &ts);
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let served_count = Rc::new(RefCell::new(0u64));
    let counter = Rc::clone(&served_count);
    let mut stop = move || {
        *counter.borrow_mut() += 1;
        *counter.borrow() > 1
    };
    let ramp: Vec<f64> = (0..60).map(|i| 1000.0 + f64::from(i)).collect();
    let mut now = clock(&ramp);

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    // Nothing ran: the only queued item waits on the pause.
    assert_eq!(served, 0);
    assert_eq!(agent.build_calls(), 0);
    let (remaining, _) = queue.try_pop().expect("the dependent still waits");
    assert_eq!(remaining.item.to_string(), format!("{REPO}#42"));
    // The pass's own decision: the deferral names the pause.
    let decided = decided_spans(&store);
    assert_eq!(decided.len(), 1, "one changed plan, one span");
    assert!(decided[0].attrs["deferred"]
        .as_array()
        .expect("a list")
        .iter()
        .any(|entry| entry["item"] == json!(format!("{REPO}#42"))
            && entry["reason"].as_str().is_some_and(|reason| {
                reason.contains("unresolved dependencies") && reason.contains(&format!("{REPO}#41"))
            })));
}

/// The end-to-end (test 8 of issue #160): one store, two serving
/// passes - a pausing run, then the resume's run. The item pauses,
/// the answer arrives, the run resumes from the recorded position and
/// finishes, and the trail tells the whole story.
#[test]
fn a_paused_run_resumes_and_completes_end_to_end() {
    use spiral_core::state::{fold, ItemState};
    use spiral_store::checkpoint_store::CheckpointStore;

    let ts = iso(Some(0.0)).expect("the stamp");
    let dir = checkpoint_worktree_dir("e2e41");
    std::fs::write(dir.join(STATUS_FILE), STATUS_CHECKPOINT).expect("the mark file");
    std::fs::write(dir.join(CHECKPOINT_FILE), PAUSE_REQUEST_TEXT).expect("the request file");
    // The worktree answer is global (`with_worktree_path`, the split
    // mark's precedent): the runner names its worktree off its own
    // stamp, the fake answers the same stand-in for any name.
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_worktree_path(&dir);
    let store = store("checkpoint-e2e");
    let cfg = config(&["alpha"]);
    let queue = JobQueue::new();
    let pause_job = job_for(41, 1.0);
    let (_pause_run, _) = queue.push(pause_job.clone());
    queued_onto(&store, &pause_job, &ts);
    let gh = FakeGitHub::new();
    {
        let served = Rc::new(RefCell::new(0u64));
        let counter = Rc::clone(&served);
        let mut stop = move || {
            let mut count = counter.borrow_mut();
            *count += 1;
            *count > 1
        };
        let ramp: Vec<f64> = (0..60).map(|i| 1000.0 + f64::from(i)).collect();
        let mut now = clock(&ramp);
        assert_eq!(
            serve(&queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None),
            1
        );
    }
    // The pause held: the item is `AwaitingInput`, the record open.
    let trail = store.read_item(&item());
    eprintln!(
        "E2E TRAIL: {:?}",
        trail
            .spans
            .iter()
            .map(|s| (s.kind.clone(), s.run, s.ts.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(fold(&trail.spans).state, Some(ItemState::AwaitingInput));
    let checkpoints = CheckpointStore::open(store.home()).expect("the checkpoint store");
    let records = checkpoints.list().expect("the listing");
    assert_eq!(records.len(), 1);
    let token = records[0].token.clone();

    // The answer arrives: the resume job queues and the line runs it.
    let mut resume_job = job_for(41, 2.0);
    resume_job.payload = Some(json!({
        "resume": {"token": token, "answer": "the checkpoint branch"}
    }));
    let (resume_run, _) = queue.push(resume_job.clone());
    // A later ramp: the resumed run's stamps sit above the pause
    // run's, the trail reads append order across both serves.
    let ramp: Vec<f64> = (0..60).map(|i| 1200.0 + f64::from(i)).collect();
    let mut now = clock(&ramp);
    // The same worktree stand-in now reads as a finished run: the
    // resumed agent's work, no mark again.
    std::fs::write(dir.join(STATUS_FILE), "").expect("the mark clears");
    {
        let served = Rc::new(RefCell::new(0u64));
        let counter = Rc::clone(&served);
        let mut stop = move || {
            let mut count = counter.borrow_mut();
            *count += 1;
            *count > 2
        };
        let ran = serve(
            &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
        );
        assert_eq!(ran, 1, "only the resume ran");
    }
    // The whole story: the pause span, then the resumed run - its
    // start stamps the run window's beginning and the resume span
    // joins next (the pause's story, on the record's clock), a
    // finished, successful run. The fold reads `Answered`, the
    // record `Resumed` with the answer.
    let trail = store.read_item(&item());
    let kinds: Vec<&str> = trail.spans.iter().map(|span| span.kind.as_str()).collect();
    let pause_position = kinds
        .iter()
        .position(|kind| *kind == "checkpoint")
        .expect("the pause span");
    let resumed_position = kinds
        .iter()
        .position(|kind| kind == &"checkpoint_resumed")
        .expect("the resume span");
    assert!(pause_position < resumed_position, "{kinds:?}");
    let mut spans = trail.spans.to_vec();
    spans.extend(
        store
            .fleet_spans()
            .into_iter()
            .filter(|span| span.kind == "run_finished" && span.run == Some(resume_run)),
    );
    assert_eq!(fold(&spans).state, Some(ItemState::Answered));
    let record = checkpoints
        .load(&token)
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(
        record.status,
        spiral_core::checkpoint::CheckpointStatus::Resumed
    );
    assert_eq!(record.answer.as_deref(), Some("the checkpoint branch"));
    // The done note fired for the completed run - the resume ran a
    // build to the end.
    assert!(gh
        .comments()
        .iter()
        .any(|comment| comment.body.contains("· done**")));
    let _ = std::fs::remove_dir_all(&dir);
}

// --------------------------------------------------------------------------
//      the quota-aware retry (issue #158): pause, resume, cancel, sweep
// --------------------------------------------------------------------------

/// The record shape the runs under test speak: one open (or closed)
/// retry checkpoint with the caller's window halves and status, the
/// core record the store keeps.
/// The window halves ride as the caller's `(reset, deadline)` epochs
/// the record's own pairs, only the epochs the comparisons read.
fn quota_record(
    item: &ItemRef,
    run: u64,
    token: &str,
    attempt: u64,
    wait: u64,
    windows: (f64, f64),
    status: spiral_core::quota::RetryStatus,
) -> spiral_core::quota::RetryCheckpoint {
    let (reset_epoch, deadline_epoch) = windows;
    let signal = spiral_core::quota::QuotaExhausted {
        model: "alpha".into(),
        provider: "alpha".into(),
        marker: "insufficient_quota",
        reset_hint_seconds: None,
    };
    let mut record = spiral_core::quota::RetryCheckpoint::open(
        item,
        run,
        token.to_string(),
        attempt,
        &signal,
        &["alpha (exit 1)".to_string()],
        Some("issue-41-parked".to_string()),
        None,
        wait,
        (iso(Some(reset_epoch)).unwrap_or_default(), reset_epoch),
        (
            iso(Some(deadline_epoch)).unwrap_or_default(),
            deadline_epoch,
        ),
        &iso(Some(reset_epoch - wait as f64)).unwrap_or_default(),
    );
    record.status = status;
    record
}

/// The quota pause (test 1 of issue #158): a chain that ended with
/// nothing started and the attempts' own words naming a provider
/// quota pauses the walk - the `quota_wait` span and the `qr-`
/// record are on the trail, the public finish is the checkpoint
/// pause's status, the slot the run held is released, the pause
/// comment names the provider, the window and the token, and the
/// paused item keeps its label and assignee.
#[test]
fn a_quota_exhaustion_pauses_the_walk_on_a_durable_record() {
    use spiral_core::state::{fold, ItemState};
    use spiral_store::retry_store::RetryStore;

    let ts = iso(Some(0.0)).expect("the stamp");
    // The attempts' transcript home: the fake appends the model's own
    // text under the runs dir, the exact file shape the probe reads.
    let dir = temp_dir("quota-pause-attempts");
    std::fs::create_dir_all(&dir).expect("the transcripts dir");
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_attempt_transcript(
            "alpha",
            "the step failed: insufficient_quota - you have exceeded \
             your current quota, please try again in 30s",
        )
        .with_runs_dir(&dir);
    let store = store("quota-pause");
    let cfg = config(&["alpha"]);
    let gh = FakeGitHub::new();
    let queue = JobQueue::new();
    let mut queued = job(1.0);
    queued.payload = Some(json!({ "item": ITEM, "correlation": "keep-me" }));
    let (run, _) = queue.push(queued.clone());
    queued_onto(&store, &queued, &ts);
    // A constant clock: the pause's windows are exact sums of the
    // record's pieces (the walk's end, the parsed window, the grace).
    let mut now = clock(&[]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        Some(&queue),
        None,
        &queued,
        run,
        None,
        &mut now,
    );

    let (token, wait, attempt) = match &outcome {
        RunOutcome::QuotaPaused {
            token,
            wait_seconds,
            attempt,
            ..
        } => (token.clone(), *wait_seconds, *attempt),
        other => panic!("expected a quota pause, got {other:?}"),
    };
    assert!(token.starts_with("qr-"), "{token}");
    assert_eq!(wait, 30, "the transcript's own hint");
    assert_eq!(attempt, 1);
    // The slot the walk held is released: the queue's next job runs
    // while this one waits.
    assert!(queue.current().is_none(), "the pause released the slot");

    // The trail: the failed attempt's evidence, then the pause's own
    // span - the token, the marker, the window and the worktree it
    // names, never the raw transcript's words.
    let spans = store.read_item(&item()).spans;
    let kinds: Vec<&str> = spans.iter().map(|span| span.kind.as_str()).collect();
    assert!(
        kinds.contains(&"run_started") && kinds.contains(&"model_retry"),
        "{kinds:?}"
    );
    let wait_span = spans
        .iter()
        .find(|span| span.kind == "quota_wait")
        .expect("the pause span");
    assert_eq!(wait_span.run, Some(run));
    assert_eq!(attr(wait_span, "token"), &json!(token));
    assert_eq!(attr(wait_span, "marker"), &json!("insufficient_quota"));
    assert_eq!(attr(wait_span, "model"), &json!("alpha"));
    assert_eq!(attr(wait_span, "provider"), &json!("alpha"));
    assert_eq!(attr(wait_span, "attempt"), &json!(1));
    assert_eq!(attr(wait_span, "wait_seconds"), &json!(30));
    assert!(!attr(wait_span, "tried")
        .as_array()
        .expect("the face")
        .is_empty());

    // The public finish is the checkpoint pause's status - every
    // #160 surface reads the paused run the same way.
    let finish = store
        .fleet_spans()
        .into_iter()
        .find(|span| span.kind == "run_finished" && span.run == Some(run))
        .expect("the fleet finish");
    assert_eq!(attr(&finish, "status"), &json!("checkpoint"));

    // The durable record: open, the resume's and the cancel's key,
    // with the job's queued payload riding it verbatim (the restart's
    // requeue reads it) and the window halves exactly the walk's end
    // plus the hint and the grace.
    let read = RetryStore::open(store.home())
        .expect("the retry store")
        .load(&token)
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read.status, spiral_core::quota::RetryStatus::Open);
    assert_eq!(read.item, ITEM);
    assert_eq!(read.run, run);
    assert_eq!(read.model, "alpha");
    assert_eq!(read.provider, "alpha");
    assert_eq!(read.marker, "insufficient_quota");
    assert_eq!(read.attempt, 1);
    assert_eq!(read.wait_seconds, 30);
    assert_eq!(
        read.tried,
        vec!["alpha (exit 1)".to_string()],
        "the safe face only, never the transcript's words"
    );
    assert_eq!(
        read.payload, queued.payload,
        "the queued payload's snapshot rides the pause"
    );
    assert_eq!(read.reset_at_epoch, 30.0);
    assert_eq!(read.deadline_epoch, 30.0 + 1_800.0);
    assert_eq!(read.reset_at, iso(Some(30.0)).unwrap_or_default());
    assert_eq!(read.created_at, ts);
    let wt = read.worktree.clone().expect("the pause's worktree");

    // The pause's comment (its notification): the provider, the
    // window, the token and the worktree's promise, plainly.
    let comments = gh.comments();
    let comment = comments
        .iter()
        .find(|comment| comment.body.contains("paused on a provider quota"))
        .expect("the pause comment");
    assert!(
        comment.body.contains(&format!("`{token}`")),
        "{}",
        comment.body
    );
    assert!(comment.body.contains("insufficient_quota"));
    assert!(comment.body.contains("`30s`"));
    assert!(comment.body.contains(&wt));
    assert!(comment.body.contains("attempt 1"));
    assert!(
        !gh.comments()
            .iter()
            .any(|comment| comment.body.contains("· done**")),
        "the pausing run is never done"
    );

    // The claim stands: the pause removed neither the label nor the
    // assignee - the work waits its window out, still claimed.
    assert!(
        !gh.labels()
            .iter()
            .any(|call| call.issue == 41 && !call.added),
        "the paused item keeps its label: {:?}",
        gh.labels()
    );
    assert!(
        !gh.assignees()
            .iter()
            .any(|call| call.issue == 41 && !call.added),
        "the paused item keeps its assignee"
    );

    // The fold: the paused item is `AwaitingInput` - not failed, not
    // closed - the finish rides beside the pause span as the one-gate
    // move records.
    let mut trail = spans.to_vec();
    trail.extend(
        store
            .fleet_spans()
            .into_iter()
            .filter(|span| span.kind == "run_finished" && span.run == Some(run)),
    );
    assert_eq!(fold(&trail).state, Some(ItemState::Blocked));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs the item once on a payload of `action` carrying `body`, a second
/// after the run before it, and answers the list the verifier would judge.
fn frozen_after(store: &TraceStore, action: &str, body: &str, at: f64) -> Option<Vec<String>> {
    let mut queued = job(at);
    queued.payload = Some(json!({ "action": action, "issue": { "body": body } }));
    let queue = JobQueue::new();
    let (run, _) = queue.push(queued.clone());
    let ticks = [at; 200];
    let mut now = clock(&ticks);
    run_one(
        &FakeGitHub::new(),
        &FakeAgentRunner::new(),
        store,
        &config(&["alpha"]),
        Some(&queue),
        None,
        &queued,
        run,
        None,
        &mut now,
    );
    spiral_core::verify::frozen_criteria(&store.read_item(&item()).spans)
        .map(|criteria| criteria.into_iter().map(|c| c.text).collect())
}

/// The freeze (issue #5071): the checklist off the whole queued body - past
/// the prompt's clip - stands through later runs, until a person's retry
/// reads an edited one. A body with no list removes nothing.
#[test]
fn a_frozen_checklist_stands_until_a_retry_reads_a_new_one() {
    let store = store("criteria-freeze");
    let first = format!(
        "{}\n## Acceptance criteria\n\n- [ ] the ask\n",
        "context ".repeat(2_000)
    );
    let edited = "## Acceptance criteria\n\n- [x] the new ask\n";
    let asked = Some(vec!["the ask".to_string()]);
    assert_eq!(frozen_after(&store, "opened", &first, 10.0), asked);
    assert_eq!(frozen_after(&store, "edited", edited, 20.0), asked);
    assert_eq!(frozen_after(&store, "retry", "", 30.0), asked);
    let renewed = Some(vec!["the new ask".to_string()]);
    assert_eq!(frozen_after(&store, "retry", edited, 40.0), renewed);
    assert_eq!(frozen_after(&store, "opened", &first, 50.0), renewed);
}

/// A first run with no checklist freezes nothing (issue #5071), so criteria
/// added afterwards are judged instead of skipped for good.
#[test]
fn a_run_without_criteria_freezes_nothing() {
    let store = store("criteria-none");
    assert_eq!(frozen_after(&store, "opened", "no list here", 10.0), None);
    assert_eq!(frozen_after(&store, "opened", "", 20.0), None);
    assert_eq!(
        frozen_after(
            &store,
            "opened",
            "## Acceptance criteria\n\n- [ ] added later\n",
            30.0
        ),
        Some(vec!["added later".to_string()])
    );
}

/// One account, one window (issue #5051): a pause whose words name no
/// reset waits for the one another open wait of the provider knows.
#[test]
fn a_quota_pause_takes_the_window_another_run_knows() {
    use spiral_core::quota::RetryStatus;
    use spiral_store::retry_store::RetryStore;

    let dir = temp_dir("quota-shared-attempts");
    std::fs::create_dir_all(&dir).expect("the transcripts dir");
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_attempt_transcript("alpha", "the step failed: insufficient_quota")
        .with_runs_dir(&dir);
    let store = store("quota-shared");
    let mut sibling = quota_record(
        &ItemRef {
            owner: "masoudghanbarii".into(),
            repo: "spiral".into(),
            issue: 77,
        },
        7,
        "qr-sibling",
        1,
        7_200,
        (7_200.0, 9_000.0),
        RetryStatus::Open,
    );
    sibling.reset_known = true;
    RetryStore::open(store.home())
        .expect("the retry store")
        .save(&sibling)
        .expect("the sibling wait");

    let cfg = config(&["alpha"]);
    let queue = JobQueue::new();
    let queued = job(1.0);
    let (run, _) = queue.push(queued.clone());
    let mut now = clock(&[]);
    let outcome = run_one(
        &FakeGitHub::new(),
        &agent,
        &store,
        &cfg,
        Some(&queue),
        None,
        &queued,
        run,
        None,
        &mut now,
    );
    match outcome {
        RunOutcome::QuotaPaused { wait_seconds, .. } => assert_eq!(wait_seconds, 7_200),
        other => panic!("expected a quota pause, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The resume (test 2 of issue #158): a job whose payload names an
/// open record's token resumes the wait from the recorded position -
/// the same worktree, the prompt carrying the window's story, the
/// record closed `resumed` (a second resume is refused), and the
/// item building again.
#[test]
fn a_resume_job_continues_the_quota_walk_from_its_position() {
    use spiral_core::quota::RetryStatus;
    use spiral_core::state::{fold, ItemState};
    use spiral_store::retry_store::RetryStore;

    let store = store("quota-resume");
    let cfg = config(&["alpha"]);
    // The record the pause wrote: an open wait, its own worktree and
    // lineage number.
    let token = "qr-resume-me";
    let mut open = quota_record(
        &item(),
        29,
        token,
        1,
        900,
        (1_600.0, 1_600.0 + 1_800.0),
        RetryStatus::Open,
    );
    open.payload = Some(json!({ "item": ITEM }));
    RetryStore::open(store.home())
        .expect("the retry store")
        .save(&open)
        .expect("the record saves");
    // The resumed run finishes its walk clean - the fresh exit.
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1);
    let gh = FakeGitHub::new();
    let mut resume = job(998.0);
    resume.payload = Some(json!({ "quota_resume": { "token": token } }));
    // A rising ramp (the trail-order precedent): every span of the
    // resume run stamps a distinct second.
    let ramp: Vec<f64> = (0..40).map(|i| 1000.0 + f64::from(i)).collect();
    let mut now = clock(&ramp);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &resume, 12, None, &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 12,
            status: "success".into()
        }
    );
    // The prompt: the resume's tail above the run's own material -
    // the token, the provider's refusal, the waited seconds.
    let call = &agent.builder_calls()[0];
    assert!(
        call.prompt
            .contains(&format!("Resumed after quota wait `{token}`")),
        "{}",
        call.prompt
    );
    assert!(call.prompt.contains("temporary provider quota refusal"));
    assert!(call.prompt.contains("`insufficient_quota`"));
    assert!(call.prompt.contains("Attempt: 1"));
    assert!(call.prompt.contains("Waited: 900s"));
    // The position the resume stands at: the record's own worktree.
    assert_eq!(call.worktree, "issue-41-parked");
    // The trail: the run's start stamps the window's opening, the
    // resume's span joins beside it - ahead of the run's own steps.
    {
        let kinds = item_kinds(&store);
        let resumed_position = kinds
            .iter()
            .position(|kind| kind == "quota_resumed")
            .expect("the resume span");
        let started_position = kinds
            .iter()
            .position(|kind| kind == "run_started")
            .expect("the started span");
        let planned_position = kinds
            .iter()
            .position(|kind| kind == "skill_decision")
            .expect("the run's plan");
        assert!(started_position < resumed_position, "{kinds:?}");
        assert!(resumed_position < planned_position, "{kinds:?}");
    }
    let mut trail = store.read_item(&item()).spans.to_vec();
    trail.extend(
        store
            .fleet_spans()
            .into_iter()
            .filter(|span| span.kind == "run_finished" && span.run == Some(12)),
    );
    assert_eq!(fold(&trail).state, Some(ItemState::Answered));

    // The record: closed `resumed`, the closing stamp carried.
    let read = RetryStore::open(store.home())
        .expect("the retry store")
        .load(token)
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read.status, RetryStatus::Resumed);
    assert!(read.ended_at.is_some());

    // A second answer to the same token is refused (the doubled
    // answer's guard): the denial, no run, the record unmoved.
    let mut again = job(997.0);
    again.payload = Some(json!({ "quota_resume": { "token": token } }));
    let mut now = clock(&[2_000.0, 2_005.0, 2_010.0]);
    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &again, 13, None, &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: "quota_resumed".into()
        }
    );
    assert_eq!(agent.build_calls(), 1, "the refused resume never ran");
    let read = RetryStore::open(store.home())
        .expect("the retry store")
        .load(token)
        .expect("the load reads")
        .expect("the record exists");
    assert!(read.ended_at.is_some(), "the closing stamp stands");
}

/// The binding (issue #5037): a resume runs the model the paused run used,
/// whatever leads the chain by then; a switch made since the pause wins.
#[test]
fn a_quota_resume_keeps_its_model_when_the_default_changes(
) -> Result<(), Box<dyn std::error::Error>> {
    use spiral_core::quota::RetryStatus;
    use spiral_store::retry_store::RetryStore;

    for (switch, expected) in [(None, "alpha"), (Some("beta"), "beta")] {
        let store = store(&format!("quota-bound-{expected}"));
        let cfg = config(&["beta", "alpha"]);
        let token = "qr-bound";
        let open = quota_record(
            &item(),
            29,
            token,
            1,
            900,
            (1_600.0, 3_400.0),
            RetryStatus::Open,
        );
        RetryStore::open(store.home())?.save(&open)?;
        if let Some(model) = switch {
            let ts = iso(Some(900.0)).ok_or("no stamp")?;
            let span = spiral_core::model_pin::switch_span(&item(), &[], model, "test", &ts);
            store.append(&span)?;
        }
        let agent = FakeAgentRunner::new()
            .with_build_exit(expected, 0)
            .with_worktree_commits(1);
        let mut resume = job(998.0);
        resume.payload = Some(json!({ "quota_resume": { "token": token } }));
        let ramp: Vec<f64> = (0..40).map(|i| 1000.0 + f64::from(i)).collect();
        let mut now = clock(&ramp);

        run_one(
            &FakeGitHub::new(),
            &agent,
            &store,
            &cfg,
            None,
            None,
            &resume,
            12,
            None,
            &mut now,
        );

        let models: Vec<String> = agent.builder_calls().into_iter().map(|c| c.model).collect();
        assert_eq!(models, [expected]);
    }
    Ok(())
}

/// A bound model the chain no longer offers: a stable code, the wait closed,
/// and no other model substituted.
#[test]
fn a_quota_resume_without_its_model_is_refused_by_code() -> Result<(), Box<dyn std::error::Error>> {
    use spiral_core::quota::RetryStatus;
    use spiral_store::retry_store::RetryStore;

    let store = store("quota-unbound");
    let cfg = config(&["beta"]);
    let token = "qr-unbound";
    let open = quota_record(
        &item(),
        29,
        token,
        1,
        900,
        (1_600.0, 3_400.0),
        RetryStatus::Open,
    );
    RetryStore::open(store.home())?.save(&open)?;
    let agent = FakeAgentRunner::new();
    let gh = FakeGitHub::new();
    let mut resume = job(998.0);
    resume.payload = Some(json!({ "quota_resume": { "token": token } }));
    let mut now = clock(&[1_000.0, 1_001.0, 1_002.0]);

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &resume, 12, None, &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: "quota_resume_model_unavailable".into()
        }
    );
    assert_eq!(agent.build_calls(), 0);
    assert!(item_kinds(&store).iter().any(|kind| kind == "run_denied"));
    let read = RetryStore::open(store.home())?
        .load(token)?
        .ok_or("no record")?;
    assert_eq!(read.status, RetryStatus::Cancelled, "no requeue loop");
    Ok(())
}

/// The cancel (test 3 of issue #158): a payload naming the token ends
/// the wait - the record closes `cancelled`, the item fails in place,
/// and the token's next resume is refused. A cancel naming no open
/// pause is refused without a second move.
#[test]
fn a_cancelled_quota_wait_never_resumes() {
    use spiral_core::quota::RetryStatus;
    use spiral_store::retry_store::RetryStore;

    // The cancel: an open record, closed by the payload's token.
    let cancel_store = store("quota-cancel");
    let cfg = config(&["alpha"]);
    let token = "qr-cancel-me";
    let open = quota_record(
        &item(),
        29,
        token,
        1,
        900,
        (1_600.0, 2_600.0),
        RetryStatus::Open,
    );
    RetryStore::open(cancel_store.home())
        .expect("the retry store")
        .save(&open)
        .expect("the record saves");
    // The pause's own trail: the paused run started, then its
    // `quota_wait` - the fold the cancel's ending joins reads
    // `AwaitingInput`.
    cancel_store
        .append(&span_at(
            "run_started",
            "29",
            iso(Some(800.0)).as_deref(),
            json!({}),
        ))
        .expect("the paused run's start appends");
    cancel_store
        .append(&span_at(
            "quota_wait",
            "29",
            iso(Some(801.0)).as_deref(),
            json!({ "token": token }),
        ))
        .expect("the pause span appends");
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let gh = FakeGitHub::new();
    let mut cancel = job(998.0);
    cancel.payload = Some(json!({ "cancel_quota": token }));
    let mut now = clock(&[1_000.0, 1_005.0, 1_010.0, 1_015.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &cancel_store,
        &cfg,
        None,
        None,
        &cancel,
        30,
        None,
        &mut now,
    );

    assert_eq!(agent.build_calls(), 0, "a cancel never runs");
    assert!(matches!(
        outcome,
        RunOutcome::Denied { repo, .. } if repo == REPO
    ));
    // The record: closed `cancelled`, the fold's ending beside it.
    let read = RetryStore::open(cancel_store.home())
        .expect("the retry store")
        .load(token)
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read.status, RetryStatus::Cancelled);
    assert!(read.ended_at.is_some());
    // The trail: the cancellation's span names the paused run.
    let kinds = item_kinds(&cancel_store);
    assert!(
        kinds.iter().any(|kind| kind == "quota_cancelled"),
        "{kinds:?}"
    );
    // The comment: the cancel's notification names the token.
    assert!(gh.comments().iter().any(|comment| comment
        .body
        .contains("The quota wait was cancelled")
        && comment.body.contains("Reopening the issue")));

    // The cancelled wait's resume is refused: the end named itself,
    // no run, no second move.
    let mut resume = job(997.0);
    resume.payload = Some(json!({ "quota_resume": { "token": token } }));
    let mut now = clock(&[1_100.0, 1_105.0]);
    let outcome = run_one(
        &gh,
        &agent,
        &cancel_store,
        &cfg,
        None,
        None,
        &resume,
        31,
        None,
        &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: "quota_cancelled".into()
        }
    );
    assert_eq!(agent.build_calls(), 0, "the refused resume never ran");
    let spans = cancel_store.read_item(&item()).spans;
    assert!(
        spans
            .iter()
            .any(|span| span.kind == "run_denied"
                && attr(span, "reason") == &json!("quota_cancelled")),
        "{kinds:?}"
    );

    // A cancel naming no open pause: refused too (a token the store
    // never heard of ends without a second move).
    let mut ghost = job(996.0);
    ghost.payload = Some(json!({ "cancel_quota": "qr-unknown" }));
    let mut now = clock(&[1_200.0, 1_205.0]);
    let outcome = run_one(
        &gh,
        &agent,
        &cancel_store,
        &cfg,
        None,
        None,
        &ghost,
        32,
        None,
        &mut now,
    );
    assert!(matches!(outcome, RunOutcome::Denied { .. }), "{outcome:?}");
    let spans = cancel_store.read_item(&item()).spans;
    assert!(
        spans.iter().any(|span| span.kind == "run_denied"
            && attr(span, "reason") == &json!("quota_cancel_refused")),
        "the ghost cancel's denial signed: {:?}",
        spans.iter().map(|span| &span.kind).collect::<Vec<_>>()
    );
}

/// The budget and the horizon (tests 4 and 5 of issue #158): a pause
/// the `[budgets]` maximum refuses (the lineage over the cap) and a
/// window the horizon refuses (a hint of zero names no wait) both
/// fail the walk clean - no pause span, no record, the plain failure
/// the pre-#158 walk always returned.
#[test]
fn a_zero_hint_or_spent_budget_fails_the_walk_clean() {
    use spiral_store::retry_store::RetryStore;

    // The window's horizon: a zero hint parses but names no wait -
    // the pause is refused, the run fails clean.
    let horizon_store = store("quota-horizon");
    let cfg = config(&["alpha"]);
    let dir = temp_dir("quota-horizon-attempts");
    std::fs::create_dir_all(&dir).expect("the transcripts dir");
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_attempt_transcript("alpha", "insufficient_quota: please try again in 0s")
        .with_runs_dir(&dir);
    let gh = FakeGitHub::new();
    let queued = job(1.0);
    let run = run_one(
        &gh,
        &agent,
        &horizon_store,
        &cfg,
        None,
        None,
        &queued,
        5,
        None,
        &mut clock(&[]),
    );
    assert_eq!(
        run,
        RunOutcome::Finished {
            run: 5,
            status: "failed".into()
        }
    );
    let kinds = item_kinds(&horizon_store);
    assert!(
        !kinds.iter().any(|kind| kind == "quota_wait"),
        "no pause span on a refused window: {kinds:?}"
    );
    assert!(
        RetryStore::open(horizon_store.home())
            .ok()
            .and_then(|retries| retries.list().ok())
            .is_some_and(|records| records.is_empty()),
        "no record on a refused window"
    );
    // Operationally stopped, not failed work (issue #5188).
    let view = fold(&horizon_store.read_item(&item()).spans);
    assert_eq!(view.state, Some(ItemState::Blocked));
    assert_eq!(view.blocked_reason.as_deref(), Some("quota_exhausted"));
    let _ = std::fs::remove_dir_all(&dir);

    // The budget: the same live signal, the cap at zero - the first
    // wait is already over the line, the walk fails clean.
    let budget_store = store("quota-budget");
    let mut cfg = config(&["alpha"]);
    cfg.quota_retries = 0;
    let dir = temp_dir("quota-budget-attempts");
    std::fs::create_dir_all(&dir).expect("the transcripts dir");
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_attempt_transcript("alpha", "insufficient_quota: please try again in 30s")
        .with_runs_dir(&dir);
    let gh = FakeGitHub::new();
    let queued = job(1.0);
    let run = run_one(
        &gh,
        &agent,
        &budget_store,
        &cfg,
        None,
        None,
        &queued,
        7,
        None,
        &mut clock(&[]),
    );
    assert_eq!(
        run,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    let kinds = item_kinds(&budget_store);
    assert!(
        !kinds.iter().any(|kind| kind == "quota_wait"),
        "no pause span over the budget: {kinds:?}"
    );
    assert!(
        RetryStore::open(budget_store.home())
            .ok()
            .and_then(|retries| retries.list().ok())
            .is_some_and(|records| records.is_empty()),
        "no record over the budget"
    );
    // Operationally stopped, not failed work (issue #5188).
    let view = fold(&budget_store.read_item(&item()).spans);
    assert_eq!(view.state, Some(ItemState::Blocked));
    assert_eq!(view.blocked_reason.as_deref(), Some("quota_exhausted"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The sweep (test 6 of issue #158): an open wait past its deadline
/// expires (the record closes, the item fails in place, the comment
/// names the deadline); an open wait past its reset with nobody
/// holding it requeues from its own payload; a still-fresh wait is
/// nobody's move.
#[test]
fn the_quota_sweep_expires_a_stale_wait_and_requeues_a_due_one() {
    use spiral_core::quota::RetryStatus;
    use spiral_store::retry_store::RetryStore;

    let store = store("quota-sweep");
    let cfg = config(&["alpha"]);
    let gh = FakeGitHub::new();
    let now = 2_000.0;
    let expired_item = "masoudghanbarii/spiral#41"
        .parse::<ItemRef>()
        .expect("the item");
    let due_item = "masoudghanbarii/spiral#42"
        .parse::<ItemRef>()
        .expect("the item");
    let fresh_item = "masoudghanbarii/spiral#43"
        .parse::<ItemRef>()
        .expect("the item");
    let expired_record = quota_record(
        &expired_item,
        5,
        "qr-expired",
        1,
        100,
        (1_200.0, 1_400.0),
        RetryStatus::Open,
    );
    let mut due_record = quota_record(
        &due_item,
        6,
        "qr-due",
        2,
        100,
        (1_500.0, 3_400.0),
        RetryStatus::Open,
    );
    // The restart's snapshot: the pause carried the queued payload,
    // the requeue reads it (the issue's material rides again).
    due_record.payload = Some(json!({ "item": "masoudghanbarii/spiral#42", "keep": true }));
    let fresh_record = quota_record(
        &fresh_item,
        7,
        "qr-fresh",
        1,
        9_000,
        (3_500.0, 5_400.0),
        RetryStatus::Open,
    );
    let retries = RetryStore::open(store.home()).expect("the retry store");
    for record in [&expired_record, &due_record, &fresh_record] {
        retries.save(record).expect("the record saves");
    }

    let queue = JobQueue::new();
    let moved = sweep_quota_retries(&queue, &gh, &store, &cfg, now);

    assert_eq!(moved, 2, "the expiry and the requeue, counted");
    // The stale wait: expired - the record closed, the span and the
    // comment on the item the wait belonged to.
    let read = retries
        .load("qr-expired")
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read.status, RetryStatus::Expired);
    let expired_trail = store.read_item(&expired_item);
    assert!(
        expired_trail
            .spans
            .iter()
            .any(|span| span.kind == "quota_expired" && span.attrs["token"] == json!("qr-expired")),
        "{:?}",
        expired_trail
            .spans
            .iter()
            .map(|span| &span.kind)
            .collect::<Vec<_>>()
    );
    assert!(gh
        .comments()
        .iter()
        .any(|comment| comment.body.contains("The quota wait expired")
            && comment.body.contains(read.deadline.as_str())));
    // The due wait: requeued from the record's own payload, the
    // resume request stamped on it.
    let read = retries
        .load("qr-due")
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read.status, RetryStatus::Open, "a requeue never closes");
    let (job, _) = queue.try_pop().expect("the requeued job");
    assert_eq!(job.item, due_item);
    assert_eq!(job.event, "retry");
    assert_eq!(job.action, "requeue");
    assert_eq!(job.delivery, "qr-due");
    assert_eq!(
        job.payload,
        Some(json!({
            "item": "masoudghanbarii/spiral#42",
            "keep": true,
            "quota_resume": {"token": "qr-due"},
        }))
    );
    assert!(queue.try_pop().is_none(), "the fresh wait requeued nothing");
    // The fresh wait: untouched, still open.
    assert_eq!(
        retries
            .load("qr-fresh")
            .expect("the load reads")
            .expect("the record exists")
            .status,
        RetryStatus::Open
    );
}

/// The serve loop's quota side line (test 7 of issue #158): the first
/// run's walk ends on a live provider quota with nothing started - the
/// pause is recorded (the `quota_wait` span, the record, the
/// checkpoint status) and the job parks until the window passes; the
/// loop then requeues it as a fresh run carrying the resume request -
/// the same worktree, the resume's prompt - whose walk ends on the
/// quota again and is counted as attempt 2, paused on its own record.
#[test]
fn the_serve_loop_parks_a_quota_wait_and_requeues_the_run_for_its_window() {
    use spiral_core::quota::RetryStatus;
    use spiral_core::state::{fold, ItemState};
    use spiral_store::retry_store::RetryStore;

    let ts = iso(Some(0.0)).expect("the stamp");
    let dir = temp_dir("quota-serve-attempts");
    std::fs::create_dir_all(&dir).expect("the transcripts dir");
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_attempt_transcript(
            "alpha",
            "the step failed: insufficient_quota - quota_exceeded, \
             please try again in 30s",
        )
        .with_runs_dir(&dir);
    let store = store("quota-serve");
    let cfg = config(&["alpha"]);
    // The serving line: one item whose walk keeps hitting the quota.
    let queue = JobQueue::new();
    let pause_job = job_for(41, 1.0);
    let (pause_run, _) = queue.push(pause_job.clone());
    queued_onto(&store, &pause_job, &ts);
    let gh = FakeGitHub::new();
    // A rising ramp, 10s a call: the runs' several clock reads, the
    // idle iterations' two, the windows the wait and the park cross.
    let ramp: Vec<f64> = (0..600).map(|i| 1000.0 + 10.0 * f64::from(i)).collect();
    let mut now = clock(&ramp);
    // The stop: both waits' records on the store - the first run's
    // pause and the requeued run's own pause - with a hard iteration
    // ceiling the ramp and the assertions ride well inside.
    let mut stop = {
        let store = &store;
        let mut iterations = 0u64;
        move || {
            iterations += 1;
            if iterations > 400 {
                return true;
            }
            RetryStore::open(store.home())
                .ok()
                .and_then(|retries| retries.list().ok())
                .is_some_and(|records| records.len() >= 2)
        }
    };

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    // A pause parks (the park arm's continue skips the served count,
    // the #160 park's precedent): both walks paused - the loop served
    // nothing to completion, and the two walks are the builder calls.
    assert_eq!(served, 0, "a pause parks, it is never a completion");
    assert_eq!(agent.build_calls(), 2, "both walks built once");
    assert!(
        queue.current().is_none(),
        "the second pause released the slot too"
    );

    // The store: two records - the first wait resumed by the
    // requeued run, the second wait open, its lineage counted.
    let records = RetryStore::open(store.home())
        .expect("the retry store")
        .list()
        .expect("the listing");
    assert_eq!(records.len(), 2);
    let resumed_record = records
        .iter()
        .find(|record| record.status == RetryStatus::Resumed)
        .expect("the resumed record");
    assert_eq!(resumed_record.attempt, 1, "the first pause");
    assert_eq!(resumed_record.run, pause_run, "the paused run's record");
    let open_record = records
        .iter()
        .find(|record| record.status == RetryStatus::Open)
        .expect("the open record");
    assert_eq!(
        open_record.attempt, 2,
        "the lineage carried through the resume: {}",
        open_record.token
    );
    assert_ne!(open_record.run, pause_run, "a fresh run id");
    assert_eq!(
        resumed_record.worktree, open_record.worktree,
        "the same worktree"
    );

    // The requeued walk's evidence: the resume request rode its
    // payload - the prompt tail names the token, and both runs
    // built inside the pause's worktree.
    let calls = agent.builder_calls();
    assert!(
        calls[1].prompt.contains(&format!(
            "Resumed after quota wait `{}`",
            resumed_record.token
        )),
        "the requeued walk resumed: {}",
        calls[1].prompt
    );
    assert_eq!(calls[1].worktree, calls[0].worktree);

    // The trail: two quotas' waits, the second's attempt the carried
    // 2; the fold ends waiting (the second pause holds the item).
    let spans = store.read_item(&item()).spans;
    let waits: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "quota_wait")
        .collect();
    assert_eq!(waits.len(), 2, "{:?}", agent.builder_calls().len());
    assert_eq!(attr(waits[0], "attempt"), &json!(1));
    assert_eq!(attr(waits[1], "attempt"), &json!(2));
    assert_eq!(
        attr(waits[1], "token"),
        &json!(open_record.token),
        "the second pause mints its own token"
    );
    assert_eq!(fold(&spans).state, Some(ItemState::Blocked));

    // The fleet records both walks' checkpoint faces.
    let finishes: Vec<_> = store
        .fleet_spans()
        .into_iter()
        .filter(|span| span.kind == "run_finished" && attr(span, "status") == &json!("checkpoint"))
        .collect();
    assert_eq!(finishes.len(), 2);

    // The two pauses' comments: each names its own token, the second
    // its carried attempt.
    let all_comments = gh.comments();
    let pause_comments: Vec<_> = all_comments
        .iter()
        .filter(|comment| comment.body.contains("paused on a provider quota"))
        .collect();
    assert_eq!(pause_comments.len(), 2, "{:?}", gh.comments().len());
    for (comment, record) in pause_comments
        .iter()
        .zip([resumed_record, open_record].iter())
    {
        assert!(
            comment.body.contains(&format!("`{}`", record.token)),
            "{}",
            comment.body
        );
        assert!(
            comment.body.contains(&format!(
                "attempt {} of this task's quota waits",
                record.attempt
            )),
            "{}",
            comment.body
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------- the plugin reference gates (#293)

/// The source identifier the plugin tests reference: the shorthand
/// grammar's shape.
const PLUGIN_SOURCE: &str = "github:octo/lint-plugin";

/// A config with the plugin half wired: the target's references keyed
/// by `owner/repo` (the map `identity_targets` keys by) and the catalog
/// directory the dispatch re-reads.
fn config_with_plugins(
    chain: &[&str],
    refs: Vec<spiral_core::plugins::PluginRef>,
    catalog_dir: std::path::PathBuf,
) -> RunnerConfig {
    let mut refs_by_repo = std::collections::BTreeMap::new();
    refs_by_repo.insert(REPO.to_string(), refs);
    let mut cfg = config(chain);
    cfg.plugin_refs = refs_by_repo;
    cfg.plugin_catalog = Some(catalog_dir);
    cfg
}

/// The catalog dir with one document: the row, under the only source
/// the tests reference, the healthy state carries one more revision
/// than the factory's pin, the cache identifier the failure spans
/// name, and the transport failure's recorded detail.
fn plugin_catalog(
    label: &str,
    row: spiral_store::plugin_catalog::CatalogSource,
    secrets: std::collections::BTreeMap<String, spiral_store::plugin_catalog::CatalogSecret>,
) -> (
    std::path::PathBuf,
    spiral_store::plugin_catalog::PluginCatalog,
) {
    let dir = temp_dir(label);
    let catalog = spiral_store::plugin_catalog::PluginCatalog::open_dir(&dir).unwrap();
    catalog
        .put(spiral_store::plugin_catalog::CatalogDocument {
            schema_version: 1,
            sources: vec![row],
            secrets,
        })
        .unwrap();
    (dir, catalog)
}

/// One healthy source row: reachable, authenticated, revisions ahead
/// of the factory's pin, cached.
fn healthy_source() -> spiral_store::plugin_catalog::CatalogSource {
    spiral_store::plugin_catalog::CatalogSource {
        source: PLUGIN_SOURCE.into(),
        revisions: vec!["v1.2.4".into()],
        cached_as: Some("cache-lint-7".into()),
        ..Default::default()
    }
}

/// The reference the tests dispatch: pinned one revision behind the
/// catalog's resolved state, secret'd.
fn plugin_ref() -> spiral_core::plugins::PluginRef {
    spiral_core::plugins::PluginRef {
        name: "lint".into(),
        source: PLUGIN_SOURCE.into(),
        revision: Some("v1.2.3".into()),
        secret: Some("LINT_API_TOKEN".into()),
    }
}

/// The dispatch's denial: one item span, kind `run_denied`.
fn denial(store: &TraceStore) -> spiral_core::span::Span {
    let trail = store.read_item(&item());
    assert!(!trail.spans.is_empty(), "the denial is on the trail");
    trail.spans[0].clone()
}

#[test]
fn a_revision_off_the_resolved_state_is_denied_at_dispatch_and_never_falls_back() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("plugin-revision");
    let (dir, _catalog) =
        plugin_catalog("plugin-revision-cat", healthy_source(), Default::default());
    let cfg = config_with_plugins(
        &["alpha"],
        vec![spiral_core::plugins::PluginRef {
            name: "lint".into(),
            source: PLUGIN_SOURCE.into(),
            revision: Some("v1.2.3".into()),
            secret: None,
        }],
        dir.clone(),
    );
    let mut now = clock(&[1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.to_string(),
            reason: "plugin_unresolved".to_string(),
        }
    );
    // The pin the resolved state does not carry is named, never
    // replaced by a default revision: the agent is never invoked.
    assert_eq!(agent.build_calls(), 0, "no silent fallback to a default");
    let denied = denial(&store);
    assert_eq!(denied.kind, "run_denied");
    assert_eq!(attr(&denied, "reason"), &json!("plugin_unresolved"));
    assert_eq!(
        attr(&denied, "error_class"),
        &json!("revision_not_available")
    );
    assert_eq!(attr(&denied, "plugin"), &json!("lint"));
    assert_eq!(attr(&denied, "source"), &json!(PLUGIN_SOURCE));
    assert_eq!(attr(&denied, "revision"), &json!("v1.2.3"));
    // The cached identifier the catalog holds rides the span too: the
    // operator sees the cache against the pin, and a checkout failure
    // is explicit here, never a silent re-fetch.
    assert_eq!(attr(&denied, "cached_as"), &json!("cache-lint-7"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unexpanded_secret_denies_the_dispatch_and_names_its_reference() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("plugin-secret");
    // The source itself is healthy; the secret-expansion table carries
    // no entry for the reference the factory names.
    let (dir, _catalog) = plugin_catalog("plugin-secret-cat", healthy_source(), Default::default());
    let cfg = config_with_plugins(
        &["alpha"],
        vec![spiral_core::plugins::PluginRef {
            name: "lint".into(),
            source: PLUGIN_SOURCE.into(),
            revision: None,
            secret: Some("LINT_API_TOKEN".into()),
        }],
        dir.clone(),
    );
    let mut now = clock(&[1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.to_string(),
            reason: "plugin_unresolved".to_string(),
        }
    );
    assert_eq!(agent.build_calls(), 0, "the expansion is the server's");
    let denied = denial(&store);
    assert_eq!(denied.kind, "run_denied");
    assert_eq!(
        attr(&denied, "error_class"),
        &json!("secret_expansion_failed")
    );
    // The specific reference is named - never the material, and no
    // generic `plugin failed` prose.
    assert_eq!(attr(&denied, "secret"), &json!("LINT_API_TOKEN"));
    assert_eq!(attr(&denied, "plugin"), &json!("lint"));
    let detail = attr(&denied, "detail").as_str().expect("the detail");
    assert!(
        detail.contains("LINT_API_TOKEN"),
        "the failing reference is named in the detail: {detail}"
    );
    assert!(
        !detail.to_lowercase().contains("token:"),
        "no secret material: {detail}"
    );
    // A secret failure names no source: it decides before resolution.
    assert!(denied.attrs.get("source").is_none(), "{:?}", denied.attrs);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_dispatch_denial_fetches_nothing_and_leaves_the_catalog_untouched() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("plugin-unreachable");
    // The source's transport is down, with the resolution's recorded
    // detail; the run is denied off the snapshot alone.
    let (dir, _catalog) = plugin_catalog(
        "plugin-unreachable-cat",
        spiral_store::plugin_catalog::CatalogSource {
            source: PLUGIN_SOURCE.into(),
            revisions: vec!["v1.2.4".into()],
            transport: spiral_store::plugin_catalog::CatalogTransport::Unreachable,
            detail: "the relay's last attempt timed out after 30s (refused 3 times in a row)"
                .into(),
            ..Default::default()
        },
        Default::default(),
    );
    let before = std::fs::read(dir.join("catalog.json")).expect("the catalog document reads");
    let cfg = config_with_plugins(
        &["alpha"],
        vec![spiral_core::plugins::PluginRef {
            name: "lint".into(),
            source: PLUGIN_SOURCE.into(),
            revision: None,
            secret: None,
        }],
        dir.clone(),
    );
    let mut now = clock(&[1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.to_string(),
            reason: "plugin_unresolved".to_string(),
        }
    );
    // Nothing was fetched at run time: zero GitHub interactions at
    // all, the store's snapshot alone decided - no lazy resolution
    // ever races the queue.
    assert_eq!(gh.calls(), 0, "no fetch at the dispatch");
    assert_eq!(gh.comments(), Vec::new());
    assert_eq!(agent.build_calls(), 0);
    // And the catalog's document is byte-identical: the validation
    // only ever reads, writes nothing back.
    let after = std::fs::read(dir.join("catalog.json")).expect("the document reads again");
    assert_eq!(before, after, "the catalog sits untouched");
    let denied = denial(&store);
    assert_eq!(denied.kind, "run_denied");
    assert_eq!(attr(&denied, "error_class"), &json!("network_unreachable"));
    let detail = attr(&denied, "detail").as_str().expect("the detail");
    assert!(
        detail.contains("timed out after 30s"),
        "the transport's detail rides whole: {detail}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_reference_that_resolves_never_denies_the_dispatch() {
    // The healthy row: the factory's pin inside the resolved state's
    // revisions, the secret reference the expansion table resolves.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("plugin-healthy");
    let (dir, _catalog) = plugin_catalog(
        "plugin-healthy-cat",
        spiral_store::plugin_catalog::CatalogSource {
            source: PLUGIN_SOURCE.into(),
            revisions: vec!["v1.2.4".into(), "v1.2.3".into()],
            cached_as: Some("cache-lint-7".into()),
            ..Default::default()
        },
        [(
            "LINT_API_TOKEN".to_string(),
            spiral_store::plugin_catalog::CatalogSecret::default(),
        )]
        .into_iter()
        .collect(),
    );
    let cfg = config_with_plugins(&["alpha"], vec![plugin_ref()], dir.clone());
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    // The resolved reference reads nothing at the dispatch - no gate
    // span, no denial - and the run proceeds exactly as the pre-#293
    // dispatch did.
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    let trail = store.read_item(&item());
    let kinds: Vec<_> = trail.spans.iter().map(|span| span.kind.as_str()).collect();
    assert!(
        !kinds.contains(&"run_denied"),
        "a resolved reference denies nothing: {kinds:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------- held child results (#4686)

use spiral_core::quota::{RetryCheckpoint, RetryStatus};
use spiral_core::quota_hold::{HoldResume, HoldState, PauseState};
use spiral_core::state::{fold, ItemView};
use spiral_store::retry_store::RetryStore;

/// A parent on `#41` and its children, driven run by run on one store.
struct Family {
    store: TraceStore,
    cfg: RunnerConfig,
    gh: FakeGitHub,
    dir: PathBuf,
    /// The clock: every read moves it a second.
    now: f64,
}

impl Family {
    fn new(label: &str) -> Self {
        let dir = temp_dir(&format!("{label}-attempts"));
        std::fs::create_dir_all(&dir).expect("the transcripts dir");
        Family {
            store: store(label),
            cfg: config(&["alpha"]),
            gh: FakeGitHub::new(),
            dir,
            now: 1_000.0,
        }
    }

    fn run(&mut self, agent: &FakeAgentRunner, job: &IntakeJob, run: u64) -> RunOutcome {
        let clock = &mut self.now;
        let mut now = || {
            *clock += 1.0;
            *clock
        };
        run_one(
            &self.gh,
            agent,
            &self.store,
            &self.cfg,
            None,
            None,
            job,
            run,
            None,
            &mut now,
        )
    }

    /// An agent the provider refuses with `words`.
    fn limited(&self, words: &str) -> FakeAgentRunner {
        FakeAgentRunner::new()
            .with_build_exit("alpha", 1)
            .with_attempt_transcript("alpha", words)
            .with_runs_dir(&self.dir)
    }

    /// Run `run` of `number` pauses on its limit; answers the token.
    fn pause_as(&mut self, number: u64, run: u64, words: &str) -> String {
        let agent = self.limited(words);
        match self.run(&agent, &job_for(number, 1.0), run) {
            RunOutcome::QuotaPaused { token, .. } => token,
            other => panic!("expected a quota pause, got {other:?}"),
        }
    }

    fn pause(&mut self, run: u64) -> String {
        self.pause_as(41, run, "insufficient_quota: try again in 30m")
    }

    /// The intake's stamp: `number` was created by `run`, just now.
    fn create_child(&self, number: u64, run: u64) {
        let mut span = queued_span(
            &job_for(number, self.now),
            &iso(Some(self.now)).expect("the stamp"),
            "test-factory",
        );
        span.created_by_run = Some(run);
        self.store.append(&span).expect("the child's span appends");
    }

    fn finish_child(&mut self, number: u64, run: u64) {
        let outcome = self.run(&working(), &job_for(number, self.now), run);
        assert!(
            matches!(&outcome, RunOutcome::Finished { status, .. } if status == "success"),
            "{outcome:?}"
        );
    }

    fn resume(&mut self, agent: &FakeAgentRunner, token: &str, run: u64) -> RunOutcome {
        let mut resume = job(self.now);
        resume.payload = Some(json!({ "quota_resume": { "token": token } }));
        self.run(agent, &resume, run)
    }

    fn sweep(&self, queue: &JobQueue) -> usize {
        sweep_quota_retries(queue, &self.gh, &self.store, &self.cfg, self.now)
    }

    fn view(&self, number: u64) -> ItemView {
        fold(&self.store.read_item(&job_for(number, 0.0).item).spans)
    }

    fn states(&self) -> Vec<HoldState> {
        let view = self.view(41);
        view.held_children.iter().map(|hold| hold.state).collect()
    }

    fn record(&self, token: &str) -> RetryCheckpoint {
        RetryStore::open(self.store.home())
            .expect("the retry store")
            .load(token)
            .expect("the record reads")
            .expect("the record exists")
    }

    fn change(&self, token: &str, change: impl FnOnce(&mut RetryCheckpoint)) {
        RetryStore::open(self.store.home())
            .expect("the retry store")
            .update_open(token, change)
            .expect("the record writes")
            .expect("the wait is open");
    }

    fn count(&self, kind: &str) -> usize {
        let spans = self.store.read_item(&item()).spans;
        spans.iter().filter(|span| span.kind == kind).count()
    }

    fn said(&self, words: &str) -> bool {
        self.gh.comments().iter().any(|c| c.body.contains(words))
    }

    /// Every hold reached a person, for `reason`.
    fn assert_released(&self, reason: &str, held: usize) {
        let holds = self.view(41).held_children;
        assert_eq!(holds.len(), held, "{holds:?}");
        for hold in &holds {
            assert_eq!(hold.state, HoldState::Released);
            assert_eq!(hold.owner.as_deref(), Some("masoudghanbarii"));
            assert_eq!(hold.released_reason.as_deref(), Some(reason));
        }
        assert!(self.said(&format!("(`{reason}`). Owner: masoudghanbarii")));
    }
}

/// An agent whose run lands work.
fn working() -> FakeAgentRunner {
    FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
}

/// The synthetic parent and three children (the issue's final check):
/// pause, hold across a restart, resume. No child completion wakes the
/// parent, one job resumes it, its one prompt carries all three results.
#[test]
fn three_held_children_reach_a_paused_parent_in_exactly_one_turn() {
    let mut family = Family::new("hold-family");
    let agent = family.limited("insufficient_quota: try again in 30m");
    // The children appear while the parent's run is in flight.
    let parent_queue = JobQueue::new();
    family
        .store
        .append(&span_at(
            "run_started",
            "900",
            iso(Some(990.0)).as_deref(),
            json!({}),
        ))
        .expect("the in-flight parent's start");
    for number in [51, 52, 53] {
        family.create_child(number, 900);
    }
    let outcome = family.run(&agent, &job(1.0), 900);
    let RunOutcome::QuotaPaused { token, .. } = outcome else {
        panic!("expected a pause, got {outcome:?}");
    };
    let paused = family.view(41).quota_pause.expect("the paused state");
    assert_eq!(paused.state, PauseState::UntilReset);
    assert!(paused.reset_at.is_some());

    family.gh = FakeGitHub::new().with_comments(
        REPO,
        52,
        vec![format!(
            "· run 902 · · summary\nThe parser now accepts tabs.\n{}\nLast line.",
            "Detail. ".repeat(100)
        )],
    );
    let runs_before = family.view(41).runs.clone();
    for (number, run) in [(51, 901), (52, 902), (53, 903)] {
        family.finish_child(number, run);
        assert_eq!(family.sweep(&parent_queue), 0, "a completion wakes nothing");
    }
    assert!(parent_queue.try_pop().is_none());
    assert_eq!(family.view(41).runs, runs_before, "the parent never ran");
    assert_eq!(family.count("child_result_held"), 3);
    assert_eq!(family.view(41).quota_pause.expect("paused").held, 3);

    // The restart: a store reopened on the same home, an empty queue.
    family.store = TraceStore::open(family.store.home()).expect("the store reopens");
    assert_eq!(family.states(), [HoldState::Held; 3]);
    family.now = family.record(&token).reset_at_epoch + 1.0;
    let queue = JobQueue::new();
    assert_eq!(family.sweep(&queue), 1);
    assert_eq!(
        family.sweep(&queue),
        0,
        "a queued resume is not queued twice"
    );
    let (resume, run) = queue.try_pop().expect("the one resume");
    assert!(queue.try_pop().is_none());

    let agent = working();
    let outcome = family.run(&agent, &resume, run);
    assert!(matches!(&outcome, RunOutcome::Finished { status, .. } if status == "success"));
    assert_eq!(agent.build_calls(), 1, "one turn");
    let prompt = &agent.builder_calls()[0].prompt;
    assert!(
        prompt.contains("Results held while you were paused (3)"),
        "{prompt}"
    );
    for number in [51, 52, 53] {
        assert!(prompt.contains(&format!("`{REPO}#{number}`")), "{prompt}");
    }
    assert!(prompt.contains("The parser now accepts tabs."), "{prompt}");
    assert!(prompt.contains("Last line."), "the whole report: {prompt}");
    assert_eq!(family.count("result_digest_delivered"), 1);
    assert_eq!(family.states(), [HoldState::Delivered; 3]);
    assert_eq!(family.view(41).quota_pause, None);
    let failed = family
        .store
        .fleet_spans()
        .into_iter()
        .any(|span| span.kind == "run_finished" && span.attrs["status"] == json!("failed"));
    assert!(!failed, "no failed parent run");
    // Settled for good: nothing is left for a later sweep.
    assert_eq!(family.sweep(&queue), 0);
    let _ = std::fs::remove_dir_all(&family.dir);
}

/// A finished child whose parent is not paused is nobody's hold, and
/// neither is a stranger that shares the paused run's number.
#[test]
fn only_a_paused_parents_own_child_is_held() {
    let mut family = Family::new("hold-stranger");
    let token = family.pause(910);
    // Created long after run 910 paused: another process's run 910.
    family.now += 3_600.0;
    family.create_child(51, 910);
    family.finish_child(51, 911);
    // Created by nobody.
    family.finish_child(52, 912);
    assert_eq!(family.count("child_result_held"), 0);
    assert_eq!(family.record(&token).status, RetryStatus::Open);
}

/// A new run of the parent invalidates the resume armed for the old one,
/// loudly, and the results it would have delivered go to a person.
#[test]
fn a_replaced_parent_run_invalidates_its_armed_resume() {
    let mut family = Family::new("hold-replaced");
    let token = family.pause(920);
    family.create_child(51, 920);
    family.finish_child(51, 921);

    let agent = working();
    family.run(&agent, &job(family.now), 922);

    assert_eq!(family.record(&token).status, RetryStatus::Superseded);
    let spans = family.store.read_item(&item()).spans;
    let ended = spans
        .iter()
        .find(|span| span.kind == "quota_superseded")
        .expect("the recorded reason");
    assert_eq!(attr(ended, "reason"), &json!("parent_run_replaced"));
    assert_eq!(attr(ended, "replaced_by"), &json!(922));
    assert!(family.said("Run 922 replaced run 920"));
    family.assert_released("parent_run_replaced", 1);

    // The armed resume fires anyway: refused by name, nothing runs.
    let outcome = family.resume(&agent, &token, 923);
    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: "quota_superseded".into()
        }
    );
    assert_eq!(agent.build_calls(), 1);
}

/// A cancelled resume tells every level: its own holds go to a person,
/// and the paused grandparent holds the ending as this item's result.
#[test]
fn a_cancelled_resume_strands_no_nested_parent() {
    let mut family = Family::new("hold-nested");
    // #60 is the grandparent, #41 its child, #51 the grandchild.
    let top = family.pause_as(60, 930, "insufficient_quota: try again in 2h");
    family.create_child(41, 930);
    let token = family.pause(931);
    family.create_child(51, 931);
    family.finish_child(51, 932);
    // The operator's request; the sweep acts on it before the window.
    family.change(&token, |open| {
        open.cancel_requested_at = Some("asked".into())
    });
    let queue = JobQueue::new();
    assert_eq!(family.sweep(&queue), 1);

    assert_eq!(family.record(&token).status, RetryStatus::Cancelled);
    family.assert_released("quota_cancelled", 1);
    let above = family.view(60);
    assert_eq!(above.held_children.len(), 1);
    assert_eq!(above.held_children[0].child_item, ITEM);
    assert_eq!(above.held_children[0].status, "quota_cancelled");
    assert_eq!(family.record(&top).status, RetryStatus::Open);
    assert!(queue.try_pop().is_none(), "the cancel wakes nobody");
}

/// A resumed run that fails, and one that is lost, both hand their
/// results to a person.
#[test]
fn a_failed_or_lost_resume_releases_what_it_was_handed() {
    let mut family = Family::new("hold-failed");
    let token = family.pause(940);
    family.create_child(51, 940);
    family.finish_child(51, 941);
    let broken = FakeAgentRunner::new().with_build_exit("alpha", 1);
    let outcome = family.resume(&broken, &token, 942);
    assert!(matches!(&outcome, RunOutcome::Finished { status, .. } if status == "failed"));
    family.assert_released("resume_failed", 1);

    // The lost one: the record says handed over, no run finished.
    let mut family = Family::new("hold-lost");
    let token = family.pause(943);
    family.create_child(51, 943);
    family.finish_child(51, 944);
    let holds = spiral_exec::quota_hold::Holds {
        github: &family.gh,
        store: &family.store,
        marker: "",
        factory_version: "test-factory",
    };
    let (_, handed) = holds
        .deliver(&item(), &token, 945, "2026-12-27T00:00:00Z")
        .expect("the wait was open");
    assert_eq!(handed.len(), 1);
    assert!(
        holds
            .deliver(&item(), &token, 946, "2026-12-27T00:00:01Z")
            .is_none(),
        "a settled wait delivers once"
    );
    assert_eq!(family.sweep(&JobQueue::new()), 1);
    family.assert_released("resume_interrupted", 1);
    assert_eq!(family.sweep(&JobQueue::new()), 0);
}

/// A resumed run refused by the same limit never read its prompt: the
/// next wait holds the results, and its resume delivers them.
#[test]
fn a_second_pause_keeps_the_results_for_the_next_resume() {
    let mut family = Family::new("hold-again");
    let first = family.pause(950);
    family.create_child(51, 950);
    family.create_child(52, 950);
    family.finish_child(51, 951);
    let limited = family.limited("insufficient_quota: try again in 30m");
    let RunOutcome::QuotaPaused { token: second, .. } = family.resume(&limited, &first, 952) else {
        panic!("expected the second pause");
    };
    assert_eq!(family.states(), [HoldState::Held]);
    // A child of the lineage's first run still finds the second wait.
    family.finish_child(52, 953);
    assert_eq!(family.view(41).quota_pause.expect("paused").held, 2);
    assert_eq!(family.sweep(&JobQueue::new()), 0, "nothing was lost");

    let agent = working();
    family.resume(&agent, &second, 954);
    assert!(agent.builder_calls()[0]
        .prompt
        .contains("Results held while you were paused (2)"));
    assert_eq!(family.states(), [HoldState::Delivered; 2]);
}

/// A limit with no reset time is its own state, and it ends: the operator
/// can run it now, and the deadline releases what nobody claimed.
#[test]
fn a_hold_with_no_reset_time_is_visible_and_bounded() {
    let mut family = Family::new("hold-no-reset");
    let token = family.pause_as(41, 960, "insufficient_quota: billing hard limit");
    family.create_child(51, 960);
    family.finish_child(51, 961);
    let paused = family.view(41).quota_pause.expect("the paused state");
    assert_eq!(paused.state, PauseState::NoReset);
    assert_eq!(paused.reset_at, None, "no reset is claimed");
    assert!(!paused.next_attempt_at.is_empty());
    assert!(family.said("named no reset time"));

    // The escape: `spiral holds resume` makes the wait due.
    let queue = JobQueue::new();
    assert_eq!(family.sweep(&queue), 0);
    let now = family.now;
    let before = family.record(&token);
    family.change(&token, |open| open.reset_at_epoch = now);
    assert_eq!(family.sweep(&queue), 1);
    assert!(queue.try_pop().is_some());

    // The bound: unclaimed, it expires and names an owner.
    family.now = before.deadline_epoch + 1.0;
    assert_eq!(family.sweep(&queue), 1);
    assert_eq!(family.record(&token).status, RetryStatus::Expired);
    family.assert_released("quota_expired", 1);
}

/// The real loop, parked on an empty queue: a due wait whose only trace is
/// its record (a restart) is queued by the sweep and run once, with its
/// held result and the job's own owner and model.
#[test]
fn the_idle_serve_loop_runs_a_due_wait_it_found_in_the_store() {
    let mut family = Family::new("hold-serve");
    let agent = family.limited("insufficient_quota: try again in 30m");
    let mut parent = job(1.0);
    parent.owner = Some("ops@example.test".into());
    parent.model = Some("alpha".into());
    let RunOutcome::QuotaPaused { token, .. } = family.run(&agent, &parent, 990) else {
        panic!("expected the pause");
    };
    family.create_child(51, 990);
    family.finish_child(51, 991);
    assert_eq!(family.record(&token).job.owner, parent.owner);
    assert_eq!(family.record(&token).job.model, parent.model);

    let queue = JobQueue::new();
    let agent = working();
    let clock = RefCell::new(family.record(&token).reset_at_epoch);
    let mut now = || {
        *clock.borrow_mut() += 1.0;
        *clock.borrow()
    };
    let mut looks = 0;
    let mut stop = || {
        looks += 1;
        looks > 200 || agent.build_calls() > 0
    };
    let served = serve(
        &queue,
        &family.gh,
        &agent,
        &family.store,
        &family.cfg,
        None,
        &mut stop,
        &mut now,
        true,
        None,
    );
    assert_eq!(served, 1);
    assert_eq!(agent.build_calls(), 1);
    assert!(agent.builder_calls()[0]
        .prompt
        .contains("held while you were paused (1)"));
    assert_eq!(family.states(), [HoldState::Delivered]);
}

/// A line that never goes idle still acts on an operator's cancel, and a
/// cancel that lands after the resume was let through still wins.
#[test]
fn an_operators_cancel_is_never_overtaken() {
    let mut family = Family::new("hold-busy-cancel");
    let token = family.pause(992);
    family.create_child(51, 992);
    family.finish_child(51, 993);
    family.change(&token, |open| {
        open.cancel_requested_at = Some("asked".into())
    });
    let holds = spiral_exec::quota_hold::Holds {
        github: &family.gh,
        store: &family.store,
        marker: "",
        factory_version: "test-factory",
    };
    assert!(holds
        .deliver(&item(), &token, 994, "2026-12-27T00:00:00Z")
        .is_none());
    assert_eq!(family.count("quota_resumed"), 0, "nothing was started");

    // One other job waits, and the loop stops after it: never idle.
    let queue = JobQueue::new();
    queue.push(job_for(70, family.now));
    let agent = working();
    let mut stop = || agent.build_calls() > 0;
    let clock = RefCell::new(family.now);
    let mut now = || {
        *clock.borrow_mut() += 1.0;
        *clock.borrow()
    };
    serve(
        &queue,
        &family.gh,
        &agent,
        &family.store,
        &family.cfg,
        None,
        &mut stop,
        &mut now,
        false,
        None,
    );
    assert_eq!(family.record(&token).status, RetryStatus::Cancelled);
    family.assert_released("quota_cancelled", 1);
}

/// A confirmed resume the runner refuses (here: no checkout) is tried once
/// per interval; the jobs behind it get their turn.
#[test]
fn a_refused_resume_does_not_starve_the_line() {
    let mut family = Family::new("hold-starve");
    let token = family.pause(995);
    let now_s = family.now;
    family.change(&token, |open| {
        open.confirmed_at = Some("yes".into());
        open.reset_at_epoch = now_s;
    });
    family.cfg.home.repos.clear();
    let queue = JobQueue::new();
    queue.push(job_for(70, now_s));
    let mut looks = 0;
    let mut stop = || {
        looks += 1;
        looks > 10 || !queue.contains_item(&job_for(70, 0.0).item)
    };
    let mut now = || now_s + 1.0;
    serve(
        &queue,
        &family.gh,
        &working(),
        &family.store,
        &family.cfg,
        None,
        &mut stop,
        &mut now,
        false,
        None,
    );
    assert!(looks <= 10, "the other job was served");
}

/// A child made before the parent paused on a question belongs to the
/// same item's later pause on a limit.
#[test]
fn a_child_of_an_earlier_pause_on_a_question_is_held_too() {
    let mut family = Family::new("hold-question");
    let stamp = |at: f64| iso(Some(at)).unwrap_or_default();
    let started = span_at("run_started", "996", Some(&stamp(family.now)), json!({}));
    let asked = spiral_core::runner::checkpoint_span(
        &item(),
        996,
        "cp-1",
        &spiral_core::checkpoint::CheckpointRequest {
            question: "Which one?".into(),
            position: "step 2".into(),
            timeout_s: None,
        },
        None,
        None,
        &stamp(family.now + 5.0),
        "test-factory",
    );
    for span in [&started, &asked] {
        assert!(family.store.append(span).is_ok());
    }
    family.create_child(51, 996);
    family.now += 600.0;
    family.pause(997);
    family.finish_child(51, 998);
    assert_eq!(family.states(), [HoldState::Held]);
}

/// `[holds] resume` moved between the arm and the settlement, both ways:
/// the hold is decided again under the current value and never dropped.
#[test]
fn a_settings_change_between_arm_and_settlement_strands_nothing() {
    // auto -> confirm: the resume waits for an operator, then delivers.
    let mut family = Family::new("hold-to-confirm");
    let token = family.pause(970);
    family.create_child(51, 970);
    family.finish_child(51, 971);
    family.cfg.hold_resume = HoldResume::Confirm;
    family.now = family.record(&token).reset_at_epoch + 1.0;
    let agent = working();
    let outcome = family.resume(&agent, &token, 972);
    assert_eq!(
        outcome,
        RunOutcome::Denied {
            repo: REPO.into(),
            reason: "hold_awaiting_confirmation".into()
        }
    );
    assert_eq!(agent.build_calls(), 0);
    assert_eq!(family.count("hold_reevaluated"), 1);
    assert_eq!(family.states(), [HoldState::Held]);
    let paused = family.view(41).quota_pause.expect("still paused");
    assert_eq!(paused.state, PauseState::AwaitingConfirmation);
    assert!(family.said(&format!("spiral holds confirm {token}")));
    // Unanswered, it does not spin; answered, it delivers.
    let queue = JobQueue::new();
    family.now += 7_200.0;
    assert_eq!(family.sweep(&queue), 0);
    family.change(&token, |open| open.confirmed_at = Some("yes".into()));
    assert_eq!(family.sweep(&queue), 1);
    let (resume, run) = queue.try_pop().expect("the confirmed resume");
    family.run(&agent, &resume, run);
    assert_eq!(agent.build_calls(), 1);
    assert_eq!(family.states(), [HoldState::Delivered]);

    // confirm -> auto: armed to ask, settled without asking.
    let mut family = Family::new("hold-to-auto");
    family.cfg.hold_resume = HoldResume::Confirm;
    let token = family.pause(973);
    assert_eq!(family.record(&token).hold_resume, HoldResume::Confirm);
    family.create_child(51, 973);
    family.finish_child(51, 974);
    family.cfg.hold_resume = HoldResume::Auto;
    let agent = working();
    family.resume(&agent, &token, 975);
    assert_eq!(agent.build_calls(), 1);
    assert_eq!(family.count("hold_reevaluated"), 1);
    assert_eq!(family.states(), [HoldState::Delivered]);
}

/// An unanswered confirmation is bounded too.
#[test]
fn an_unconfirmed_hold_expires_to_its_owner() {
    let mut family = Family::new("hold-unconfirmed");
    family.cfg.hold_resume = HoldResume::Confirm;
    let token = family.pause(980);
    family.create_child(51, 980);
    family.finish_child(51, 981);
    family.resume(&working(), &token, 982);
    family.now = family.record(&token).deadline_epoch + 1.0;
    assert_eq!(family.sweep(&JobQueue::new()), 1);
    family.assert_released("quota_expired", 1);
}

// --------------------------------------------------- recovery (#4683)

use spiral_core::state::{fold as fold_item, ItemState};

fn interrupt_onto(store: &TraceStore, number: u64, run: u64, from: f64) {
    let item: ItemRef = format!("{REPO}#{number}")
        .parse()
        .expect("owner/repo#issue");
    for (offset, kind) in [(0.0, "run_started"), (1.0, "run_finished")] {
        let at = from + offset;
        let ts = iso(Some(at)).expect("the stamp");
        let mut attrs = serde_json::Map::new();
        if kind == "run_finished" {
            attrs.insert("status".into(), serde_json::json!("interrupted"));
        }
        store
            .append(&Span::new(
                span_id("daemon", &format!("recovery-test:{number}:{run}:{offset}")),
                ts,
                Some(item.clone()),
                Some(run),
                spiral_core::span::Stage::Build,
                kind,
                "daemon",
                "3fa9c1e2b7d0",
                attrs,
            ))
            .expect("the span appends");
    }
}

/// The fold's state of one work item, read from the store.
fn folded_state(store: &TraceStore, number: u64) -> Option<ItemState> {
    let item: ItemRef = format!("{REPO}#{number}")
        .parse()
        .expect("owner/repo#issue");
    fold_item(&store.read_item(&item).spans).state
}

/// The kinds one work item's trail carries.
fn trail_kinds(store: &TraceStore, number: u64) -> Vec<String> {
    let item: ItemRef = format!("{REPO}#{number}")
        .parse()
        .expect("owner/repo#issue");
    store
        .read_item(&item)
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect()
}

/// The stage's pending count, driven to exhaustion: one directive a
/// call, the stamp clock reading one step past the last one it took.
fn drive_recovery(store: &TraceStore, queue: &JobQueue, mut now: f64) -> usize {
    loop {
        now += 1.0;
        let mut stamp = move || {
            now += 1.0;
            now
        };
        let pending =
            spiral_exec::runner::recovery_stage(store, queue, &config(&["alpha"]), &mut stamp);
        if pending == 0 {
            return 0;
        }
    }
}

/// The recovery stage walks an interrupted batch back, and the queue
/// runs on: three interrupted items re-queue (the batch, not just the
/// first run touched), the job behind them keeps its place, and the
/// fresh projection names no item in interruption (acceptances 5, 8
/// and 10).
#[test]
fn the_recovery_stage_walks_the_interrupted_batch_back() {
    let store = store("recovery-stage-batch");
    for (number, run) in [(51, 61), (52, 62), (53, 63)] {
        interrupt_onto(&store, number, run, 10.0);
    }
    // The job behind the interrupted runs - the queue holds it.
    let queue = JobQueue::new();
    queue.push(job_for(54, 5.0));

    drive_recovery(&store, &queue, 20.0);

    // The waiting job holds its place ahead of the recovered items; the
    // recovered ones re-queue behind it, in trace order.
    let (popped, _) = queue.try_pop().expect("the waiting job still waits");
    assert_eq!(popped.item.to_string(), format!("{REPO}#54"));
    for number in [51, 52, 53] {
        let (popped, _) = queue.try_pop().expect("the recovered item re-queued");
        assert_eq!(popped.item.to_string(), format!("{REPO}#{number}"));
    }
    assert!(queue.is_empty());
    // The fleet view: every item re-queued - none stuck in interruption
    // - and each trail carrying its pass and its settled cut.
    for number in [51, 52, 53] {
        assert_eq!(folded_state(&store, number), Some(ItemState::Queued));
        let kinds = trail_kinds(&store, number);
        assert!(
            kinds.iter().any(|kind| kind == "recovery_pass"),
            "{kinds:?}"
        );
        assert!(kinds.iter().any(|kind| kind == "recovery_cut"), "{kinds:?}");
    }
    let _ = std::fs::remove_dir_all(temp_dir("recovery-stage-batch"));
}

/// The undefined settled cut is an incomplete pass, never a success
/// (acceptance 6): a stray `recovery_pass` whose cut never landed is
/// re-passed by the stage - the trail carries the pass again, and the
/// cut that was missing.
#[test]
fn the_undefined_settled_cut_is_an_incomplete_pass() {
    let store = store("recovery-stage-undefined-cut");
    interrupt_onto(&store, 71, 81, 1.0);
    // The stray: a pass appended without its settled cut - exactly the
    // record an interrupted writer would leave behind.
    let item: ItemRef = format!("{REPO}#71").parse().expect("owner/repo#issue");
    let [stray_pass, _the_cut_that_never_landed] =
        spiral_core::recover::pass_spans(81, &item, 12.0, 1, "3fa9c1e2b7d0");
    store.append(&stray_pass).expect("the stray pass appends");

    {
        let mut at = 20.0;
        let mut stamp = move || {
            at += 1.0;
            at
        };
        spiral_exec::runner::recovery_stage(
            &store,
            &JobQueue::new(),
            &config(&["alpha"]),
            &mut stamp,
        )
    };

    // The stage re-passed (the stray was incomplete): the trail now
    // carries a second pass and the cut, and the item re-queued.
    let kinds = trail_kinds(&store, 71);
    assert_eq!(
        kinds.iter().filter(|kind| *kind == "recovery_pass").count(),
        2,
        "the stray pass was never read as success: {kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|kind| *kind == "recovery_cut").count(),
        1,
        "the missing cut has landed: {kinds:?}"
    );
    assert_eq!(folded_state(&store, 71), Some(ItemState::Queued));
    let _ = std::fs::remove_dir_all(temp_dir("recovery-stage-undefined-cut"));
}

/// The recovery's spent budget parks the run with its reason (issue
/// #4683): the trail carries the parked span, the fold names Parked
/// with the note, and the queue moves on - no run left looking busy.
#[test]
fn the_recovery_stage_parks_when_the_projection_never_settles() {
    let store = store("recovery-stage-park");
    interrupt_onto(&store, 72, 91, 1.0);
    // Three passes on the record, no settled cut anywhere: the budget
    // the projection itself carries.
    let item: ItemRef = format!("{REPO}#72").parse().expect("owner/repo#issue");
    for attempt in 1..=3 {
        let [pass, _cut] = spiral_core::recover::pass_spans(
            91,
            &item,
            10.0 + attempt as f64,
            attempt,
            "3fa9c1e2b7d0",
        );
        store.append(&pass).expect("the pass span appends");
    }

    {
        let mut at = 20.0;
        let mut stamp = move || {
            at += 1.0;
            at
        };
        spiral_exec::runner::recovery_stage(
            &store,
            &JobQueue::new(),
            &config(&["alpha"]),
            &mut stamp,
        )
    };

    let kinds = trail_kinds(&store, 72);
    assert!(
        kinds.iter().any(|kind| kind == "recovery_parked"),
        "the park landed: {kinds:?}"
    );
    assert_eq!(folded_state(&store, 72), Some(ItemState::Parked));
    let item_trace = store.read_item(&item);
    let says = item_trace
        .spans
        .iter()
        .filter(|span| span.kind == "recovery_parked")
        .any(|span| {
            span.attrs.get("reason").and_then(|r| r.as_str())
                == Some(spiral_core::recover::PARK_REASON)
        });
    assert!(says, "the park names its reason");
    let _ = std::fs::remove_dir_all(temp_dir("recovery-stage-park"));
}

/// The projection mutated between stage calls: a fresh interruption
/// lands after one run settled. The next call reads it fresh and passes
/// the re-interrupted surface - never the earlier read trusted
/// (acceptance 9, #4683's no-cache rule).
#[test]
fn the_recovery_stage_re_reads_a_mutated_projection() {
    let store = store("recovery-stage-mutated");
    interrupt_onto(&store, 73, 101, 1.0);
    let queue = JobQueue::new();

    drive_recovery(&store, &queue, 10.0);
    assert_eq!(
        folded_state(&store, 73),
        Some(ItemState::Queued),
        "run 101 settled with its pass"
    );
    assert_eq!(
        trail_kinds(&store, 73)
            .iter()
            .filter(|kind| *kind == "recovery_cut")
            .count(),
        1
    );

    // The mutation lands after the recovery: the same item interrupted
    // again under a new run.
    interrupt_onto(&store, 73, 102, 20.0);
    assert_eq!(
        folded_state(&store, 73),
        Some(ItemState::Interrupted),
        "the mutation interrupted the item again"
    );

    drive_recovery(&store, &queue, 30.0);

    // The fresh read found the new run and passed it too: a cut on the
    // trail for the re-interrupted surface as well, the item back in
    // the queue, nothing pending (the exact cut count is each round's
    // own: the re-interrupted run re-passes within its budget).
    assert!(
        trail_kinds(&store, 73)
            .iter()
            .filter(|kind| *kind == "recovery_cut")
            .count()
            >= 2,
        "both surfaces settled on fresh reads"
    );
    assert_eq!(folded_state(&store, 73), Some(ItemState::Queued));
    let _ = std::fs::remove_dir_all(temp_dir("recovery-stage-mutated"));
}

/// The stall, and the queue that resumes (acceptance 7): a queued job
/// waits behind an interrupted run; the clock advances while the
/// recovery holds the pop; when the stage settles the run the queue
/// drains - the waiting job runs first, the recovered item behind it,
/// and the fleet view names no interruption.
#[test]
fn the_queue_advances_after_the_recovery_settles() {
    let store = store("recovery-stage-advance");
    // Three interrupted runs (the multi-interruption case the trivial
    // path hides, issue #4683).
    for (number, run) in [(76, 121), (77, 122), (78, 123)] {
        interrupt_onto(&store, number, run, 5.0);
    }
    // The run behind them.
    let queue = JobQueue::new();
    queue.push(job_for(79, 3.0));
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let served_count = Rc::new(RefCell::new(0u64));
    let counter = Rc::clone(&served_count);
    let mut stop = move || {
        *counter.borrow_mut() += 1;
        *counter.borrow() > 400
    };
    // The clock advances through the recovery passes and the runs.
    let steps: Vec<f64> = (1..=400).map(|step| step as f64).collect();
    let mut now = clock(&steps);

    let served = serve(
        &queue,
        &gh,
        &agent,
        &store,
        &config(&["alpha"]),
        None,
        &mut stop,
        &mut now,
        false,
        None,
    );

    // The queue drained: the waiting job and every recovered item ran.
    assert_eq!(served, 4);
    assert_eq!(agent.build_calls(), 4);
    // No run stuck in interruption in the fleet view, and the recovered
    // items' trails carry their passes and cuts.
    for (number, run) in [(76, 121), (77, 122), (78, 123)] {
        let got = folded_state(&store, number);
        assert_ne!(
            got,
            Some(ItemState::Interrupted),
            "item {number} recovered (run {run})"
        );
        let kinds = trail_kinds(&store, number);
        assert!(
            kinds.iter().any(|kind| kind == "recovery_pass"),
            "{kinds:?}"
        );
    }
    // The waiting job ran in its own right (its trail started a run).
    let kinds = trail_kinds(&store, 79);
    assert!(kinds.iter().any(|kind| kind == "run_started"), "{kinds:?}");
    let _ = std::fs::remove_dir_all(temp_dir("recovery-stage-advance"));
}

#[test]
fn a_paused_model_is_recorded_as_skipped_on_the_run() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("paused-model");
    let mut cfg = config(&["alpha"]);
    cfg.paused_models = vec!["beta".into()];
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    let trace = store.read_item(&item());
    let spans: Vec<_> = trace
        .spans
        .iter()
        .filter(|span| span.kind == "model_chain")
        .collect();
    assert_eq!(spans.len(), 1);
    assert_eq!(attr(spans[0], "chain"), &serde_json::json!(["alpha"]));
    assert_eq!(
        attr(spans[0], "skipped"),
        &serde_json::json!([{"model": "beta", "reason": "paused"}])
    );
}

#[test]
fn a_paused_model_is_not_called_as_advisor() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_build_exit("gamma", 0);
    let store = store("paused-advisor");
    let mut cfg = config(&["alpha", "gamma"]);
    cfg.paused_models = vec!["beta".into()];
    // alpha's own advisor is paused, so the default stands in for it;
    // once the default is paused too, no advisor is called.
    cfg.advisors.insert("alpha".into(), "beta".into());
    cfg.advisor = Some("delta".into());
    cfg.advisors.insert("gamma".into(), "beta".into());
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);
    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );
    let advisors: Vec<_> = agent
        .builder_calls()
        .iter()
        .map(|c| c.advisor.clone())
        .collect();
    assert_eq!(advisors, vec![Some("delta".to_string()); 2]);

    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    cfg.advisor = Some("beta".into());
    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        8,
        None,
        &mut now,
    );
    assert_eq!(agent.builder_calls()[0].advisor, None);
}

// ------------------------------------------- agent CLI version (#5060)

fn old_cli() -> spiral_core::cli_version::CliInfo {
    spiral_core::cli_version::CliInfo {
        path: "/usr/local/bin/opencode".into(),
        version: Some("1.0.0".into()),
        ownership: spiral_core::cli_version::Ownership::User,
    }
}

fn run_for_cli(
    agent: &FakeAgentRunner,
    cfg: &RunnerConfig,
    label: &str,
) -> (FakeGitHub, Vec<Span>) {
    let gh = FakeGitHub::new();
    let store = store(label);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);
    run_one(
        &gh,
        agent,
        &store,
        cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );
    (gh, store.read_item(&item()).spans)
}

#[test]
fn a_cli_below_the_minimum_parks_the_item_without_a_launch() {
    use spiral_core::state::{fold, ItemState};
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_cli(old_cli());
    let mut cfg = config(&["alpha"]);
    let repo = format!("{}/{}", item().owner, item().repo);
    cfg.min_cli_versions = BTreeMap::from([(repo, "2.0.0".to_string())]);
    let (_, spans) = run_for_cli(&agent, &cfg, "cli-outdated");
    assert_eq!(agent.build_calls(), 0);
    assert_eq!(fold(&spans).state, Some(ItemState::Parked));
    let started = spans.iter().find(|span| span.kind == "run_started");
    let started = started.map(|span| (attr(span, "cli_path"), attr(span, "cli_version")));
    assert_eq!(
        started,
        Some((&json!("/usr/local/bin/opencode"), &json!("1.0.0")))
    );
    let card = spiral_core::cli_version::card(&spans);
    assert_eq!(card.map(|card| card.required), Some("2.0.0".to_string()));
}

#[test]
fn a_version_refusal_parks_without_showing_the_providers_words() {
    use spiral_core::state::{fold, ItemState};
    let dir = temp_dir("cli-refusal-attempts");
    assert!(std::fs::create_dir_all(&dir).is_ok());
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_attempt_transcript(
            "alpha",
            "Error: SECRETWORDS this model requires opencode 3.1.0 or newer",
        )
        .with_runs_dir(&dir)
        .with_cli(old_cli());
    let (gh, spans) = run_for_cli(&agent, &config(&["alpha"]), "cli-refusal");
    assert_eq!(fold(&spans).state, Some(ItemState::Parked));
    let said = format!("{:?}", gh.comments());
    assert!(said.contains("3.1.0 or newer"), "{said}");
    assert!(!said.contains("SECRETWORDS") && !said.contains("All models failed"));
}

#[test]
fn a_cli_park_is_retried_into_a_new_run() {
    use spiral_core::state::{fold, ItemState};
    let gh = FakeGitHub::new();
    let store = store("cli-retry");
    let mut cfg = config(&["alpha"]);
    let repo = format!("{}/{}", item().owner, item().repo);
    cfg.min_cli_versions = BTreeMap::from([(repo, "2.0.0".to_string())]);
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_cli(old_cli());
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);
    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        // Far past the queue's own counter, which other tests advance.
        7_000,
        None,
        &mut now,
    );

    let spans = store.read_item(&item()).spans;
    let plan = spiral_core::retry::plan(&spans);
    assert_eq!(plan.map(|plan| plan.of_run), Ok(7_000));
    let ticket = Span::new(
        span_id("test", "cli-retry"),
        iso(Some(2000.0)).unwrap_or_default(),
        Some(item()),
        None,
        Stage::Build,
        spiral_core::retry::RETRY_KIND,
        "test",
        "test-factory",
        Default::default(),
    );
    assert!(store.append(&ticket).is_ok());
    let spans = store.read_item(&item()).spans;
    assert_eq!(fold(&spans).state, Some(ItemState::Queued));

    // The CLI was updated: the rerun launches.
    cfg.min_cli_versions.clear();
    let queue = JobQueue::new();
    assert_eq!(reconcile_retries(&queue, &gh, &store, &cfg, 2001.0), 1);
    let (queued, run) = queue.snapshot().remove(0);
    let mut now = clock(&[2005.0]);
    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        Some(&queue),
        None,
        &queued,
        run,
        None,
        &mut now,
    );
    let spans = store.read_item(&item()).spans;
    assert!(spans
        .iter()
        .any(|span| span.kind == "run_started" && span.run == Some(run)));
    assert_eq!(agent.build_calls(), 1);
    assert_eq!(spiral_core::cli_version::card(&spans), None);
}

/// A provider that rejects the credential stops the run without failing
/// the work (issue #5188).
#[test]
fn a_rejected_credential_blocks_the_item_instead_of_failing_it() -> std::io::Result<()> {
    let store = store("refused-credential");
    let cfg = config(&["alpha"]);
    let dir = temp_dir("refused-credential-attempts");
    std::fs::create_dir_all(&dir)?;
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_attempt_transcript("alpha", "API Error: 401 authentication_error")
        .with_runs_dir(&dir);
    run_one(
        &FakeGitHub::new(),
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(1.0),
        3,
        None,
        &mut clock(&[]),
    );
    let view = fold(&store.read_item(&item()).spans);
    assert_eq!(view.state, Some(ItemState::Blocked));
    assert_eq!(view.blocked_reason.as_deref(), Some("provider_refusal"));
    // The supervisor's exit: a retry is open on it.
    assert!(spiral_core::retry::status(&store.read_item(&item()).spans).allowed);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A refused label removal does not change the run, and is on record
/// (issue #4905).
#[test]
fn a_refused_teardown_step_is_recorded_and_leaves_the_run_successful() {
    let gh = FakeGitHub::new().with_remove_label_error();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("teardown-refused");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    let view = spiral_core::state::fold(&store.read_item(&item()).spans);
    let steps: Vec<(u64, &str)> = view
        .background_failures
        .iter()
        .map(|failure| (failure.run, failure.step.as_str()))
        .collect();
    assert_eq!(steps, [(7, "in-flight label")]);
}

// ------------------------------------------------- relay handoff (#5230)

/// A checkout on `main` with a task worktree one commit ahead of it, and the
/// config that points the runner at it.
type Checked = Result<(), Box<dyn std::error::Error>>;

fn relay_checkout() -> std::io::Result<(RunnerConfig, std::path::PathBuf)> {
    let root = temp_dir("relay-checkout");
    let repo = root.join("repo");
    let work = root.join("work");
    std::fs::create_dir_all(&repo)?;
    let git = |dir: &std::path::Path, args: &[&str]| {
        let ran = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output();
        assert!(ran.is_ok_and(|ran| ran.status.success()), "git {args:?}");
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let path = work.to_string_lossy().into_owned();
    git(&repo, &["worktree", "add", "-q", "-b", "task", &path]);
    std::fs::write(work.join("feature.txt"), "half done\n")?;
    git(&work, &["add", "feature.txt"]);
    git(&work, &["commit", "-q", "-m", "first half"]);
    let mut cfg = config(&["alpha"]);
    cfg.home
        .repos
        .insert(REPO.to_string(), repo.to_string_lossy().into_owned());
    cfg.relay.enabled = true;
    Ok((cfg, work))
}

fn leave_note(work: &std::path::Path) -> std::io::Result<()> {
    std::fs::write(
        work.join(spiral_core::relay::NOTE_FILE),
        r#"{"remaining":"wire the second half","open_questions":["which flag?"]}"#,
    )
}

/// The fake agent, leaving the relay note during its first build only.
struct NotingAgent {
    inner: FakeAgentRunner,
    work: std::path::PathBuf,
    noted: std::cell::Cell<bool>,
}

impl AgentRunner for NotingAgent {
    fn complete(&self, prompt: &str, model: &str, timeout_s: u64) -> Result<String, AgentError> {
        self.inner.complete(prompt, model, timeout_s)
    }

    fn run_build(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
        model: &str,
        prompt: &str,
        timeout_s: u64,
        tuning: StepTuning<'_>,
    ) -> Result<AgentExit, AgentError> {
        if !self.noted.replace(true) {
            leave_note(&self.work).map_err(|e| AgentError::Spawn(e.to_string()))?;
        }
        self.inner
            .run_build(repo_dir, worktree, model, prompt, timeout_s, tuning)
    }

    fn worktree_path(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
    ) -> Option<std::path::PathBuf> {
        self.inner.worktree_path(repo_dir, worktree)
    }

    fn worktree_commit_count(&self, repo_dir: &std::path::Path, worktree: &str) -> Option<u64> {
        self.inner.worktree_commit_count(repo_dir, worktree)
    }
}

#[test]
fn an_unfinished_slice_hands_over_and_the_next_one_finishes() -> Checked {
    let (cfg, work) = relay_checkout()?;
    let gh = FakeGitHub::new();
    let agent = NotingAgent {
        inner: FakeAgentRunner::new()
            .with_build_exit("alpha", 0)
            .with_worktree_commits(1)
            .with_worktree_path(&work),
        work: work.clone(),
        noted: Default::default(),
    };
    let store = store("relay-two-slices");
    let queue = JobQueue::new();
    queue.push(job(0.0));
    let loops = Rc::new(RefCell::new(0u64));
    let counter = Rc::clone(&loops);
    let mut stop = move || {
        *counter.borrow_mut() += 1;
        *counter.borrow() > 2
    };
    let mut now = clock(&[]);

    let served = serve(
        &queue, &gh, &agent, &store, &cfg, None, &mut stop, &mut now, false, None,
    );

    assert_eq!(
        served, 2,
        "the handed-off slice continues, then the last ends"
    );
    let calls = agent.inner.builder_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].worktree, calls[1].worktree);
    assert!(calls[0].prompt.contains("Relay slice 1 of at most 5"));
    assert!(calls[1].prompt.contains("Handoff from slice 1"));
    assert!(calls[1].prompt.contains("wire the second half"));

    let fleet = store.fleet_spans();
    let statuses: BTreeMap<_, _> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .map(|span| (span.run, attr(span, "status").clone()))
        .collect();
    assert_eq!(
        statuses.into_values().collect::<Vec<_>>(),
        ["split", "success"]
    );

    let spans = store.read_item(&item()).spans;
    let handoff = spans
        .iter()
        .find(|span| span.kind == spiral_core::relay::HANDOFF_KIND)
        .ok_or("no handoff span")?;
    let path = attr(handoff, "artifact").as_str().ok_or("no path")?;
    let artifact = spiral_core::relay::parse(&std::fs::read_to_string(path)?, &item())?;
    assert!(artifact.patch.contains("+half done"));
    assert_eq!(artifact.open_questions, ["which flag?"]);
    Ok(())
}

#[test]
fn a_handoff_with_no_readable_artifact_stops_the_next_slice() -> Checked {
    let (cfg, work) = relay_checkout()?;
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_worktree_path(&work);
    let store = store("relay-lost-artifact");
    store.append(&spiral_core::relay::handoff_span(
        &item(),
        3,
        1,
        "gone",
        "2000-01-01T00:00:00+00:00",
        "test-factory",
    ))?;
    let mut now = clock(&[]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert!(
        matches!(&outcome, RunOutcome::Denied { reason, .. } if reason == "relay_artifact_invalid"),
        "{outcome:?}"
    );
    assert_eq!(agent.build_calls(), 0);
    Ok(())
}

#[test]
fn a_note_changes_nothing_while_relay_is_off() -> Checked {
    let (mut cfg, work) = relay_checkout()?;
    cfg.relay.enabled = false;
    leave_note(&work)?;
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_worktree_path(&work);
    let store = store("relay-off");
    let mut now = clock(&[]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert!(!agent.builder_calls()[0].prompt.contains("Relay slice"));
    Ok(())
}

#[test]
fn a_resumed_slice_keeps_its_count_and_its_handoff() -> Checked {
    use spiral_core::checkpoint::{CheckpointRecord, CheckpointRequest};
    use spiral_store::checkpoint_store::CheckpointStore;

    let (mut cfg, work) = relay_checkout()?;
    cfg.relay.max_slices = 2;
    let store = store("relay-resume");
    // Run 3 was slice 1; run 8 picked it up as slice 2, then paused.
    let artifact = spiral_core::relay::Artifact {
        schema: spiral_core::relay::SCHEMA,
        item: ITEM.to_string(),
        factory_version: "test-factory".into(),
        slice: 1,
        worktree: "wt".into(),
        patch: String::new(),
        commands: Vec::new(),
        open_questions: Vec::new(),
        remaining: "the second half".into(),
    };
    let path = spiral_exec::relay::artifact_path(&store, &item(), 3);
    std::fs::create_dir_all(path.parent().ok_or("no parent")?)?;
    std::fs::write(&path, serde_json::to_string(&artifact)?)?;
    store.append(&span_at(
        "run_started",
        "8",
        Some("2026-12-10T20:00:00+00:00"),
        json!({"relay_slice": 2, "relay_from_run": 3}),
    ))?;
    let paused = CheckpointRecord::open(
        &item(),
        8,
        "cp-relay".into(),
        &CheckpointRequest {
            question: "Which?".into(),
            position: "half way".into(),
            timeout_s: None,
        },
        "2026-12-10T21:00:00Z",
        Some("wt".into()),
        None,
    );
    CheckpointStore::open(store.home())?.save(&paused)?;
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_worktree_path(&work);
    let mut resume = job(998.0);
    resume.payload = Some(json!({"resume": {"token": "cp-relay", "answer": "that one"}}));
    let mut now = clock(&[]);

    run_one(
        &gh, &agent, &store, &cfg, None, None, &resume, 12, None, &mut now,
    );

    let prompt = &agent.builder_calls()[0].prompt;
    assert!(prompt.contains("Relay slice 2 of at most 2"), "{prompt}");
    assert!(prompt.contains("the second half"));
    Ok(())
}

#[test]
fn a_note_that_is_a_link_or_tracked_is_not_handed_off() -> Checked {
    let (_, work) = relay_checkout()?;
    let agent = FakeAgentRunner::new().with_worktree_path(&work);
    let note = work.join(spiral_core::relay::NOTE_FILE);
    let elsewhere = work.with_file_name("secret");
    std::fs::write(&elsewhere, r#"{"remaining":"s","open_questions":[]}"#)?;
    std::os::unix::fs::symlink(&elsewhere, &note)?;
    let read = spiral_exec::relay::note(&agent, &work, "wt");
    assert!(matches!(&read, Some(Err(why)) if why.contains("not a regular file")));

    std::fs::remove_file(&note)?;
    std::fs::write(&note, "x".repeat(70_000))?;
    let read = spiral_exec::relay::note(&agent, &work, "wt");
    assert!(matches!(&read, Some(Err(why)) if why.contains("64 KiB")));

    // Excluded and removed before a run.
    leave_note(&work)?;
    spiral_exec::relay::prepare(&agent, &work, "wt")?;
    assert!(!note.exists());
    leave_note(&work)?;
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&work)
        .args(["status", "--porcelain"])
        .output()?;
    assert_eq!(String::from_utf8_lossy(&status.stdout), "");
    Ok(())
}

#[test]
fn a_committed_note_stops_the_handoff() -> Checked {
    let (cfg, work) = relay_checkout()?;
    leave_note(&work)?;
    for args in [
        &["add", "-f", spiral_core::relay::NOTE_FILE][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "note",
        ][..],
    ] {
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&work)
            .args(args)
            .status()?
            .success());
    }
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 0)
        .with_worktree_commits(1)
        .with_worktree_path(&work);
    let store = store("relay-tracked");
    let mut now = clock(&[]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "split".into()
        }
    );
    assert!(gh
        .comments()
        .iter()
        .any(|c| c.body.contains("is tracked by git")));
    Ok(())
}
