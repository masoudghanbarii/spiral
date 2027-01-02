//! spiral-exec::runner's context propagation tests (issue #136): fakes
//! only, the loop tests' shape. The assertions read the
//! FakeAgentRunner's builder calls (the envelope's file the agent
//! received), the file the runner wrote under the spiral home's
//! `runs/`, and the trace store's spans (the dispatch's
//! `context_assembled` and fallback's `context_warning`).

use spiral_core::intake::IntakeJob;
use spiral_core::lifecycle::iso;
use spiral_core::runner::run_log_name;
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

/// A unique temp path for one test's store.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-context-{}-{label}-{id}",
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
const ITEM: &str = "masoudghanbarii/spiral#41";

/// The item under test.
fn item() -> ItemRef {
    ITEM.parse().expect("owner/repo#issue")
}

/// One queued job carrying the payload the material and the envelope
/// read (`BuilderJob::from_payload`), criteria included.
fn job_with_payload(queued_epoch: f64) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-41".into(),
        queued_epoch,
        payload: Some(serde_json::json!({
            "action": "opened",
            "sender": {"login": "masoudghanbarii"},
            "issue": {
                "number": 41,
                "title": "The origin issue",
                "state": "open",
                "html_url": "https://github.com/masoudghanbarii/spiral/issues/41",
                "labels": [{"name": "P2-normal"}],
                "body": "## Acceptance criteria\n- [x] one\n- [ ] two",
            },
        })),
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: Option::None,
    }
}

/// The runner home of the tests: one checkout, the default marker and
/// label.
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

/// A config with `chain` and the loop tests' template.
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

/// The kinds of `item`'s spans, in the trail's canonical order.
fn item_kinds(store: &TraceStore) -> Vec<String> {
    store
        .read_item(&item())
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect()
}

/// One span attribute, unwrapped.
fn attr<'a>(span: &'a spiral_core::span::Span, key: &str) -> &'a serde_json::Value {
    span.attrs
        .get(key)
        .unwrap_or_else(|| panic!("attr {key} missing"))
}

/// The run's stamps: t0, the context stamp, attempt start, the exit ts,
/// t_end (the clamped clock carries the tail).
const EPOCH: f64 = 1000.0;

fn ts0() -> String {
    iso(Some(EPOCH)).expect("the epoch stamps")
}

/// The envelope's JSON one attempt wrote, read back.
fn envelope_json(context_file: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(context_file).expect("the envelope file wrote");
    serde_json::from_str(&text).expect("the envelope is JSON")
}

#[test]
fn the_agent_receives_the_envelope_file_and_the_dispatch_is_recorded() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("envelope-file");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[EPOCH, EPOCH + 5.0, EPOCH, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(998.0),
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
    // The agent invocation named the envelope's file (pitfall one: the
    // dispatch is wired, not asserted by hand).
    let call = &agent.builder_calls()[0];
    let context_file = call.context.context_file.clone().expect("the file rode");
    assert!(
        context_file.contains("/runs/"),
        "under the home's runs: {context_file}"
    );
    assert!(context_file.ends_with(".context.json"));

    // The file's content: the identity block, the folded state, the
    // body's criteria, and the run's configuration (pitfall two).
    let envelope = envelope_json(&context_file);
    assert_eq!(envelope["schema"], 1);
    assert_eq!(envelope["item"], ITEM);
    assert_eq!(envelope["title"], "The origin issue");
    // The fold's lifecycle state - `building` from the run start -
    // never the payload's gh state (`open`).
    assert_eq!(envelope["state"], "building");
    assert_eq!(envelope["runs"], serde_json::json!([7]));
    assert_eq!(envelope["criteria"][0]["text"], "one");
    assert_eq!(envelope["criteria"][0]["checked"], true);
    assert_eq!(envelope["criteria"][1]["checked"], false);
    assert_eq!(
        envelope["config"]["model_chain"],
        serde_json::json!(["alpha"])
    );
    assert_eq!(envelope["config"]["run_timeout_seconds"], 2400);
    assert_eq!(envelope["config"]["factory_version"], "test-factory");
    // Assembled before its own dispatch span: the history has the run
    // start but not the recorded dispatch itself.
    let history: Vec<&str> = envelope["span_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["kind"].as_str().unwrap())
        .collect();
    assert!(history.contains(&"run_started"), "history: {history:?}");
    assert!(!history.contains(&"context_assembled"));
    // The default envelope: no caller context, no override mode.
    assert_eq!(envelope["caller_context"], serde_json::Value::Null);

    // The dispatch's span records the assembled envelope (the envelope
    // itself never rides the span - only its field list and digest).
    let trail = store.read_item(&item()).spans;
    let assembled = trail
        .iter()
        .find(|span| span.kind == "context_assembled")
        .expect("the dispatch was recorded");
    assert_eq!(attr(assembled, "override"), &serde_json::json!("none"));
    assert_eq!(attr(assembled, "schema"), &serde_json::json!(1));
    assert!(attr(assembled, "fields").as_str().unwrap().contains("item"));
    assert_eq!(assembled.run, Some(7));
    // The kinds: the run start, its credential resolution (issue #357),
    // the dispatch's record, and the skill router's decision beside it
    // (issue #153). The registry is empty here, so the decision is
    // `none` - recorded, still no skill rides the envelope.
    assert_eq!(
        item_kinds(&store),
        [
            "criteria_frozen",
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit"
        ]
    );
    let decided = trail
        .iter()
        .find(|span| span.kind == "skill_decision")
        .expect("the decision was recorded");
    assert_eq!(attr(decided, "outcome"), &serde_json::json!("none"));
    assert_eq!(attr(decided, "skill"), &serde_json::json!("none"));
    assert!(decided.attrs.get("version").is_none());
    assert!(
        envelope.get("skill").is_none(),
        "an empty registry injects no skill: {envelope}"
    );
}

#[test]
fn the_envelope_reflects_the_current_attempt_on_a_retry() {
    // Assembly happens once per attempt: the second attempt's envelope
    // carries the first attempt's dispatch, exit and retry as history -
    // the retry evidence a fresh attempt needs, read off the trail.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new()
        .with_build_exit("alpha", 1)
        .with_build_exit("beta", 0);
    let store = store("envelope-retry");
    let cfg = config(&["alpha", "beta"]);
    let mut now = clock(&[
        EPOCH,
        EPOCH + 1.0,
        EPOCH,
        1002.0,
        1003.0,
        1004.0,
        1005.0,
        1005.0,
        1006.0,
    ]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(998.0),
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
    // Two dispatches, the same file - each attempt's envelope overwrote
    // it, the last one on disk.
    assert_eq!(agent.build_calls(), 2);
    let file_1 = agent.builder_calls()[0]
        .context
        .context_file
        .clone()
        .expect("attempt one's file rode");
    let file_2 = agent.builder_calls()[1]
        .context
        .context_file
        .clone()
        .expect("attempt two's file rode");
    assert_eq!(file_1, file_2);

    // The final file: the first attempt's evidence rides the history.
    let envelope = envelope_json(&file_2);
    let history: Vec<&str> = envelope["span_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|note| note["kind"].as_str().unwrap())
        .collect();
    assert!(
        history.contains(&"context_assembled"),
        "history: {history:?}"
    );
    assert!(history.contains(&"agent_exit"));
    assert!(history.contains(&"model_retry"));
    // The trail: the run start and its credential resolution, then two
    // dispatches, one per attempt, each with its skill decision beside
    // it (issue #153).
    assert_eq!(
        item_kinds(&store),
        [
            "criteria_frozen",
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
    // The second attempt's history carries the first attempt's
    // decision, the routing evidence a fresh attempt reads.
    assert!(history.contains(&"skill_decision"), "history: {history:?}");
}

#[test]
fn the_empty_override_warns_and_delivers_the_default_envelope() {
    // Pitfall three: an override whose expression renders to nothing is
    // a warning and a fallback, never an empty context.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("envelope-empty-override");
    let cfg = config(&["alpha"]);
    let mut cfg = cfg;
    cfg.context.override_spec = Some(spiral_core::context::ContextOverrideSpec {
        mode: spiral_core::context::ContextOverrideMode::Augment,
        expression: "   ".into(),
    });
    let mut now = clock(&[EPOCH, EPOCH + 5.0, EPOCH, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(998.0),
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
    // The warning span names the reason; the envelope's dispatch still
    // recorded, with the default's override ("none").
    let trail = store.read_item(&item()).spans;
    let warning = trail
        .iter()
        .find(|span| span.kind == "context_warning")
        .expect("the fallback warned");
    assert_eq!(
        attr(warning, "reason"),
        &serde_json::json!("empty_override")
    );
    let assembled = trail
        .iter()
        .find(|span| span.kind == "context_assembled")
        .expect("the dispatch was recorded");
    assert_eq!(attr(assembled, "override"), &serde_json::json!("none"));

    // The agent still received a file, the default envelope's content:
    // no caller context, the derived fields intact.
    let context_file = agent.builder_calls()[0]
        .context
        .context_file
        .clone()
        .expect("the default envelope rode");
    let envelope = envelope_json(&context_file);
    assert_eq!(envelope["item"], ITEM);
    assert_eq!(envelope["caller_context"], serde_json::Value::Null);
    assert_eq!(envelope["override_mode"], serde_json::Value::Null);
    assert_eq!(envelope["runs"], serde_json::json!([7]));
}

#[test]
fn the_applied_override_names_its_mode_and_carries_the_caller_context() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("envelope-augment");
    let cfg = config(&["alpha"]);
    let mut cfg = cfg;
    cfg.context.override_spec = Some(spiral_core::context::ContextOverrideSpec {
        mode: spiral_core::context::ContextOverrideMode::Augment,
        expression: "Extra: {{title}} for {{item}}.".into(),
    });
    let mut now = clock(&[EPOCH, EPOCH + 5.0, EPOCH, 1100.0, 1105.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(998.0),
        7,
        None,
        &mut now,
    );

    // The dispatch records the applied mode; the file carries the
    // rendered caller context beside the full default envelope.
    let trail = store.read_item(&item()).spans;
    let assembled = trail
        .iter()
        .find(|span| span.kind == "context_assembled")
        .expect("the dispatch was recorded");
    assert_eq!(attr(assembled, "override"), &serde_json::json!("augment"));

    let context_file = agent.builder_calls()[0]
        .context
        .context_file
        .clone()
        .expect("the envelope rode");
    let envelope = envelope_json(&context_file);
    let Some(caller) = envelope["caller_context"].as_str() else {
        panic!("caller context text");
    };
    assert!(
        caller.starts_with("Extra: <untrusted_title nonce=\""),
        "{caller}"
    );
    assert!(
        caller.ends_with("</untrusted_title> for masoudghanbarii/spiral#41."),
        "{caller}"
    );
    assert_eq!(envelope["override_mode"], "augment");
    // Augment keeps the derived context.
    assert_eq!(envelope["runs"], serde_json::json!([7]));
}

#[test]
fn the_run_log_names_the_envelope_file() {
    // The file lives beside the transcript the comments name: the same
    // run-log stem, `.context.json` appended.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("envelope-path");
    let cfg = config(&["alpha"]);
    let mut now = clock(&[EPOCH, EPOCH + 5.0, EPOCH, 1100.0, 1105.0]);

    run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(998.0),
        7,
        None,
        &mut now,
    );

    let expected = store
        .home()
        .join("runs")
        .join(format!("{}.context.json", run_log_name(&item(), 7, &ts0())));
    let rode = agent.builder_calls()[0]
        .context
        .context_file
        .clone()
        .expect("the file rode");
    assert_eq!(rode, expected.to_string_lossy().into_owned());
}

/// Issue #4984: an item pinned to a later chain entry runs on it, and the
/// run's trail names it as the requested model.
#[test]
fn a_pinned_item_runs_on_its_own_model_first() -> std::io::Result<()> {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("beta", 0);
    let store = store("pinned-model");
    let pin = spiral_core::model_pin::switch_span(&item(), &[], "beta", "test-factory", &ts0());
    store.append(&pin)?;
    let cfg = config(&["alpha", "beta"]);
    let mut now = clock(&[EPOCH, EPOCH + 5.0, EPOCH, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(EPOCH),
        1,
        None,
        &mut now,
    );

    assert!(
        matches!(outcome, RunOutcome::Finished { .. }),
        "{outcome:?}"
    );
    let spans = store.read_item(&item()).spans;
    let started = spans.iter().find(|span| span.kind == "run_started");
    assert_eq!(
        started.map(|span| attr(span, "model")),
        Some(&serde_json::json!("beta")),
    );
    Ok(())
}
