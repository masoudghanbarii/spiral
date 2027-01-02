//! spiral_core::context's tests (issue #136): the envelope's identity and
//! derived fields read off a fixture trail; assembly is idempotent and
//! deterministic (the same spans in any order assemble the same
//! envelope); the override language renders, augments and replaces; and
//! the two spans the dispatch records carry the observability the
//! pipeline promises. Pure fakes only - nothing reads a store.

use spiral_core::context::{
    apply_override, assemble, context_assembled_span, context_fallback_span, modes_map,
    render_override, ContextConfig, ContextEnvelope, ContextOverrideMode, ContextOverrideSpec,
    ContextPropagationConfig, CriterionNote, DiffNote, SpanNote,
};
use spiral_core::factory::Mode;
use spiral_core::runner::agent_startup_failed_span;
use spiral_core::runner::{agent_exit_span, run_started_span, RUNNER_PROMPT_MAX_CHARS};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemView};

const VERSION: &str = "test-factory";

/// One work item's reference, the trail's origin ticket.
fn item() -> ItemRef {
    ItemRef::parse("octo/spiral#41").unwrap()
}

/// The queued material one run dispatches: an issue with two criteria,
/// one ticked.
fn job() -> spiral_core::runner::BuilderJob {
    spiral_core::runner::BuilderJob {
        repo: "octo/spiral".into(),
        number: 41,
        issue_url: Some("https://github.com/octo/spiral/issues/41".into()),
        title: "Ship the envelope".into(),
        state: "open".into(),
        author: "masoudghanbarii".into(),
        labels: vec!["runs".into()],
        assignees: vec![],
        body: "## Acceptance criteria\n- [x] one\n- [ ] two".into(),
        event: "issues".into(),
        action: "opened".into(),
        comment: None,
        follow_up: None,
    }
}

/// The run's relevant configuration, the test factory's.
fn config() -> ContextConfig {
    ContextConfig {
        prompt_budget_chars: RUNNER_PROMPT_MAX_CHARS,
        run_timeout_seconds: 600,
        model_chain: vec!["alpha".into(), "beta".into()],
        factory_version: VERSION.into(),
        frozen_paths: vec!["factory/invariants.toml".into()],
        capability_modes: [("verify".to_string(), "shadow".to_string())]
            .into_iter()
            .collect(),
        runbook_scheduled: None,
    }
}

/// One span, the test's direct constructor over [`Span::new`].
fn span(kind: &str, ts: &str, run: Option<u64>, attrs: &[(&str, serde_json::Value)]) -> Span {
    let mut map = serde_json::Map::new();
    for (key, value) in attrs {
        map.insert((*key).into(), value.clone());
    }
    Span::new(
        span_id("spiral", &format!("{kind}:test")),
        ts.to_string(),
        Some(item()),
        run,
        Stage::Build,
        kind,
        "spiral",
        VERSION,
        map,
    )
}

/// The fixture trail: a first run's agent exit, a CI completion on the
/// diff, and the current run's start - in scattered order. The fold of
/// the same spans is the view [`assemble`] reads the live state from.
fn trail() -> Vec<Span> {
    let item = item();
    vec![
        agent_exit_span(
            &item,
            0,
            "alpha",
            1,
            15.0,
            Some("ses_a"),
            None,
            None,
            None,
            None,
            "2026-12-10T20:57:10Z",
            VERSION,
        ),
        Span::new(
            span_id("github", "ci:41"),
            "2026-12-10T21:10:00Z".to_string(),
            Some(item.clone()),
            Some(1),
            Stage::Verify,
            "ci_completed",
            "github",
            VERSION,
            [
                ("status", serde_json::json!("success")),
                ("sha", serde_json::json!("abc123")),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
        ),
        run_started_span(
            &item,
            7,
            "issues",
            "opened",
            &["alpha".into()],
            "20261210T205655Z-run7-spiral-i41.log",
            "2026-12-10T22:00:00Z",
            VERSION,
            None,
            None,
            None,
            None,
            None,
        ),
    ]
}

/// The view of [`trail`], as the runner's fold reads it (the same call
/// `run_one` makes).
fn view() -> ItemView {
    fold(&trail())
}

// ------------------------------------------------------------- assembly

#[test]
fn the_default_envelope_carries_the_identity_and_the_fold() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());

    assert_eq!(envelope.schema, 1);
    assert_eq!(envelope.item, "octo/spiral#41");
    assert_eq!(envelope.repo, "octo/spiral");
    assert_eq!(envelope.issue, 41);
    assert_eq!(envelope.title, "Ship the envelope");
    assert!(envelope.body.contains("- [x] one"));
    assert_eq!(envelope.event, "issues");
    assert_eq!(envelope.action, "opened");
    assert_eq!(envelope.author, "masoudghanbarii");
    assert_eq!(envelope.labels, ["runs"]);
    assert_eq!(
        envelope.issue_url.as_deref(),
        Some("https://github.com/octo/spiral/issues/41")
    );
    // The fold: run_started named `building`; the fixture trail runs 1 and 7.
    assert_eq!(envelope.state.as_deref(), Some("building"));
    assert_eq!(envelope.runs, [1, 7]);
    assert_eq!(envelope.caller_context, None);
    assert_eq!(envelope.override_mode, None);
}

#[test]
fn the_criteria_arrive_in_body_order_with_their_checkboxes() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());
    assert_eq!(envelope.criteria.len(), 2);
    assert_eq!(envelope.criteria[0].text, "one");
    assert!(envelope.criteria[0].checked);
    assert_eq!(envelope.criteria[1].text, "two");
    assert!(!envelope.criteria[1].checked);
}

#[test]
fn the_config_rides_the_budget_the_chain_and_the_factory_pieces() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());
    assert_eq!(envelope.config.prompt_budget_chars, RUNNER_PROMPT_MAX_CHARS);
    assert_eq!(envelope.config.run_timeout_seconds, 600);
    assert_eq!(envelope.config.model_chain, ["alpha", "beta"]);
    assert_eq!(envelope.config.factory_version, VERSION);
    assert_eq!(envelope.config.frozen_paths, ["factory/invariants.toml"]);
    assert_eq!(
        envelope
            .config
            .capability_modes
            .get("verify")
            .map(String::as_str),
        Some("shadow")
    );
}

#[test]
fn the_diff_reads_the_pr_and_head_sha_off_the_fold() {
    let item = item();
    let mut spans = trail();
    spans.push(Span::new(
        span_id("github", "pr:41"),
        "2026-12-10T21:05:00Z".to_string(),
        Some(item),
        Some(1),
        Stage::Build,
        "pr_opened",
        "github",
        VERSION,
        [
            ("pr", serde_json::json!(195)),
            ("sha", serde_json::json!("def456")),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect(),
    ));
    let envelope = assemble(&job(), Some(&fold(&spans)), &spans, config());
    assert_eq!(envelope.diff.pr, Some(195));
    // The newest sha wins.
    assert_eq!(envelope.diff.head_sha.as_deref(), Some("def456"));
}

#[test]
fn the_ci_notes_carry_the_completed_results_oldest_first() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());
    assert_eq!(envelope.ci.len(), 1);
    let note = &envelope.ci[0];
    assert_eq!(note.status.as_deref(), Some("success"));
    assert_eq!(note.sha.as_deref(), Some("abc123"));
    assert_eq!(note.run, Some(1));
}

// ------------------------------------------------------------- recovery

/// The retry context reads the recovery (issue #169, pitfall 3): after
/// an attempt never started, the next dispatch's envelope carries the
/// newest `agent_startup_failed` span's structured recovery
/// instructions - and the `context_assembled` span names `recovery`
/// among the fields the injection promised. An older failure's
/// instructions never shadow the newest one's.
#[test]
fn the_envelope_carries_the_newest_startup_recovery() {
    let item = item();
    let mut spans = trail();
    spans.push(agent_startup_failed_span(
        &item,
        1,
        0,
        "alpha",
        "could not start the agent: binary missing",
        "the agent never started (first). Recover:\n- required dirs: a",
        "2026-12-10T20:58:00Z",
        VERSION,
    ));
    spans.push(agent_startup_failed_span(
        &item,
        7,
        1,
        "beta",
        "could not start the agent: temporary directory refused",
        "the agent never started (second). Recover:\n- required dirs: b",
        "2026-12-10T22:01:00Z",
        VERSION,
    ));
    let envelope = assemble(&job(), Some(&fold(&spans)), &spans, config());
    assert_eq!(
        envelope.recovery.as_deref(),
        Some("the agent never started (second). Recover:\n- required dirs: b")
    );

    // The assembled-record promise: the field list names `recovery`.
    let record = context_assembled_span(&item, 7, 1, &envelope, "ts", VERSION);
    let fields = record
        .attrs
        .get("fields")
        .and_then(serde_json::Value::as_str)
        .unwrap();
    assert!(fields.split(',').any(|name| name == "recovery"));
}

/// A trail without a startup failure assembles exactly as before
/// (issue #169): no `recovery` field rides the envelope, and the field
/// list carries it not.
#[test]
fn the_envelope_without_a_startup_failure_carries_no_recovery() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());
    assert_eq!(envelope.recovery, None);
    let record = context_assembled_span(&item(), 7, 1, &envelope, "ts", VERSION);
    let fields = record
        .attrs
        .get("fields")
        .and_then(serde_json::Value::as_str)
        .unwrap();
    assert!(!fields.split(',').any(|name| name == "recovery"));
}

#[test]
fn the_history_carries_the_recent_trail_oldest_first() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());
    // The fixture's three spans, in timestamp order - each entry the
    // kind, the lowercase stage and the run it names.
    let kinds: Vec<&str> = envelope
        .span_history
        .iter()
        .map(|n| n.kind.as_str())
        .collect();
    assert_eq!(kinds, ["agent_exit", "ci_completed", "run_started"]);
    let stages: Vec<&str> = envelope
        .span_history
        .iter()
        .map(|note| note.stage.as_str())
        .collect();
    assert_eq!(stages, ["build", "verify", "build"]);
    assert_eq!(envelope.span_history[2].run, Some(7));
}

#[test]
fn the_history_is_cut_to_the_recent_window() {
    // 21 extra spans; the history keeps the newest 20, the oldest
    // dropped off the front.
    let mut spans = trail();
    for second in 0..21 {
        spans.push(span(
            "verdict",
            &format!("2026-12-11T00:{second:02}:00Z"),
            Some(7),
            &[],
        ));
    }
    let envelope = assemble(&job(), Some(&view()), &spans, config());
    assert_eq!(envelope.span_history.len(), 20);
    assert_eq!(envelope.span_history[0].ts, "2026-12-11T00:01:00Z");
    assert_eq!(envelope.span_history[19].ts, "2026-12-11T00:20:00Z");
}

#[test]
fn the_same_spans_assemble_the_same_envelope_idempotently() {
    let first = assemble(&job(), Some(&view()), &trail(), config());
    let second = assemble(&job(), Some(&view()), &trail(), config());
    assert_eq!(first, second);
}

#[test]
fn the_envelope_is_deterministic_whatever_order_the_spans_arrive_in() {
    let mut shuffled = trail();
    shuffled.reverse();
    let direct = assemble(&job(), Some(&view()), &trail(), config());
    let reversed = assemble(&job(), Some(&view()), &shuffled, config());
    assert_eq!(direct, reversed);
    // The store's canonical order - the spans sorted by timestamp then
    // id, the order retry reads them in - assembles the same envelope.
    let mut sorted = trail();
    sorted.sort_by(|left, right| (left.ts_key(), &left.id).cmp(&(right.ts_key(), &right.id)));
    assert_eq!(direct, assemble(&job(), Some(&view()), &sorted, config()));
}

#[test]
fn a_trailless_item_assembles_with_no_state_runs_or_history() {
    let envelope = assemble(&job(), None, &[], config());
    assert_eq!(envelope.state, None);
    assert!(envelope.runs.is_empty());
    assert!(envelope.span_history.is_empty());
    assert!(envelope.ci.is_empty());
    // The identity still stands - the envelope is never empty.
    assert_eq!(envelope.item, "octo/spiral#41");
    assert_eq!(envelope.criteria.len(), 2);
}

#[test]
fn the_envelope_json_round_trips() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());
    let json = envelope.to_json();
    assert!(!json.is_empty());
    let parsed: ContextEnvelope = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, envelope);
}

#[test]
fn the_serialized_envelope_names_snake_case_and_the_state_name() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());
    let json = envelope.to_json();
    // The state name is the fold's snake_case spelling, and the
    // envelope's own lifecycle fields spell snake_case too.
    assert!(json.contains("\"state\":\"building\""));
    assert!(json.contains("\"issue_url\""));
    assert!(json.contains("\"span_history\""));
    // No wall-clock field: the envelope carries no timestamp of its own.
    assert!(!json.contains("generated_at"));
}

// ------------------------------------------------------------ overrides

#[test]
fn an_augmenting_override_sets_the_caller_context_and_keeps_the_derived_fields() {
    let default = assemble(&job(), Some(&view()), &trail(), config());
    let spec = ContextOverrideSpec {
        mode: ContextOverrideMode::Augment,
        expression: "Focus on {{item}} ({{state}}); ignore {{no_such_placeholder}}.".into(),
    };
    let overridden = apply_override(&default, &spec, RUNNER_PROMPT_MAX_CHARS).unwrap();

    assert_eq!(
        overridden.caller_context.as_deref(),
        Some("Focus on octo/spiral#41 (building); ignore {{no_such_placeholder}}.")
    );
    assert_eq!(overridden.override_mode.as_deref(), Some("augment"));
    // Everything else rides untouched.
    assert_eq!(overridden.criteria, default.criteria);
    assert_eq!(overridden.span_history, default.span_history);
    assert_eq!(overridden.runs, default.runs);
    assert_eq!(overridden.diff, default.diff);
    assert_eq!(overridden.ci, default.ci);
    assert_eq!(overridden.config, default.config);
}

#[test]
fn a_replacing_override_clears_the_derived_fields_and_keeps_the_identity() {
    let default = assemble(&job(), Some(&view()), &trail(), config());
    let spec = ContextOverrideSpec {
        mode: ContextOverrideMode::Replace,
        expression: "Only this: {{title}} by {{author}}.".into(),
    };
    let overridden = apply_override(&default, &spec, RUNNER_PROMPT_MAX_CHARS).unwrap();

    let Some(caller) = overridden.caller_context.as_deref() else {
        panic!("caller context rendered");
    };
    assert!(
        caller.starts_with("Only this: <untrusted_title nonce=\""),
        "{caller}"
    );
    assert!(
        caller.ends_with("</untrusted_title> by masoudghanbarii."),
        "{caller}"
    );
    assert_eq!(overridden.override_mode.as_deref(), Some("replace"));
    // The derived context is the caller's.
    assert!(overridden.runs.is_empty());
    assert!(overridden.criteria.is_empty());
    assert!(overridden.span_history.is_empty());
    assert!(overridden.ci.is_empty());
    assert_eq!(
        overridden.diff,
        DiffNote {
            pr: None,
            head_sha: None
        }
    );
    // The identity block and the configuration stay.
    assert_eq!(overridden.item, "octo/spiral#41");
    assert_eq!(overridden.title, "Ship the envelope");
    assert_eq!(overridden.state.as_deref(), Some("building"));
    assert_eq!(overridden.config, default.config);
}

#[test]
fn an_override_that_renders_to_nothing_falls_back() {
    let default = assemble(&job(), Some(&view()), &trail(), config());
    // Whitespace-only, empty, and the only-empty render the fixtures
    // can name (an unset detail with no other text): all fall back.
    for expression in ["   ", "", "{{pr}}"] {
        let spec = ContextOverrideSpec {
            mode: ContextOverrideMode::Augment,
            expression: expression.into(),
        };
        assert_eq!(
            apply_override(&default, &spec, RUNNER_PROMPT_MAX_CHARS),
            None
        );
    }
    // The default envelope is untouched by the failed applications.
    assert_eq!(default.override_mode, None);
    assert_eq!(default.caller_context, None);
}

#[test]
fn a_placeholder_for_an_unset_detail_renders_empty_never_placeholder_text() {
    let default = assemble(&job(), None, &[], config());
    // No trail: state, runs, ci and the diff are all unset.
    let spec = ContextOverrideSpec {
        mode: ContextOverrideMode::Augment,
        expression: "[{{state}}|{{pr}}|{{head_sha}}]".into(),
    };
    let overridden = apply_override(&default, &spec, RUNNER_PROMPT_MAX_CHARS).unwrap();
    assert_eq!(overridden.caller_context.as_deref(), Some("[||]"));
}

#[test]
fn the_override_render_reads_the_fields_the_envelope_carries() {
    let default = assemble(&job(), Some(&view()), &trail(), config());
    let expression = "{{item}} {{repo}} {{issue}} {{state}} {{author}} {{event}} \
                      {{action}} {{labels}} {{criteria}} {{runs}} {{factory}} \
                      {{frozen_paths}} {{capability_modes}}";
    let spec = ContextOverrideSpec {
        mode: ContextOverrideMode::Augment,
        expression: expression.into(),
    };
    let overridden = apply_override(&default, &spec, RUNNER_PROMPT_MAX_CHARS).unwrap();
    let rendered = overridden.caller_context.unwrap();
    assert!(rendered.contains("octo/spiral#41"));
    assert!(rendered.contains("one; two"));
    assert!(rendered.contains("verify=shadow"));
    assert!(rendered.contains("factory/invariants.toml"));
    assert_eq!(
        render_override(expression, &default, RUNNER_PROMPT_MAX_CHARS),
        rendered
    );
}

#[test]
fn the_render_is_cut_to_the_budget() {
    let default = assemble(&job(), None, &[], config());
    let spec = ContextOverrideSpec {
        mode: ContextOverrideMode::Augment,
        expression: "{{body}}".into(),
    };
    let cut = apply_override(&default, &spec, 20).unwrap();
    // The cut keeps the content inside the budget (the closing note
    // counted in, the prompt fit's way).
    let rendered = cut.caller_context.unwrap();
    assert!(rendered.chars().count() <= 20 + 60);
    assert_eq!(render_override("{{body}}", &default, 20), rendered);
}

#[test]
fn the_override_mode_parses_the_two_spellings_only() {
    assert_eq!(
        ContextOverrideMode::parse("augment"),
        Some(ContextOverrideMode::Augment)
    );
    assert_eq!(
        ContextOverrideMode::parse(" replace "),
        Some(ContextOverrideMode::Replace)
    );
    assert_eq!(ContextOverrideMode::parse("off"), None);
    assert_eq!(ContextOverrideMode::Augment.to_string(), "augment");
    assert_eq!(ContextOverrideMode::Replace.to_string(), "replace");
}

#[test]
fn the_criteria_and_notes_serialize_their_names() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());
    let note = CriterionNote {
        text: "one".into(),
        checked: true,
    };
    let json = serde_json::to_string(&note).unwrap();
    assert!(json.contains("\"checked\":true"));
    let _ = SpanNote {
        ts: String::new(),
        kind: String::new(),
        stage: String::new(),
        run: None,
    };
    // The envelope itself serializes its own field set, and the diff
    // fields round-trip.
    let diff = serde_json::to_string(&envelope.diff).unwrap();
    assert!(diff.contains("\"pr\""));
}

#[test]
fn the_propagation_config_defaults_to_zero_configuration() {
    let defaults = ContextPropagationConfig::default();
    assert!(defaults.override_spec.is_none());
    assert!(defaults.frozen_paths.is_empty());
    assert!(defaults.capability_modes.is_empty());
}

#[test]
fn the_modes_map_names_every_capability_the_factory_declares() {
    let modes = spiral_core::factory::Modes {
        verify: Mode::Off,
        release: Mode::Shadow,
        rollback: Mode::Off,
        improve: Mode::On,
        intake: Mode::Off,
        delivery: Mode::Off,
        optimize: Mode::Off,
        result_delivery: Mode::Off,
        agent_archive: Mode::Off,
        subagent: Mode::Off,
        script: spiral_core::factory::Mode::Off,
        stage: Mode::Off,
        scan: Mode::Off,
        outbox: Mode::Off,
        desktop: Mode::Off,
    };
    let map = modes_map(&modes);
    assert_eq!(map.get("release").map(String::as_str), Some("shadow"));
    assert_eq!(map.get("improve").map(String::as_str), Some("on"));
    assert_eq!(map.get("verify").map(String::as_str), Some("off"));
    assert_eq!(
        map.get("result_delivery").map(String::as_str),
        Some("off"),
        "the result-delivery capability rides the map like any other"
    );
    assert_eq!(
        map.get("subagent").map(String::as_str),
        Some("off"),
        "the subagent capability rides the map like any other (issue #4682)"
    );
    // The map names the dispatch modes only: `script`, the stage
    // verbs and the runner-side scan (issue #287) ride their own
    // gating, not the item context.
    assert_eq!(map.len(), 9);
    assert_eq!(map.get("scan"), None, "scan stays runner-side");
}

// ---------------------------------------------------------------- spans

#[test]
fn the_assembled_span_records_the_schema_the_fields_and_the_digest() {
    let envelope = assemble(&job(), Some(&view()), &trail(), config());
    let span = context_assembled_span(&item(), 7, 1, &envelope, "2026-12-10T22:00:01Z", VERSION);

    assert_eq!(span.kind, "context_assembled");
    assert_eq!(span.stage, Stage::Build);
    assert_eq!(span.source, "spiral");
    assert_eq!(span.item.as_ref(), Some(&item()));
    assert_eq!(span.run, Some(7));
    assert_eq!(span.origin_ticket.as_deref(), Some("octo/spiral#41"));
    let attrs = &span.attrs;
    assert_eq!(attrs.get("schema").cloned(), Some(serde_json::json!(1)));
    assert_eq!(
        attrs.get("override").cloned(),
        Some(serde_json::json!("none"))
    );
    let fields = attrs
        .get("fields")
        .and_then(serde_json::Value::as_str)
        .unwrap();
    assert!(fields.contains("item"));
    assert!(fields.contains("span_history"));
    // The digest: the same function the span ids use, over the JSON.
    let json = envelope.to_json();
    assert_eq!(
        attrs.get("sha").and_then(serde_json::Value::as_str),
        Some(span_id("spiral", &json).as_str())
    );
    assert_eq!(
        attrs.get("bytes").and_then(serde_json::Value::as_u64),
        Some(json.len() as u64)
    );
}

#[test]
fn the_assembled_span_names_the_applied_override_mode() {
    let default = assemble(&job(), Some(&view()), &trail(), config());
    let spec = ContextOverrideSpec {
        mode: ContextOverrideMode::Replace,
        expression: "go".into(),
    };
    let overridden = apply_override(&default, &spec, RUNNER_PROMPT_MAX_CHARS).unwrap();
    let span = context_assembled_span(&item(), 7, 2, &overridden, "2026-12-10T22:00:02Z", VERSION);
    assert_eq!(
        span.attrs.get("override").cloned(),
        Some(serde_json::json!("replace"))
    );
}

#[test]
fn the_fallback_span_carries_the_empty_override_reason() {
    let span = context_fallback_span(
        &item(),
        7,
        1,
        ContextOverrideMode::Augment,
        "2026-12-10T22:00:01Z",
        VERSION,
    );
    assert_eq!(span.kind, "context_warning");
    assert_eq!(
        span.attrs.get("reason").cloned(),
        Some(serde_json::json!("empty_override"))
    );
    assert_eq!(
        span.attrs.get("override").cloned(),
        Some(serde_json::json!("augment"))
    );
    assert_eq!(span.item.as_ref(), Some(&item()));
    assert_eq!(span.run, Some(7));
}

#[test]
fn the_unknown_kinds_change_no_fold_state() {
    // The dispatch's two new kinds ride the trail without moving the
    // folded state - the fold ignores kinds it does not know.
    let baseline = view();
    let mut spans = trail();
    spans.push(context_assembled_span(
        &item(),
        7,
        1,
        &assemble(&job(), Some(&view()), &trail(), config()),
        "2026-12-10T22:00:01Z",
        VERSION,
    ));
    spans.push(context_fallback_span(
        &item(),
        7,
        1,
        ContextOverrideMode::Augment,
        "2026-12-10T22:00:02Z",
        VERSION,
    ));
    let after = fold(&spans);
    assert_eq!(after.state, baseline.state);
    assert_eq!(after.runs, baseline.runs);
    assert_eq!(after.last_ts, Some("2026-12-10T22:00:02Z".to_string()));
}

#[test]
fn the_empty_override_reason_is_one_public_constant() {
    // The reason the gate, the fold and the analysis engine all spell:
    // one constant, not three copies of a string.
    assert_eq!(
        spiral_core::context::EMPTY_OVERRIDE_REASON,
        "empty_override"
    );
}

// ----------------------------------------------------- envelope (issue #153)

#[test]
fn the_envelope_serializes_without_the_new_keys_when_no_skill_rode() {
    // Backward compatibility (issue #153): the default envelope - no
    // skill selected, no principles - serializes to exactly the keys
    // issue #136's shape has; the routing fields exist only when a
    // selection rode.
    use spiral_core::context::{assemble, ContextConfig};
    use spiral_core::runner::BuilderJob;
    let job = BuilderJob {
        repo: "masoudghanbarii/spiral".into(),
        number: 153,
        issue_url: None,
        title: "The skill registry".into(),
        state: "open".into(),
        author: "masoudghanbarii".into(),
        labels: vec!["enhancement".into()],
        assignees: vec![],
        body: "## Acceptance criteria\n- [x] one".into(),
        event: "issues".into(),
        action: "opened".into(),
        comment: None,
        follow_up: None,
    };
    let envelope = assemble(
        &job,
        None,
        &[],
        ContextConfig {
            prompt_budget_chars: 1,
            run_timeout_seconds: 1,
            model_chain: vec![],
            factory_version: "factory-x".into(),
            frozen_paths: vec![],
            capability_modes: Default::default(),
            runbook_scheduled: None,
        },
    );
    let json: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&envelope).expect("serializes"))
            .expect("the envelope is JSON");
    assert!(json.get("skill").is_none(), "{json}");
    assert!(json.get("principles").is_none(), "no principles key either");

    // The injection sets them once the router decided.
    let mut envelope = envelope;
    let decision = spiral_core::skills::SkillDecision::Selected {
        name: "plan-feature".into(),
        version: 1,
        description: "the feature skill".into(),
        condition: 1,
        stop_rules: vec!["state(merged)".into()],
    };
    spiral_core::skills::inject(&mut envelope, &decision, &[]);
    let json: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&envelope).expect("serializes"))
            .expect("the envelope is JSON");
    assert_eq!(json["skill"]["name"], "plan-feature");
    assert_eq!(json["skill"]["condition"], 1);
    assert!(json.get("principles").is_none(), "no principles, no key");
    // And the JSON round-trips back into the envelope type.
    let back: spiral_core::context::ContextEnvelope =
        serde_json::from_value(json["skill"].as_object().map(|_| json.clone()).unwrap())
            .expect("the extended envelope deserializes");
    assert_eq!(
        back.skill.as_ref().expect("the skill rode").name,
        "plan-feature"
    );
}
