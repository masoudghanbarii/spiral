//! spiral_core::skills — the skill and principle definitions with the
//! selection router (issue #153). The regression tests the issue hands
//! over, on the committed registry files and on hand-built registries:
//!
//!   - the conflation guard: no principle file carries procedural steps
//!     (the verbs "run", "create", "deploy" and friends) and no skill
//!     file carries a principle statement — either fails the test;
//!   - the schema rejects a skill with empty selection criteria and a
//!     skill with empty stop rules (and every other missing field);
//!   - the unbounded self-improvement gate: a work item with no
//!     qualifying improvement halts at the stop rule, without changes;
//!   - the version stamp: a selection span records the version active
//!     at selection time, and a later redefinition rewrote it not.

use spiral_core::context::ContextEnvelope;
use spiral_core::skills::{
    inject, registry_errors, select_skill, skill_decision_span, Principle, SkillCondition,
    SkillDefinition, SkillInput, SKILL_DECISION_KIND,
};
use spiral_core::span::{parse_line, to_line, ItemRef, Stage};
use std::path::PathBuf;

/// The committed checkout: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// Every file under `dir`, `(name, text)` in name order.
fn files_under(dir: &str) -> Vec<(String, String)> {
    let path = repo_root().join(dir);
    let mut names = std::fs::read_dir(&path)
        .unwrap_or_else(|e| panic!("{dir} reads: {e}"))
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(String::from))
        .filter(|name| name.ends_with(".toml"))
        .collect::<Vec<_>>();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let text = std::fs::read_to_string(path.join(&name))
                .unwrap_or_else(|e| panic!("{dir}/{name} reads: {e}"));
            (name, text)
        })
        .collect()
}

/// The registered skills, loaded from the committed files; each test
/// that needs them parses its own (the file side lives in
/// `spiral_store`, this crate stays pure).
fn committed() -> Vec<SkillDefinition> {
    files_under("factory/skills")
        .iter()
        .map(|(name, text)| SkillDefinition::parse(text).unwrap_or_else(|e| panic!("{name}: {e}")))
        .collect()
}

/// The principles, loaded the same way.
fn committed_principles() -> Vec<Principle> {
    files_under("factory/principles")
        .iter()
        .map(|(name, text)| Principle::parse(text).unwrap_or_else(|e| panic!("{name}: {e}")))
        .collect()
}

/// One default envelope (issue #136's assembly): the injection tests
/// start from the assembled default, never a hand-built shell.
fn envelope_for() -> ContextEnvelope {
    use spiral_core::context::{assemble, ContextConfig};
    use spiral_core::runner::BuilderJob;
    let job = BuilderJob {
        repo: "masoudghanbarii/spiral".into(),
        number: 153,
        issue_url: None,
        title: "Skills and principles".into(),
        state: "open".into(),
        author: "masoudghanbarii".into(),
        labels: vec![],
        assignees: vec![],
        body: String::new(),
        event: "issues".into(),
        action: "opened".into(),
        comment: None,
        follow_up: None,
    };
    assemble(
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
    )
}

/// The item reference the span tests build with.
fn item() -> ItemRef {
    "masoudghanbarii/spiral#153"
        .parse()
        .expect("owner/repo#issue")
}

// ------------------------------------------------- registry composition

#[test]
fn the_committed_registries_are_three_skills_and_three_principles() {
    let skills = committed();
    assert!(
        skills.len() >= 3,
        "the issue ships plan-feature, code-review and self-improvement"
    );
    let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
    assert!(names.contains(&"plan-feature"));
    assert!(names.contains(&"code-review"));
    assert!(names.contains(&"self-improvement"));
    assert!(
        committed_principles().len() >= 3,
        "at least three standalone principles"
    );
    assert_eq!(
        registry_errors(&skills, &committed_principles()),
        Vec::<String>::new(),
        "no duplicate skill names, no duplicate principle ids"
    );
}

#[test]
fn every_committed_skill_carries_all_four_required_fields() {
    for skill in committed() {
        assert!(!skill.description.trim().is_empty(), "{}", skill.name);
        assert!(!skill.selection.is_empty(), "{}", skill.name);
        assert!(!skill.stop_rules.is_empty(), "{}", skill.name);
        assert!(skill.version >= 1, "{}", skill.name);
        assert!(
            !skill.description.contains("\n\n"),
            "a description stays one paragraph: {}",
            skill.name
        );
    }
}

// ------------------------------------ regression: principle-skill conflation

#[test]
fn no_principle_carries_procedural_steps() {
    // The verbs a procedure names. A principle is a declarative
    // statement; if it starts instructing, it conflated and this test
    // fails (issue #153, pitfall 1).
    let procedural = [
        "run",
        "runs",
        "running",
        "create",
        "creates",
        "creating",
        "deploy",
        "deploys",
        "deploying",
        "write",
        "writes",
        "write",
        "delete",
        "deletes",
        "install",
        "installs",
        "implement",
        "implements",
        "execute",
        "executes",
        "spawn",
        "spawns",
        "push",
        "pushes",
        "merge",
        "merges",
        "commit",
        "commits",
        "publish",
        "publishes",
        "restart",
        "restarts",
        "rebase",
        "rebases",
    ];
    for (name, text) in files_under("factory/principles") {
        let principle = Principle::parse(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
        for word in principle.statement.split_whitespace() {
            let lowered = word
                .to_lowercase()
                .trim_end_matches(|c: char| !c.is_ascii_alphanumeric())
                .to_string();
            assert!(
                !procedural.contains(&lowered.as_str()),
                "{name}: the statement carries the procedural verb {lowered:?} — \
                 principles are declarative, not procedures (issue #153, pitfall 1): {}",
                principle.statement
            );
        }
        assert!(
            !text.contains("[[selection]]") && !text.contains("[[stop_rules]]"),
            "{name}: a principle carrying skill machinery conflated (pitfall 1)"
        );
    }
    assert!(!files_under("factory/principles").is_empty());
}

#[test]
fn no_skill_carries_principle_statements() {
    for (name, text) in files_under("factory/skills") {
        let skill = SkillDefinition::parse(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            !text.contains("statement"),
            "{name}: a skill carrying a principle statement conflated \
             (issue #153, pitfall 1) — the strict schema would reject the \
             key, the file must not ship one"
        );
        // The skill side of the conflation guard: a skill with neither
        // selection criteria nor stop rules is not a skill.
        assert!(
            !skill.selection.is_empty(),
            "{name}: selection criteria required"
        );
        assert!(!skill.stop_rules.is_empty(), "{name}: stop rules required");
        // And the schema really would reject the conflation both ways:
        let conflated = format!(
            "{}\nstatement = \"a declarative statement\"\n",
            text.trim_end()
        );
        assert!(
            SkillDefinition::parse(&conflated).is_err(),
            "{name}: the schema rejects a statement in a skill file"
        );
    }
    assert!(!files_under("factory/skills").is_empty());
}

// ------------------------------------------ regression: missing selection

#[test]
fn a_skill_with_empty_selection_criteria_is_rejected() {
    let text = r#"
schema = 1
name = "unroutable"
version = 1
priority = 50
description = "Matches everything and therefore nothing."
selection = []
[[stop_rules]]
runs_reached = 1
"#;
    let error = SkillDefinition::parse(text).expect_err("empty selection rejected");
    assert!(
        error.contains("selection criteria are empty"),
        "the error names the pitfall: {error}"
    );
    // And a file missing the key entirely rejects the same way.
    let text = r#"
schema = 1
name = "unroutable"
version = 1
priority = 50
description = "No selection key at all."
[[stop_rules]]
runs_reached = 1
"#;
    let error = SkillDefinition::parse(text).expect_err("missing selection rejected");
    assert!(
        error.contains("selection criteria are empty"),
        "the error names the pitfall: {error}"
    );
}

// ----------------------------------------------- regression: missing stops

#[test]
fn a_skill_with_empty_stop_rules_is_rejected() {
    let text = r#"
schema = 1
name = "churning"
version = 1
priority = 50
description = "Never knows when to stop."
stop_rules = []
[[selection]]
label = "anything"
"#;
    let error = SkillDefinition::parse(text).expect_err("empty stop rules rejected");
    assert!(
        error.contains("stop rules are empty"),
        "the error names the pitfall: {error}"
    );
    // A stop-rule entry naming no condition rejects too — a rule that
    // never fires is no stop rule.
    let text = r#"
schema = 1
name = "hollow"
version = 1
priority = 50
description = "A rule that never fires."
[[selection]]
label = "anything"
[[stop_rules]]
"#;
    let error = SkillDefinition::parse(text).expect_err("a term-less stop rule rejected");
    assert!(
        error.contains("stop rule 0") && error.contains("names no condition"),
        "the error names the pitfall: {error}"
    );
}

// ------------------------------------- regression: unbounded self-improvement

#[test]
fn self_improvement_halts_when_no_qualifying_improvement_exists() {
    // The committed self-improvement file, routed for an item that
    // talks about improvement but carries no acceptance criteria — no
    // concrete, verifiable improvement criterion, no qualifying work.
    let text = files_under("factory/skills")
        .into_iter()
        .find(|(name, _)| name == "self-improvement.toml")
        .expect("self-improvement ships")
        .1;
    let skill = SkillDefinition::parse(&text).expect("the committed file parses");

    let labels = vec!["factory-improvement".to_string()];
    let input = SkillInput {
        state: Some("queued"),
        labels: &labels,
        title: "Improve the factory",
        action: "opened",
        criteria: 0,
        runs: 0,
    };
    let decision = select_skill(std::slice::from_ref(&skill), &input);
    match &decision {
        spiral_core::skills::SkillDecision::Halted { name, rule, .. } => {
            assert_eq!(name.as_str(), "self-improvement");
            assert_eq!(rule, "no_criteria");
        }
        other => panic!("the stop rule fired not: {other:?}"),
    }

    // The halt injects nothing: the agent stops without producing
    // changes, the envelope carries no skill.
    let mut envelope = envelope_for();
    inject(&mut envelope, &decision, &committed_principles());
    assert!(
        envelope.skill.is_none(),
        "a halted skill never rides the agent's context"
    );
    assert!(
        !envelope.principles.is_empty(),
        "the principles still inject as context"
    );

    // The decision span says so: the outcome is `halted`, the rule
    // named `no_criteria`.
    let span = skill_decision_span(
        &item(),
        3,
        1,
        &decision,
        "2026-12-14T00:00:00Z",
        "factory-x",
    );
    assert_eq!(
        span.attrs.get("outcome").and_then(|o| o.as_str()),
        Some("halted")
    );
    assert_eq!(
        span.attrs.get("rule").and_then(|o| o.as_str()),
        Some("no_criteria")
    );

    // And when a concrete criterion exists, the skill applies: the
    // same registry selects.
    let input = SkillInput {
        state: Some("queued"),
        labels: &labels,
        title: "Improve the factory",
        action: "opened",
        criteria: 2,
        runs: 0,
    };
    let decision = select_skill(std::slice::from_ref(&skill), &input);
    assert_eq!(
        decision.outcome(),
        "selected",
        "a qualifying improvement proceeds"
    );
}

#[test]
fn self_improvement_never_outranks_feature_work_and_stops_after_its_run() {
    let skills = committed();
    // Same item, richer labels: plan-feature's priority (10) is below
    // self-improvement's (90), so feature labels win the routing —
    // an improvement label on a feature item does not displace the
    // feature skill.
    let labels = vec!["enhancement".to_string(), "improvement".to_string()];
    let input = SkillInput {
        state: Some("queued"),
        labels: &labels,
        title: "Add retries",
        action: "opened",
        criteria: 1,
        runs: 1,
    };
    let decision = select_skill(&skills, &input);
    assert_eq!(decision.skill_name(), "plan-feature");
    // One run in: plan-feature's run ceiling (3) has not been reached.
    assert_eq!(decision.outcome(), "selected");

    // The self-improvement skill alone stops after its first run: its
    // `runs_reached = 1` ceiling.
    let improvement = skills
        .iter()
        .find(|skill| skill.name == "self-improvement")
        .expect("self-improvement ships");
    let labels = vec!["improvement".to_string()];
    let input = SkillInput {
        state: Some("building"),
        labels: &labels,
        title: "Improve the factory",
        action: "opened",
        criteria: 2,
        runs: 1,
    };
    let decision = select_skill(std::slice::from_ref(improvement), &input);
    match decision {
        spiral_core::skills::SkillDecision::Halted { rule, .. } => {
            assert_eq!(rule, "runs_reached(1)");
        }
        other => panic!("the run ceiling fired not: {other:?}"),
    }
}

// -------------------------------------------------- the router's routing

#[test]
fn the_router_routes_sample_work_items() {
    let skills = committed();
    // A feature request routes to plan-feature.
    let labels = vec!["enhancement".to_string(), "P2-normal".to_string()];
    let decision = select_skill(
        &skills,
        &SkillInput {
            state: Some("queued"),
            labels: &labels,
            title: "Add retries to the runner",
            action: "opened",
            criteria: 4,
            runs: 0,
        },
    );
    assert_eq!(decision.skill_name(), "plan-feature");
    assert_eq!(decision.outcome(), "selected");

    // An item under the review-pending gate routes to code-review.
    let labels = Vec::new();
    let decision = select_skill(
        &skills,
        &SkillInput {
            state: Some("review_pending"),
            labels: &labels,
            title: "The retries pull request",
            action: "synchronize",
            criteria: 4,
            runs: 2,
        },
    );
    assert_eq!(decision.skill_name(), "code-review");

    // A plain bug report matches no skill: the router returns none,
    // and the span says the registry routed nothing.
    let labels = vec!["bug".to_string()];
    let decision = select_skill(
        &skills,
        &SkillInput {
            state: Some("queued"),
            labels: &labels,
            title: "The ingest drops spans",
            action: "opened",
            criteria: 1,
            runs: 0,
        },
    );
    assert_eq!(decision.outcome(), "none");
    assert!(decision.version().is_none());
}

#[test]
fn an_ambiguous_same_priority_match_is_rejected_never_guessed() {
    let skills = vec![
        SkillDefinition {
            schema: spiral_core::skills::SKILL_SCHEMA,
            name: "twin-a".into(),
            version: 1,
            priority: 10,
            description: "the first twin".into(),
            selection: vec![SkillCondition {
                state: Some("queued".into()),
                ..Default::default()
            }],
            stop_rules: vec![spiral_core::skills::StopRule {
                runs_reached: Some(5),
                ..Default::default()
            }],
        },
        SkillDefinition {
            schema: spiral_core::skills::SKILL_SCHEMA,
            name: "twin-b".into(),
            version: 1,
            priority: 10,
            description: "the second twin".into(),
            selection: vec![SkillCondition {
                label: Some("anything-these-tests-name".into()),
                ..Default::default()
            }],
            stop_rules: vec![spiral_core::skills::StopRule {
                runs_reached: Some(5),
                ..Default::default()
            }],
        },
    ];
    let labels = vec!["anything-these-tests-name".to_string()];
    let decision = select_skill(
        &skills,
        &SkillInput {
            state: Some("queued"),
            labels: &labels,
            title: "Both twins' conditions hold",
            action: "opened",
            criteria: 1,
            runs: 0,
        },
    );
    assert_eq!(decision.outcome(), "none");
    assert_eq!(
        spiral_core::skills::SkillDecision::None {
            reason: Some("ambiguous".into())
        },
        decision,
        "the router rejects, never guesses"
    );

    // The same registry, presented again, rejects again — the ambiguity
    // is in the registry's priorities, not in the input.
    let again = select_skill(
        &skills,
        &SkillInput {
            state: Some("queued"),
            labels: &labels,
            title: "Both twins' conditions hold",
            action: "opened",
            criteria: 1,
            runs: 0,
        },
    );
    assert_eq!(again, decision);
}

// ------------------------------------------------------ schema validators

#[test]
fn the_schema_rejects_definitions_missing_required_fields() {
    // No description.
    let text = r#"
schema = 1
name = "bare"
version = 1
priority = 1
[[selection]]
label = "anything"
[[stop_rules]]
runs_reached = 1
"#;
    let error = SkillDefinition::parse(text).expect_err("missing description rejected");
    assert!(error.contains("description"), "{error}");
    // Wrong schema version.
    let text = r#"
schema = 999
name = "from-the-future"
version = 1
priority = 1
description = "Read by mistake."
[[selection]]
label = "anything"
[[stop_rules]]
runs_reached = 1
"#;
    let error = SkillDefinition::parse(text).expect_err("wrong schema rejected");
    assert!(error.contains("schema"), "{error}");
    // Unknown keys (the conflation side of the strict schema).
    let text = r#"
schema = 1
name = "cargo-cult"
version = 1
priority = 1
description = "Carries keys nothing reads."
mystery = true
[[selection]]
label = "anything"
[[stop_rules]]
runs_reached = 1
"#;
    let error = SkillDefinition::parse(text).expect_err("unknown keys rejected");
    assert!(
        error.contains("unknown field"),
        "the toml error names the field: {error}"
    );
    // Missing name, bad slug.
    let text = r#"
schema = 1
version = 1
priority = 1
description = "No name anywhere."
[[selection]]
label = "anything"
[[stop_rules]]
runs_reached = 1
"#;
    let error = SkillDefinition::parse(text).expect_err("missing name rejected");
    assert!(error.contains("name"), "{error}");
    let text = r#"
schema = 1
name = "Not A Slug"
version = 1
priority = 1
description = "An unparseable name."
[[selection]]
label = "anything"
[[stop_rules]]
runs_reached = 1
"#;
    assert!(SkillDefinition::parse(text).is_err(), "bad slug rejected");
    // And the principle side: missing statement, unknown keys, oversize.
    let text = r#"
schema = 1
id = "p-999"
version = 1
"#;
    let error = Principle::parse(text).expect_err("missing statement rejected");
    assert!(error.contains("statement"), "{error}");
    let oversize = format!(
        r#"
schema = 1
id = "p-999"
version = 1
statement = "{}"
"#,
        "a".repeat(spiral_core::skills::PRINCIPLE_MAX_CHARS + 1)
    );
    let error = Principle::parse(&oversize).expect_err("an oversized statement rejected");
    assert!(error.contains("paragraph"), "{error}");
}

#[test]
fn a_term_less_selection_condition_is_rejected() {
    let text = r#"
schema = 1
name = "matches-everything"
version = 1
priority = 1
description = "Its condition names no term."
[[selection]]
[[stop_rules]]
runs_reached = 1
"#;
    let error = SkillDefinition::parse(text).expect_err("a term-less condition rejected");
    assert!(
        error.contains("selection 0") && error.contains("names no term"),
        "{error}"
    );
    // An empty term is the same rejection.
    let text = r#"
schema = 1
name = "matches-nothing"
version = 1
priority = 1
description = "Its condition names an empty label."
[[selection]]
label = ""
[[stop_rules]]
runs_reached = 1
"#;
    let error = SkillDefinition::parse(text).expect_err("an empty term rejected");
    assert!(error.contains("empty label term"), "{error}");
}

// ------------------------------------------------------- version stamping

#[test]
fn a_selection_span_records_the_version_active_at_selection_time() {
    // Regression (issue #153, pitfall 5): the span records which
    // version was active when a skill was selected, so a later
    // redefinition of the definition file rewrites it not.
    let v1 = r#"
schema = 1
name = "stamped"
version = 1
priority = 10
description = "The skill as first defined."
[[selection]]
label = "stamped-work"
[[stop_rules]]
runs_reached = 10
"#;
    let skill = SkillDefinition::parse(v1).expect("v1 parses");
    let labels = vec!["stamped-work".to_string()];
    let decision = select_skill(
        std::slice::from_ref(&skill),
        &SkillInput {
            state: Some("queued"),
            labels: &labels,
            title: "The stamped work item",
            action: "opened",
            criteria: 1,
            runs: 0,
        },
    );
    // The span, serialized exactly as the trace store persists it.
    let line = to_line(&skill_decision_span(
        &item(),
        9,
        1,
        &decision,
        "2026-12-14T00:00:00Z",
        "factory-v1",
    ));
    // Now the definition changes under the span's feet: version 2.
    let v2 = v1.replace("version = 1", "version = 2");
    let redefined = SkillDefinition::parse(&v2).expect("v2 parses");
    assert_eq!(redefined.version, 2);
    // The persisted span still reads the old version — the decision
    // is immutable history, the redefinition changed nothing about it.
    let persisted = parse_line(&line).expect("the span round-trips");
    assert_eq!(persisted.kind, SKILL_DECISION_KIND);
    assert_eq!(
        persisted.attrs.get("skill").and_then(|s| s.as_str()),
        Some("stamped")
    );
    assert_eq!(
        persisted.attrs.get("version").and_then(|v| v.as_u64()),
        Some(1)
    );
    assert_eq!(persisted.stage, Stage::Build);
    assert_eq!(persisted.source, "spiral");
    assert_eq!(
        persisted.attrs.get("outcome").and_then(|o| o.as_str()),
        Some("selected")
    );
}

#[test]
fn the_registry_error_checks_catch_duplicates() {
    let skill = SkillDefinition {
        schema: spiral_core::skills::SKILL_SCHEMA,
        name: "twice".into(),
        version: 1,
        priority: 1,
        description: "the same name twice".into(),
        selection: vec![SkillCondition {
            state: Some("queued".into()),
            ..Default::default()
        }],
        stop_rules: vec![spiral_core::skills::StopRule {
            runs_reached: Some(1),
            ..Default::default()
        }],
    };
    let errors = registry_errors(std::slice::from_ref(&skill), &[]);
    assert!(errors.is_empty(), "one skill is no duplicate: {errors:?}");
    let errors = registry_errors(&[skill.clone(), skill], &[]);
    assert_eq!(errors, vec![r#"duplicate skill name "twice""#]);
    let principle = Principle {
        schema: spiral_core::skills::PRINCIPLE_SCHEMA,
        id: "p-001".into(),
        version: 1,
        statement: "a statement".into(),
    };
    let errors = registry_errors(&[], std::slice::from_ref(&principle));
    assert!(errors.is_empty(), "one principle is no duplicate");
    let errors = registry_errors(&[], &[principle.clone(), principle]);
    assert_eq!(errors, vec![r#"duplicate principle id "p-001""#]);
}

// ------------------------------------------------------------- injection

#[test]
fn the_inject_rides_the_selection_and_the_principles() {
    let skills = committed();
    let principles = committed_principles();
    let labels = vec!["enhancement".to_string()];
    let decision = select_skill(
        &skills,
        &SkillInput {
            state: Some("queued"),
            labels: &labels,
            title: "Add retries",
            action: "opened",
            criteria: 1,
            runs: 0,
        },
    );
    let mut envelope = envelope_for();
    inject(&mut envelope, &decision, &principles);
    let skill = envelope.skill.as_ref().expect("the selection rides");
    assert_eq!(skill.name, "plan-feature");
    assert_eq!(skill.version, 1);
    assert_eq!(skill.condition, 0, "the matched condition's index");
    assert!(!skill.stop_rules.is_empty());
    assert_eq!(envelope.principles.len(), principles.len());
    assert_eq!(envelope.principles[0].id, principles[0].id);
    assert_eq!(envelope.principles[0].statement, principles[0].statement);

    // The no-match decision: principles ride, the skill does not.
    let empty = SkillInput {
        state: None,
        labels: &[],
        title: "",
        action: "",
        criteria: 0,
        runs: 0,
    };
    let decision = select_skill(&skills, &empty);
    let mut envelope = envelope_for();
    inject(&mut envelope, &decision, &principles);
    assert!(envelope.skill.is_none());
    assert_eq!(envelope.principles.len(), principles.len());

    // No principles loaded: the injection leaves the envelope's
    // principle list empty (and the envelope serializes without it).
    let mut envelope = envelope_for();
    inject(&mut envelope, &decision, &[]);
    assert!(envelope.principles.is_empty());
    assert!(
        !serde_json::to_string(&envelope)
            .expect("serialises")
            .contains("\"principles\""),
        "an empty registry serialises to no principles key"
    );
}
