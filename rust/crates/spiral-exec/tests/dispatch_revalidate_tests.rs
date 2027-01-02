//! Dispatch-boundary sender re-validation regressions (issue #6191): one
//! regression per known pitfall of re-checking sender permission right
//! before a queued job starts work. Everything runs against in-memory
//! [`FakeGitHub`] / [`FakeAgentRunner`] fakes and a temp trace store — no
//! process is spawned and no network or checkout is touched.

use serde_json::{json, Map, Value};
use spiral_core::factory::{
    Budgets, Factory, Frozen, Improve, Mode, Models, Modes, Promotion, Release, Target, Watch,
};
use spiral_core::intake::{
    admit, dispatch_revalidation_reason, sender_admission, Admit, IntakeJob, IntakeState,
    SenderAdmissionInput, SkipReason, WebhookEvent,
};
use spiral_core::span::{span_id, Span, Stage};
use spiral_core::state::{fold, ItemState};
use spiral_exec::agent::FakeAgentRunner;
use spiral_exec::github::FakeGitHub;
use spiral_exec::runner::{serve, JobQueue, RunnerConfig};
use spiral_store::trace::TraceStore;
use std::collections::BTreeMap;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const REPO: &str = "masoudghanbarii/spiral";
const NOW: f64 = 1_700_000_000.0;

fn factory() -> Factory {
    let mut f = Factory {
        instructions: Default::default(),
        identity: None,
        agent: spiral_core::factory::AgentSettings::default(),
        providers: Vec::new(),
        usage_windows: Vec::new(),
        merge_policy: Default::default(),
        pipeline: Default::default(),
        switch: Default::default(),
        builder: Default::default(),
        loop_guard: spiral_core::factory::LoopGuardConfig::default(),
        relay: Default::default(),
        contention: spiral_core::factory::ContentionConfig::default(),
        outbox: None,
        alerting: None,
        alert: Vec::new(),
        stuck: None,
        holds: Default::default(),
        merge_gate: Default::default(),
        flags: None,
        runbook: None,
        confidence_gate: None,
        ci_feedback: None,
        intake_routing: spiral_core::factory::IntakeRouting::default(),
        ci: spiral_core::factory::Ci::default(),
        schema: 1,
        trusted_authors: vec!["masoudghanbarii".into()],
        modes: Modes {
            script: Mode::Off,
            optimize: spiral_core::factory::Mode::Off,
            stage: spiral_core::factory::Mode::Off,
            scan: spiral_core::factory::Mode::Off,
            outbox: Mode::Off,
            delivery: spiral_core::factory::Mode::Off,
            verify: Mode::On,
            release: Mode::Shadow,
            rollback: Mode::Off,
            improve: Mode::Shadow,
            intake: Mode::On,
            result_delivery: Mode::Off,
            agent_archive: Mode::Off,
            subagent: Mode::Off,
            desktop: Mode::Off,
        },
        promotion: Promotion { after: 5 },
        budgets: Budgets {
            continuation_window_seconds: 30,
            max_chained_continuations: 3,
            script_seconds: 30,
            script_operations: 200,
            command_deadline_seconds: 300,
            retries_per_item: 3,
            run_minutes: 60,
            runs_per_hour: 10,
            cooldown_seconds: 420,
            max_pending: 12,
            max_artifact_inflated_bytes: 1_073_741_824,
            max_desktops: 2,
            desktop_disk_bytes: 21_474_836_480,
            desktop_boot_seconds: 120,
        },
        models: Models {
            paused: Vec::new(),
            verify: Vec::new(),
            chain: vec!["ollama-cloud/glm-5.3-flash:cloud".into()],
            efforts: std::collections::BTreeMap::new(),
            effort: None,
            advisor: None,
            advisors: std::collections::BTreeMap::new(),
            routes: std::collections::BTreeMap::new(),
            aliases: std::collections::BTreeMap::new(),
        },
        release: Release { quiet_minutes: 60 },
        watch: Watch {
            minutes: 10,
            interval_seconds: 30,
            fail_threshold: 3,
            min_success_rate: 0.8,
        },
        improve: Improve {
            max_open: 3,
            trial_items: 10,
            min_count: 3,
            window_items: 30,
            every_hours: 24,
            guard_delta: 0.1,
        },
        frozen: Frozen { paths: vec![] },
        runner_fleets: Vec::new(),
        commit_attribution: None,
        credential_scopes: Default::default(),
        delivery_limits: Default::default(),
        governance_intake: None,
        target: vec![Target {
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: "masoudghanbarii/spiral".into(),
            default_branch: "master".into(),
            max_diff_lines: None,
            release: "tag".into(),
            cd: false,
            soak_paths: vec![],
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            runner: None,
            human_review: false,
            reviewers: vec![],
            confidence_gate: None,
            line_automation_id: None,
        }],
        quality_budget: None,
        paused_senders: Vec::new(),
        dispatch_revalidate: true,
        image_variants: vec![],
        // Issue #157: no manifest in the fixture - the permission
        // layer is inert, the runs behave exactly as before.
        permissions: Default::default(),
        merge: None,
        diff_guard: Default::default(),
        scheduling: Default::default(),
        max_simultaneous_runs: None,
        review_thresholds: None,
        backend: Default::default(),
        tracker: Default::default(),
    };
    f.trusted_authors = vec!["alice".into(), "bob".into()];
    f.modes.intake = Mode::On;
    f.budgets.retries_per_item = 3;
    f.budgets.run_minutes = 60;
    f.budgets.runs_per_hour = 10;
    f.budgets.cooldown_seconds = 420;
    f.budgets.max_pending = 12;
    f.models.chain = vec!["alpha".into()];
    f.target[0].repo = REPO.into();
    f.target[0].default_branch = "master".into();
    f.paused_senders = Vec::new();
    f.dispatch_revalidate = true;
    f
}

fn event(
    delivery: &str,
    kind: &str,
    action: &str,
    sender: &str,
    number: u64,
    extra: Value,
) -> WebhookEvent {
    let mut body = json!({
        "action": action,
        "sender": {"login": sender, "id": 1001},
        "repository": {"full_name": REPO},
        "issue": {"number": number, "title": format!("title-{delivery}")},
    });
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj {
            body[k] = v.clone();
        }
    }
    WebhookEvent {
        event: kind.into(),
        delivery: delivery.into(),
        signature: None,
        body: Some(body),
    }
}

fn issues_opened(delivery: &str, sender: &str, number: u64) -> WebhookEvent {
    event(delivery, "issues", "opened", sender, number, json!({}))
}

fn answer_comment(delivery: &str, sender: &str, number: u64, answer: &str) -> WebhookEvent {
    event(
        delivery,
        "issue_comment",
        "created",
        sender,
        number,
        json!({"comment": {"body": answer}}),
    )
}

/// Enqueue through the real `admit` gate pipeline and consume budgets once
/// at enqueue (`record_queued`), exactly as the daemon intake does.
fn admit_and_enqueue(
    event: &WebhookEvent,
    state: &mut IntakeState,
    f: &Factory,
    now: f64,
) -> IntakeJob {
    match admit(event, state, f, now) {
        Admit::Queue(job) => {
            state.record_queued(job.clone(), now);
            job
        }
        other => panic!("expected enqueue admission for {event:?}, got {other:?}"),
    }
}

fn append_queued_span(store: &TraceStore, job: &IntakeJob) -> TestResult {
    // Timestamped before `NOW` (2023-11-14T22:13:20Z) so chronological fold
    // order matches admission -> dispatch order.
    let span = Span::new(
        span_id("spiral", &format!("queued|{}", job.delivery)),
        "2023-11-14T00:00:00Z".to_string(),
        Some(job.item.clone()),
        None,
        Stage::Intake,
        "queued",
        "spiral",
        "test-factory",
        Map::new(),
    );
    store.append(&span)?;
    Ok(())
}

fn runner_config() -> RunnerConfig {
    let mut repos = BTreeMap::new();
    repos.insert(REPO.to_string(), "/nonexistent/spiral-6191".to_string());
    let home = spiral_core::runner::RunnerHome {
        repos,
        login: "alice".into(),
        label: "agent-run".into(),
        marker: spiral_core::runner::DEFAULT_MARKER.into(),
        opencode_path: String::new(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
    };
    let mut c: RunnerConfig = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: None,
        identity_targets: Default::default(),
        identity_settings: None,
        scheduling: Default::default(),
        runbook: None,
        home: home.clone(),
        paused_models: Vec::new(),
        chain: vec!["alpha".to_string()],
        run_minutes: 40,
        command_deadline_seconds: 300,
        continuation_window_seconds: spiral_core::continuation::DEFAULT_CONTINUATION_WINDOW_SECS,
        max_chained_continuations: spiral_core::continuation::DEFAULT_MAX_CHAINED_CONTINUATIONS,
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
    };
    c.home = home;
    c.chain = vec!["alpha".to_string()];
    c.run_minutes = 40;
    c.template = "Ship {{issue_title}}.".into();
    c.factory_version = "test-factory".into();
    c
}

// ---------------------------------------------------------------------------
// Pitfall 1: permission checked only at enqueue -> revocation mid-wait still runs.
// ---------------------------------------------------------------------------

#[test]
fn revocation_during_wait_blocks_the_run() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut f = factory();
    let mut state = IntakeState::default();

    let job_a = admit_and_enqueue(
        &issues_opened("d-revoke", "alice", 101),
        &mut state,
        &f,
        NOW,
    );
    let job_b = admit_and_enqueue(
        &issues_opened("d-behind", "bob", 102),
        &mut state,
        &f,
        NOW + 10.0,
    );

    let queue = JobQueue::new();
    queue.push(job_a.clone());
    queue.push(job_b.clone());

    let store = TraceStore::open(dir.path().join("traces"))?;
    append_queued_span(&store, &job_a)?;
    append_queued_span(&store, &job_b)?;

    // Mid-wait revocation: `alice` is removed from `trusted_authors` after
    // both jobs were admitted and charged against the budgets.
    f.trusted_authors.retain(|name| name != "alice");

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let cfg = runner_config();
    let f_shared = Arc::new(f);
    let f_check = Arc::clone(&f_shared);
    let revalidate = move |job: &IntakeJob| dispatch_revalidation_reason(job, &f_check);
    let mut stop = || queue.is_empty();
    let mut t = NOW + 1_000.0;
    let mut now = move || {
        t += 1.0;
        t
    };

    let served = serve(
        &queue,
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        &mut stop,
        &mut now,
        false,
        Some(&revalidate),
    );

    assert_eq!(served, 1, "only the still-trusted job behind it dispatches");
    assert!(queue.is_empty());
    assert!(queue.current().is_none(), "the execution slot is released");

    let trace_a = store.read_item(&job_a.item);
    assert!(trace_a.spans.iter().all(|s| s.kind != "run_started"));
    assert!(trace_a.spans.iter().all(|s| s.kind != "pr_opened"));
    let view_a = fold(&trace_a.spans);
    assert_eq!(view_a.state, Some(ItemState::Cancelled));
    assert_eq!(view_a.cancel_reason.as_deref(), Some("untrusted_author"));
    assert!(
        view_a.runs.is_empty(),
        "no run count for a run that never started"
    );

    let cancel = trace_a
        .spans
        .iter()
        .find(|s| s.kind == "job_cancelled")
        .ok_or("job_cancelled span emitted")?;
    assert!(cancel.run.is_none());
    assert_eq!(
        cancel.attrs.get("delivery").and_then(Value::as_str),
        Some("d-revoke")
    );
    assert_eq!(
        cancel.attrs.get("reason").and_then(Value::as_str),
        Some("untrusted_author")
    );

    // Dashboard JSON row shape (`serve.rs` serializes `ItemView` directly).
    let row = serde_json::to_value(&view_a)?;
    assert_eq!(row["state"], json!("cancelled"));
    assert_eq!(row["cancel_reason"], json!("untrusted_author"));

    // The job queued behind it actually ran an agent build.
    let trace_b = store.read_item(&job_b.item);
    assert!(trace_b.spans.iter().any(|s| s.kind == "run_started"));
    assert!(!trace_b.spans.iter().any(|s| s.kind == "job_cancelled"));
    let builds = agent.builder_calls();
    assert_eq!(builds.len(), 1, "only bob's job reached the builder");
    Ok(())
}

// ---------------------------------------------------------------------------
// Pitfall 2: second check written as a separate predicate and drifts.
// ---------------------------------------------------------------------------

#[test]
fn both_call_sites_invoke_the_identical_predicate_with_identical_inputs() -> TestResult {
    let dir = tempfile::tempdir()?;

    let mut untrusted_f = factory();
    untrusted_f.trusted_authors.retain(|n| n != "alice");

    let mut paused_f = factory();
    paused_f.paused_senders.push("alice".into());

    let mut bot_f = factory();
    bot_f.loop_guard.bot_account_ids.push(424_242);
    let bot_event = WebhookEvent {
        delivery: "d-bot".into(),
        ..event(
            "d-bot",
            "issues",
            "opened",
            "alice",
            113,
            json!({"sender": {"login": "alice", "id": 424242, "type": "Bot"}}),
        )
    };

    let cases: Vec<(&str, WebhookEvent, Factory)> = vec![
        ("trusted", issues_opened("d-ok", "alice", 110), factory()),
        (
            "untrusted",
            issues_opened("d-untrusted", "mallory", 111),
            factory(),
        ),
        (
            "revoked",
            issues_opened("d-revoked", "alice", 112),
            untrusted_f,
        ),
        ("paused", issues_opened("d-paused", "alice", 114), paused_f),
        ("bot", bot_event, bot_f),
        (
            "no-login",
            {
                let mut e = issues_opened("d-nologin", "alice", 115);
                e.body = Some(json!({
                    "action": "opened",
                    "sender": {},
                    "repository": {"full_name": REPO},
                    "issue": {"number": 115, "title": "no login"},
                }));
                e
            },
            factory(),
        ),
    ];

    for (label, ev, f) in cases {
        let predicate_at_enqueue =
            sender_admission(&SenderAdmissionInput::from(&ev), &f).map_err(|r| r.as_str());

        // Enqueue gate pipeline result must match the predicate exactly.
        let state = IntakeState::default();
        let job = match admit(&ev, &state, &f, NOW) {
            Admit::Queue(job) => {
                assert_eq!(
                    predicate_at_enqueue,
                    Ok(()),
                    "{label}: enqueue skipped an admitted sender"
                );
                job
            }
            Admit::Skip(reason) => {
                assert_eq!(
                    predicate_at_enqueue,
                    Err(reason.as_str()),
                    "{label}: enqueue predicate drift"
                );
                // Reconstruct the job as if it had been admitted before the
                // mid-wait change so the dispatch boundary sees this job.
                let job = IntakeJob {
                    item: ev.item().ok_or("event item")?,
                    event: ev.event.clone(),
                    action: ev.action().unwrap_or_default().to_string(),
                    delivery: ev.delivery.clone(),
                    queued_epoch: NOW,
                    payload: ev.body.clone(),
                    owner: None,
                    force_start: false,
                    stage: String::new(),
                    step: String::new(),
                    model: None,
                    runner: None,
                };
                // Now compare dispatch second look on identical inputs.
                let from_job =
                    sender_admission(&SenderAdmissionInput::from(&job), &f).map_err(|r| r.as_str());
                assert_eq!(
                    from_job, predicate_at_enqueue,
                    "{label}: event vs job input drift"
                );
                assert_eq!(
                    dispatch_revalidation_reason(&job, &f),
                    predicate_at_enqueue.err().map(str::to_string),
                    "{label}: dispatch revalidation drifted from sender_admission"
                );

                let queue = JobQueue::new();
                queue.push(job.clone());
                let store = TraceStore::open(dir.path().join(format!("traces-{label}")))?;
                let gh = FakeGitHub::new();
                let agent = FakeAgentRunner::new();
                let cfg = runner_config();
                let f_c = f.clone();
                let check = move |j: &IntakeJob| dispatch_revalidation_reason(j, &f_c);
                let mut stop = || queue.is_empty();
                let mut t = NOW;
                let mut now = move || {
                    t += 1.0;
                    t
                };
                let served = serve(
                    &queue,
                    &gh,
                    &agent,
                    &store,
                    &cfg,
                    None,
                    &mut stop,
                    &mut now,
                    false,
                    Some(&check),
                );
                assert_eq!(served, 0, "{label}: a skipped sender ran");
                assert!(agent.builder_calls().is_empty());
                assert_eq!(
                    fold(&store.read_item(&job.item).spans).state,
                    Some(ItemState::Cancelled),
                    "{label}: cancelled item folded to Cancelled"
                );
                continue;
            }
            other => panic!("{label}: unexpected admit outcome {other:?}"),
        };

        // Positive predicate case: dispatch revalidation also passes and runs.
        assert_eq!(dispatch_revalidation_reason(&job, &f), None, "{label}");
        let queue = JobQueue::new();
        queue.push(job.clone());
        let store = TraceStore::open(dir.path().join(format!("traces-{label}")))?;
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new();
        let cfg = runner_config();
        let f_c = f.clone();
        let check = move |j: &IntakeJob| dispatch_revalidation_reason(j, &f_c);
        let mut stop = || queue.is_empty();
        let mut t = NOW;
        let mut now = move || {
            t += 1.0;
            t
        };
        let served = serve(
            &queue,
            &gh,
            &agent,
            &store,
            &cfg,
            None,
            &mut stop,
            &mut now,
            false,
            Some(&check),
        );
        assert_eq!(
            served, 1,
            "{label}: an admitted sender was blocked at dispatch"
        );
        assert!(!agent.builder_calls().is_empty());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Pitfall 3: second look re-runs full admission -> double-counts or resets caps.
// ---------------------------------------------------------------------------

#[test]
fn second_look_leaves_cap_and_rate_limit_counters_unchanged() -> TestResult {
    let mut f = factory();
    f.budgets.runs_per_hour = 2;
    f.budgets.cooldown_seconds = 600;
    f.budgets.max_pending = 5;

    let mut state = IntakeState::default();
    let job1 = admit_and_enqueue(&issues_opened("d-cap-1", "alice", 120), &mut state, &f, NOW);
    let before = state.clone();
    let runs_before = state.runs_in_last_hour(NOW + 1.0);
    let cooldown_before =
        state.cooldown_remaining(&job1.item, NOW + 1.0, f.budgets.cooldown_seconds);

    // Hammer the second look with both positive and negative outcomes.
    let mut revoked_f = f.clone();
    revoked_f.paused_senders.push("alice".into());
    for _ in 0..50 {
        assert_eq!(dispatch_revalidation_reason(&job1, &f), None);
        assert_eq!(
            dispatch_revalidation_reason(&job1, &revoked_f),
            Some("sender_paused".to_string())
        );
        assert_eq!(
            sender_admission(&SenderAdmissionInput::from(&job1), &f),
            Ok(())
        );
        assert_eq!(state, before, "second look mutated IntakeState");
    }

    assert_eq!(
        state.runs_in_last_hour(NOW + 1.0),
        runs_before,
        "hourly cap counter unchanged"
    );
    assert_eq!(
        state.cooldown_remaining(&job1.item, NOW + 1.0, f.budgets.cooldown_seconds),
        cooldown_before,
        "cooldown clock not reset or extended by second looks"
    );

    // Identical downstream budget behaviour against a control state that
    // never ran a second look (proves no double-count and no reset).
    let mut control = before.clone();
    let ev2 = issues_opened("d-cap-2", "bob", 121);
    let ev3 = issues_opened("d-cap-3", "alice", 122);
    for ev in [&ev2, &ev3] {
        let a = admit(ev, &state, &f, NOW + 10.0);
        let b = admit(ev, &control, &f, NOW + 10.0);
        assert_eq!(
            format!("{a:?}"),
            format!("{b:?}"),
            "admission outcome identical to control"
        );
        if let Admit::Queue(job) = a {
            state.record_queued(job, NOW + 10.0);
        }
        if let Admit::Queue(job) = b {
            control.record_queued(job, NOW + 10.0);
        }
    }
    // With runs_per_hour = 2, the third event hits the hourly cap on both.
    let ev3_retry = issues_opened("d-cap-4", "alice", 123);
    let a = admit(&ev3_retry, &state, &f, NOW + 20.0);
    let b = admit(&ev3_retry, &control, &f, NOW + 20.0);
    assert!(
        matches!(a, Admit::Skip(SkipReason::HourlyCap)),
        "hourly cap still charged once at enqueue: {a:?}"
    );
    assert_eq!(format!("{a:?}"), format!("{b:?}"));
    Ok(())
}

// ---------------------------------------------------------------------------
// Pitfall 4: second look takes a lock held by work queued behind the message.
// ---------------------------------------------------------------------------

#[test]
fn queued_job_behind_lock_holding_message_dispatches_without_deadlock() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut trusted_f = factory();
    // Bob's job is queued behind nothing yet, then bob is revoked mid-wait
    // (exercises the cancel path under lock contention); alice's job pushed
    // by the lock-holding producer behind it stays trusted and runs after.
    let mut state = IntakeState::default();
    let full_f = factory();
    let job1 = admit_and_enqueue(
        &issues_opened("d-lock-1", "bob", 130),
        &mut state,
        &full_f,
        NOW,
    );
    let job2 = admit_and_enqueue(
        &issues_opened("d-lock-2", "alice", 131),
        &mut state,
        &full_f,
        NOW + 1.0,
    );
    trusted_f.trusted_authors.retain(|n| n != "bob");

    let queue = Arc::new(JobQueue::new());
    queue.push(job1.clone());

    // Producer holds `message_lock` and pushes follow-up work into `JobQueue`
    // (lock order: message_lock -> inner.jobs). `revalidate` acquires both
    // `inner.jobs` (via queue.len/current) and `message_lock`. That only
    // completes if the dispatcher holds NEITHER `inner.jobs` NOR
    // `message_lock` across `revalidate`.
    let message_lock = Arc::new(Mutex::new(()));
    let (ready_tx, ready_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let (serve_tx, serve_rx) = mpsc::channel();

    let producer = {
        let queue = Arc::clone(&queue);
        let message_lock = Arc::clone(&message_lock);
        std::thread::spawn(move || -> TestResult {
            let _msg_guard = message_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = ready_tx.send(());
            std::thread::sleep(Duration::from_millis(100));
            queue.push(job2);
            let _ = done_tx.send(());
            Ok(())
        })
    };

    ready_rx.recv_timeout(Duration::from_secs(5))?;

    let store_path = dir.path().join("traces");
    let runner_store_path = store_path.clone();
    let cfg = runner_config();
    let item1 = job1.item.clone();

    let runner = {
        let queue = Arc::clone(&queue);
        let message_lock = Arc::clone(&message_lock);
        std::thread::spawn(move || -> TestResult {
            let store = TraceStore::open(runner_store_path)?;
            let gh = FakeGitHub::new();
            let agent = FakeAgentRunner::new();
            let check = |job: &IntakeJob| -> Option<String> {
                // Re-lock queue internals from inside the hook (would
                // immediately deadlock on a non-reentrant Mutex if the serve
                // loop held `inner.jobs` across `check`).
                let _ = queue.len();
                let _ = queue.is_empty();
                let _ = queue.current();
                // Acquire the message lock while holding NO queue lock
                // (producer's order is message_lock -> jobs; dispatcher's
                // order here is never jobs + message_lock simultaneously).
                {
                    let _msg = message_lock.lock().unwrap_or_else(|e| e.into_inner());
                }
                dispatch_revalidation_reason(job, &trusted_f)
            };
            let mut stop = || queue.is_empty();
            let mut t = NOW + 500.0;
            let mut now = move || {
                t += 1.0;
                t
            };
            let served = serve(
                &queue,
                &gh,
                &agent,
                &store,
                &cfg,
                None,
                &mut stop,
                &mut now,
                false,
                Some(&check),
            );
            let prompts: Vec<String> = agent
                .builder_calls()
                .into_iter()
                .map(|c| c.prompt)
                .collect();
            let _ = serve_tx.send((served, prompts.len()));
            Ok(())
        })
    };

    // Bounded waits: a lock-order regression fails the test in seconds
    // instead of hanging the suite.
    done_rx.recv_timeout(Duration::from_secs(15))?;
    let (served, builder_calls) = serve_rx.recv_timeout(Duration::from_secs(15))?;

    producer.join().map_err(|_| "producer panicked")??;
    runner.join().map_err(|_| "runner panicked")??;

    assert_eq!(
        served, 1,
        "bob's cancelled job never ran; alice's job behind it ran"
    );
    assert!(queue.is_empty(), "queue drained, nothing stuck pending");
    assert!(queue.current().is_none(), "single in-flight slot is empty");

    let store = TraceStore::open(store_path)?;
    let view1 = fold(&store.read_item(&item1).spans);
    assert_eq!(view1.state, Some(ItemState::Cancelled));
    assert_eq!(view1.cancel_reason.as_deref(), Some("untrusted_author"));
    assert_eq!(builder_calls, 1);
    Ok(())
}

// ---------------------------------------------------------------------------
// Pitfall 5: queued answers / choices treated as covered by the parent's check.
// ---------------------------------------------------------------------------

#[test]
fn queued_answer_is_revalidated_independently() -> TestResult {
    let dir = tempfile::tempdir()?;
    let f = factory(); // both alice and bob trusted at enqueue
    let mut state = IntakeState::default();

    // Parent work item from trusted `alice` (stays trusted) and a queued
    // follow-up carrying `bob`'s answer/choice on its own work item.
    let parent = admit_and_enqueue(
        &issues_opened("d-parent", "alice", 140),
        &mut state,
        &f,
        NOW,
    );
    let answer_ev = answer_comment(
        "d-answer",
        "bob",
        141,
        "choice B: proceed with the migration",
    );
    let answer = admit_and_enqueue(&answer_ev, &mut state, &f, NOW + 1.0);
    assert_eq!(answer.event, "issue_comment");

    // Also an answer on the SAME work item as the parent: it must get its own
    // `job_cancelled` span and never spawn a second run.
    let same_item_answer_ev = answer_comment(
        "d-same-item-answer",
        "bob",
        140,
        "choice A: ship it for bob",
    );
    // After the 420s per-item cooldown so this second job on #140 also
    // passes enqueue admission and is genuinely sitting in the queue.
    let same_item_answer = admit_and_enqueue(&same_item_answer_ev, &mut state, &f, NOW + 1_000.0);

    let queue = JobQueue::new();
    queue.push(parent.clone());
    queue.push(answer.clone());
    queue.push(same_item_answer.clone());

    let store = TraceStore::open(dir.path().join("traces"))?;
    append_queued_span(&store, &parent)?;
    append_queued_span(&store, &answer)?;
    append_queued_span(&store, &same_item_answer)?;

    // Mid-wait: `bob` is removed from `trusted_authors`, `alice` stays trusted.
    let mut mid_wait_f = f.clone();
    mid_wait_f.trusted_authors.retain(|n| n != "bob");

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let cfg = runner_config();
    let check = move |job: &IntakeJob| dispatch_revalidation_reason(job, &mid_wait_f);
    let mut stop = || queue.is_empty();
    let mut t = NOW + 10_000.0;
    let mut now = move || {
        t += 1.0;
        t
    };

    let served = serve(
        &queue,
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        &mut stop,
        &mut now,
        false,
        Some(&check),
    );

    assert_eq!(served, 1, "only the parent's run executed, neither answer");
    assert!(queue.is_empty());
    assert_eq!(agent.builder_calls().len(), 1);

    // Standalone answer job on item #141 folds cleanly to Cancelled.
    let trace_answer = store.read_item(&answer.item);
    let view_answer = fold(&trace_answer.spans);
    assert_eq!(view_answer.state, Some(ItemState::Cancelled));
    assert_eq!(
        view_answer.cancel_reason.as_deref(),
        Some("untrusted_author")
    );

    // Same-item answer got its own `job_cancelled` span (not covered by the
    // parent job's admission), without clobbering the parent's completed run.
    let trace_parent = store.read_item(&parent.item);
    let cancel_deliveries: Vec<&str> = trace_parent
        .spans
        .iter()
        .filter(|s| s.kind == "job_cancelled")
        .filter_map(|s| s.attrs.get("delivery").and_then(Value::as_str))
        .collect();
    assert_eq!(cancel_deliveries, vec!["d-same-item-answer"]);
    let run_starts = trace_parent
        .spans
        .iter()
        .filter(|s| s.kind == "run_started")
        .count();
    assert_eq!(run_starts, 1, "the same-item answer never started a run");
    Ok(())
}

// ---------------------------------------------------------------------------
// Pitfall 6: removal or pause ignored -> job lingers as pending in the queue.
// ---------------------------------------------------------------------------

#[test]
fn removal_mid_wait_produces_cancelled_state_and_empty_queue_slot() -> TestResult {
    type Mutation = fn(&mut Factory);
    let mutations: Vec<(&str, Mutation, &str)> = vec![
        (
            "trust-removed",
            |f: &mut Factory| f.trusted_authors.retain(|n| n != "alice"),
            "untrusted_author",
        ),
        (
            "sender-paused",
            |f: &mut Factory| f.paused_senders.push("alice".into()),
            "sender_paused",
        ),
        (
            "capability-paused",
            |f: &mut Factory| f.modes.intake = Mode::Off,
            "intake_paused",
        ),
        (
            "target-removed",
            |f: &mut Factory| f.target.clear(),
            "repo_not_watched",
        ),
    ];

    for (label, mutate, expected_reason) in mutations {
        let dir = tempfile::tempdir()?;
        let f = factory();
        let mut state = IntakeState::default();
        // Admitted cleanly at enqueue (none of the holds apply yet).
        let job = admit_and_enqueue(&issues_opened("d-mid", "alice", 150), &mut state, &f, NOW);
        let queue = JobQueue::new();
        queue.push(job.clone());
        let store = TraceStore::open(dir.path().join(label))?;
        append_queued_span(&store, &job)?;
        assert_eq!(
            fold(&store.read_item(&job.item).spans).state,
            Some(ItemState::Queued),
            "{label}: starts out visibly queued"
        );

        // Mutate while the job sits in the queue behind cooldown/slot.
        let mut mid_wait_f = f.clone();
        mutate(&mut mid_wait_f);

        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new();
        let cfg = runner_config();
        let check = move |job: &IntakeJob| dispatch_revalidation_reason(job, &mid_wait_f);
        let mut stop = || queue.is_empty();
        let mut t = NOW + 50.0;
        let mut now = move || {
            t += 1.0;
            t
        };
        let served = serve(
            &queue,
            &gh,
            &agent,
            &store,
            &cfg,
            None,
            &mut stop,
            &mut now,
            false,
            Some(&check),
        );

        assert_eq!(served, 0, "{label}: no run started");
        assert!(
            agent.builder_calls().is_empty(),
            "{label}: no builder spawned"
        );
        assert_eq!(
            queue.len(),
            0,
            "{label}: job left the queue, not lingering pending"
        );
        assert!(queue.is_empty(), "{label}: queue is empty");
        assert!(queue.current().is_none(), "{label}: execution slot is free");

        let view = fold(&store.read_item(&job.item).spans);
        assert_eq!(
            view.state,
            Some(ItemState::Cancelled),
            "{label}: cancelled state folded"
        );
        assert_eq!(
            view.cancel_reason.as_deref(),
            Some(expected_reason),
            "{label}"
        );
        assert!(view.runs.is_empty());
        let row = serde_json::to_value(&view)?;
        assert_eq!(
            row["state"],
            json!("cancelled"),
            "{label}: dashboard JSON state"
        );
        assert_eq!(
            row["cancel_reason"],
            json!(expected_reason),
            "{label}: dashboard JSON reason"
        );

        // Pause / removal is a state transition, not a terminal tombstone:
        // a later operator re-queue moves it back to Queued and clears reason.
        let requeue_span = Span::new(
            span_id("spiral", &format!("queued|{}|retry", job.delivery)),
            "2027-01-01T00:00:00Z".to_string(),
            Some(job.item.clone()),
            None,
            Stage::Intake,
            "queued",
            "spiral",
            "test-factory",
            Map::new(),
        );
        store.append(&requeue_span)?;
        let requeued = fold(&store.read_item(&job.item).spans);
        assert_eq!(
            requeued.state,
            Some(ItemState::Queued),
            "{label}: re-queued after cancel"
        );
        assert_eq!(
            requeued.cancel_reason, None,
            "{label}: stale reason cleared"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Fold guard: a cancellation never rewrites an already-started or finished run.
// ---------------------------------------------------------------------------

#[test]
fn job_cancelled_span_does_not_rewrite_a_started_run() -> TestResult {
    let f = factory();
    let mut state = IntakeState::default();
    let job = admit_and_enqueue(&issues_opened("d-fold", "alice", 160), &mut state, &f, NOW);

    let mut run_started_attrs = Map::new();
    run_started_attrs.insert("model".into(), json!("alpha"));
    let run_started = Span::new(
        span_id("spiral", "run_started|d-fold"),
        "2027-01-01T00:01:00Z".to_string(),
        Some(job.item.clone()),
        Some(77),
        Stage::Build,
        "run_started",
        "spiral",
        "test-factory",
        run_started_attrs,
    );
    let cancelled = spiral_core::intake::job_cancelled_span(
        &job,
        78,
        "sender_paused",
        "2027-01-01T00:02:00Z",
        "test-factory",
    );

    let view = fold(&[run_started, cancelled]);
    assert_eq!(
        view.state,
        Some(ItemState::Building),
        "in-flight run state is preserved"
    );
    assert_eq!(view.cancel_reason, None);
    assert_eq!(
        view.runs,
        vec![77],
        "cancelled run id never joins view.runs"
    );

    // And the rollout gate `dispatch_revalidate = false` leaves queued jobs alone.
    let mut gated_f = f.clone();
    gated_f.paused_senders.push("alice".into());
    gated_f.dispatch_revalidate = false;
    assert_eq!(dispatch_revalidation_reason(&job, &gated_f), None);
    Ok(())
}
