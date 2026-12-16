//! Tests for `spiral_core::pipeline` (issue #206): the schema's
//! round-trip serde, every parse-time validator the handoff names, the
//! deep-clone override rule, the loop engine's break semantics — file,
//! expression, timeout, cap, gate rejection and the explicit
//! unsupported path — and the live loop fold. Everything runs in
//! memory: no store, no clock, no network (ADR-0001 D2).

use serde_json::{json, Map};
use spiral_core::pipeline::{
    apply_override, is_safe_workspace_path, live_loops, pipeline_errors, run_pipeline,
    BreakCondition, BreakWhen, ChildOutcome, LiveLoop, LoopStatus, PipelineDefinition,
    PipelineExecutor, PipelineStep, StepOverrides, PIPELINE_LOOP_KIND, PIPELINE_SCHEMA,
    PIPELINE_STEP_KIND,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};

// --------------------------------------------------------------- helpers

fn run_step(name: &str, action: &str) -> PipelineStep {
    PipelineStep {
        kind: "run".into(),
        name: name.into(),
        run: Some(action.into()),
        check: None,
        model: None,
        harness: None,
        before: None,
        after: None,
        body: None,
        break_when: None,
        max_iterations: None,
        per_iteration_hooks: None,
    }
}

fn gate_step(name: &str, check: &str) -> PipelineStep {
    PipelineStep {
        kind: "gate".into(),
        name: name.into(),
        run: None,
        check: Some(check.into()),
        model: None,
        harness: None,
        before: None,
        after: None,
        body: None,
        break_when: None,
        max_iterations: None,
        per_iteration_hooks: None,
    }
}

fn break_file(path: &str) -> BreakWhen {
    BreakWhen {
        when: "file".into(),
        path: Some(path.into()),
        condition: None,
        seconds: None,
    }
}

fn break_expr(condition: &str) -> BreakWhen {
    BreakWhen {
        when: "expression".into(),
        path: None,
        condition: Some(condition.into()),
        seconds: None,
    }
}

fn break_timeout(seconds: u64) -> BreakWhen {
    BreakWhen {
        when: "timeout".into(),
        path: None,
        condition: None,
        seconds: Some(seconds),
    }
}

fn loop_step(name: &str, body: Vec<PipelineStep>, break_when: BreakWhen, max: u32) -> PipelineStep {
    PipelineStep {
        kind: "loop".into(),
        name: name.into(),
        run: None,
        check: None,
        model: None,
        harness: None,
        before: None,
        after: None,
        body: Some(body),
        break_when: Some(break_when),
        max_iterations: Some(max),
        per_iteration_hooks: None,
    }
}

fn definition(name: &str, steps: Vec<PipelineStep>) -> PipelineDefinition {
    PipelineDefinition {
        schema: PIPELINE_SCHEMA,
        name: name.into(),
        steps,
    }
}

/// The errors reported for `def`, as one joined string for the tests'
/// substring assertions.
fn errors_of(def: &PipelineDefinition) -> String {
    pipeline_errors(def).join("\n")
}

// The executor fakes.

/// A run/gate script: names map to pass results; an unknown name is an
/// explicit `ran: false`, and the script remembers what ran.
#[derive(Default)]
struct ScriptExecutor {
    runs: std::collections::BTreeMap<String, Result<bool, String>>,
    gates: std::collections::BTreeMap<String, Result<bool, String>>,
    files: std::collections::BTreeSet<String>,
    /// What ran, in order: `(action, iteration)`.
    ran: Vec<(String, Option<u32>)>,
}

impl ScriptExecutor {
    fn script(pairs: &[(&str, bool)]) -> std::collections::BTreeMap<String, Result<bool, String>> {
        pairs
            .iter()
            .map(|(name, pass)| ((*name).to_string(), Ok(*pass)))
            .collect()
    }
}

impl PipelineExecutor for ScriptExecutor {
    fn run(&mut self, action: &str, iteration: Option<u32>) -> ChildOutcome {
        self.ran.push((action.to_string(), iteration));
        match self
            .runs
            .get(action)
            .cloned()
            .unwrap_or_else(|| Err("the script does not know the action".into()))
        {
            Ok(pass) => ChildOutcome {
                ran: true,
                pass,
                message: None,
            },
            Err(message) => ChildOutcome {
                ran: false,
                pass: false,
                message: Some(message),
            },
        }
    }

    fn check(&mut self, check: &str, _passed_runs: &[bool]) -> ChildOutcome {
        match self
            .gates
            .get(check)
            .cloned()
            .unwrap_or_else(|| Err("the script does not know the check".into()))
        {
            Ok(pass) => ChildOutcome {
                ran: true,
                pass,
                message: None,
            },
            Err(message) => ChildOutcome {
                ran: false,
                pass: false,
                message: Some(message),
            },
        }
    }

    fn file_exists(&self, path: &str) -> bool {
        self.files.contains(path)
    }
}

/// The identity clock: everything takes zero seconds.
fn zero_clock() -> f64 {
    0.0
}

fn item() -> ItemRef {
    "owner/repo#206".parse().expect("the item ref")
}

fn ts() -> String {
    "2026-01-01T00:00:00Z".to_string()
}

fn epoch_of(ts: &str) -> f64 {
    spiral_core::lifecycle::to_epoch(&json!(ts)).unwrap_or(0.0)
}

fn status_of_first_loop_span(result: &spiral_core::pipeline::PipelineRunResult) -> String {
    result
        .spans
        .iter()
        .find(|span| span.kind == PIPELINE_LOOP_KIND)
        .and_then(|span| span.attrs.get("status"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

fn iteration_indices(result: &spiral_core::pipeline::PipelineRunResult) -> Vec<u64> {
    result
        .spans
        .iter()
        .filter(|span| span.kind == PIPELINE_LOOP_KIND)
        .map(|span| {
            span.attrs
                .get("iteration")
                .and_then(|v| v.as_u64())
                .unwrap_or(u64::MAX)
        })
        .collect()
}

// ------------------------------------------------------------------ schema

/// Handoff 1: the schema round-trip, loop step and all.
#[test]
fn loop_step_round_trips_through_serde() {
    let def = definition(
        "verify-retry",
        vec![
            run_step("prepare", "set_status"),
            loop_step(
                "retry-loop",
                vec![
                    run_step("verify", "run_verifier"),
                    gate_step("gate", "criteria"),
                ],
                break_expr("passed"),
                3,
            ),
        ],
    );
    let json = serde_json::to_string(&def).expect("serialise");
    let back: PipelineDefinition = serde_json::from_str(&json).expect("deserialise");
    assert_eq!(back, def);
    // The loop's fields survive in the JSON the control plane stores.
    assert!(json.contains("\"loop\""));
    assert!(json.contains("\"body\""));
    assert!(json.contains("\"break_when\""));
    assert!(json.contains("\"max_iterations\":3"));
    assert!(json.contains("\"expression\""));
}

/// All three break-when discriminants round-trip.
#[test]
fn break_when_kinds_round_trip() {
    for when in [
        break_file("tmp/ok.txt"),
        break_expr("passed"),
        break_timeout(60),
    ] {
        let def = definition(
            "loop",
            vec![loop_step("l", vec![run_step("s", "park")], when.clone(), 2)],
        );
        let json = serde_json::to_string(&def).expect("serialise");
        let back: PipelineDefinition = serde_json::from_str(&json).expect("deserialise");
        assert_eq!(back, def);
    }
}

/// Unknown fields on a definition are an error — the schema keeps
/// every future field honest.
#[test]
fn unknown_definition_field_is_rejected() {
    let raw = r#"{"schema":1,"name":"x","steps":[],"mystery":1}"#;
    let parsed: Result<PipelineDefinition, _> = serde_json::from_str(raw);
    assert!(parsed.is_err(), "the schema must deny unknown fields");
}

// ------------------------------------------------------------- validators

/// Handoff 2 (regression): a loop inside a loop is a parse-time error.
#[test]
fn nested_loops_rejected_at_parse_time() {
    let inner = loop_step(
        "inner",
        vec![run_step("work", "park")],
        break_expr("passed"),
        2,
    );
    let outer = loop_step("outer", vec![inner], break_expr("passed"), 2);
    let def = definition("nested", vec![outer]);
    let report = errors_of(&def);
    assert!(
        report.contains("must not contain another loop step"),
        "the nesting error, got: {report}"
    );
    assert!(report.contains("inner"), "the nested step is named");
}

/// Handoff 3 (regression): before/after hooks on a loop body's
/// children are a parse-time error.
#[test]
fn hooks_on_loop_children_rejected() {
    let mut hooked = run_step("verify", "run_verifier");
    hooked.before = Some("warm_cache".into());
    hooked.after = Some("flush".into());
    let def = definition(
        "hooked-children",
        vec![loop_step("loop", vec![hooked], break_expr("passed"), 2)],
    );
    let report = errors_of(&def);
    assert!(
        report.contains("may not carry a before hook"),
        "the before error, got: {report}"
    );
    assert!(
        report.contains("may not carry an after hook"),
        "the after error, got: {report}"
    );
}

/// Handoff 4 (regression): the break-when file path is
/// traversal-checked.
#[test]
fn break_when_path_traversal_rejected() {
    for traversal in [
        "../escaped",
        "a/../b",
        "dir/../../out",
        "/abs/path",
        "~/home",
    ] {
        let def = definition(
            "traversal",
            vec![loop_step(
                "loop",
                vec![run_step("work", "park")],
                break_file(traversal),
                2,
            )],
        );
        let report = errors_of(&def);
        assert!(
            report.contains("workspace-relative path"),
            "traversal {traversal:?} must be rejected, got: {report}"
        );
    }
    // An honest relative path passes.
    let ok = definition(
        "safe",
        vec![loop_step(
            "loop",
            vec![run_step("work", "park")],
            break_file("build/ok.txt"),
            2,
        )],
    );
    assert!(pipeline_errors(&ok).is_empty());
}

/// The safe-path checker agrees with the resolution.
#[test]
fn is_safe_workspace_path_agrees() {
    assert!(is_safe_workspace_path("verify/report.txt"));
    assert!(is_safe_workspace_path("report.txt"));
    assert!(!is_safe_workspace_path(""));
    assert!(!is_safe_workspace_path("/absolute"));
    assert!(!is_safe_workspace_path("../up"));
    assert!(!is_safe_workspace_path("a/../b"));
    assert!(!is_safe_workspace_path("~/home"));
    assert!(!is_safe_workspace_path("./dot"));
}

/// Handoff 5 (regression): two children sharing a name in one loop
/// body are rejected.
#[test]
fn duplicate_loop_child_names_rejected() {
    let def = definition(
        "dupes",
        vec![loop_step(
            "loop",
            vec![
                run_step("verify", "run_verifier"),
                run_step("verify", "run_verifier"),
            ],
            break_expr("passed"),
            2,
        )],
    );
    assert!(errors_of(&def).contains("child step names must be unique"));
}

/// Duplicate names among the pipeline's own steps are rejected too.
#[test]
fn duplicate_top_level_names_rejected() {
    let def = definition(
        "dupes",
        vec![run_step("same", "park"), run_step("same", "park")],
    );
    assert!(errors_of(&def).contains("step names must be unique"));
}

/// Handoff 8 (regression): a gate child mid-body is rejected; the
/// trailing gate is accepted.
#[test]
fn mid_body_gate_rejected() {
    let def = definition(
        "mid-gate",
        vec![loop_step(
            "loop",
            vec![
                run_step("verify", "run_verifier"),
                gate_step("mid-gate", "criteria"),
                run_step("patch", "set_status"),
            ],
            break_expr("passed"),
            2,
        )],
    );
    let report = errors_of(&def);
    assert!(
        report.contains("must come after every run child"),
        "the gate-position error, got: {report}"
    );
    let ok = definition(
        "trailing-gate",
        vec![loop_step(
            "loop",
            vec![
                run_step("verify", "run_verifier"),
                gate_step("final", "criteria"),
            ],
            break_expr("passed"),
            2,
        )],
    );
    assert!(pipeline_errors(&ok).is_empty(), "got: {}", errors_of(&ok));
}

/// The loop step's required fields: body, break_when, and a positive
/// max_iterations are each enforced.
#[test]
fn loop_step_fields_enforced() {
    let mut step = loop_step("loop", vec![run_step("w", "park")], break_expr("passed"), 2);
    step.body = None;
    assert!(errors_of(&definition("d", vec![step])).contains("a loop body must not be empty"));

    let mut step = loop_step("loop", vec![run_step("w", "park")], break_expr("passed"), 2);
    step.break_when = None;
    assert!(errors_of(&definition("d", vec![step])).contains("needs break_when"));

    let mut step = loop_step("loop", vec![run_step("w", "park")], break_expr("passed"), 2);
    step.max_iterations = None;
    assert!(errors_of(&definition("d", vec![step])).contains("needs max_iterations"));

    let step = loop_step("loop", vec![run_step("w", "park")], break_expr("passed"), 0);
    assert!(errors_of(&definition("d", vec![step])).contains("max_iterations must be at least 1"));
}

/// Unknown kinds and wrong-kind fields are rejected.
#[test]
fn unknown_kind_and_misplaced_fields_rejected() {
    let mut step = run_step("weird", "park");
    step.kind = "while".into();
    assert!(errors_of(&definition("d", vec![step])).contains("unknown kind"));

    let mut step = run_step("s", "park");
    step.body = Some(vec![]);
    assert!(errors_of(&definition("d", vec![step])).contains("body belongs on loop steps"));

    let mut step = gate_step("g", "criteria");
    step.run = Some("park".into());
    assert!(errors_of(&definition("d", vec![step])).contains("belongs on run steps"));
}

/// Incomplete break-when documents are rejected, in the loop's own
/// vocabulary.
#[test]
fn break_when_resolution_rejects_incomplete_documents() {
    let raw = |when: &str| BreakWhen {
        when: when.into(),
        path: None,
        condition: None,
        seconds: None,
    };
    for (when, needle) in [
        (raw("magic"), "unknown break_when when"),
        (raw("file"), "needs a path"),
        (raw("expression"), "needs a condition"),
        (raw("timeout"), "needs seconds"),
    ] {
        let def = definition(
            "d",
            vec![loop_step("loop", vec![run_step("w", "park")], when, 2)],
        );
        assert!(
            errors_of(&def).contains(needle),
            "{needle}, got: {}",
            errors_of(&def)
        );
    }
}

/// The `timeout` break's seconds must be at least 1; the `expression`
/// condition must be `passed` or `failed`.
#[test]
fn zero_second_timeout_and_unknown_condition_rejected() {
    let def = definition(
        "d",
        vec![loop_step(
            "loop",
            vec![run_step("w", "park")],
            break_timeout(0),
            2,
        )],
    );
    assert!(errors_of(&def).contains("seconds must be at least 1"));

    let def = definition(
        "d",
        vec![loop_step(
            "loop",
            vec![run_step("w", "park")],
            break_expr("converged"),
            2,
        )],
    );
    assert!(errors_of(&def).contains("unknown break_when condition"));
}

// -------------------------------------------------------------- overrides

/// Handoff 6 (regression): an override applied to one preset never
/// mutates another's loop body — the deep-clone rule.
#[test]
fn overrides_deep_clone_the_definition() {
    let presets = [
        definition(
            "preset-a",
            vec![loop_step(
                "loop",
                vec![run_step("verify", "run_verifier")],
                break_expr("passed"),
                3,
            )],
        ),
        definition(
            "preset-b",
            vec![loop_step(
                "loop",
                vec![run_step("verify", "run_verifier")],
                break_expr("passed"),
                3,
            )],
        ),
    ];
    let overrides = StepOverrides {
        model: Some("override-model".into()),
        harness: Some("override-harness".into()),
    };
    let overridden = apply_override(&presets[0], &overrides);
    let first_body = |def: &PipelineDefinition| {
        def.steps
            .iter()
            .find_map(|step| step.body.as_deref())
            .expect("the loop body")
            .to_vec()
    };
    // The overridden preset's run child names the override.
    assert_eq!(
        first_body(&overridden)[0].model.as_deref(),
        Some("override-model")
    );
    assert_eq!(
        first_body(&overridden)[0].harness.as_deref(),
        Some("override-harness")
    );
    // The OTHER preset is exactly as it was: the deep clone holds.
    assert_eq!(first_body(&presets[1])[0].model, None);
    assert_eq!(first_body(&presets[1])[0].harness, None);
    // The source preset is untouched too.
    assert_eq!(first_body(&presets[0])[0].model, None);
    assert_eq!(first_body(&presets[0])[0].harness, None);
}

/// Handoff 9 (regression): overrides reach run-type children inside
/// loops but never gate-type children.
#[test]
fn overrides_reach_run_children_not_gate_children() {
    let mut gate_child = gate_step("eval", "criteria");
    // The gate's own deliberately different configuration, which a
    // pipeline-level override must never step on.
    gate_child.model = Some("gate-model".into());
    let def = definition(
        "mixed-children",
        vec![loop_step(
            "loop",
            vec![run_step("verify", "run_verifier"), gate_child],
            break_expr("passed"),
            3,
        )],
    );
    let overridden = apply_override(
        &def,
        &StepOverrides {
            model: Some("run-model".into()),
            harness: Some("run-harness".into()),
        },
    );
    let body = overridden
        .steps
        .iter()
        .find_map(|step| step.body.clone())
        .expect("the loop body");
    // The run child took the override.
    assert_eq!(body[0].model.as_deref(), Some("run-model"));
    assert_eq!(body[0].harness.as_deref(), Some("run-harness"));
    // The gate child kept its own model — not the override's.
    assert_eq!(body[1].model.as_deref(), Some("gate-model"));
    assert!(body[1].harness.is_none());
    // The original definition keeps its loop body unchanged.
    let original_body = def
        .steps
        .iter()
        .find_map(|step| step.body.clone())
        .expect("the loop body");
    assert_eq!(original_body[0].model, None);
}

/// A child that names its own model keeps it: the step-level value
/// wins over the pipeline-level default.
#[test]
fn step_level_model_survives_override() {
    let mut verify = run_step("verify", "run_verifier");
    verify.model = Some("step-model".into());
    let def = definition(
        "own-model",
        vec![loop_step("l", vec![verify], break_expr("passed"), 1)],
    );
    let overridden = apply_override(
        &def,
        &StepOverrides {
            model: Some("default-model".into()),
            harness: None,
        },
    );
    let body = overridden
        .steps
        .iter()
        .find_map(|step| step.body.clone())
        .expect("the loop body");
    assert_eq!(body[0].model.as_deref(), Some("step-model"));
}

// ----------------------------------------------------------------- engine

/// Handoff 7: the engine iterates the body, emits one loop span per
/// iteration with `attrs.iteration` stamped, and breaks on the
/// expression condition.
#[test]
fn loop_engine_breaks_when_expression_holds() {
    let def = definition(
        "retry",
        vec![loop_step(
            "retry-loop",
            vec![run_step("verify", "run_verifier")],
            break_expr("passed"),
            5,
        )],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("run_verifier", true)]),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(result.ok, "the run passes: {:?}", result.message);
    // The body ran once; the break after iteration 0 ended the loop.
    assert_eq!(executor.ran.len(), 1);
    assert_eq!(executor.ran[0].1, Some(0), "iteration 0 stamped");
    let loop_spans: Vec<_> = result
        .spans
        .iter()
        .filter(|span| span.kind == PIPELINE_LOOP_KIND)
        .collect();
    assert_eq!(loop_spans.len(), 1, "one iteration, one loop span");
    assert_eq!(
        loop_spans[0]
            .attrs
            .get("iteration")
            .and_then(|v| v.as_u64()),
        Some(0),
        "attrs.iteration is the trace's first-class loop context"
    );
    assert_eq!(
        loop_spans[0].attrs.get("status").and_then(|v| v.as_str()),
        Some("broke_expression")
    );
    assert_eq!(
        loop_spans[0].attrs.get("pipeline").and_then(|v| v.as_str()),
        Some("retry")
    );
    assert_eq!(loop_spans[0].stage, Stage::Run);
    // The spans are only the two recorded kinds.
    assert!(result
        .spans
        .iter()
        .all(|span| span.kind == PIPELINE_LOOP_KIND || span.kind == PIPELINE_STEP_KIND));
}

/// The `failed` expression breaks the loop when any run child failed.
#[test]
fn loop_engine_breaks_on_failed_expression() {
    let def = definition(
        "fail-fast",
        vec![loop_step(
            "loop",
            vec![run_step("check", "probe")],
            break_expr("failed"),
            5,
        )],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", false)]),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(
        result.ok,
        "the loop's expression was met: {:?}",
        result.message
    );
    assert_eq!(executor.ran.len(), 1);
    assert_eq!(status_of_first_loop_span(&result), "broke_expression");
}

/// Handoff 7's regression: a definition that parses but names an
/// action the executor cannot run is an explicit unsupported failure —
/// never an empty success and never a silent skip.
#[test]
fn unsupported_action_is_explicit_failure() {
    let def = definition(
        "d",
        vec![loop_step(
            "loop",
            vec![run_step("w", "no_such_action")],
            break_expr("passed"),
            3,
        )],
    );
    let mut executor = ScriptExecutor::default();
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(!result.ok);
    let message = result.message.clone().unwrap_or_default();
    assert!(message.contains("cannot run"), "got: {message}");
    // The iteration's span says the same, with the reason.
    let span = result
        .spans
        .iter()
        .find(|span| span.kind == PIPELINE_LOOP_KIND)
        .expect("the failing iteration is recorded");
    assert_eq!(
        span.attrs.get("status").and_then(|v| v.as_str()),
        Some("failed")
    );
    let span_message = span
        .attrs
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    assert!(
        span_message.contains("does not know the action"),
        "the span carries the executor's reason, got: {span_message}"
    );
    // No loop span ever claims the loop passed.
    assert!(!result
        .spans
        .iter()
        .filter(|span| span.kind == PIPELINE_LOOP_KIND)
        .any(|span| span.attrs.get("passed").and_then(|v| v.as_bool()) == Some(true)));
}

/// An iteration whose only run child did not run never satisfies the
/// `passed` expression: no empty successes break the loop.
#[test]
fn expression_break_ignores_did_not_run_children() {
    let def = definition(
        "d",
        vec![loop_step(
            "l",
            vec![run_step("w", "set_status")],
            break_expr("passed"),
            5,
        )],
    );
    let mut executor = ScriptExecutor::default();
    executor
        .runs
        .insert("set_status".into(), Err("the runner cannot run it".into()));
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(!result.ok, "never a success when nothing ran");
    let message = result.message.clone().unwrap_or_default();
    assert!(message.contains("cannot run"), "got: {message}");
    assert_eq!(status_of_first_loop_span(&result), "failed");
}

/// The `file` break breaks when the file exists, keeps going until it
/// does, and the cap ends a loop whose file never arrives.
#[test]
fn loop_engine_breaks_when_file_appears() {
    let def = definition(
        "watcher",
        vec![loop_step(
            "watch-loop",
            vec![run_step("probe", "probe")],
            break_file("reports/done.txt"),
            4,
        )],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", true)]),
        files: ["reports/done.txt".to_string()].into_iter().collect(),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(result.ok);
    assert_eq!(executor.ran.len(), 1, "the file is there: one iteration");
    assert_eq!(status_of_first_loop_span(&result), "broke_file");

    // Without the file, the cap ends the loop.
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", true)]),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(result.ok, "the cap is not a failure: {:?}", result.message);
    assert_eq!(executor.ran.len(), 4, "exactly the cap, and no more");
}

/// Handoff 7: the iteration cap is enforced — `max_iterations`
/// iterations run, then the loop ends `exhausted`, its iterations
/// stamped 0..n-1.
#[test]
fn loop_engine_exhausts_at_max_iterations() {
    let def = definition(
        "capped",
        vec![loop_step(
            "loop",
            vec![run_step("w", "probe")],
            break_file("never/arrives.txt"),
            3,
        )],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", true)]),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(result.ok);
    assert_eq!(executor.ran.len(), 3, "exactly the cap");
    let statuses: Vec<String> = result
        .spans
        .iter()
        .filter(|span| span.kind == PIPELINE_LOOP_KIND)
        .map(|span| {
            span.attrs
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(statuses, vec!["ran", "ran", "ran", "exhausted"]);
    // One span per iteration, then the cap's `exhausted` — the live
    // fold's done marker — stamping the last iteration's index.
    assert_eq!(iteration_indices(&result), vec![0, 1, 2, 2]);
    // The iterations ran with their own index stamp.
    assert_eq!(
        executor
            .ran
            .iter()
            .map(|(_, iteration)| iteration.expect("the iteration stamp"))
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
}

/// The timeout break fires when the elapsed clock reaches the ceiling.
#[test]
fn loop_engine_breaks_on_timeout() {
    let def = definition(
        "t",
        vec![loop_step(
            "loop",
            vec![run_step("w", "probe")],
            break_timeout(120),
            10,
        )],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", true)]),
        ..ScriptExecutor::default()
    };
    // The clock advances 60 s per tick: the loop's start reads 0, the
    // first break reads 60 (below the ceiling — carry on), the second
    // reads 120 (reached). Cell keeps the closure `Fn` for the engine.
    let ticks = std::cell::Cell::new(0_u32);
    let advancing_clock = || {
        let tick = f64::from(ticks.get()) * 60.0;
        ticks.set(ticks.get() + 1);
        tick
    };
    let result = run_pipeline(
        &def,
        &mut executor,
        None,
        None,
        ts,
        advancing_clock,
        "factory",
    );
    assert!(result.ok);
    // Exactly the two iterations before the timeout: the first
    // carried on, the second's break ended the loop.
    assert_eq!(executor.ran.len(), 2);
    assert_eq!(iteration_indices(&result), vec![0, 1]);
    let statuses: Vec<String> = result
        .spans
        .iter()
        .filter(|span| span.kind == PIPELINE_LOOP_KIND)
        .map(|span| {
            span.attrs
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(statuses, vec!["ran", "broke_timeout"]);
}

/// A trailing gate child that refuses ends the loop with an explicit
/// `gate_rejected`, and the pipeline ends early with it.
#[test]
fn trail_gate_rejection_ends_the_pipeline() {
    let def = definition(
        "gated",
        vec![loop_step(
            "loop",
            vec![
                run_step("verify", "run_verifier"),
                gate_step("criteria-gate", "criteria"),
            ],
            break_expr("passed"),
            5,
        )],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("run_verifier", true)]),
        gates: [("criteria".to_string(), Ok(false))].into_iter().collect(),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(!result.ok, "a refused gate is the pipeline's failure");
    let message = result.message.clone().unwrap_or_default();
    assert!(message.contains("refused by gate"), "got: {message}");
    // Exactly one iteration ran, and its span says gate_rejected.
    assert_eq!(executor.ran.len(), 1);
    assert_eq!(status_of_first_loop_span(&result), "gate_rejected");
}

/// A gate child seeing its iteration's run outcomes — the gate judges
/// the run children in body order.
#[test]
fn gate_child_sees_its_iteration_passes() {
    let def = definition(
        "gated",
        vec![loop_step(
            "loop",
            vec![
                run_step("one", "probe"),
                run_step("two", "set_status"),
                gate_step("criteria", "all_green"),
            ],
            break_file("no/arrives.txt"),
            4,
        )],
    );
    // Gate script: the gate held every iteration, so only the cap
    // stopped the loop.
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", true), ("set_status", true)]),
        gates: [("all_green".to_string(), Ok(true))].into_iter().collect(),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(result.ok, "got: {:?}", result.message);
    // Two run children times four iterations.
    assert_eq!(executor.ran.len(), 8);
    // The iteration's span carries the run children's joint outcome
    // the gate judged: two run children plus the held gate.
    let ran_span = result
        .spans
        .iter()
        .find(|span| span.kind == PIPELINE_LOOP_KIND)
        .expect("a loop span");
    assert_eq!(
        ran_span
            .attrs
            .get("passed_children")
            .and_then(|v| v.as_u64()),
        Some(3)
    );
    // Every iteration ended `ran`/`exhausted` — the gate held each
    // time, so only the cap stopped the loop.
    assert!(!result
        .spans
        .iter()
        .filter(|span| span.kind == PIPELINE_LOOP_KIND)
        .any(|span| span.attrs.get("status").and_then(|v| v.as_str()) == Some("gate_rejected")));
}

/// A run child that did not pass does not abort a loop whose break is
/// independent of it — the cap ends the loop; the pipeline still
/// reports its own run-step failures.
#[test]
fn run_child_failure_does_not_abort_a_non_judging_loop() {
    let def = definition(
        "d",
        vec![loop_step(
            "loop",
            vec![run_step("w", "probe")],
            break_file("no/arrives.txt"),
            3,
        )],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", false)]),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(
        result.ok,
        "the cap ends the loop, not a failure: {:?}",
        result.message
    );
    assert_eq!(executor.ran.len(), 3);
}

/// The per-iteration hooks run after the body, before the break
/// evaluation.
#[test]
fn per_iteration_hooks_run_after_the_body() {
    let mut step = loop_step(
        "loop",
        vec![run_step("w", "probe")],
        break_expr("passed"),
        3,
    );
    step.per_iteration_hooks = Some(vec!["post_iteration".into()]);
    let def = definition("d", vec![step]);
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", true), ("post_iteration", true)]),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(result.ok);
    assert_eq!(
        executor
            .ran
            .iter()
            .map(|(action, _)| action.as_str())
            .collect::<Vec<_>>(),
        vec!["probe", "post_iteration"],
        "the body first, the hook after"
    );
}

/// A per-iteration hook that cannot run is an explicit failure, after
/// the body ran.
#[test]
fn failing_hook_is_explicit_failure() {
    let mut step = loop_step(
        "loop",
        vec![run_step("w", "probe")],
        break_expr("passed"),
        3,
    );
    step.per_iteration_hooks = Some(vec!["post_iteration".into()]);
    let def = definition("d", vec![step]);
    let mut executor = ScriptExecutor::default();
    executor.runs.insert("probe".into(), Ok(true));
    executor.runs.insert(
        "post_iteration".into(),
        Err("the hook's backend is down".into()),
    );
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(!result.ok);
    let message = result.message.clone().unwrap_or_default();
    assert!(
        message.contains("the hook's backend is down"),
        "got: {message}"
    );
}

/// A top-level run step that fails ends the whole pipeline before the
/// later steps run.
#[test]
fn top_level_failure_ends_the_pipeline_early() {
    let def = definition(
        "d",
        vec![
            run_step("first", "set_status"),
            loop_step(
                "loop",
                vec![run_step("w", "probe")],
                break_expr("passed"),
                2,
            ),
        ],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("set_status", false)]),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(!result.ok);
    assert!(result.message.unwrap_or_default().contains("failed"));
    // The failing step ran, the loop never did.
    assert_eq!(
        executor
            .ran
            .iter()
            .map(|(action, _)| action.as_str())
            .collect::<Vec<_>>(),
        vec!["set_status"]
    );
    assert!(
        result
            .spans
            .iter()
            .all(|span| span.kind == PIPELINE_STEP_KIND),
        "the failure is a step span; no loop ran"
    );
}

/// A top-level gate step that holds lets the pipeline carry on.
#[test]
fn top_level_gate_holds_the_pipeline() {
    let def = definition(
        "d",
        vec![gate_step("pre", "criteria"), run_step("w", "probe")],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", true)]),
        gates: [("criteria".to_string(), Ok(true))].into_iter().collect(),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    assert!(result.ok, "got: {:?}", result.message);
    // Two step spans (gate + run), no loop spans.
    assert_eq!(
        result
            .spans
            .iter()
            .filter(|span| span.kind == PIPELINE_STEP_KIND)
            .count(),
        2
    );
}

/// The item, run and factory stamps reach the spans the engine emits.
#[test]
fn spans_carry_item_run_and_factory() {
    let def = definition(
        "d",
        vec![loop_step(
            "loop",
            vec![run_step("w", "probe")],
            break_expr("passed"),
            1,
        )],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", true)]),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(
        &def,
        &mut executor,
        Some(&item()),
        Some(77),
        ts,
        zero_clock,
        "factory-v",
    );
    assert!(result.ok);
    let span = result
        .spans
        .iter()
        .find(|span| span.kind == PIPELINE_LOOP_KIND)
        .expect("one loop span");
    assert_eq!(
        span.item.as_ref().map(std::string::ToString::to_string),
        Some("owner/repo#206".to_string())
    );
    assert_eq!(span.run, Some(77));
    assert_eq!(span.factory, "factory-v");
    assert_eq!(span.source, "spiral");
}

/// The iteration spans' ids differ per iteration (the store's
/// deduplication check reads them).
#[test]
fn iteration_ids_differ_per_iteration() {
    let def = definition(
        "d",
        vec![loop_step(
            "loop",
            vec![run_step("w", "probe")],
            break_file("no/arrives.txt"),
            3,
        )],
    );
    let mut executor = ScriptExecutor {
        runs: ScriptExecutor::script(&[("probe", true)]),
        ..ScriptExecutor::default()
    };
    let result = run_pipeline(&def, &mut executor, None, None, ts, zero_clock, "factory");
    let iterated: Vec<String> = result
        .spans
        .iter()
        .filter(|span| span.kind == PIPELINE_LOOP_KIND)
        .filter(|span| span.attrs.get("status").and_then(|v| v.as_str()) == Some("ran"))
        .map(|span| span.id.clone())
        .collect();
    assert_eq!(iterated.len(), 3, "one span per ran iteration");
    // Every span the run emitted — iteration and status both — holds
    // its own id, so the store deduplicates a replay of the same
    // iteration and never a distinct one.
    let all: std::collections::BTreeSet<_> =
        result.spans.iter().map(|span| span.id.clone()).collect();
    assert_eq!(all.len(), 4, "one id per (iteration, status)");
}

// ------------------------------------------------------------------- live

/// Handoff 11's fold: live loops read per (pipeline, item, run, loop),
/// in flight with elapsed-to-now, stopped with the recorded elapsed.
#[test]
fn live_loops_fold_reports_iteration_status_and_elapsed() {
    // An in-flight loop: two `ran` spans; the newest is iteration 1.
    let spans = demo_spans(&[
        ("2026-01-01T00:00:00Z", 0, "ran"),
        ("2026-01-01T00:16:39Z", 1, "ran"),
    ]);
    let now = epoch_of("2026-01-01T00:16:40Z");
    let live = live_loops(&spans, now);
    assert_eq!(live.len(), 1);
    let live: &LiveLoop = live.first().expect("one loop");
    assert_eq!(live.pipeline, "watch");
    assert_eq!(live.loop_name, "loop");
    assert_eq!(live.iteration, 1);
    assert_eq!(live.status, "ran");
    assert!(!live.done);
    assert!(
        (live.elapsed_s - 1000.0).abs() < 1.0,
        "the elapsed runs from the group's first span to now, got: {}",
        live.elapsed_s
    );

    // A stopped loop: the stopping span's status and recorded elapsed.
    let spans = demo_spans(&[
        ("2026-01-01T00:00:00Z", 0, "ran"),
        ("2026-01-01T00:00:05Z", 1, "broke_file"),
    ]);
    let live = live_loops(&spans, now);
    let live: &LiveLoop = live.first().expect("one loop");
    assert_eq!(live.status, "broke_file");
    assert!(live.done);
    assert!((live.elapsed_s - 0.05).abs() < 0.001, "recorded elapsed");
}

/// Handhold for the synthesised spans: one per `(ts, iteration,
/// status)` tuple, all one loop's.
fn demo_spans(ticks: &[(&str, u64, &str)]) -> Vec<Span> {
    ticks
        .iter()
        .map(|(ts, iteration, status)| {
            let mut attrs = Map::new();
            attrs.insert("pipeline".into(), json!("watch"));
            attrs.insert("loop".into(), json!("loop"));
            attrs.insert("iteration".into(), json!(iteration));
            attrs.insert("status".into(), json!(status));
            attrs.insert("break_when".into(), json!("file d.txt"));
            attrs.insert(
                "elapsed_s".into(),
                json!(f64::from(*iteration as u32) / 20.0),
            );
            let raw = format!("pipeline_loop:watch:loop:{iteration}");
            Span::new(
                span_id("spiral", &raw),
                (*ts).to_string(),
                None,
                None,
                Stage::Run,
                PIPELINE_LOOP_KIND,
                "spiral",
                "factory",
                attrs,
            )
        })
        .collect()
}

/// The fold reports the break condition, the item and the run the
/// loop's spans stamp.
#[test]
fn live_loops_carry_break_condition_item_and_run() {
    let mut attrs: Map<String, serde_json::Value> = Map::new();
    attrs.insert("pipeline".into(), json!("release-watch"));
    attrs.insert("loop".into(), json!("stability"));
    attrs.insert("iteration".into(), json!(4));
    attrs.insert("status".into(), json!("ran"));
    attrs.insert("break_when".into(), json!("timeout 300s"));
    let spans = vec![Span::new(
        span_id("spiral", "pipeline_loop:release-watch:stability:4"),
        "2026-01-01T00:00:00Z".to_string(),
        Some(item()),
        Some(12),
        Stage::Run,
        PIPELINE_LOOP_KIND,
        "spiral",
        "factory",
        attrs,
    )];
    let now = epoch_of("2026-01-01T00:00:30Z");
    let live = live_loops(&spans, now);
    let live: &LiveLoop = live.first().expect("one loop");
    assert_eq!(live.pipeline, "release-watch");
    assert_eq!(live.loop_name, "stability");
    assert_eq!(live.item.as_deref(), Some("owner/repo#206"));
    assert_eq!(live.run, Some(12));
    assert_eq!(live.iteration, 4);
    assert_eq!(live.break_when.as_deref(), Some("timeout 300s"));
    assert!(
        (live.elapsed_s - 30.0).abs() < 1.0,
        "elapsed ~30s: {}",
        live.elapsed_s
    );
    assert!(!live.done);
}

/// The fold ignores spans of other kinds.
#[test]
fn live_loops_ignore_foreign_kinds() {
    let mut attrs: Map<String, serde_json::Value> = Map::new();
    attrs.insert("pipeline".into(), json!("p"));
    attrs.insert("loop".into(), json!("l"));
    let spans = vec![Span::new(
        span_id("spiral", "pipeline_step:p:l"),
        "2026-01-01T00:00:00Z".to_string(),
        None,
        None,
        Stage::Run,
        PIPELINE_STEP_KIND,
        "spiral",
        "factory",
        attrs,
    )];
    assert!(live_loops(&spans, 0.0).is_empty());
}

// ------------------------------------------------------- break resolution

/// The resolved break condition matches the document kind.
#[test]
fn break_when_resolves_to_engine_conditions() {
    assert_eq!(
        break_file("out.txt").resolve("loop").ok(),
        Some(BreakCondition::File("out.txt".into()))
    );
    assert!(matches!(
        break_expr("passed").resolve("loop").ok(),
        Some(BreakCondition::Passed)
    ));
    assert!(matches!(
        break_expr("failed").resolve("loop").ok(),
        Some(BreakCondition::Failed)
    ));
    assert!(matches!(
        break_timeout(90).resolve("loop").ok(),
        Some(BreakCondition::Timeout(90))
    ));
    assert_eq!(
        break_expr("convergence").resolve("loop"),
        Err(
            "pipeline: loop loop: unknown break_when condition \"convergence\" (passed or failed)"
                .to_string()
        )
    );
}

/// The status spellings are the span words the fold reads.
#[test]
fn loop_status_spellings_are_the_span_words() {
    assert_eq!(
        LoopStatus::Broke {
            iteration: 2,
            status: "broke_file",
        }
        .as_str(),
        "broke_file"
    );
    assert_eq!(LoopStatus::Exhausted.as_str(), "exhausted");
    assert_eq!(
        LoopStatus::GateRejected {
            iteration: 0,
            name: "g".into(),
        }
        .as_str(),
        "gate_rejected"
    );
    assert_eq!(
        LoopStatus::Failed {
            message: "why".into(),
        }
        .as_str(),
        "failed"
    );
}

/// `ChildOutcome`'s shape.
#[test]
fn child_outcome_shape() {
    let outcome = ChildOutcome::passed();
    assert!(outcome.ran && outcome.pass);
    assert_eq!(outcome.message, None);
}
