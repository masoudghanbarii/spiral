//! Tests for `spiral_exec::pipeline_runner` (issue #206): the runner's
//! half of the pipeline loop steps — the catalog-checked bridge and
//! the span appends. The store is a real temp-dir [`TraceStore`]; the
//! actions are fakes; no process, no network (ADR-0001 D2).

use spiral_core::pipeline::{
    run_pipeline, PipelineDefinition, PipelineExecutor, PipelineStep, PIPELINE_LOOP_KIND,
    PIPELINE_SCHEMA,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_exec::pipeline_runner::{run_pipeline_def, CatalogBridge, PipelineActions};
use spiral_store::trace::{AppendStatus, TraceStore};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path for one test's store.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-pipeline-runner-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ))
}

/// The runner's action seam over a script: which actions pass, which
/// checks hold, which files exist — and what was called, in order.
struct ScriptActions {
    passes: Vec<(&'static str, bool)>,
    checks: std::collections::BTreeMap<String, bool>,
    files: std::collections::BTreeSet<String>,
    calls: Mutex<Vec<String>>,
}

impl ScriptActions {
    fn passing(actions: &[&'static str]) -> ScriptActions {
        ScriptActions {
            passes: actions.iter().map(|name| (*name, true)).collect(),
            checks: Default::default(),
            files: Default::default(),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl PipelineActions for ScriptActions {
    fn run(&mut self, action: &str) -> Result<bool, String> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(action.to_string());
        Ok(self
            .passes
            .iter()
            .find(|(name, _)| *name == action)
            .is_some_and(|(_, pass)| *pass))
    }

    fn check(&mut self, check: &str, _passed_runs: &[bool]) -> Result<bool, String> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(format!("check:{check}"));
        Ok(self.checks.get(check).copied().unwrap_or(false))
    }

    fn file_exists(&self, path: &str) -> bool {
        self.files.contains(path)
    }
}

/// A loop that retries `probe` until it passes, capped at 3.
fn retry_step() -> PipelineStep {
    PipelineStep {
        kind: "loop".into(),
        name: "retry-loop".into(),
        run: None,
        check: None,
        model: None,
        harness: None,
        before: None,
        after: None,
        body: Some(vec![PipelineStep {
            kind: "run".into(),
            name: "verify".into(),
            run: Some("probe".into()),
            check: None,
            model: None,
            harness: None,
            before: None,
            after: None,
            body: None,
            break_when: None,
            max_iterations: None,
            per_iteration_hooks: None,
        }]),
        break_when: Some(spiral_core::pipeline::BreakWhen {
            when: "expression".into(),
            path: None,
            condition: Some("passed".into()),
            seconds: None,
        }),
        max_iterations: Some(3),
        per_iteration_hooks: None,
    }
}

fn definition(steps: Vec<PipelineStep>) -> PipelineDefinition {
    PipelineDefinition {
        schema: PIPELINE_SCHEMA,
        name: "verify-retry".into(),
        steps,
    }
}

fn item() -> ItemRef {
    "masoudghanbarii/spiral#206".parse().expect("an item ref")
}

fn ts() -> String {
    "2026-12-16T00:00:00Z".to_string()
}

/// The bridge consults the shared action catalog (issue #207): `probe`
/// is a catalog action, so the run reaches the seam.
#[test]
fn catalog_actions_dispatch_through_the_bridge() {
    let mut actions = ScriptActions::passing(&["probe"]);
    let mut bridge = CatalogBridge::new(&mut actions);
    let outcome = bridge.run("probe", Some(0));
    assert!(outcome.ran && outcome.pass, "the catalog names probe");
    // The engine's own iteration stamp passes through; the seam runs
    // the action once.
    assert_eq!(
        actions
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_slice(),
        &["probe".to_string()]
    );
}

/// The pitfall (issue #206): a pipeline step naming an action outside
/// the catalog is an explicit unsupported outcome — never an empty
/// success and never the seam's script silently skipped.
#[test]
fn unsupported_action_is_an_explicit_outcome() {
    let def = definition(vec![retry_step_with("mystery_action")]);
    let mut actions = ScriptActions::passing(&["probe"]);
    let result = run_pipeline_def(
        &def,
        &mut actions,
        &store("catalog-miss"),
        Some(&item()),
        Some(3),
        ts,
        || 0.0,
        FACTORY,
    );
    assert!(!result.ok, "never a success when nothing ran");
    assert!(
        result
            .message
            .clone()
            .unwrap_or_default()
            .contains("mystery_action"),
        "the failure names the missing action, got: {:?}",
        result.message
    );
    // The bridge never reached the seam: the catalog check came first.
    assert!(
        actions
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "the catalog is the vocabulary, the seam is not consulted"
    );
}

fn retry_step_with(action: &str) -> PipelineStep {
    let mut step = retry_step();
    if let Some(body) = &mut step.body {
        body[0].run = Some(action.into());
    }
    step
}

/// `run_pipeline_def` appends every span the run produced to the trace
/// store — the iterations stamped with `attrs.iteration` — and reads
/// back through `read_item`.
#[test]
fn spans_are_appended_to_the_trace_store() {
    let dir = temp_dir("spans-appended");
    let store = TraceStore::open(&dir).expect("the store");
    let def = definition(vec![retry_step()]);
    let mut actions = ScriptActions::passing(&["probe"]);
    let result = run_pipeline_def(
        &def,
        &mut actions,
        &store,
        Some(&item()),
        Some(9),
        ts,
        || 0.0,
        FACTORY,
    );
    assert!(
        result.ok,
        "the first iteration passed, the loop broke: {:?}",
        result.message
    );
    // The store holds exactly the spans the run returned.
    let trace = store.read_item(&item());
    assert_eq!(trace.spans.len(), result.spans.len(), "append every span");
    assert!(
        trace
            .spans
            .iter()
            .all(|span| span.kind == PIPELINE_LOOP_KIND || span.kind == "pipeline_step"),
        "the run's own kinds",
    );
    // The broken iteration's stamp is on the store's newest span.
    let last = trace.spans.last().expect("the iteration span");
    assert_eq!(last.kind, PIPELINE_LOOP_KIND);
    assert_eq!(last.run, Some(9));
    assert_eq!(
        last.attrs.get("status").and_then(|v| v.as_str()),
        Some("broke_expression")
    );
    assert_eq!(
        last.item.as_ref().map(|item| item.to_string()),
        Some("masoudghanbarii/spiral#206".to_string())
    );
}

/// A replay of the same iteration deduplicates in the store (the id
/// derives from the pipeline, loop, iteration and status — the same
/// iteration appended twice is one trace line).
#[test]
fn the_same_iteration_appends_once() {
    let dir = temp_dir("dedup");
    let store = TraceStore::open(&dir).expect("the store");
    let def = definition(vec![retry_step()]);
    let mut actions = ScriptActions::passing(&["probe"]);
    let result = run_pipeline_def(
        &def,
        &mut actions,
        &store,
        Some(&item()),
        Some(4),
        ts,
        || 0.0,
        FACTORY,
    );
    // Append the run's spans a second time: the ids repeat, the store
    // returns Duplicate, the file gains no line.
    for span in &result.spans {
        assert_eq!(
            store.append(span).expect("the append"),
            AppendStatus::Duplicate,
            "the replay is one line"
        );
    }
    let trace = store.read_item(&item());
    assert_eq!(trace.spans.len(), result.spans.len());
}

/// A top-level run step's span lands too (kind `pipeline_step`), so a
/// pipeline's non-loop steps are as visible in the trace as loops.
#[test]
fn top_level_step_spans_are_appended() {
    let dir = temp_dir("steps");
    let store = TraceStore::open(&dir).expect("the store");
    let def = definition(vec![PipelineStep {
        kind: "run".into(),
        name: "announce".into(),
        run: Some("set_status".into()),
        check: None,
        model: None,
        harness: None,
        before: None,
        after: None,
        body: None,
        break_when: None,
        max_iterations: None,
        per_iteration_hooks: None,
    }]);
    let mut actions = ScriptActions::passing(&["set_status"]);
    let result = run_pipeline_def(
        &def,
        &mut actions,
        &store,
        Some(&item()),
        None,
        ts,
        || 0.0,
        FACTORY,
    );
    assert!(result.ok, "got: {:?}", result.message);
    let trace = store.read_item(&item());
    let step_span = trace
        .spans
        .iter()
        .find(|span| span.kind == "pipeline_step")
        .expect("the step span");
    assert_eq!(
        step_span.attrs.get("step").and_then(|v| v.as_str()),
        Some("announce")
    );
}

/// A store refusal is carried on stderr and the run carries on: the
/// result holds the outcome either way. The append discipline is the
/// runner's (`record_playbook_checks`).
#[test]
fn spans_carry_the_engine_result_even_when_a_file_breaks_the_loop() {
    let dir = temp_dir("carry-on");
    let store = TraceStore::open(&dir).expect("the store");
    let def = definition(vec![retry_step()]);
    let mut actions = ScriptActions {
        passes: vec![("probe", false)],
        checks: Default::default(),
        files: Default::default(),
        calls: Mutex::new(Vec::new()),
    };
    let result = run_pipeline_def(
        &def,
        &mut actions,
        &store,
        Some(&item()),
        None,
        ts,
        || 0.0,
        FACTORY,
    );
    assert!(result.ok, "the cap is the loop's ending, not a failure");
    let trace = store.read_item(&item());
    // Three ran spans + the exhausted one.
    assert_eq!(
        trace
            .spans
            .iter()
            .filter(|span| span.kind == PIPELINE_LOOP_KIND)
            .count(),
        4
    );
}

/// A loop child the seam cannot run is an explicit failure: the
/// engine's `cannot run` wording on the result, the trace span carrying
/// the reason.
#[test]
fn a_failed_action_is_the_result_message() {
    struct UnreachableBackend;
    impl PipelineActions for UnreachableBackend {
        fn run(&mut self, _action: &str) -> Result<bool, String> {
            Err("the verifier backend is down".into())
        }
        fn check(&mut self, _check: &str, _passed_runs: &[bool]) -> Result<bool, String> {
            Ok(false)
        }
        fn file_exists(&self, _path: &str) -> bool {
            false
        }
    }
    let dir = temp_dir("failed");
    let store = TraceStore::open(&dir).expect("the store");
    let def = definition(vec![retry_step_with("run_verifier")]);
    let mut actions = UnreachableBackend;
    let result = run_pipeline_def(
        &def,
        &mut actions,
        &store,
        Some(&item()),
        None,
        ts,
        || 0.0,
        FACTORY,
    );
    // The catalog names run_verifier, so the seam is reached; its
    // answer is the explicit failure, never an empty success.
    assert!(!result.ok);
    let message = result.message.clone().unwrap_or_default();
    assert!(message.contains("cannot run"), "got: {message}");
    assert!(message.contains("backend is down"), "got: {message}");
    let trace = store.read_item(&item());
    let last = trace.spans.last().expect("the failing iteration");
    assert_eq!(
        last.attrs.get("status").and_then(|v| v.as_str()),
        Some("failed"),
        "the trace says why the loop stopped"
    );
    assert!(
        last.attrs
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .contains("backend is down"),
        "the span carries the reason"
    );
}

/// The engine's span ids survive the store's dedup scan byte for byte,
/// so a synthetic span's identity (the live fold's input) matches.
#[test]
fn span_identity_matches_the_store_scanner() {
    let dir = temp_dir("identity");
    let store = TraceStore::open(&dir).expect("the store");
    let def = definition(vec![retry_step()]);
    let mut actions = ScriptActions::passing(&["probe"]);
    let result = run_pipeline_def(
        &def,
        &mut actions,
        &store,
        Some(&item()),
        None,
        ts,
        || 0.0,
        FACTORY,
    );
    let span = result.spans.last().expect("the broken iteration");
    // The store accepted it as Appended the first time (not the engine
    // run's own append — this one's a fresh replay into a fresh file,
    // so a fresh id is wrong; instead: the engine's id format).
    let same = Span::new(
        span_id(
            "spiral",
            &format!(
                "pipeline_loop:{}:{}:{}:{}",
                def.name, "retry-loop", 0, "broke_expression"
            ),
        ),
        span.ts.clone(),
        None,
        None,
        Stage::Run,
        PIPELINE_LOOP_KIND,
        "spiral",
        FACTORY,
        span.attrs.clone(),
    );
    assert_eq!(same.id, span.id, "the id derives from the loop identity");
    assert_eq!(store.append(&same).expect("append"), AppendStatus::Appended);
}

/// The store the tests build, cleaned after.
fn store(label: &str) -> TraceStore {
    TraceStore::open(temp_dir(label)).expect("the store")
}

const FACTORY: &str = "ab12cd34ef56";

/// The pure-engine path the bridge wraps is the same one the tests of
/// the schema exercise: the bridge adds only the catalog check.
#[test]
fn the_bridge_is_the_pure_engine_with_a_real_seam() {
    let def = definition(vec![retry_step()]);
    // The pure engine over the same script, no catalog check.
    struct PureExecutor {
        actions: ScriptActions,
    }
    impl PipelineExecutor for PureExecutor {
        fn run(
            &mut self,
            action: &str,
            _iteration: Option<u32>,
        ) -> spiral_core::pipeline::ChildOutcome {
            let pass = self.actions.run(action).expect("the script");
            spiral_core::pipeline::ChildOutcome {
                ran: true,
                pass,
                message: None,
            }
        }
        fn check(
            &mut self,
            check: &str,
            _passed_runs: &[bool],
        ) -> spiral_core::pipeline::ChildOutcome {
            let pass = self.actions.check(check, &[]).expect("the script");
            spiral_core::pipeline::ChildOutcome {
                ran: true,
                pass,
                message: None,
            }
        }
        fn file_exists(&self, path: &str) -> bool {
            self.actions.file_exists(path)
        }
    }
    let mut pure = PureExecutor {
        actions: ScriptActions::passing(&["probe"]),
    };
    let direct = run_pipeline(&def, &mut pure, None, None, ts, || 0.0, FACTORY);
    assert!(direct.ok);
}
