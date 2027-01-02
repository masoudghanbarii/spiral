//! Tests for `spiral_exec::executor` (ADR-0001 D5, issues #26 and #29):
//! the capability modes, the span each attempt writes, idempotency per
//! action key, the three-failure abandonment, and the verifier's run -
//! its verdict span, its comment and its park. Everything runs against a
//! temp trace store, the in-memory [`FakeGitHub`] and the in-memory
//! [`FakeAgentRunner`] - no test spawns a process or touches the network
//! (ADR-0001 D2).

use serde_json::{json, Map, Value};
use spiral_core::action_catalog::{ActionLog, Denial, RunContext, ACTION_DENIED};
use spiral_core::decide::{decide, is_settled_kind, Action, VERIFY_STATUS_UNPUBLISHED};
use spiral_core::factory::{Factory, Mode};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::ItemState;
use spiral_core::verify::DAEMON_MARKER;
use spiral_core::verify::{feedback_comment, parse_criteria, Overall};
use spiral_exec::agent::{AgentError, FakeAgentRunner};
use spiral_exec::executor::{execute, Outcome, RETRY_LIMIT};
use spiral_exec::github::{CommentCall, FakeGitHub, GhError, Issue, PullRequest};
use spiral_exec::ingest_github::views_from_store;
use spiral_exec::prober::{FakeProber, ProbeOutcome};
use spiral_store::trace::TraceStore;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path for one test's store.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-executor-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

const NOW: &str = "2026-12-11T00:02:00Z";
const FACTORY: &str = "ab12cd34ef56";
const SHA: &str = "0123456789abcdef";
const REPO: &str = "masoudghanbarii/spiral";
const TEMPLATE: &str = "# Verifier\n\nChange for {{issue_title}}.\n\n## Criteria\n\n{{criteria}}\n\n## Diff\n\n{{diff}}\n\n## CI\n\n{{ci}}\n";
/// The model chain of the factory under test: two models, so the
/// fallback is exercisable.
const MODELS: [&str; 2] = ["model/one", "model/two"];

/// The one action of V2: the pending `spiral/verify` status.
fn action() -> Action {
    let item = "masoudghanbarii/spiral#26"
        .parse()
        .expect("owner/repo#issue");
    Action::SetStatus {
        item,
        repo: REPO.into(),
        sha: SHA.into(),
        context: spiral_core::decide::VERIFY_CONTEXT.into(),
        state: spiral_core::decide::StatusState::Pending,
        description: spiral_core::decide::VERIFY_DESCRIPTION.into(),
    }
}

fn store(label: &str) -> TraceStore {
    TraceStore::open(temp_dir(label)).expect("temp store opens")
}

/// Every span the store holds for the action's item.
fn spans_of(store: &TraceStore, action: &Action) -> Vec<Span> {
    store
        .read_item(action.item().expect("test actions carry an item"))
        .spans
}

/// An empty executor harness: a temp store, no GitHub effects recorded
/// yet and a fresh agent fake.
struct Harness {
    store: TraceStore,
    gh: FakeGitHub,
    agent: FakeAgentRunner,
    prober: FakeProber,
}

impl Harness {
    fn new(label: &str) -> Self {
        Harness {
            store: store(label),
            gh: FakeGitHub::new(),
            agent: FakeAgentRunner::new(),
            prober: FakeProber::healthy(),
        }
    }

    /// Execute one action in mode `On` - the harness rides the guarded
    /// routine with no run scope and a closed merge gate (issue #207):
    /// the catalog authorizes, and `None` proves the missing logger
    /// dispatches with a no-op recorder.
    fn exec(&self, action: &Action, mode: Mode) -> Outcome {
        self.exec_ctx(action, &RunContext::new(mode))
    }

    /// Execute one action in mode `On` with the merge gate attested
    /// (issue #207): the guarded routine's context behind a ship
    /// decision - the only way a merge-class action performs.
    fn exec_gate(&self, action: &Action, mode: Mode) -> Outcome {
        self.exec_ctx(action, &RunContext::new(mode).with_gate_open())
    }

    /// Execute one action under an explicit dispatch context (issue
    /// #207): the catalog's mode, scope, budget, gate and cancellation
    /// checks all apply, and the logger stays absent.
    fn exec_ctx(&self, action: &Action, run: &RunContext) -> Outcome {
        let models: Vec<String> = MODELS.iter().map(|model| model.to_string()).collect();
        execute(
            action,
            run,
            &self.store,
            &self.gh,
            &self.agent,
            &self.prober,
            TEMPLATE,
            &models,
            NOW,
            FACTORY,
            None,
        )
    }
}

/// A `pr_opened` span with the given PR and head SHA.
fn pr_opened(issue: u64, pr: u64, sha: &str, ts: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("pr".into(), json!(pr));
    attrs.insert("sha".into(), json!(sha));
    attrs.insert("branch".into(), json!(format!("agent/issue-{issue}")));
    Span::new(
        span_id("spiral", &format!("pr_opened:{issue}:{pr}:{ts}")),
        ts.into(),
        Some("masoudghanbarii/spiral#29".parse().unwrap()),
        None,
        Stage::Verify,
        "pr_opened",
        "spiral",
        FACTORY,
        attrs,
    )
}

/// A `ci_completed` span with `success` for the SHA.
fn ci_success(sha: &str, ts: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("sha".into(), json!(sha));
    attrs.insert("conclusion".into(), json!("success"));
    Span::new(
        span_id("spiral", &format!("ci_completed:{sha}:{ts}")),
        ts.into(),
        Some("masoudghanbarii/spiral#29".parse().unwrap()),
        None,
        Stage::Verify,
        "ci_completed",
        "spiral",
        FACTORY,
        attrs,
    )
}

/// An issue body with two acceptance criteria (one box unticked).
const CRITERIA_BODY: &str =
    "## Acceptance criteria\n\n- [ ] the first criterion\n- [ ] the second criterion\n";

fn issue_with_criteria() -> Issue {
    Issue {
        number: 12,
        state: "open".into(),
        title: "the work item".into(),
        body: Some(CRITERIA_BODY.into()),
        created_at: String::new(),
        updated_at: String::new(),
        closed_at: None,
        author: "masoudghanbarii".into(),
    }
}

/// The pass answers the verifier gives: a full `pass` on both criteria,
/// a `fail` on the first, and an answer with no JSON at all.
const PASS_ANSWER: &str = r#"{"results":[{"index":1,"pass":true,"evidence":"shown"},{"index":2,"pass":true,"evidence":"shown"}]}"#;
const FAIL_ANSWER: &str = r#"{"results":[{"index":1,"pass":false,"evidence":"not shown"},{"index":2,"pass":true,"evidence":"shown"}]}"#;
const ERROR_ANSWER: &str = "I cannot answer in JSON, sorry.";

/// The factory for the reactor-style pass tests: verify `On`.
fn factory() -> Factory {
    Factory {
        instructions: Default::default(),
        identity: None,
        agent: spiral_core::factory::AgentSettings::default(),
        merge_policy: Default::default(),
        pipeline: Default::default(),
        switch: Default::default(),
        builder: Default::default(),
        loop_guard: spiral_core::factory::LoopGuardConfig::default(),
        relay: Default::default(),
        contention: spiral_core::factory::ContentionConfig::default(),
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
        modes: spiral_core::factory::Modes {
            script: spiral_core::factory::Mode::Off,
            optimize: spiral_core::factory::Mode::Off,
            stage: spiral_core::factory::Mode::Off,
            scan: spiral_core::factory::Mode::Off,
            delivery: spiral_core::factory::Mode::Off,
            outbox: spiral_core::factory::Mode::Off,
            verify: Mode::On,
            release: Mode::Shadow,
            rollback: Mode::Off,
            improve: Mode::Shadow,
            intake: Mode::Off,
            result_delivery: Mode::Off,
            agent_archive: Mode::Off,
            subagent: Mode::Off,
            desktop: Mode::Off,
        },
        promotion: spiral_core::factory::Promotion { after: 5 },
        budgets: spiral_core::factory::Budgets {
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
        models: spiral_core::factory::Models {
            paused: Vec::new(),
            verify: Vec::new(),
            chain: vec!["model/one".into(), "model/two".into()],
            efforts: std::collections::BTreeMap::new(),
            effort: None,
            advisor: None,
            advisors: std::collections::BTreeMap::new(),
            routes: std::collections::BTreeMap::new(),
            aliases: std::collections::BTreeMap::new(),
        },
        release: spiral_core::factory::Release { quiet_minutes: 5 },
        watch: spiral_core::factory::Watch {
            minutes: 10,
            interval_seconds: 30,
            fail_threshold: 3,
            min_success_rate: 0.8,
        },
        improve: spiral_core::factory::Improve {
            max_open: 5,
            trial_items: 2,
            min_count: 3,
            window_items: 30,
            every_hours: 24,
            guard_delta: 0.1,
        },
        frozen: spiral_core::factory::Frozen {
            paths: vec!["scripts/ci.sh".into()],
        },
        runner_fleets: Vec::new(),
        commit_attribution: None,
        credential_scopes: Default::default(),
        target: Vec::new(),
        outbox: None,
        quality_budget: None,
        paused_senders: Vec::new(),
        dispatch_revalidate: true,
        image_variants: vec![],
        backend: Default::default(),
        tracker: Default::default(),
        permissions: spiral_core::permissions::Permissions::default(),
        merge: None,
        diff_guard: Default::default(),
        delivery_limits: Default::default(),
        scheduling: Default::default(),
        governance_intake: None,
        max_simultaneous_runs: None,
        review_thresholds: None,
        providers: Vec::new(),
        usage_windows: Vec::new(),
    }
}

/// The store's whole history (the reader's order) and its settled keys -
/// the `run` reactor's step 4, shrunk for the tests.
fn history(store: &TraceStore) -> (std::collections::HashSet<String>, Vec<Span>) {
    let mut spans = Vec::new();
    for item in store.list_items().expect("items list") {
        spans.extend(store.read_item(&item).spans);
    }
    spans.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    let done_keys = spans
        .iter()
        .filter(|span| is_settled_kind(&span.kind))
        .filter_map(|span| span.attrs.get("key").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    (done_keys, spans)
}

/// One reactor pass (issues #29): fold, decide, execute in mode `On`.
/// Mirrors `spiral run` up to the ingest.
fn run_pass(h: &Harness) -> Vec<Outcome> {
    let views = views_from_store(&h.store).expect("the fold works");
    let (done_keys, spans) = history(&h.store);
    let actions = decide(&views, &done_keys, &spans, &factory());
    actions
        .iter()
        .map(|action| h.exec(action, Mode::On))
        .collect()
}

/// Verdict spans of the item, in store order.
fn verdict_spans(store: &TraceStore) -> Vec<Span> {
    store
        .read_item(&"masoudghanbarii/spiral#29".parse().unwrap())
        .spans
        .into_iter()
        .filter(|span| span.kind == "verdict")
        .collect()
}

// --------------------------------------------------------------------- mode

#[test]
fn mode_off_decides_nothing_at_all() {
    let store = store("off");
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let action = action();
    let outcome = execute(
        &action,
        &RunContext::new(Mode::Off),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(outcome, Outcome::Skipped);
    assert_eq!(gh.calls(), 0, "off mode must not touch GitHub");
    assert!(
        spans_of(&store, &action).is_empty(),
        "off mode writes no span"
    );
}

#[test]
fn mode_shadow_records_the_decision_and_performs_no_effect() {
    let store = store("shadow");
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let action = action();
    let key = action.key();

    let outcome = execute(
        &action,
        &RunContext::new(Mode::Shadow),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(outcome, Outcome::Shadow);
    assert_eq!(gh.calls(), 0, "shadow mode makes no GitHub call");
    assert!(gh.statuses().is_empty(), "shadow mode sets no status");

    let spans = spans_of(&store, &action);
    assert_eq!(spans.len(), 1);
    let span = &spans[0];
    assert_eq!(span.kind, "action_shadow");
    assert_eq!(span.stage, Stage::Verify);
    assert_eq!(span.source, "spiral");
    assert_eq!(span.ts, NOW);
    assert_eq!(span.factory, FACTORY);
    assert_eq!(
        span.id,
        span_id("spiral", &format!("action_shadow:{key}:1"))
    );
    assert_eq!(
        span.attrs.get("key").and_then(Value::as_str),
        Some(key.as_str())
    );
    assert_eq!(
        span.attrs.get("capability").and_then(Value::as_str),
        Some("verify")
    );
    assert_eq!(span.attrs.get("sha").and_then(Value::as_str), Some(SHA));
    assert_eq!(
        span.attrs.get("context").and_then(Value::as_str),
        Some(spiral_core::decide::VERIFY_CONTEXT)
    );
    assert_eq!(
        span.attrs.get("state").and_then(Value::as_str),
        Some("pending")
    );
    assert_eq!(
        span.attrs.get("description").and_then(Value::as_str),
        Some(spiral_core::decide::VERIFY_DESCRIPTION)
    );

    // The same decision is not recorded twice: a settled key is closed.
    let again = execute(
        &action,
        &RunContext::new(Mode::Shadow),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(again, Outcome::Skipped);
    assert_eq!(spans_of(&store, &action).len(), 1);
}

#[test]
fn mode_on_calls_set_status_once_and_appends_action_done() {
    let store = store("on");
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let action = action();
    let key = action.key();

    let outcome = execute(
        &action,
        &RunContext::new(Mode::On),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(outcome, Outcome::Done);

    let statuses = gh.statuses();
    assert_eq!(statuses.len(), 1, "the effect happens exactly once");
    let call = &statuses[0];
    assert_eq!(call.repo, REPO);
    assert_eq!(call.sha, SHA);
    assert_eq!(call.context, spiral_core::decide::VERIFY_CONTEXT);
    assert_eq!(call.state, "pending");
    assert_eq!(call.description, spiral_core::decide::VERIFY_DESCRIPTION);

    let spans = spans_of(&store, &action);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].kind, "action_done");
    assert_eq!(
        spans[0].id,
        span_id("spiral", &format!("action_done:{key}:1"))
    );
    assert_eq!(spans[0].factory, FACTORY);
    assert_eq!(spans[0].ts, NOW);

    // Executing the same action twice performs the effect once.
    let again = execute(
        &action,
        &RunContext::new(Mode::On),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(again, Outcome::Skipped);
    assert_eq!(gh.statuses().len(), 1, "no second call");
    assert_eq!(spans_of(&store, &action).len(), 1, "no second done span");
}

// ------------------------------------------------------------------ failures

#[test]
fn a_failing_set_status_appends_action_failed() {
    let store = store("failed");
    let gh = FakeGitHub::new().with_failing_repo(REPO);
    let agent = FakeAgentRunner::new();
    let action = action();
    let key = action.key();

    let outcome = execute(
        &action,
        &RunContext::new(Mode::On),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(outcome, Outcome::Failed);
    assert!(gh.statuses().is_empty(), "a failing call sets no status");

    let spans = spans_of(&store, &action);
    assert_eq!(
        spans.len(),
        1,
        "only the failure span, not an abandoned one"
    );
    assert_eq!(spans[0].kind, "action_failed");
    assert_eq!(
        spans[0].id,
        span_id("spiral", &format!("action_failed:{key}:1"))
    );
    let error = spans[0].attrs.get("error").and_then(Value::as_str);
    assert!(error.is_some(), "attrs.error carries the typed error");
    assert!(error.unwrap().contains("gh exited non-zero"));

    // A failed key is not settled: the next pass decides and retries it.
    let outcome = execute(
        &action,
        &RunContext::new(Mode::On),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(outcome, Outcome::Failed);
    let spans = spans_of(&store, &action);
    let ids: Vec<String> = spans.iter().map(|span| span.id.clone()).collect();
    assert_eq!(ids.len(), 2, "the second failure is a second span");
    let second = span_id("spiral", &format!("action_failed:{key}:2"));
    assert!(ids.contains(&second), "the attempt number moved");
}

#[test]
fn three_failures_append_action_abandoned_and_stop_the_key() {
    let store = store("abandoned");
    let gh = FakeGitHub::new().with_failing_repo(REPO);
    let agent = FakeAgentRunner::new();
    let action = action();

    for attempt in 1..=RETRY_LIMIT {
        let outcome = execute(
            &action,
            &RunContext::new(Mode::On),
            &store,
            &gh,
            &agent,
            &FakeProber::healthy(),
            TEMPLATE,
            &[],
            NOW,
            FACTORY,
            None,
        );
        assert_eq!(outcome, Outcome::Failed);
        let spans = spans_of(&store, &action);
        assert_eq!(
            spans.iter().filter(|s| s.kind == "action_failed").count(),
            attempt as usize,
            "failure {attempt} is recorded"
        );
        if attempt < RETRY_LIMIT {
            assert!(
                !spans.iter().any(|s| s.kind == "action_abandoned"),
                "attempt {attempt} must not abandon yet"
            );
        } else {
            let abandoned: Vec<&Span> = spans
                .iter()
                .filter(|s| s.kind == "action_abandoned")
                .collect();
            assert_eq!(abandoned.len(), 1, "the abandonment marker is there");
        }
    }

    // No further attempts: the key is abandoned.
    let outcome = execute(
        &action,
        &RunContext::new(Mode::On),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(outcome, Outcome::Skipped);
    assert!(gh.statuses().is_empty());
    let spans = spans_of(&store, &action);
    assert_eq!(
        spans
            .iter()
            .filter(|s| s.kind == "action_abandoned")
            .count(),
        1
    );
    assert_eq!(
        spans.iter().filter(|s| s.kind == "action_failed").count(),
        3
    );
}

/// A status write GitHub refuses (HTTP 403) is the permissions failure
/// (issue #237): the pass records one `action_failed`, then parks the
/// item with the gate's note - no futile retries, the item folds
/// `Parked`, and `decide` stops proposing the same write. A generic
/// (non-permissions) failure stays on the ordinary retry road.
#[test]
fn a_permissions_refused_set_status_parks_the_item() {
    let store = store("permissions-park");
    let gh = FakeGitHub::new().with_set_status_failures(
        REPO,
        vec![GhError::Failed {
            stderr: "gh: HTTP 403: Resource not accessible by integration".into(),
        }],
    );
    let agent = FakeAgentRunner::new();
    let action = action();

    let outcome = execute(
        &action,
        &RunContext::new(Mode::On),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(outcome, Outcome::Failed);
    assert!(gh.statuses().is_empty(), "a refused write sets no status");

    let spans = spans_of(&store, &action);
    assert_eq!(
        spans.len(),
        2,
        "the attempt's failure span and the park, nothing else"
    );
    assert_eq!(spans[0].kind, "action_failed");
    let parked = &spans[1];
    assert_eq!(parked.kind, "parked");
    assert_eq!(parked.stage, Stage::Verify);
    assert_eq!(
        parked.attrs.get("note").and_then(Value::as_str),
        Some(VERIFY_STATUS_UNPUBLISHED),
        "the merge gate's note rides the park"
    );
    assert_eq!(parked.attrs.get("sha").and_then(Value::as_str), Some(SHA));
    // The fold: the item is at the side exit.
    let view = views_from_store(&store)
        .expect("the items fold")
        .into_iter()
        .find(|(item, _)| Some(item) == action.item())
        .expect("the action's item folds")
        .1;
    assert_eq!(view.state, Some(ItemState::Parked));
    // The pass-level guard is the fold: `decide` proposes nothing for a
    // `Parked` item (issue #29's tests), so the executor is never asked
    // for the same write again. A repeat `execute` here would retry the
    // key - the key guard's own business, not the park's.
}

/// A generic (non-permissions) `set_status` failure keeps the ordinary
/// retry road: no park is written for it (issue #237).
#[test]
fn a_generic_set_status_failure_writes_no_park() {
    let store = store("generic-failure");
    let gh = FakeGitHub::new().with_set_status_failures(
        REPO,
        vec![GhError::Failed {
            stderr: "gh: HTTP 502:Bad Gateway".into(),
        }],
    );
    let agent = FakeAgentRunner::new();
    let action = action();
    let outcome = execute(
        &action,
        &RunContext::new(Mode::On),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(outcome, Outcome::Failed);
    let spans = spans_of(&store, &action);
    assert_eq!(spans.len(), 1, "only the failure span");
    assert_eq!(spans[0].kind, "action_failed");
    assert!(
        spans.iter().all(|s| s.kind != "parked"),
        "no park for a failure that is not the permissions class"
    );
}

// ----------------------------------------------------------------- attempts

#[test]
fn a_key_that_failed_twice_succeeds_as_attempt_three() {
    let store = store("attempt3");
    let action = action();

    let failing = FakeGitHub::new().with_failing_repo(REPO);
    let agent = FakeAgentRunner::new();
    assert_eq!(
        execute(
            &action,
            &RunContext::new(Mode::On),
            &store,
            &failing,
            &agent,
            &FakeProber::healthy(),
            TEMPLATE,
            &[],
            NOW,
            FACTORY,
            None,
        ),
        Outcome::Failed
    );
    let working = FakeGitHub::new();
    let outcome = execute(
        &action,
        &RunContext::new(Mode::On),
        &store,
        &working,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    );
    assert_eq!(outcome, Outcome::Done, "the retry goes through");
    assert_eq!(working.statuses().len(), 1);

    let spans = spans_of(&store, &action);
    let done: Vec<&Span> = spans.iter().filter(|s| s.kind == "action_done").collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].factory, FACTORY);
    assert_eq!(done[0].ts, NOW);
}

// ----------------------------------------------------------------- verifier

#[test]
fn a_run_verifier_renders_and_appends_the_verdict_span() {
    let mut h = Harness::new("verifier-run");
    h.gh =
        h.gh.clone()
            .with_issue(REPO, 29, issue_with_criteria())
            .with_diff(REPO, 5, "diff --git a/x b/x\n+the change\n");
    // The prompt the fake sees is not kept by the fake; the verdict is.
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);

    assert_eq!(h.agent.calls(), 1, "the first model answers, no fallback");
    let spans = verdict_spans(&h.store);
    assert_eq!(spans.len(), 1, "one verdict span");
    let span = &spans[0];
    assert_eq!(span.kind, "verdict");
    assert_eq!(span.stage, Stage::Verify);
    assert_eq!(span.ts, NOW);
    assert_eq!(span.factory, FACTORY);
    assert_eq!(
        span.id,
        span_id(
            "spiral",
            &format!("verdict:masoudghanbarii/spiral#29:{SHA}:pass:0")
        )
    );
    assert_eq!(
        span.attrs.get("overall").and_then(Value::as_str),
        Some("pass")
    );
    assert_eq!(span.attrs.get("sha").and_then(Value::as_str), Some(SHA));
    assert_eq!(span.attrs.get("pr").and_then(Value::as_u64), Some(5));
    assert_eq!(
        span.attrs.get("model").and_then(Value::as_str),
        Some("model/one")
    );
    assert_eq!(span.attrs.get("attempt").and_then(Value::as_u64), Some(0));
    let results = span
        .attrs
        .get("results")
        .and_then(Value::as_array)
        .expect("results ride along");
    assert_eq!(results.len(), 2);
    // The criteria the verdict judged ride along too (issue #29).
    let criteria = span
        .attrs
        .get("criteria")
        .and_then(Value::as_array)
        .expect("criteria ride along");
    assert_eq!(criteria.len(), 2);

    assert_eq!(
        span.attrs.get("criteria_source").and_then(Value::as_str),
        Some("issue_body"),
        "an item no run froze reads the body"
    );

    // The action itself settled with a done span.
    let spans = spans_of(&h.store, &action);
    assert!(spans.iter().any(|s| s.kind == "action_done"));
}

/// The frozen list outranks the live body (issue #5071): an agent that
/// rewrites the issue is still judged on what was asked, on every attempt.
#[test]
fn an_edited_issue_body_does_not_change_the_frozen_criteria() {
    let mut h = Harness::new("verifier-frozen");
    h.gh =
        h.gh.clone()
            .with_issue(REPO, 29, issue_with_criteria())
            .with_diff(REPO, 5, "a reviewable diff");
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);
    let item: ItemRef = "masoudghanbarii/spiral#29".parse().expect("the item");
    let asked = spiral_core::verify::parse_criteria(
        "## Acceptance criteria\n\n- [ ] the first ask\n- [ ] the second ask\n",
    );
    let frozen = spiral_core::verify::criteria_frozen_span(&item, 1, false, &asked, NOW, FACTORY);
    h.store.append(&frozen).expect("the freeze lands");
    // A later freeze of another list is the same span id: the first stands.
    let edited = spiral_core::verify::criteria_frozen_span(&item, 2, false, &[], NOW, FACTORY);
    h.store.append(&edited).expect("the duplicate is accepted");

    assert_eq!(h.exec(&run_verifier_action(), Mode::On), Outcome::Done);
    let spans = verdict_spans(&h.store);
    assert_eq!(
        spiral_core::verify::criteria_from_span(&spans[0]),
        asked,
        "the frozen text, not the live body's"
    );
    assert_eq!(
        spans[0]
            .attrs
            .get("criteria_source")
            .and_then(Value::as_str),
        Some("frozen")
    );
}

#[test]
fn an_issue_without_criteria_gets_a_skipped_verdict() {
    let mut h = Harness::new("verifier-skipped");
    h.gh = h.gh.with_diff(REPO, 5, "a reviewable diff");
    // The default issue of the fake has no body: no criteria to judge.
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let spans = verdict_spans(&h.store);
    assert_eq!(spans.len(), 1);
    assert_eq!(
        spans[0].attrs.get("overall").and_then(Value::as_str),
        Some("skipped")
    );
    assert_eq!(
        spans[0].attrs.get("note").and_then(Value::as_str),
        Some("no acceptance criteria")
    );
}

#[test]
fn an_error_answer_falls_back_to_the_next_model_once() {
    let mut h = Harness::new("verifier-fallback");
    h.gh = h.gh.with_diff(REPO, 5, "a reviewable diff");
    h.gh = h.gh.clone().with_issue(REPO, 29, issue_with_criteria());
    h.agent = FakeAgentRunner::new()
        .with_answer("model/one", ERROR_ANSWER)
        .with_answer("model/two", PASS_ANSWER);
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done, "the second model saved the run");
    assert_eq!(h.agent.calls(), 2, "the fallback is exactly one model");
    let spans = verdict_spans(&h.store);
    assert_eq!(spans.len(), 1, "only the final model's verdict lands");
    assert_eq!(
        spans[0].attrs.get("model").and_then(Value::as_str),
        Some("model/two")
    );
    assert_eq!(
        spans[0].attrs.get("overall").and_then(Value::as_str),
        Some("pass")
    );
}

#[test]
fn pinned_verifier_models_replace_the_chain_and_are_stamped() {
    let mut h = Harness::new("verifier-pinned");
    h.gh = h.gh.with_diff(REPO, 5, "a reviewable diff");
    h.gh = h.gh.clone().with_issue(REPO, 29, issue_with_criteria());
    h.agent = FakeAgentRunner::new()
        .with_answer("judge/one", ERROR_ANSWER)
        .with_answer("judge/two", ERROR_ANSWER)
        .with_answer("judge/three", PASS_ANSWER);
    let pinned = ["judge/one", "judge/two", "judge/three"].map(String::from);
    let run = RunContext::new(Mode::On).with_verifier_models(Some(pinned.to_vec()));

    assert_eq!(h.exec_ctx(&run_verifier_action(), &run), Outcome::Done);
    assert_eq!(h.agent.calls(), 3, "the whole pinned list is walked");
    let spans = verdict_spans(&h.store);
    let attr = |key: &str| spans.first().and_then(|span| span.attrs.get(key).cloned());
    assert_eq!(attr("model"), Some(json!("judge/three")));
    assert_eq!(attr("model_source"), Some(json!("verify")));
    assert_eq!(attr("model_position"), Some(json!(2)));
}

#[test]
fn an_unpinned_verifier_says_its_model_came_from_the_chain() {
    let mut h = Harness::new("verifier-unpinned");
    h.gh = h.gh.with_diff(REPO, 5, "a reviewable diff");
    h.gh = h.gh.clone().with_issue(REPO, 29, issue_with_criteria());
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);

    assert_eq!(h.exec(&run_verifier_action(), Mode::On), Outcome::Done);
    let spans = verdict_spans(&h.store);
    let attr = |key: &str| spans.first().and_then(|span| span.attrs.get(key).cloned());
    assert_eq!(attr("model_source"), Some(json!("chain")));
    assert_eq!(attr("model_position"), Some(json!(0)));
}

#[test]
fn a_runner_error_also_moves_to_the_next_model() {
    let mut h = Harness::new("verifier-runner-error");
    h.gh = h.gh.with_diff(REPO, 5, "a reviewable diff");
    h.gh = h.gh.clone().with_issue(REPO, 29, issue_with_criteria());
    h.agent = FakeAgentRunner::new()
        .with_error(
            "model/one",
            AgentError::Failed {
                stderr: "the model is down".into(),
            },
        )
        .with_answer("model/two", PASS_ANSWER);
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(h.agent.calls(), 2);
    let spans = verdict_spans(&h.store);
    assert_eq!(
        spans[0].attrs.get("model").and_then(Value::as_str),
        Some("model/two")
    );
}

#[test]
fn an_unusable_final_verdict_lands_and_fails_the_action() {
    let mut h = Harness::new("verifier-error-verdict");
    h.gh = h.gh.with_diff(REPO, 5, "a reviewable diff");
    h.gh = h.gh.clone().with_issue(REPO, 29, issue_with_criteria());
    h.agent = FakeAgentRunner::new()
        .with_answer("model/one", ERROR_ANSWER)
        .with_answer("model/two", ERROR_ANSWER);
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Failed);
    // The error verdict itself lands as evidence - rule 6 counts them.
    let spans = verdict_spans(&h.store);
    assert_eq!(spans.len(), 1);
    assert_eq!(
        spans[0].attrs.get("overall").and_then(Value::as_str),
        Some("error")
    );
    assert!(spans[0]
        .attrs
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .contains("JSON"));
    // The failed attempt carries the typed error.
    let spans = spans_of(&h.store, &action);
    let failed: Vec<&Span> = spans.iter().filter(|s| s.kind == "action_failed").collect();
    assert_eq!(failed.len(), 1);
    let error = failed[0]
        .attrs
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(error.contains("agent"));
}

#[test]
fn a_failing_comment_or_diff_fails_the_run_verifier() {
    let mut h = Harness::new("verifier-gh-error");
    h.gh =
        h.gh.clone()
            .with_issue(REPO, 29, issue_with_criteria())
            .with_failing_repo(REPO);
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Failed);
    assert_eq!(h.agent.calls(), 0, "the agent never ran");
    assert!(
        verdict_spans(&h.store).is_empty(),
        "no verdict without material"
    );
}

fn run_verifier_action() -> Action {
    Action::RunVerifier {
        item: "masoudghanbarii/spiral#29".parse().unwrap(),
        repo: REPO.into(),
        pr: 5,
        sha: SHA.into(),
    }
}

// Issue #248: the evidence gates - visual proof and failure-mode test
// coverage - beside the criteria and CI checks.

/// Configure the fake's verifier material: issue, diff, changed paths
/// and the PR the `pr` read answers with.
fn gate_gh(body: &str, files: Vec<String>, diff: &str) -> FakeGitHub {
    FakeGitHub::new()
        .with_issue(REPO, 29, issue_with_criteria())
        .with_diff(REPO, 5, diff)
        .with_files(REPO, 5, files)
        .with_pr(
            REPO,
            "agent/issue-29",
            PullRequest::open(5, SHA, "2026-12-14T09:00:00Z").titled("the change", body),
        )
}

#[test]
fn a_visual_pr_without_rendered_proof_is_held_by_the_gate() {
    let mut h = Harness::new("verifier-visual-missing");
    h.gh = gate_gh(
        "A careful change, described, with no proof of the rendering.",
        vec!["rust/crates/spiral-app/src/ui.rs".into()],
        "diff --git a/ui b/ui\n+ui.label(\"hello\");\n",
    );
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);

    let outcome = h.exec(&run_verifier_action(), Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let spans = verdict_spans(&h.store);
    assert_eq!(spans.len(), 1);
    // The criteria passed but the gate holds the verdict.
    assert_eq!(
        spans[0].attrs.get("overall").and_then(Value::as_str),
        Some("fail")
    );
    assert!(spans[0]
        .attrs
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .contains("without rendered proof"));
    // The evidence checks ride the structured verdict.
    assert_eq!(
        spans[0].attrs.get("visual").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        spans[0]
            .attrs
            .get("visual_evidence")
            .and_then(Value::as_str),
        Some("missing")
    );
    assert!(
        spans[0].attrs.get("requires_human_review").is_none(),
        "the plain missing case is non-compliant, not a review request"
    );
}

#[test]
fn a_visual_pr_with_a_screenshot_passes_the_gate() {
    let mut h = Harness::new("verifier-visual-proof");
    h.gh = gate_gh(
        "The change, rendered:\n\n![after](https://github.com/user-attachments/assets/after.png)",
        vec!["rust/crates/spiral-app/src/ui.rs".into()],
        "diff --git a/ui b/ui\n+ui.label(\"hello\");\n",
    );
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);

    let outcome = h.exec(&run_verifier_action(), Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let spans = verdict_spans(&h.store);
    assert_eq!(spans.len(), 1);
    assert_eq!(
        spans[0].attrs.get("overall").and_then(Value::as_str),
        Some("pass")
    );
    assert_eq!(
        spans[0]
            .attrs
            .get("visual_evidence")
            .and_then(Value::as_str),
        Some("present")
    );
}

#[test]
fn a_headless_visual_pr_is_flagged_for_human_review() {
    let mut h = Harness::new("verifier-visual-headless");
    h.gh = gate_gh(
        "visual-evidence: headless - this run has no display, the rendering \
         could not be captured",
        vec!["rust/crates/spiral-app/src/ui.rs".into()],
        "diff --git a/ui b/ui\n+ui.label(\"hello\");\n",
    );
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);

    let outcome = h.exec(&run_verifier_action(), Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let spans = verdict_spans(&h.store);
    assert_eq!(spans.len(), 1);
    // Held - never a merge verdict - but flagged as review-required.
    assert_eq!(
        spans[0].attrs.get("overall").and_then(Value::as_str),
        Some("fail")
    );
    assert_eq!(
        spans[0]
            .attrs
            .get("requires_human_review")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert!(spans[0]
        .attrs
        .get("visual_evidence")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .contains("headless"));
}

#[test]
fn a_sandbox_pr_without_failure_mode_tests_is_held() {
    let mut h = Harness::new("verifier-sandbox-missing");
    h.gh = gate_gh(
        "",
        vec!["rust/crates/spiral-exec/src/sandbox.rs".into()],
        "diff --git a/s b/s\n+fn run(command: &str) {\n+    spawn(command)\n+}",
    );
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);

    let outcome = h.exec(&run_verifier_action(), Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let spans = verdict_spans(&h.store);
    assert_eq!(spans.len(), 1);
    assert_eq!(
        spans[0].attrs.get("overall").and_then(Value::as_str),
        Some("fail")
    );
    assert_eq!(
        spans[0].attrs.get("visual").and_then(Value::as_bool),
        Some(false)
    );
    let modes = spans[0]
        .attrs
        .get("missing_failure_modes")
        .and_then(Value::as_array)
        .expect("the missing modes ride along");
    assert_eq!(modes.len(), 3);
    assert!(spans[0]
        .attrs
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .contains("missing failure-mode tests"));
}

#[test]
fn a_sandbox_pr_with_the_failure_mode_tests_is_accepted() {
    let mut h = Harness::new("verifier-sandbox-covered");
    let diff = "diff --git a/s b/s\n\
                +fn run(command: &str) {\n\
                +    spawn(command)\n\
                +}\n\
                +#[test]\n\
                +fn envs_do_not_leak_into_the_child() {}\n\
                +#[test]\n\
                +fn partial_result_write_is_not_published() {}\n\
                +#[test]\n\
                +fn malformed_input_is_rejected() {}\n";
    h.gh = gate_gh(
        "",
        vec!["rust/crates/spiral-exec/src/sandbox.rs".into()],
        diff,
    );
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);

    let outcome = h.exec(&run_verifier_action(), Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let spans = verdict_spans(&h.store);
    assert_eq!(spans.len(), 1);
    assert_eq!(
        spans[0].attrs.get("overall").and_then(Value::as_str),
        Some("pass")
    );
    assert!(
        spans[0].attrs.get("missing_failure_modes").is_none(),
        "nothing missing, nothing to record"
    );
}

/// The evidence gate failures reach the author through the feedback
/// comment's note line.
#[test]
fn the_gate_failure_reaches_the_feedback_comment() {
    let verdict = spiral_core::verify::Verdict {
        item: "masoudghanbarii/spiral#29".parse().unwrap(),
        pr: Some(5),
        sha: SHA.into(),
        model: "model/one".into(),
        overall: Overall::Fail,
        results: Vec::new(),
        note: "visual change without rendered proof: add a screenshot or video".into(),
    };
    let comment = feedback_comment(&verdict, &parse_criteria(CRITERIA_BODY));
    assert!(comment.contains("Note: visual change without rendered proof"));
    assert!(comment.contains("push to the same branch"));
}

fn comment_action(body: &str, purpose: spiral_core::decide::CommentPurpose) -> Action {
    Action::PostComment {
        item: "masoudghanbarii/spiral#29".parse().unwrap(),
        repo: REPO.into(),
        issue: 29,
        sha: SHA.into(),
        body: body.into(),
        purpose,
    }
}

#[test]
fn a_post_comment_posts_once_per_key() {
    let h = Harness::new("comment");
    let action = comment_action("the body", spiral_core::decide::CommentPurpose::Feedback);

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let comments = h.gh.comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(
        comments[0],
        CommentCall {
            repo: REPO.into(),
            issue: 29,
            body: "the body".into(),
        }
    );

    // The same comment is not posted twice.
    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Skipped);
    assert_eq!(h.gh.comments().len(), 1);
}

#[test]
fn a_park_appends_the_parked_span() {
    let h = Harness::new("park");
    let action = Action::Park {
        item: "masoudghanbarii/spiral#29".parse().unwrap(),
        sha: SHA.into(),
        note: "reached the retry budget (3)".into(),
    };

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let all = spans_of(&h.store, &action);
    let parked: Vec<&Span> = all.iter().filter(|s| s.kind == "parked").collect();
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].stage, Stage::Verify);
    assert_eq!(parked[0].source, "spiral");
    assert_eq!(parked[0].ts, NOW);
    assert_eq!(parked[0].factory, FACTORY);
    assert_eq!(
        parked[0].attrs.get("note").and_then(Value::as_str),
        Some("reached the retry budget (3)")
    );
    assert_eq!(
        parked[0].attrs.get("sha").and_then(Value::as_str),
        Some(SHA)
    );

    // The parked span folds the item back to `Parked`.
    let views = views_from_store(&h.store).expect("the fold works");
    let (_, view) = views
        .iter()
        .find(|(item, _)| item.issue == 29 && item.owner == "masoudghanbarii")
        .expect("the item is in the fold");
    assert_eq!(view.state, Some(ItemState::Parked));
}

// ---------------------------------------------------- the reactor, end to end

/// Seed the store with the item's two GitHub facts: a PR and green CI on
/// its head SHA - enough for the verifier cycle to start.
fn seeded(label: &str) -> Harness {
    let mut h = Harness::new(label);
    // The verifiable diff: the guard's fail-closed mouth (issue #4690)
    // only speaks when the head carries nothing at all.
    h.gh = h.gh.with_diff(REPO, 5, "a reviewable diff");
    h.store
        .append(&pr_opened(29, 5, SHA, "2026-12-11T00:00:00Z"))
        .expect("pr span");
    h.store
        .append(&ci_success(SHA, "2026-12-11T00:00:01Z"))
        .expect("ci span");
    h
}

#[test]
fn green_ci_leads_to_the_verifier_run_and_a_success_status() {
    let mut h = seeded("reactor-pass");
    h.gh =
        h.gh.clone()
            .with_issue(REPO, 29, issue_with_criteria())
            .with_diff(REPO, 5, "diff --git a/x b/x\n+the change\n");
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);

    // Pass 1: the pending status and the verifier run.
    let outcomes = run_pass(&h);
    assert_eq!(outcomes, vec![Outcome::Done, Outcome::Done]);
    // Pass 2: the verdict from pass 1 completes the status.
    let outcomes = run_pass(&h);
    assert_eq!(outcomes.len(), 1, "only the success status is left");
    let statuses = h.gh.statuses();
    assert_eq!(statuses.len(), 2, "{statuses:?}");
    let success = statuses
        .iter()
        .find(|call| call.state == "success")
        .expect("the success status");
    assert_eq!(success.sha, SHA);
    assert_eq!(success.description, "verification passed");

    // Pass 3: nothing new - an unchanged SHA never runs the verifier
    // again after a verdict.
    let outcomes = run_pass(&h);
    assert!(outcomes.is_empty(), "{outcomes:?}");
}

#[test]
fn a_failed_verdict_sends_exactly_one_feedback_comment() {
    let mut h = seeded("reactor-fail");
    h.gh = h.gh.clone().with_issue(REPO, 29, issue_with_criteria());
    h.agent = FakeAgentRunner::new().with_answer("model/one", FAIL_ANSWER);

    // Pass 1: pending status + verifier run (verdict: fail).
    let outcomes = run_pass(&h);
    assert_eq!(outcomes, vec![Outcome::Done, Outcome::Done]);
    // Pass 2: the folded item answers the failure status and feedback.
    let outcomes = run_pass(&h);
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    let comments = h.gh.comments();
    assert_eq!(comments.len(), 1, "one feedback comment");
    assert!(
        !comments[0].body.contains(DAEMON_MARKER),
        "the feedback has no marker, so the daemon re-runs the builder"
    );
    assert!(comments[0].body.contains("Criteria 1"));
    assert!(
        comments[0].body.contains("not shown"),
        "the evidence is quoted"
    );

    // Pass 3: the same verdict decides nothing new - the comment does
    // not repeat while the SHA and verdict stand.
    let outcomes = run_pass(&h);
    assert!(outcomes.is_empty(), "{outcomes:?}");
    assert_eq!(h.gh.comments().len(), 1);

    // The item folded to Building: the builder owns it now.
    let views = views_from_store(&h.store).expect("the fold works");
    let (_, view) = views
        .iter()
        .find(|(item, _)| item.issue == 29)
        .expect("the item is in the fold");
    assert_eq!(view.state, Some(ItemState::Building));
    assert_eq!(view.retries, 1);
}

/// Three passes of an agent that always answers without JSON: three
/// `error` verdicts, the retry budget reached, the item parked.
#[test]
fn three_error_verdicts_park_the_item_with_the_unavailable_note() {
    let mut h = seeded("reactor-error-park");
    h.gh = h.gh.clone().with_issue(REPO, 29, issue_with_criteria());
    h.agent = FakeAgentRunner::new()
        .with_answer("model/one", ERROR_ANSWER)
        .with_answer("model/two", ERROR_ANSWER);

    // Pass 1: the verdict errored once; the action failed once.
    let outcomes = run_pass(&h);
    assert_eq!(outcomes, vec![Outcome::Done, Outcome::Failed]);
    assert_eq!(verdict_spans(&h.store).len(), 1);
    // Pass 2: the verifier runs again (one error so far), errors again.
    let outcomes = run_pass(&h);
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert_eq!(verdict_spans(&h.store).len(), 2);
    // Pass 3: the third error verdict, the third failure - abandoned.
    // Only the verifier run remains to decide: the error status key
    // settled in pass 2.
    let outcomes = run_pass(&h);
    assert_eq!(outcomes, vec![Outcome::Failed], "{outcomes:?}");
    assert_eq!(verdict_spans(&h.store).len(), 3);
    // Pass 4: the budget is reached; the item parks.
    let outcomes = run_pass(&h);
    assert_eq!(outcomes.len(), 2, "{outcomes:?} - comment and park");
    let comments = h.gh.comments();
    assert_eq!(comments.len(), 1);
    assert!(comments[0].body.contains("verifier unavailable"));
    assert!(
        comments[0].body.ends_with(DAEMON_MARKER),
        "the park comment ends with the marker"
    );

    // The fold carries the item to `Parked`, and nothing runs after.
    let views = views_from_store(&h.store).expect("the fold works");
    let (_, view) = views
        .iter()
        .find(|(item, _)| item.issue == 29)
        .expect("the item is in the fold");
    assert_eq!(view.state, Some(ItemState::Parked));
    let outcomes = run_pass(&h);
    assert!(outcomes.is_empty(), "{outcomes:?}");
}

#[test]
fn shadow_mode_runs_no_verifier_and_posts_no_comment() {
    let mut h = seeded("reactor-shadow");
    h.gh = h.gh.clone().with_issue(REPO, 29, issue_with_criteria());
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);

    // The same decisions, but in shadow mode: every one of them lands as
    // `action_shadow`, and nothing reaches GitHub.
    let views = views_from_store(&h.store).expect("the fold works");
    let (done_keys, spans) = history(&h.store);
    let actions = decide(&views, &done_keys, &spans, &factory());
    assert!(!actions.is_empty());
    for action in &actions {
        let outcome = h.exec(action, Mode::Shadow);
        assert_eq!(outcome, Outcome::Shadow);
    }
    assert_eq!(h.gh.calls(), 0, "shadow mode makes no GitHub call");
    assert!(h.gh.statuses().is_empty(), "no status was set");
    assert!(h.gh.comments().is_empty(), "no comment was posted");
    assert_eq!(h.agent.calls(), 0, "the agent never runs in shadow");
}

#[test]
fn a_new_head_sha_starts_a_new_cycle() {
    // Pass 1: the first SHA is verified to a pass.
    let mut h = seeded("reactor-new-sha");
    h.gh =
        h.gh.clone()
            .with_issue(REPO, 29, issue_with_criteria())
            .with_diff(REPO, 5, "diff one\n");
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);
    let outcomes = run_pass(&h);
    assert_eq!(outcomes.len(), 2);
    let outcomes = run_pass(&h);
    assert_eq!(outcomes.len(), 1, "the success status completes cycle 1");

    // The builder pushes again: the new head SHA has its own CI span,
    // and the cycle restarts from a pending status.
    h.store
        .append(&ci_success("aaaa1111aaaa", "2026-12-11T00:10:00Z"))
        .expect("new ci span");
    h.gh = h.gh.clone().with_diff(REPO, 5, "diff two\n");
    // The fake answers per call order is not possible; the same pass
    // answer covers both calls.
    let outcomes = run_pass(&h);
    assert_eq!(
        outcomes.len(),
        2,
        "the pending status and the new verifier run"
    );
    let runs = verdict_spans(&h.store);
    let new_sha_verdict = runs
        .iter()
        .find(|span| span.attrs.get("sha").and_then(Value::as_str) == Some("aaaa1111aaaa"))
        .expect("the new cycle's verdict");
    assert_eq!(
        new_sha_verdict.attrs.get("attempt").and_then(Value::as_u64),
        Some(0),
        "the attempt count is per SHA"
    );
}

// ------------------------------------------------------------------ releases

/// A `pr_merged` span (source `ingest`): the state a release waits on.
fn pr_merged(item: &ItemRef, ts: &str) -> Span {
    Span::new(
        span_id("spiral", &format!("pr_merged:{ts}")),
        ts.into(),
        Some(item.clone()),
        None,
        Stage::Merge,
        "pr_merged",
        "ingest",
        FACTORY,
        Map::new(),
    )
}

/// The release action of the tests: two shipped items, tag `v0.1.0`,
/// publishing against the test SHA.
fn release_action() -> Action {
    Action::PublishRelease {
        repo: REPO.into(),
        tag: "v0.1.0".into(),
        target_sha: SHA.into(),
        notes: "- masoudghanbarii/spiral#26\n- masoudghanbarii/spiral#29".into(),
        items: vec![
            "masoudghanbarii/spiral#26"
                .parse()
                .expect("owner/repo#issue"),
            "masoudghanbarii/spiral#29"
                .parse()
                .expect("owner/repo#issue"),
        ],
    }
}

#[test]
fn a_release_in_shadow_mode_records_the_rehearsal_not_the_tag() {
    let h = Harness::new("release-shadow");
    let action = release_action();

    let outcome = h.exec(&action, Mode::Shadow);
    assert_eq!(outcome, Outcome::Shadow);

    // The rehearsal span on the anchor item (the first shipped item,
    // the decision's stable order): `action_shadow`, the release stage,
    // the release key and capability in its attrs.
    let anchor = action.item().expect("release actions anchor on an item");
    let spans = h.store.read_item(anchor).spans;
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].kind, "action_shadow");
    assert_eq!(spans[0].stage, Stage::Release);
    assert_eq!(spans[0].source, "spiral");
    assert_eq!(spans[0].item.as_ref(), Some(anchor));
    assert_eq!(
        spans[0].attrs.get("key").and_then(Value::as_str),
        Some("release:masoudghanbarii/spiral:v0.1.0")
    );
    assert_eq!(
        spans[0].attrs.get("capability").and_then(Value::as_str),
        Some("release")
    );
    assert_eq!(
        spans[0].attrs.get("tag").and_then(Value::as_str),
        Some("v0.1.0"),
        "the rehearsed tag is in the attrs"
    );

    // No effect was performed: no release, no comment, no status - and
    // the second shipped item's trace stayed empty.
    assert!(h.gh.releases_created().is_empty(), "no tag in shadow");
    assert!(h.gh.comments().is_empty());
    assert!(h.gh.statuses().is_empty());
    let second = "masoudghanbarii/spiral#29"
        .parse()
        .expect("owner/repo#issue");
    assert!(h.store.read_item(&second).spans.is_empty());

    // A second shadow of the same tag is its settled key: skipped, and
    // no second span.
    let again = h.exec(&action, Mode::Shadow);
    assert_eq!(again, Outcome::Skipped);
    assert_eq!(h.store.read_item(anchor).spans.len(), 1);
}

#[test]
fn a_release_in_on_mode_creates_the_tag_once_and_releases_the_items() {
    let h = Harness::new("release-on");
    // The items are already merged, as the pipeline left them: the
    // release is what folds them to `Released`.
    let first: ItemRef = "masoudghanbarii/spiral#26"
        .parse()
        .expect("owner/repo#issue");
    let second: ItemRef = "masoudghanbarii/spiral#29"
        .parse()
        .expect("owner/repo#issue");
    for item in [&first, &second] {
        h.store
            .append(&pr_merged(item, "2026-12-11T00:01:00Z"))
            .expect("the merge span appends");
    }
    let action = release_action();

    let outcome = h.exec_gate(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);

    // The effect: exactly one `create_release` with the tag, the target
    // sha and the notes as the body.
    let calls = h.gh.releases_created();
    assert_eq!(calls.len(), 1, "the release is created once per tag");
    assert_eq!(calls[0].repo, REPO);
    assert_eq!(calls[0].tag, "v0.1.0");
    assert_eq!(calls[0].target_sha, SHA);
    assert_eq!(
        calls[0].notes,
        "- masoudghanbarii/spiral#26\n- masoudghanbarii/spiral#29"
    );

    let anchor = action.item().expect("release actions anchor on an item");
    let second = "masoudghanbarii/spiral#29"
        .parse()
        .expect("owner/repo#issue");

    // Every shipped item got its `release_published` span: stage
    // `Release`, source `spiral`, the repo, tag and sha in attrs.
    for item in [anchor, &second] {
        let spans = h.store.read_item(item).spans;
        let published: Vec<&Span> = spans
            .iter()
            .filter(|s| s.kind == "release_published")
            .collect();
        assert_eq!(published.len(), 1, "one publish span for {item}");
        assert_eq!(published[0].stage, Stage::Release);
        assert_eq!(published[0].source, "spiral");
        assert_eq!(published[0].factory, FACTORY);
        assert_eq!(published[0].ts, NOW);
        assert_eq!(
            published[0].attrs.get("repo").and_then(Value::as_str),
            Some(REPO)
        );
        assert_eq!(
            published[0].attrs.get("tag").and_then(Value::as_str),
            Some("v0.1.0")
        );
        assert_eq!(
            published[0].attrs.get("sha").and_then(Value::as_str),
            Some(SHA)
        );
    }

    // The fold: a `Merged` item the release names turns `Released` and
    // is no longer unreleased; the anchor also carries its `action_done`.
    let anchor = action.item().expect("release actions anchor on an item");
    let view = spiral_core::state::fold(&h.store.read_item(anchor).spans);
    assert_eq!(view.state, Some(ItemState::Released));
    assert!(!view.unreleased);
    assert!(h
        .store
        .read_item(anchor)
        .spans
        .iter()
        .any(|s| s.kind == "action_done"));
    let second = "masoudghanbarii/spiral#29"
        .parse()
        .expect("owner/repo#issue");
    let view = spiral_core::state::fold(&h.store.read_item(&second).spans);
    assert_eq!(view.state, Some(ItemState::Released));

    // Once per tag: a second On attempt is the settled key - skipped,
    // and no second effect, no second span.
    let again = h.exec(&action, Mode::On);
    assert_eq!(again, Outcome::Skipped);
    assert_eq!(h.gh.releases_created().len(), 1);
    assert_eq!(
        h.store
            .read_item(&second)
            .spans
            .iter()
            .filter(|s| s.kind == "release_published")
            .count(),
        1
    );
}

#[test]
fn a_failing_release_appends_action_failed_and_no_publish_span() {
    let mut h = Harness::new("release-failed");
    h.gh = h.gh.clone().with_failing_repo(REPO);
    let action = release_action();

    let outcome = h.exec_gate(&action, Mode::On);
    assert_eq!(outcome, Outcome::Failed);

    // The failing repo recorded nothing: no tag, and the anchor holds
    // only the `action_failed` span - no `release_published` followed.
    assert!(h.gh.releases_created().is_empty());
    let anchor = action.item().expect("release actions anchor on an item");
    let spans = h.store.read_item(anchor).spans;
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].kind, "action_failed");
    let second = "masoudghanbarii/spiral#29"
        .parse()
        .expect("owner/repo#issue");
    assert!(h.store.read_item(&second).spans.is_empty());
}

// ---------------------------------------------------- the release watch

/// A `release_published` span for one item, the executor's shape - the
/// seed a rollback reads its contradiction evidence from.
fn published(item: &ItemRef, tag: &str, ts: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(REPO));
    attrs.insert("tag".into(), json!(tag));
    attrs.insert("sha".into(), json!(SHA));
    Span::new(
        span_id("spiral", &format!("release_published:{tag}:{item}")),
        ts.into(),
        Some(item.clone()),
        None,
        Stage::Release,
        "release_published",
        "spiral",
        FACTORY,
        attrs,
    )
}

/// Every fleet span - the item-less spans the watch actions write (issue
/// #34) and read their key history from.
fn fleet(h: &Harness) -> Vec<Span> {
    h.store.fleet_spans()
}

fn items() -> Vec<ItemRef> {
    vec![
        "masoudghanbarii/spiral#26"
            .parse()
            .expect("owner/repo#issue"),
        "masoudghanbarii/spiral#29"
            .parse()
            .expect("owner/repo#issue"),
    ]
}

/// The watch's probe action: the health URL the prober calls (which
/// never may appear in a span).
fn probe_action() -> Action {
    Action::Probe {
        repo: REPO.into(),
        tag: "v1.0.1".into(),
        slot: 0,
        url: "http://sp:8080/healthz".into(),
    }
}

/// A rollback of `v1.0.1` to `v1.0.0`, the deploy workflow wired.
fn rollback_action() -> Action {
    Action::Rollback {
        repo: REPO.into(),
        from_tag: "v1.0.1".into(),
        to_tag: "v1.0.0".into(),
        workflow: Some("deploy.yml".into()),
        input: Some("deploy_tag".into()),
        items: items(),
    }
}

fn watch_seed(label: &str) -> Harness {
    let h = Harness::new(label);
    for issue in [26, 29] {
        let item: ItemRef = format!("masoudghanbarii/spiral#{issue}").parse().unwrap();
        h.store
            .append(&published(&item, "v1.0.1", "2026-12-11T00:00:00Z"))
            .expect("the seed appends");
    }
    h
}

#[test]
fn a_probe_appends_one_probe_span_and_records_no_url() {
    let mut h = watch_seed("probe-span");
    h.prober = FakeProber::healthy().with_results(vec![ProbeOutcome::failed(503)]);

    let outcome = h.exec(&probe_action(), Mode::On);
    assert_eq!(outcome, Outcome::Done);
    // The probe span: item-less, deploy stage, the result in attrs -
    // repo, tag, slot, result, status and latency, never the URL.
    let spans = fleet(&h);
    let probes: Vec<&Span> = spans.iter().filter(|s| s.kind == "probe").collect();
    assert_eq!(probes.len(), 1, "one probe span: {spans:?}");
    let probe = probes[0];
    assert!(probe.item.is_none());
    assert_eq!(probe.stage, Stage::Deploy);
    assert_eq!(probe.source, "spiral");
    assert_eq!(probe.attrs.get("repo").and_then(Value::as_str), Some(REPO));
    assert_eq!(
        probe.attrs.get("tag").and_then(Value::as_str),
        Some("v1.0.1")
    );
    assert_eq!(probe.attrs.get("slot").and_then(Value::as_u64), Some(0));
    assert_eq!(
        probe.attrs.get("result").and_then(Value::as_str),
        Some("failure")
    );
    assert_eq!(probe.attrs.get("status").and_then(Value::as_u64), Some(503));
    // The health URL is configuration, not telemetry: it appears in no
    // span field of anything the store now holds.
    for span in fleet(&h) {
        let line = serde_json::to_string(&span).expect("the span serializes");
        assert!(
            !line.contains("http://sp:8080"),
            "the URL leaked into a span: {line}"
        );
    }
}

#[test]
fn a_probe_in_shadow_records_the_rehearsal_and_calls_nothing() {
    let h = watch_seed("probe-shadow");
    let outcome = h.exec(&probe_action(), Mode::Shadow);
    assert_eq!(outcome, Outcome::Shadow);
    // The rehearsal decision, and nothing else: no probe ran.
    let spans = fleet(&h);
    assert_eq!(spans.len(), 1, "{spans:?}");
    assert_eq!(spans[0].kind, "action_shadow");
    assert_eq!(spans[0].stage, Stage::Deploy);
    assert!(spans[0].item.is_none());
}

#[test]
fn a_settled_probe_key_is_never_probed_again() {
    let h = watch_seed("probe-settled");
    let action = probe_action();
    assert_eq!(h.exec(&action, Mode::On), Outcome::Done);
    // The next pass re-reads the fleet history: the key is settled.
    assert_eq!(h.exec(&action, Mode::On), Outcome::Skipped);
    assert_eq!(
        fleet(&h).iter().filter(|s| s.kind == "probe").count(),
        1,
        "one probe ran once"
    );
    assert_eq!(
        fleet(&h).iter().filter(|s| s.kind == "action_done").count(),
        1
    );
}

#[test]
fn a_rollback_reruns_the_workflow_and_records_its_items() {
    let h = watch_seed("rollback-on");

    let outcome = h.exec(&rollback_action(), Mode::On);
    assert_eq!(outcome, Outcome::Done);
    // The deploy re-run: the input value is the tag to deploy.
    let calls = h.gh.workflow_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].repo, REPO);
    assert_eq!(calls[0].workflow, "deploy.yml");
    assert_eq!(calls[0].input, "deploy_tag");
    assert_eq!(calls[0].value, "v1.0.0");
    // Both shipped items were rolled back to the previous tag.
    for item in items() {
        let spans = h.store.read_item(&item).spans;
        let rolled: Vec<&Span> = spans.iter().filter(|s| s.kind == "rolled_back").collect();
        assert_eq!(
            rolled.len(),
            1,
            "one rolled_back span for {item}: {spans:?}"
        );
        assert_eq!(rolled[0].stage, Stage::Deploy);
        assert_eq!(
            rolled[0].attrs.get("tag").and_then(Value::as_str),
            Some("v1.0.1")
        );
        assert_eq!(
            rolled[0].attrs.get("to_tag").and_then(Value::as_str),
            Some("v1.0.0")
        );
    }
    // The release capability shipped those items: one contradiction
    // span demotes it (ADR-0001 D10), carried with the release tags.
    let contradictions: Vec<Span> = fleet(&h)
        .into_iter()
        .filter(|s| s.kind == "contradiction")
        .collect();
    assert_eq!(contradictions.len(), 1, "{contradictions:?}");
    assert!(
        contradictions[0].item.is_none(),
        "the contradiction belongs to the release, not an item"
    );
    assert_eq!(
        contradictions[0]
            .attrs
            .get("capability")
            .and_then(Value::as_str),
        Some("release")
    );
}

#[test]
fn a_rollback_notes_the_contradiction_only_for_the_release_it_shipped() {
    // Items whose `release_published` spans are missing - a rollback of
    // a tag the release capability never shipped - record the undo but
    // not the demotion.
    let h = Harness::new("rollback-unpublished");
    let outcome = h.exec(&rollback_action(), Mode::On);
    assert_eq!(outcome, Outcome::Done);
    assert!(h.gh.workflow_calls().len() == 1);
    assert!(
        fleet(&h).iter().all(|span| span.kind != "contradiction"),
        "nothing the release capability shipped lands a contradiction"
    );
    for item in items() {
        assert_eq!(
            h.store
                .read_item(&item)
                .spans
                .iter()
                .filter(|s| s.kind == "rolled_back")
                .count(),
            1
        );
    }
}

#[test]
fn a_rollback_without_the_input_records_unsupported_and_no_call() {
    // The target declares the workflow but no rollback input: no deploy
    // can be triggered, and the undo is recorded as unsupported.
    let h = watch_seed("rollback-unsupported");
    let action = Action::Rollback {
        repo: REPO.into(),
        from_tag: "v1.0.1".into(),
        to_tag: "v1.0.0".into(),
        workflow: Some("deploy.yml".into()),
        input: None,
        items: items(),
    };
    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done, "the record is the effect");
    assert!(
        h.gh.workflow_calls().is_empty(),
        "no workflow runs without its input"
    );
    let spans = fleet(&h);
    let unsupported: Vec<&Span> = spans
        .iter()
        .filter(|s| s.kind == "rollback_unsupported")
        .collect();
    assert_eq!(unsupported.len(), 1, "{spans:?}");
    assert!(unsupported[0].item.is_none());
    assert_eq!(unsupported[0].stage, Stage::Deploy);
    assert!(
        unsupported[0]
            .attrs
            .get("reason")
            .and_then(Value::as_str)
            .map(|reason| reason.contains("rollback input"))
            .unwrap_or(false),
        "the reason names the missing piece: {:?}",
        unsupported[0].attrs.get("reason")
    );
}

#[test]
fn a_shadowed_rollback_makes_no_call_at_all() {
    let h = watch_seed("rollback-shadow");
    let outcome = h.exec(&rollback_action(), Mode::Shadow);
    assert_eq!(outcome, Outcome::Shadow);
    assert!(h.gh.workflow_calls().is_empty(), "no deploy re-ran");
    assert!(h.gh.issues_created().is_empty());
    assert_eq!(fleet(&h).len(), 1);
    assert_eq!(fleet(&h)[0].kind, "action_shadow");
}

#[test]
fn the_rollback_issue_opens_via_create_issue() {
    let h = watch_seed("issue-on");
    let action = Action::OpenIssue {
        repo: REPO.into(),
        title: "Rollback of v1.0.1: health degraded".into(),
        body: "The release `v1.0.1` degraded during the post-release watch.".into(),
        dedupe: "v1.0.1".into(),
    };
    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let issues = h.gh.issues_created();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].repo, REPO);
    assert_eq!(issues[0].title, "Rollback of v1.0.1: health degraded");
    assert!(
        issues[0].body.starts_with("The release `v1.0.1` degraded"),
        "the body rides in the action: {:?}",
        issues[0].body
    );
    // The same decision never opens a second issue.
    assert_eq!(h.exec(&action, Mode::On), Outcome::Skipped);
    assert_eq!(h.gh.issues_created().len(), 1);
}

#[test]
fn a_confirm_healthy_raises_the_items_live() {
    let h = watch_seed("healthy-on");
    let action = Action::ConfirmHealthy {
        repo: REPO.into(),
        tag: "v1.0.1".into(),
        items: items(),
    };
    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);
    // Each shipped item got its `deploy_healthy` span - and folds to
    // `Live`.
    for item in items() {
        let spans = h.store.read_item(&item).spans;
        let healthy: Vec<&Span> = spans
            .iter()
            .filter(|s| s.kind == "deploy_healthy")
            .collect();
        assert_eq!(healthy.len(), 1, "one span for {item}: {spans:?}");
        assert_eq!(healthy[0].stage, Stage::Deploy);
        assert_eq!(
            healthy[0].attrs.get("tag").and_then(Value::as_str),
            Some("v1.0.1")
        );
    }
    let views = views_from_store(&h.store).expect("the items fold");
    for (_, view) in views {
        assert_eq!(view.state, Some(ItemState::Live), "{view:?}");
    }
}

// ------------------------------------------------------------------- catalog

/// A distinct `set_status` on `repo` - a second key for the multi-step
/// criterion tests.
fn status_on(repo: &str, sha: &str) -> Action {
    Action::SetStatus {
        item: "masoudghanbarii/spiral#26"
            .parse()
            .expect("owner/repo#issue"),
        repo: repo.into(),
        sha: sha.into(),
        context: spiral_core::decide::VERIFY_CONTEXT.into(),
        state: spiral_core::decide::StatusState::Pending,
        description: spiral_core::decide::VERIFY_DESCRIPTION.into(),
    }
}

#[test]
fn a_denial_records_an_action_denied_span_and_the_done_span_stamps_the_catalog() {
    let h = Harness::new("denied");
    // The run declares one tracker target; the action names another.
    // The catalog refuses before any effect (issue #207).
    let run = RunContext::guarded(Mode::On, [REPO.to_string()]);
    let other = status_on("other/repo", SHA);
    assert_eq!(h.exec_ctx(&other, &run), Outcome::Skipped);
    assert_eq!(h.gh.calls(), 0, "no effect rode the denial");
    let spans = spans_of(&h.store, &other);
    assert_eq!(spans.len(), 1, "one denial record: {spans:?}");
    let denied = &spans[0];
    assert_eq!(denied.kind, ACTION_DENIED);
    assert_eq!(
        denied.attrs.get("denial").and_then(Value::as_str),
        Some("out_of_scope")
    );
    // The stamp: the catalog name and permission class read back.
    assert_eq!(
        denied.attrs.get("action").and_then(Value::as_str),
        Some("set_status")
    );
    assert_eq!(
        denied.attrs.get("action_class").and_then(Value::as_str),
        Some("mutation")
    );
    // The denial settles nothing: the kind is unknown to the settled
    // set, and the next pass may still execute the action.
    assert!(!is_settled_kind(ACTION_DENIED));

    // The in-scope dispatch: its `action_done` span carries the same
    // stamp, so the fold can show the action classes a run used.
    let action = action();
    assert_eq!(
        h.exec_ctx(&action, &RunContext::new(Mode::On)),
        Outcome::Done
    );
    let done = spans_of(&h.store, &action)
        .into_iter()
        .find(|s| s.kind == "action_done")
        .expect("the done span is there");
    assert_eq!(
        done.attrs.get("action").and_then(Value::as_str),
        Some("set_status")
    );
    assert_eq!(
        done.attrs.get("action_class").and_then(Value::as_str),
        Some("mutation")
    );
}

#[test]
fn a_cancelled_run_denies_every_further_dispatch() {
    let h = Harness::new("cancel");
    // The first dispatch runs; the run is then cancelled - the next
    // decision on the same run is refused with a record, never an
    // effect (issue #207's cancellation criterion).
    let first = action();
    let run = RunContext::new(Mode::On);
    assert_eq!(h.exec_ctx(&first, &run), Outcome::Done);
    let cancelled = run.cancelled();
    let after_first = h.gh.calls();
    let second = status_on(REPO, "def");
    assert_eq!(h.exec_ctx(&second, &cancelled), Outcome::Skipped);
    assert_eq!(
        h.gh.calls(),
        after_first,
        "the cancelled dispatch touched nothing"
    );
    // The item trace also holds the first dispatch's spans (the two
    // actions share the work item); the second key's own history is
    // the one denial record.
    let key = second.key();
    let denied_all = spans_of(&h.store, &second);
    let denied: Vec<&Span> = denied_all
        .iter()
        .filter(|s| s.attrs.get("key").and_then(Value::as_str) == Some(key.as_str()))
        .collect();
    assert_eq!(denied.len(), 1, "{denied:?}");
    assert_eq!(denied[0].kind, ACTION_DENIED);
    assert_eq!(
        denied[0].attrs.get("denial").and_then(Value::as_str),
        Some("cancelled")
    );
    // The refusal consumes no retry: the key's history holds no
    // `action_failed`, so a later run (uncancelled) may still act.
    assert!(denied.iter().all(|s| s.kind != "action_failed"));
    let fresh = RunContext::new(Mode::On);
    assert_eq!(
        h.exec_ctx(&second, &fresh),
        Outcome::Done,
        "the run recovered"
    );
}

/// The test logger: the dispatch edges' port, recording what it saw.
struct Log {
    denied: std::cell::RefCell<Vec<String>>,
    dispatched: std::cell::RefCell<Vec<String>>,
}

impl ActionLog for Log {
    fn action_denied(&self, name: &str, denial: &Denial) {
        self.denied
            .borrow_mut()
            .push(format!("{}:{}", name, denial.reason()));
    }

    fn action_dispatched(&self, name: &str, outcome: &str) {
        self.dispatched
            .borrow_mut()
            .push(format!("{}:{}", name, outcome));
    }
}

#[test]
fn an_absent_logger_never_panics_and_a_present_one_sees_the_dispatch() {
    // The absent logger: every dispatch degrades to the no-op
    // recorder (issue #207's nil-logger pitfall).
    let h = Harness::new("nil-logger");
    assert_eq!(
        h.exec_ctx(&action(), &RunContext::new(Mode::On)),
        Outcome::Done,
        "the missing logger dispatches fine"
    );
    assert!(
        h.gh.calls() > 0,
        "the dispatch still reached the tracker with no logger"
    );

    // The present logger: the denial and the perform both land.
    let store = store("with-logger");
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let log = Log {
        denied: std::cell::RefCell::new(Vec::new()),
        dispatched: std::cell::RefCell::new(Vec::new()),
    };
    let models: Vec<String> = MODELS.iter().map(|m| m.to_string()).collect();
    // Out of scope: the denial is logged.
    let run = RunContext::guarded(Mode::On, [REPO.to_string()]);
    let other = status_on("other/repo", SHA);
    let outcome = execute(
        &other,
        &run,
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &models,
        NOW,
        FACTORY,
        Some(&log),
    );
    assert_eq!(outcome, Outcome::Skipped);
    assert_eq!(
        *log.denied.borrow(),
        vec!["set_status:out_of_scope".to_string()]
    );
    // In scope: the perform is logged.
    let outcome = execute(
        &action(),
        &RunContext::new(Mode::On),
        &store,
        &gh,
        &agent,
        &FakeProber::healthy(),
        TEMPLATE,
        &models,
        NOW,
        FACTORY,
        Some(&log),
    );
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(
        *log.dispatched.borrow(),
        vec!["set_status:perform".to_string()]
    );
}

// --------------------------------------------------- the standing merge (#229)

/// The standing merge action of one pinned head (issue #229).
fn merge_action() -> Action {
    Action::MergePR {
        item: "masoudghanbarii/spiral#29"
            .parse()
            .expect("owner/repo#issue"),
        repo: REPO.into(),
        pr: 5,
        sha: SHA.into(),
        methods: Vec::new(),
    }
}

/// Execute one action against a configured fake, the way the plain
/// tests do (the fake is built before it is referenced: `with_pr` is a
/// consuming builder). The dispatch rides the catalog's run context
/// (issue #207): the mode's policy, unscoped - these actions target
/// `REPO`, which the unscoped context does not restrict.
fn exec_merge(store: &TraceStore, gh: &FakeGitHub, action: &Action, mode: Mode) -> Outcome {
    execute(
        action,
        &RunContext::new(mode),
        store,
        gh,
        &FakeAgentRunner::new(),
        &FakeProber::healthy(),
        TEMPLATE,
        &[],
        NOW,
        FACTORY,
        None,
    )
}

#[test]
fn the_standing_merge_merges_the_pinned_head_once() {
    let store = store("merge-on");
    let gh = FakeGitHub::new().with_pr(
        REPO,
        "agent/issue-29",
        spiral_exec::github::PullRequest::open(5, SHA, NOW),
    );
    let action = merge_action();
    let key = action.key();
    let outcome = exec_merge(&store, &gh, &action, Mode::On);
    assert_eq!(outcome, Outcome::Done);
    // The merge call carried the pinned head.
    assert_eq!(
        gh.merges(),
        vec![spiral_exec::github::MergeCall {
            repo: REPO.into(),
            pr: 5,
            sha: SHA.into(),
            method: MergeMethod::Squash,
        }],
        "the merge rode one pinned commit"
    );
    // The attempt settles the key (`action_done`), so a second pass
    // never merges again.
    let (records, spans): (Vec<Span>, Vec<Span>) = spans_of(&store, &action)
        .into_iter()
        .partition(|span| span.kind == "merge_method_resolved");
    let recorded = records
        .first()
        .map(|span| (&span.attrs["method"], &span.attrs["reason"]));
    assert_eq!(
        recorded,
        Some((&"squash".into(), &"no preference configured".into()))
    );
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].kind, "action_done");
    assert_eq!(
        spans[0].id,
        span_id("spiral", &format!("action_done:{key}:1"))
    );
    let mut attrs = spans[0].attrs.clone();
    let key_attr = attrs
        .remove("key")
        .and_then(|v| v.as_str().map(str::to_string));
    assert_eq!(key_attr.as_deref(), Some(key.as_str()));
    let capability = attrs
        .remove("capability")
        .and_then(|v| v.as_str().map(str::to_string));
    assert_eq!(capability.as_deref(), Some("verify"));
    assert_eq!(attrs.remove("pr").and_then(|v| v.as_i64()), Some(5));
    let sha_attr = attrs
        .remove("sha")
        .and_then(|v| v.as_str().map(str::to_string));
    assert_eq!(sha_attr.as_deref(), Some(SHA));

    let again = exec_merge(&store, &gh, &action, Mode::On);
    assert_eq!(again, Outcome::Skipped);
    assert_eq!(gh.merges().len(), 1, "the settled key never merges twice");
}

#[test]
fn the_standing_merge_refuses_a_head_that_moved_after_the_review() {
    // The concrete regression (issue #146, standing via #229): the live
    // head differs from the pinned commit - the adapter refuses, the
    // attempt records `action_failed` and the merge never happens.
    let gh = FakeGitHub::new().with_pr(
        REPO,
        "agent/issue-29",
        spiral_exec::github::PullRequest::open(5, "fedcba9876543210", NOW),
    );
    let action = merge_action();
    let store = store("merge-moved");
    let outcome = exec_merge(&store, &gh, &action, Mode::On);
    assert_eq!(outcome, Outcome::Failed);
    assert!(gh.merges().is_empty(), "a moved head is merged by nothing");
    let spans = spans_of(&store, &action);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].kind, "action_failed");
    let error = spans[0]
        .attrs
        .get("error")
        .and_then(|value| value.as_str())
        .expect("the failure names its error");
    assert!(
        error.contains("the head moved after the review"),
        "the refusal names the divergence: {error}"
    );
}

#[test]
fn the_standing_merge_refuses_closed_and_unknown_pull_requests() {
    // A merged pull request is not open: the standing authorization has
    // nothing left to merge, the attempt fails and records.
    let gh = FakeGitHub::new().with_pr(
        REPO,
        "agent/issue-29",
        spiral_exec::github::PullRequest::merged(5, SHA, NOW, NOW),
    );
    let action = merge_action();
    let closed_store = store("merge-closed");
    assert_eq!(
        exec_merge(&closed_store, &gh, &action, Mode::On),
        Outcome::Failed
    );
    assert!(gh.merges().is_empty());

    // An unconfigured pull request: fail closed (no head to compare).
    let gh = FakeGitHub::new();
    let action = merge_action();
    let unknown_store = store("merge-unknown");
    assert_eq!(
        exec_merge(&unknown_store, &gh, &action, Mode::On),
        Outcome::Failed
    );
    let spans = spans_of(&unknown_store, &action);
    assert!(
        spans[0]
            .attrs
            .get("error")
            .and_then(|value| value.as_str())
            .is_some_and(|error| error.contains("no such pull request")),
        "the unknown pull request refuses to merge: {spans:?}"
    );
}

#[test]
fn the_standing_merge_rehearses_in_shadow_mode() {
    // The rehearsal records the decision and performs no effect: the
    // D10 promotion ladder the merge policy rides (Shadow records, On
    // performs).
    let gh = FakeGitHub::new().with_pr(
        REPO,
        "agent/issue-29",
        spiral_exec::github::PullRequest::open(5, SHA, NOW),
    );
    let action = merge_action();
    let shadow_store = store("merge-shadow");
    let outcome = exec_merge(&shadow_store, &gh, &action, Mode::Shadow);
    assert_eq!(outcome, Outcome::Shadow);
    assert!(gh.merges().is_empty());
    let spans = spans_of(&shadow_store, &action);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].kind, "action_shadow");

    // Off performs nothing at all: no effect, no span.
    let gh = FakeGitHub::new().with_pr(
        REPO,
        "agent/issue-29",
        spiral_exec::github::PullRequest::open(5, SHA, NOW),
    );
    let off_store = store("merge-off");
    let outcome = exec_merge(&off_store, &gh, &action, Mode::Off);
    assert_eq!(outcome, Outcome::Skipped);
    assert!(gh.merges().is_empty());
    assert!(
        spans_of(&off_store, &action).is_empty(),
        "mode Off decides nothing, writes nothing"
    );
}

#[test]
fn a_method_the_branch_forbids_is_never_sent() {
    let gh = FakeGitHub::new().with_pr(
        REPO,
        "agent/issue-29",
        spiral_exec::github::PullRequest::open(5, SHA, NOW),
    );
    gh.set_branch_rules(vec![serde_json::json!({
        "type": "pull_request",
        "parameters": {"allowed_merge_methods": ["rebase"]},
    })]);
    let mut action = merge_action();
    if let Action::MergePR { methods, .. } = &mut action {
        *methods = vec![MergeMethod::Squash];
    }
    let refused = store("merge-forbidden");
    assert_eq!(
        exec_merge(&refused, &gh, &action, Mode::On),
        Outcome::Failed
    );
    assert!(gh.merges().is_empty(), "nothing permitted, nothing sent");

    if let Action::MergePR { methods, .. } = &mut action {
        methods.push(MergeMethod::Rebase);
    }
    let fallen = store("merge-fallback");
    assert_eq!(exec_merge(&fallen, &gh, &action, Mode::On), Outcome::Done);
    assert_eq!(
        gh.merges().first().map(|call| call.method),
        Some(MergeMethod::Rebase)
    );
}

// ------------------------------------- the review snapshots (issue #204)

use spiral_core::merge_method::MergeMethod;
use spiral_core::review::{span_review_decision, Decision};
use spiral_core::review_history::{fold_from_span, ReviewSubmission};
use spiral_exec::review_refresh::refresh_task_reviewer_state;

/// The item of the verifier tests (parse once, panic on the shape -
/// the tests never unwrap, the budget counts those).
fn item29() -> ItemRef {
    match "masoudghanbarii/spiral#29".parse() {
        Ok(parsed) => parsed,
        Err(err) => panic!("a valid item ref: {err}"),
    }
}

/// One item ref of the test text, likewise.
fn item_of(text: &str) -> ItemRef {
    match text.parse() {
        Ok(parsed) => parsed,
        Err(err) => panic!("a valid item ref: {err}"),
    }
}

/// The fold one snapshot span reads back, panicking when it does not.
fn read_fold(span: &Span) -> spiral_core::review_history::ReviewFold {
    match fold_from_span(span) {
        Some(folded) => folded,
        None => panic!("the snapshot reads back"),
    }
}

/// Append one span, panicking on a store error (the tests never
/// unwrap).
fn append_span(store: &TraceStore, span: &Span) {
    if let Err(err) = store.append(span) {
        panic!("the span appends: {err}");
    }
}

/// The task-level reviewer decision of one item, off the store's views.
fn reviewer_decision_of(store: &TraceStore) -> Option<String> {
    let views = match views_from_store(store) {
        Ok(views) => views,
        Err(err) => panic!("the store's views fold: {err}"),
    };
    let wanted = item29();
    match views.into_iter().find(|(found, _)| *found == wanted) {
        Some((_, view)) => view.reviewer_decision,
        None => panic!("the item folds"),
    }
}

/// A recorded review-decision span (the review API's webhook path):
/// source `spiral`, the decision's kind, the reviewer and round token.
fn recorded_decision(item_index: u64, decision: Decision, reviewer: &str, ts: &str) -> Span {
    let item: ItemRef = item_of(&format!("masoudghanbarii/spiral#{item_index}"));
    span_review_decision(ts, &item, FACTORY, decision, reviewer, "verifier-round-tok")
}

/// The store's `review_snapshot` spans of the verifier's item.
fn snapshot_spans(store: &TraceStore) -> Vec<Span> {
    store
        .read_item(&item29())
        .spans
        .into_iter()
        .filter(|span| span.kind == "review_snapshot")
        .collect()
}

/// The verify stage reads the pull request's review history and appends
/// the folded decision as a `review_snapshot` span (issue #204) - before
/// the verdict, whatever it says, and the round trips into the fold.
#[test]
fn a_verifier_run_records_the_review_snapshot_span() {
    let mut h = Harness::new("verifier-review-snapshot");
    h.gh =
        h.gh.clone()
            .with_issue(REPO, 29, issue_with_criteria())
            .with_diff(REPO, 5, "diff --git a/x b/x\n+the change\n")
            .with_reviews(REPO, 5, vec![ReviewSubmission::new("maya", "approved", 7)]);
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(
        outcome,
        Outcome::Done,
        "a readable review history fails nothing"
    );

    let snapshots = snapshot_spans(&h.store);
    assert_eq!(snapshots.len(), 1, "one review_snapshot span");
    let span = &snapshots[0];
    assert_eq!(span.stage, Stage::Verify);
    assert_eq!(span.source, "spiral");
    let folded = read_fold(span);
    assert_eq!(folded.decision, "approved");
    assert_eq!(folded.latest.len(), 1);
    assert_eq!(folded.latest[0].reviewer, "maya");
    assert_eq!(folded.latest[0].submission, 7);
    assert_eq!(folded.dropped_hints, 0, "nothing recorded, nothing dropped");
    // The verdict still landed - the snapshot never replaced it.
    assert_eq!(verdict_spans(&h.store).len(), 1);
    // And the fold: the task's reviewer decision rides the view.
    assert_eq!(reviewer_decision_of(&h.store).as_deref(), Some("approved"));
}

/// The webhook-recorded review facts are hints (issue #204): a recorded
/// rejection the fetched submission-ordered history contradicts is
/// dropped - never a veto of the approval the history supports.
#[test]
fn a_recorded_veto_absent_from_the_history_never_blocks_the_verdict() {
    let mut h = Harness::new("verifier-stale-veto");
    h.gh =
        h.gh.clone()
            .with_issue(REPO, 29, issue_with_criteria())
            .with_diff(REPO, 5, "diff --git a/x b/x\n+the change\n")
            .with_reviews(REPO, 5, vec![ReviewSubmission::new("maya", "approved", 9)]);
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);
    append_span(
        &h.store,
        &recorded_decision(29, Decision::Reject, "maya", "2026-12-11T00:01:00Z"),
    );
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let snapshots = snapshot_spans(&h.store);
    assert_eq!(snapshots.len(), 1);
    let folded = read_fold(&snapshots[0]);
    assert_eq!(folded.decision, "approved", "the history's word wins");
    assert_eq!(folded.dropped_hints, 1, "the stale recorded veto dropped");
}

/// A failed review lookup (the 404, the dead gh) records the unknown
/// decision and never fails the verification and never approves or
/// blocks (issue #204, regression 3): the verdict still completes the
/// action exactly as before.
#[test]
fn a_failed_review_lookup_records_unknown_and_changes_nothing() {
    let mut h = Harness::new("verifier-review-404");
    h.gh =
        h.gh.clone()
            .with_issue(REPO, 29, issue_with_criteria())
            .with_diff(REPO, 5, "diff --git a/x b/x\n+the change\n")
            .with_review_flaw(GhError::Failed {
                stderr: "gh: HTTP 404: Not Found".into(),
            });
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(
        outcome,
        Outcome::Done,
        "a failed lookup is not a failed verification"
    );
    let snapshots = snapshot_spans(&h.store);
    assert_eq!(snapshots.len(), 1, "the unknown fold is still the record");
    let folded = read_fold(&snapshots[0]);
    assert_eq!(
        folded.decision, "unknown",
        "never an approval, never a block"
    );
    assert!(folded.latest.is_empty());
    // The verdict itself is untouched by the lookup's failure.
    assert_eq!(verdict_spans(&h.store).len(), 1);
    let fallback = item29();
    let spans = h.store.read_item(action.item().unwrap_or(&fallback)).spans;
    assert!(
        spans.iter().all(|span| span.kind != "action_failed"),
        "no failed action: the failed read routes nowhere hostile"
    );
}

/// Webhook arrival order invariance (issue #204, regression 2) at the
/// collector: the fake answers the reviews in reverse arrival order and
/// the decision still reads the submission order's answer - the fold
/// re-asserts the ascending submission order.
#[test]
fn the_collector_folds_submission_order_not_arrival_order() {
    let mut h = Harness::new("verifier-review-order");
    h.gh =
        h.gh.clone()
            .with_issue(REPO, 29, issue_with_criteria())
            .with_diff(REPO, 5, "diff --git a/x b/x\n+the change\n")
            .with_reviews(
                REPO,
                5,
                // Arrival: the newer submission first (any caller's order).
                vec![
                    ReviewSubmission::new("maya", "approved", 11),
                    ReviewSubmission::new("maya", "changes_requested", 4),
                ],
            );
    h.agent = FakeAgentRunner::new().with_answer("model/one", PASS_ANSWER);
    let action = run_verifier_action();

    let outcome = h.exec(&action, Mode::On);
    assert_eq!(outcome, Outcome::Done);
    let snapshots = snapshot_spans(&h.store);
    assert_eq!(snapshots.len(), 1);
    let folded = read_fold(&snapshots[0]);
    assert_eq!(
        folded.decision, "approved",
        "submission 11 wins, not arrival"
    );
    assert_eq!(folded.latest[0].submission, 11);
    assert_eq!(folded.latest[0].state, "approved");
}

/// The background refresh after a run completes (issue #204, regression
/// 4): the task-level reviewer state updates from the review history -
/// the state fold carries it, not one run's output.
#[test]
fn the_background_refresh_moves_the_task_level_reviewer_state() {
    let store = store("review-refresh");
    let gh = FakeGitHub::new().with_reviews(
        REPO,
        5,
        vec![
            ReviewSubmission::new("maya", "changes_requested", 3),
            ReviewSubmission::new("maya", "approved", 8),
        ],
    );
    // The item's trace carries its pull request (the refresh reads it
    // off the newest PR-numbered span).
    append_span(&store, &pr_opened(29, 5, SHA, "2026-12-11T00:01:00Z"));
    let item = item29();

    refresh_task_reviewer_state(&store, &gh, &item, REPO, Some(4), NOW, FACTORY);

    assert_eq!(reviewer_decision_of(&store).as_deref(), Some("approved"));
    let snapshots = snapshot_spans(&store);
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        snapshots[0].run,
        Some(4),
        "the run that refreshed rides the span"
    );

    // Idempotence: the same history re-read appends nothing (the id
    // folds the content).
    refresh_task_reviewer_state(&store, &gh, &item, REPO, Some(5), NOW, FACTORY);
    assert_eq!(
        snapshot_spans(&store).len(),
        1,
        "an unchanged history dedupes"
    );
}

/// An item without a pull request has nothing for the background
/// refresh to read - no span, no error.
#[test]
fn the_background_refresh_skips_an_item_without_a_pr() {
    let store = store("review-refresh-no-pr");
    let gh =
        FakeGitHub::new().with_reviews(REPO, 5, vec![ReviewSubmission::new("maya", "approved", 7)]);
    let item = item29();
    refresh_task_reviewer_state(&store, &gh, &item, REPO, Some(4), NOW, FACTORY);
    assert!(
        snapshot_spans(&store).is_empty(),
        "no pull request: no refresh, no read"
    );
}

// ---- the verifier's fail-closed mouth (issue #4690) ---------------------

#[test]
fn an_empty_output_verdict_is_an_error_with_no_criteria_scored() {
    // The absence-pitfall (issue #4690): a failed run's head carries no
    // diff. An absence-based criterion ("the diff never touches X")
    // would pass vacuously on nothing — the verdict is an error with no
    // criteria results at all, and the note names the missing output.
    let item = ItemRef::parse("octo/sp#1").expect("a valid item ref");
    let v = spiral_exec::executor::empty_output_verdict(&item, 4242, "abc123");
    assert_eq!(v.overall, spiral_core::verify::Overall::Error);
    assert!(v.results.is_empty(), "no absence criterion is scored");
    assert!(
        v.note.contains("no verifiable output"),
        "the note: {}",
        v.note
    );
    assert_eq!(v.pr, Some(4242));
}
