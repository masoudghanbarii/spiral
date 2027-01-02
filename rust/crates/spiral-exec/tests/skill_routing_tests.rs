//! spiral-exec::runner's skill routing at the dispatch (issue #153):
//! fakes only, the context tests' shape. The selection router runs per
//! attempt against the queued material and the folded state; the
//! decision is recorded as a `skill_decision` span (outcome, skill,
//! version stamp, matched condition, stop rules) and a selected skill
//! and the principles ride the context envelope the agent invocation
//! receives. A halt injects nothing.

use spiral_core::intake::IntakeJob;
use spiral_core::runner::RunnerHome;
use spiral_core::skills::{Principle, SkillCondition, SkillDefinition, SkillSet, StopRule};
use spiral_core::span::ItemRef;
use spiral_exec::agent::FakeAgentRunner;
use spiral_exec::github::FakeGitHub;
use spiral_exec::runner::{run_one, RunOutcome, RunnerConfig};
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-skill-routing-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn store(label: &str) -> TraceStore {
    TraceStore::open(temp_dir(label)).expect("temp store opens")
}

const REPO: &str = "masoudghanbarii/spiral";
const ITEM: &str = "masoudghanbarii/spiral#153";

fn item() -> ItemRef {
    ITEM.parse().expect("owner/repo#issue")
}

/// A queued feature request (the labels plan-feature selects on,
/// criteria in the body).
fn job_with_payload(queued_epoch: f64, body: &str) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-153".into(),
        queued_epoch,
        payload: Some(serde_json::json!({
            "action": "opened",
            "sender": {"login": "masoudghanbarii"},
            "issue": {
                "number": 153,
                "title": "The skill registry",
                "state": "open",
                "html_url": "https://github.com/masoudghanbarii/spiral/issues/153",
                "labels": [{"name": "P2-normal"}, {"name": "enhancement"}],
                "body": body,
            },
        })),
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: None,
    }
}

fn home() -> RunnerHome {
    let mut repos = BTreeMap::new();
    repos.insert(REPO.to_string(), "/checkouts/spiral".to_string());
    RunnerHome {
        repos,
        login: "masoudghanbarii".into(),
        label: "agent-run".into(),
        marker: spiral_core::runner::DEFAULT_MARKER.into(),
        opencode_path: String::new(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
    }
}

/// One registered skill.
fn skill(name: &str, priority: i64, label: &str, rules: Vec<StopRule>) -> SkillDefinition {
    SkillDefinition {
        schema: spiral_core::skills::SKILL_SCHEMA,
        name: name.into(),
        version: 3,
        priority,
        description: format!("the {name} skill"),
        selection: vec![SkillCondition {
            label: Some(label.into()),
            ..Default::default()
        }],
        stop_rules: rules,
    }
}

/// The config with the given registries.
fn config(skills: Vec<SkillDefinition>, principles: Vec<Principle>) -> RunnerConfig {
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
        image_variant_name: None,
        image_compressed_size_bytes: None,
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
        skills: SkillSet { skills, principles },
        diff_guard: Default::default(),
        owner_directory: None,
        runner_selection: None,
        commit_attribution: None,
        delivery: Default::default(),
        backend: None,
        scan_mode: spiral_core::factory::Mode::Off,
        credential_binding: BTreeMap::new(),
        min_cli_versions: BTreeMap::new(),
        credit_ledger_home: None,
        usage_windows: Vec::new(),
    }
}

/// A scripted clock: `now()` pops the queue; an empty queue repeats the
/// last value.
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

const EPOCH: f64 = 1000.0;

fn attr<'a>(span: &'a spiral_core::span::Span, key: &str) -> &'a serde_json::Value {
    span.attrs
        .get(key)
        .unwrap_or_else(|| panic!("attr {key} missing"))
}

/// The principles two of the tests inject.
fn principles() -> Vec<Principle> {
    vec![
        Principle {
            schema: spiral_core::skills::PRINCIPLE_SCHEMA,
            id: "p-001".into(),
            version: 2,
            statement: "Evidence outranks opinion.".into(),
        },
        Principle {
            schema: spiral_core::skills::PRINCIPLE_SCHEMA,
            id: "p-002".into(),
            version: 1,
            statement: "The smallest diff that completes the work wins.".into(),
        },
    ]
}

#[test]
fn the_selected_skill_and_the_principles_ride_the_envelope() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("selected");
    let cfg = config(
        vec![skill(
            "plan-feature",
            10,
            "enhancement",
            vec![StopRule {
                runs_reached: Some(4),
                ..Default::default()
            }],
        )],
        principles(),
    );
    let mut now = clock(&[EPOCH, EPOCH + 5.0, EPOCH, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(998.0, "## Acceptance criteria\n- [x] one\n- [ ] two"),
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

    // The envelope the agent received: the selected skill's note and
    // the principles.
    let context_file = agent.builder_calls()[0]
        .context
        .context_file
        .clone()
        .expect("the file rode");
    let envelope: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&context_file).expect("envelope"))
            .expect("json");
    let rode = &envelope["skill"];
    assert_eq!(rode["name"], "plan-feature");
    assert_eq!(rode["version"], 3);
    assert_eq!(rode["description"], "the plan-feature skill");
    assert_eq!(rode["condition"], 0, "the matched condition's file index");
    assert_eq!(rode["stop_rules"], serde_json::json!(["runs_reached(4)"]));
    let rode_principles: Vec<&str> = envelope["principles"]
        .as_array()
        .expect("the principles rode")
        .iter()
        .map(|note| note["id"].as_str().expect("id"))
        .collect();
    assert_eq!(rode_principles, ["p-001", "p-002"]);
    assert_eq!(envelope["principles"][0]["version"], 2);
    // The envelope's history was read before this attempt's dispatch:
    // the decision span is not its own history.
    let history: Vec<&str> = envelope["span_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["kind"].as_str().unwrap())
        .collect();
    assert!(!history.contains(&"skill_decision"));

    // The decision span: outcome, skill, the version stamp, condition.
    let trail = store.read_item(&item()).spans;
    let decided = trail
        .iter()
        .find(|span| span.kind == "skill_decision")
        .expect("the decision was recorded");
    assert_eq!(attr(decided, "outcome"), &serde_json::json!("selected"));
    assert_eq!(attr(decided, "skill"), &serde_json::json!("plan-feature"));
    assert_eq!(attr(decided, "version"), &serde_json::json!(3));
    assert_eq!(attr(decided, "condition"), &serde_json::json!(0));
    assert_eq!(
        attr(decided, "stop_rules"),
        &serde_json::json!(["runs_reached(4)"])
    );
    assert_eq!(decided.run, Some(7));
    assert_eq!(decided.factory, "test-factory");
    assert_eq!(decided.source, "spiral");

    // And the same selection again with a fresh input: when the run
    // ceiling is reached the decision halts and the note rides no more
    // (the router, not the agent, watches the ceilings).
    let input = spiral_core::skills::SkillInput {
        state: Some("building"),
        labels: &["enhancement".to_string()],
        title: "The skill registry",
        action: "opened",
        criteria: 2,
        runs: 4,
    };
    let decision = spiral_core::skills::select_skill(&cfg.skills.skills, &input);
    assert_eq!(decision.outcome(), "halted");
}

#[test]
fn a_halt_injects_nothing_and_is_recorded_with_its_rule() {
    // The body carries no acceptance criteria: the anti-loop stop rule
    // fires at selection, the agent stops without the skill's context
    // (the unbounded self-improvement gate, issue #153 pitfall 4).
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("halted");
    let cfg = config(
        vec![skill(
            "self-improvement",
            90,
            "enhancement",
            vec![StopRule {
                no_criteria: true,
                ..Default::default()
            }],
        )],
        principles(),
    );
    let mut now = clock(&[EPOCH, EPOCH + 5.0, EPOCH, 1100.0, 1105.0]);
    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(998.0, "Just do better."),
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

    let context_file = agent.builder_calls()[0]
        .context
        .context_file
        .clone()
        .expect("the file rode");
    let envelope: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&context_file).expect("envelope"))
            .expect("json");
    assert!(
        envelope.get("skill").is_none(),
        "a halt injects no skill note: {envelope}"
    );
    assert_eq!(
        envelope["principles"].as_array().map(Vec::len),
        Some(2),
        "the principles still ride"
    );

    let trail = store.read_item(&item()).spans;
    let decided = trail
        .iter()
        .find(|span| span.kind == "skill_decision")
        .expect("the decision was recorded");
    assert_eq!(attr(decided, "outcome"), &serde_json::json!("halted"));
    assert_eq!(
        attr(decided, "skill"),
        &serde_json::json!("self-improvement")
    );
    assert_eq!(attr(decided, "version"), &serde_json::json!(3));
    assert_eq!(attr(decided, "rule"), &serde_json::json!("no_criteria"));
    assert!(decided.attrs.get("condition").is_none());
}

#[test]
fn the_priority_order_decides_and_no_match_records_none() {
    // Two registries against the same item: the lower priority wins
    // (plan-feature at 10 over code-review at 20), and an item neither
    // selects records the `none` outcome.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("priority");
    let cfg = config(
        vec![
            skill(
                "plan-feature",
                10,
                "enhancement",
                vec![StopRule {
                    runs_reached: Some(4),
                    ..Default::default()
                }],
            ),
            skill(
                "code-review",
                20,
                "enhancement",
                vec![StopRule {
                    runs_reached: Some(2),
                    ..Default::default()
                }],
            ),
        ],
        Vec::new(),
    );
    let mut now = clock(&[EPOCH, EPOCH + 5.0, EPOCH, 1100.0, 1105.0]);
    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(998.0, "## Acceptance criteria\n- [x] one"),
        7,
        None,
        &mut now,
    );
    assert!(matches!(outcome, RunOutcome::Finished { .. }));

    let decided = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "skill_decision")
        .expect("the decision was recorded");
    assert_eq!(attr(&decided, "skill"), &serde_json::json!("plan-feature"));

    // No principles registered: the envelope serializes without a
    // principles key (the committed tests' backward-compat shape).
    let context_file = agent.builder_calls()[0]
        .context
        .context_file
        .clone()
        .expect("the file rode");
    let text = std::fs::read_to_string(&context_file).expect("envelope");
    assert!(
        !text.contains("\"principles\""),
        "an empty registry serializes to no principles key"
    );
}

#[test]
fn an_empty_registry_records_none() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("none");
    let cfg = config(Vec::new(), Vec::new());
    let mut now = clock(&[EPOCH, EPOCH + 5.0, EPOCH, 1100.0, 1105.0]);
    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(998.0, "## Acceptance criteria\n- [x] one"),
        8,
        None,
        &mut now,
    );
    let decided = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "skill_decision")
        .expect("the decision was recorded");
    assert_eq!(attr(&decided, "outcome"), &serde_json::json!("none"));
    assert_eq!(attr(&decided, "skill"), &serde_json::json!("none"));
    assert!(decided.attrs.get("version").is_none());
}
