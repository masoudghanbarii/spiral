//! The code-quality budget tests (spiral #116): the pure half — the
//! `[quality_budget]` section codec, the enforcement comparison, the
//! lowered-never-raised ratchet, the drift proposals and the raise span.
//! The measurement and the command surface are the edge's
//! (`spiral-cli/tests/quality_contract.rs`).

use spiral_core::factory::{validate, Factory, Invariants};
use spiral_core::quality::{
    check, quality_budget_errors, quality_budget_raised_span, ratchet, refresh_proposals,
    Measurement, QualityBudget, QualityMetric, RatchetAction,
};
use spiral_core::span::{parse_line, to_line, Stage};

// ---------------------------------------------------------------- helpers

/// One budget metric with no `since`.
fn metric(name: &str, limit: u64) -> QualityMetric {
    QualityMetric {
        name: name.to_string(),
        limit,
        since: None,
    }
}

/// One measurement.
fn measured(name: &str, value: u64) -> Measurement {
    Measurement {
        name: name.to_string(),
        value,
    }
}

fn budget(metrics: &[QualityMetric]) -> QualityBudget {
    QualityBudget {
        scope: None,
        metrics: metrics.to_vec(),
    }
}

/// The factory/invariants pair as minimal two-table TOML, with the extra
/// factory TOML text appended before the `[[target]]`.
fn factory_text(with_budget: &str) -> String {
    format!(
        "schema = 1\ntrusted_authors = [\"masoudghanbarii\"]\n[modes]\nverify = \"on\"\nrelease = \
         \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n[promotion]\n\
         after = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\
         \nchain = [\"test/model\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n\
         [improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = [\"x\"]\n{with_budget}\
         [[target]]\nrepo = \"octo/sp\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n"
    )
}

fn invariants_text() -> String {
    "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\n\
     improve_max_open = 5\n[frozen]\npaths = [\"x\"]\n"
        .to_string()
}

fn validated_pair(with_budget: &str) -> Result<(), Vec<String>> {
    let factory = Factory::parse(&factory_text(with_budget)).expect("the factory.toml parses");
    let invariants = Invariants::parse(&invariants_text()).expect("the invariants.toml parses");
    validate(&factory, &invariants)
}

// ------------------------------------------------------------------ codec

#[test]
fn the_quality_budget_section_round_trips_deterministically() {
    let text = "[quality_budget]\nscope = \"rust/crates\"\n\n[[quality_budget.metrics]]\nname = \
                \"lint_suppressions\"\nlimit = 3\n\n[[quality_budget.metrics]]\nname = \
                \"panicking_calls\"\nlimit = 40\nsince = \"2026-12-12T10:00:00Z\"\n";
    let parsed = QualityBudget::parse_section(text).expect("the section parses");
    assert_eq!(parsed.scope.as_deref(), Some("rust/crates"));
    assert_eq!(parsed.metrics.len(), 2);
    assert_eq!(parsed.metrics[0].name, "lint_suppressions");
    assert_eq!(parsed.metrics[0].limit, 3);
    assert_eq!(parsed.metrics[0].since, None);
    assert_eq!(
        parsed.metrics[1].since.as_deref(),
        Some("2026-12-12T10:00:00Z")
    );

    // The render is deterministic and the same section re-reads the same.
    let rendered = parsed.to_section();
    assert_eq!(
        rendered.matches("[[quality_budget.metrics]]").count(),
        2,
        "{rendered}"
    );
    assert_eq!(QualityBudget::parse_section(&rendered), Ok(parsed));
}

#[test]
fn the_section_reader_names_unknown_keys() {
    let error = QualityBudget::parse_section("[quality_budget]\nsurprise = 1\n")
        .expect_err("an unknown key is an error");
    assert!(error.contains("surprise"), "{error}");
}

// -------------------------------------------------------------- enforcement

#[test]
fn the_check_passes_at_or_below_the_limits_and_names_the_regressions() {
    let budget = budget(&[
        metric("lint_suppressions", 3),
        metric("panicking_calls", 40),
    ]);

    // At the limit exactly: a pass (at or below), delta zero.
    let at_limit = check(
        &budget,
        &[
            measured("lint_suppressions", 3),
            measured("panicking_calls", 40),
        ],
    )
    .expect("the measurements match the budget");
    assert!(at_limit.ok);
    assert!(at_limit.entries.iter().all(|e| e.pass));
    assert_eq!(at_limit.entries[0].delta, 0);

    // One metric above: the report fails with the value, the budget and
    // the per-metric delta; the healthy metric still passes.
    let over = check(
        &budget,
        &[
            measured("lint_suppressions", 3),
            measured("panicking_calls", 41),
        ],
    )
    .expect("the measurements match the budget");
    assert!(!over.ok);
    let panicking = over
        .entries
        .iter()
        .find(|e| e.name == "panicking_calls")
        .expect("the budgeted metric is reported");
    assert!(!panicking.pass);
    assert_eq!(panicking.value, 41);
    assert_eq!(panicking.limit, 40);
    assert_eq!(panicking.delta, 1);
    assert_eq!(
        over.to_string(),
        "quality budget: panicking_calls is 41, above the budget 40 (+1)\n"
    );

    // Below the limits: a pass with negative deltas (the ratchet's room).
    let under = check(
        &budget,
        &[
            measured("lint_suppressions", 1),
            measured("panicking_calls", 2),
        ],
    )
    .expect("the measurements match the budget");
    assert!(under.ok);
    assert_eq!(under.entries[1].delta, -38);
}

#[test]
fn the_check_reports_a_missing_measurement_instead_of_passing_silently() {
    let budget = budget(&[metric("lint_suppressions", 3)]);
    let error = check(&budget, &[measured("panicking_calls", 1)])
        .expect_err("the budgeted metric has no measurement");
    assert!(
        error.contains("no measurement for metric lint_suppressions"),
        "{error}"
    );

    // A measurement the budget does not name is ignored, not an error.
    let extra = check(
        &QualityBudget {
            scope: None,
            metrics: vec![metric("lint_suppressions", 3)],
        },
        &[measured("lint_suppressions", 2), measured("todo_marks", 9)],
    )
    .expect("an unbudgeted measurement is ignored");
    assert!(extra.ok);
    assert_eq!(extra.entries.len(), 1);
}

// ----------------------------------------------------------------- ratchet

#[test]
fn the_ratchet_lowes_and_keeps_without_ceremony() {
    let old = [
        metric("lint_suppressions", 5),
        metric("panicking_calls", 40),
    ];
    let new = [
        metric("lint_suppressions", 4),
        metric("panicking_calls", 40),
    ];
    let decision = ratchet(&old, &new, false);
    assert!(decision.accepted, "{decision:?}");
    assert!(decision.declines.is_empty());
    let lowered = decision
        .changes
        .iter()
        .find(|c| c.name == "lint_suppressions")
        .expect("the lowered metric");
    assert_eq!(lowered.action, RatchetAction::Lowered);
    assert_eq!(lowered.old_limit, Some(5));
    assert_eq!(lowered.new_limit, Some(4));
    assert!(decision
        .changes
        .iter()
        .any(|c| c.name == "panicking_calls" && c.action == RatchetAction::Kept));
}

#[test]
fn the_ratchet_rejects_a_raise_without_the_override_and_accepts_it_with() {
    let old = [metric("lint_suppressions", 5)];
    let new = [metric("lint_suppressions", 9)];

    // Without the override: declined, nothing loosens silently.
    let declined = ratchet(&old, &new, false);
    assert!(!declined.accepted);
    assert_eq!(declined.declines.len(), 1);
    let message = &declined.declines[0];
    assert!(message.contains("lint_suppressions"), "{message}");
    assert!(message.contains("from 5 to 9"), "{message}");
    assert!(message.contains("--allow-raise"), "{message}");

    // With the override: accepted, and the change names the raise.
    let accepted = ratchet(&old, &new, true);
    assert!(accepted.accepted);
    assert!(accepted.declines.is_empty());
    let raised = accepted
        .changes
        .iter()
        .find(|c| c.name == "lint_suppressions")
        .expect("the raised metric");
    assert_eq!(raised.action, RatchetAction::Raised);
    assert_eq!(raised.old_limit, Some(5));
    assert_eq!(raised.new_limit, Some(9));
}

#[test]
fn the_ratchet_adds_and_removes_metrics() {
    let old = [metric("lint_suppressions", 5)];
    let new = [metric("todo_marks", 2)];
    let decision = ratchet(&old, &new, false);
    assert!(decision.accepted, "{decision:?}");
    let added = decision
        .changes
        .iter()
        .find(|c| c.name == "todo_marks")
        .expect("the added metric");
    assert_eq!(added.action, RatchetAction::Added);
    assert_eq!(added.old_limit, None);
    assert_eq!(added.new_limit, Some(2));
    let removed = decision
        .changes
        .iter()
        .find(|c| c.name == "lint_suppressions")
        .expect("the removed metric");
    assert_eq!(removed.action, RatchetAction::Removed);
    assert_eq!(removed.new_limit, None);
}

// ----------------------------------------------------------------- drift

#[test]
fn the_refresh_proposals_tighten_the_stale_baseline() {
    let budget = budget(&[
        metric("lint_suppressions", 5),
        metric("panicking_calls", 40),
    ]);
    // One metric measured strictly below its limit (the codebase improved)
    // proposes lowering the limit to the measured value, in budget order.
    let proposals = refresh_proposals(
        &[
            measured("lint_suppressions", 2),
            measured("panicking_calls", 40),
        ],
        &budget,
    );
    assert_eq!(proposals.len(), 1, "{proposals:?}");
    assert_eq!(proposals[0].name, "lint_suppressions");
    assert_eq!(proposals[0].measured, 2);
    assert_eq!(proposals[0].limit, 5);
    assert_eq!(proposals[0].proposed_limit, 2);

    // No measurement below a limit: nothing to propose.
    let tight = refresh_proposals(
        &[
            measured("lint_suppressions", 5),
            measured("panicking_calls", 41),
        ],
        &budget,
    );
    assert!(tight.is_empty(), "{tight:?}");
}

// ------------------------------------------------------ factory.toml shape

#[test]
fn a_factory_without_the_section_stays_valid() {
    assert!(validated_pair("").is_ok());
}

#[test]
fn a_factory_with_the_section_parses_and_validates() {
    let section = "[quality_budget]\n[[quality_budget.metrics]]\nname = \"lint_suppressions\"\
                   \nlimit = 3\n\n[[quality_budget.metrics]]\nname = \"panicking_calls\"\n\
                   limit = 40\nsince = \"2026-12-12T10:00:00Z\"\n";
    let factory = Factory::parse(&factory_text(section)).expect("the factory.toml parses");
    let budget = factory.quality_budget.as_ref().expect("the section reads");
    assert_eq!(budget.metrics.len(), 2);
    assert_eq!(budget.metrics[0].limit, 3);
    assert!(validated_pair(section).is_ok());
}

#[test]
fn a_factory_rejects_an_unknown_or_empty_or_duplicate_metric() {
    // An unknown metric name: the vocabulary is the checker's.
    let unknown =
        "[quality_budget]\n[[quality_budget.metrics]]\nname = \"cyclomatic_total\"\nlimit = 3\n";
    let errors = validated_pair(unknown).expect_err("unknown metrics are rejected");
    let all = errors.join("\n");
    assert!(all.contains("cyclomatic_total"), "{all}");
    assert!(all.contains("not a known metric"), "{all}");

    // An empty metrics list: the gate would pass vacuously.
    let empty = validated_pair("[quality_budget]\n");
    let all = empty.expect_err("an empty budget is rejected").join("\n");
    assert!(all.contains("at least one metric"), "{all}");

    // A duplicate name: one metric, one limit.
    let duplicate = "[quality_budget]\n[[quality_budget.metrics]]\nname = \
                     \"lint_suppressions\"\nlimit = 3\n\n[[quality_budget.metrics]]\nname = \
                     \"lint_suppressions\"\nlimit = 4\n";
    let all = validated_pair(duplicate)
        .expect_err("duplicates are rejected")
        .join("\n");
    assert!(all.contains("appears more than once"), "{all}");

    // Zero limits are legal — the zero-tolerance ratchet.
    let zero = "[quality_budget]\n[[quality_budget.metrics]]\nname = \"todo_marks\"\nlimit = 0\n";
    assert!(validated_pair(zero).is_ok());
}

// ---------------------------------------------------------------- ---span

#[test]
fn the_raise_span_logs_the_overridden_raise() {
    let span = quality_budget_raised_span(
        "2026-12-13T06:00:00Z",
        "fac012345678",
        "lint_suppressions",
        5,
        9,
    );
    assert_eq!(span.kind, "quality_budget_raised");
    assert_eq!(span.stage, Stage::Verify);
    assert_eq!(span.source, "spiral");
    assert_eq!(span.ts, "2026-12-13T06:00:00Z");
    assert_eq!(span.factory, "fac012345678");
    assert_eq!(span.item, None);
    assert_eq!(
        span.attrs
            .get("metric")
            .and_then(spiral_core::serde_json::Value::as_str),
        Some("lint_suppressions")
    );
    assert_eq!(
        span.attrs
            .get("old")
            .and_then(spiral_core::serde_json::Value::as_u64),
        Some(5)
    );
    assert_eq!(
        span.attrs
            .get("new")
            .and_then(spiral_core::serde_json::Value::as_u64),
        Some(9)
    );
    assert_eq!(
        span.attrs
            .get("override")
            .and_then(spiral_core::serde_json::Value::as_bool),
        Some(true)
    );

    // The line round-trips — the store can read the log back.
    let line = to_line(&span);
    let read = parse_line(&line).expect("the span line reads back");
    assert_eq!(read, span);
}

// ------------------------------------------------------------- vocabulary

#[test]
fn the_configuration_messages_carry_the_known_vocabulary() {
    let unknown = budget(&[metric("cyclomatic_total", 3)]);
    let errors = quality_budget_errors(&unknown);
    assert!(
        errors.iter().any(|e| e.contains("not a known metric")),
        "{errors:?}"
    );

    let duplicated = budget(&[
        metric("lint_suppressions", 3),
        metric("lint_suppressions", 4),
    ]);
    let errors = quality_budget_errors(&duplicated);
    assert!(
        errors.iter().any(|e| e.contains("appears more than once")),
        "{errors:?}"
    );

    let good = budget(&[metric("lint_suppressions", 3)]);
    assert!(quality_budget_errors(&good).is_empty());
}
