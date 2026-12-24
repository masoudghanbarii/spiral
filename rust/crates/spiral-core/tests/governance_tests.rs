//! `spiral_core::governance`'s tests (issue #180): the classification
//! ladder — first match wins, every rule a table row — the stop rule
//! and the two spans' shapes. Pure: tables in, verdicts out.

use spiral_core::governance::{
    anti_churn_span, classify, governance_parked_span, rejected_tail, stop_rule, ChurnClass,
    ChurnLimits, DiffSummary,
};
use spiral_core::span::ItemRef;

/// A summary of just the counts a rule reads; the other counts stay
/// zero.
fn summary(files: u64, added: u64, removed: u64, types: u64, asserts: u64) -> DiffSummary {
    DiffSummary {
        files_changed: files,
        lines_added: added,
        lines_removed: removed,
        new_types: types,
        removed_asserts: asserts,
        padding_tests: 0,
    }
}

fn item() -> ItemRef {
    "octo/sp#180".parse().expect("owner/repo#issue")
}

// ------------------------------------------------- the classification

/// The empty default: the classifier labels it substantive — the
/// empty-run gate (issue #177) owns the no-work runs, and a diff the
/// rules cannot label churn passes.
#[test]
fn an_empty_measured_diff_is_substantive() {
    let verdict = classify(&DiffSummary::default(), &ChurnLimits::default());
    assert_eq!(verdict.class, ChurnClass::Substantive);
    assert!(verdict.accepted);
}

/// A real feature: files, lines both ways, no churn signals — the one
/// accepting class.
#[test]
fn a_feature_diff_is_substantive() {
    let verdict = classify(&summary(6, 320, 40, 0, 0), &ChurnLimits::default());
    assert_eq!(verdict.class, ChurnClass::Substantive);
    assert!(verdict.accepted);
}

/// Invariant G5: a diff above the ceiling is a megadiff — the files
/// rule and the changed-lines rule each on its own.
#[test]
fn a_diff_above_either_ceiling_is_a_megadiff() {
    let files = summary(26, 500, 10, 0, 0);
    assert_eq!(
        classify(&files, &ChurnLimits::default()).class,
        ChurnClass::MegaDiff
    );
    let lines = summary(10, 1_000, 501, 0, 0);
    assert_eq!(
        classify(&lines, &ChurnLimits::default()).class,
        ChurnClass::MegaDiff
    );
    // At the ceiling exactly: not a megadiff — the ceiling is the
    // ceiling, and a diff at it passes the first rung.
    let at = summary(25, 1_000, 500, 0, 0);
    assert_eq!(
        classify(&at, &ChurnLimits::default()).class,
        ChurnClass::Substantive
    );
}

/// Invariant G4: deleted test assertions are coverage padding, before
/// every other rule answers.
#[test]
fn removed_assertions_are_coverage_padding() {
    let verdict = classify(&summary(4, 30, 6, 2, 1), &ChurnLimits::default());
    assert_eq!(verdict.class, ChurnClass::CoveragePadding);
    assert!(!verdict.accepted);
    assert!(
        verdict.reason.contains("assertions"),
        "the reason names the coverage"
    );
}

/// A test the diff moved (its `#[test]` twin added back) is not
/// padding at the classifier: the measurement nets only deletions,
/// and a net of zero is not padding.
#[test]
fn coverage_padding_beats_the_cosmetic_read() {
    // A sweep that also deletes an assertion is padding — the ladder's
    // second rung answers before the sweep rule does.
    let verdict = classify(&summary(6, 5, 2, 0, 1), &ChurnLimits::default());
    assert_eq!(verdict.class, ChurnClass::CoveragePadding);
}

/// Invariant G3: new types declared in a short purely additive diff
/// are speculative; the same types with the room a feature needs are
/// not.
#[test]
fn short_purely_additive_type_declarations_are_speculative() {
    // Two declarations in 24 added lines: the declarations, the room.
    let verdict = classify(&summary(2, 24, 0, 2, 0), &ChurnLimits::default());
    assert_eq!(verdict.class, ChurnClass::Speculative);
    assert!(!verdict.accepted);
    // The same two types plus a feature's worth of lines: substantive.
    let feature = classify(&summary(5, 400, 0, 2, 0), &ChurnLimits::default());
    assert_eq!(feature.class, ChurnClass::Substantive);
    // Additive but no declarations: not speculative.
    let no_types = classify(&summary(2, 24, 0, 0, 0), &ChurnLimits::default());
    assert_eq!(no_types.class, ChurnClass::Substantive);
}

/// Invariant G4: the trivial sweep — many files, almost no lines —
/// is cosmetic.
#[test]
fn a_trivial_multi_file_sweep_is_cosmetic() {
    let verdict = classify(&summary(6, 5, 2, 0, 0), &ChurnLimits::default());
    assert_eq!(verdict.class, ChurnClass::Cosmetic);
    assert!(!verdict.accepted);
    // The same line count on one file is a real fix, not a sweep.
    let single = classify(&summary(1, 5, 2, 0, 0), &ChurnLimits::default());
    assert_eq!(single.class, ChurnClass::Substantive);
}

/// Precedence: the megadiff ceiling beats the coverage read — a huge
/// diff that deletes assertions is a megadiff (the ceiling is the
/// ladder's first rung), and padding beats speculative.
#[test]
fn the_ladder_runs_first_match_wins() {
    // Megadiff beats coverage padding: a huge diff that deletes
    // assertions is a megadiff — the ceiling is the ladder's first
    // rung.
    let mega = classify(&summary(40, 900, 700, 5, 3), &ChurnLimits::default());
    assert_eq!(mega.class, ChurnClass::MegaDiff);
    // Coverage padding beats speculative: deletes an assert while it
    // declares the types.
    let both = summary(2, 24, 1, 2, 1);
    assert_eq!(
        classify(&both, &ChurnLimits::default()).class,
        ChurnClass::CoveragePadding
    );
}

/// The labels round-trip: the span `class` attrs and the history read
/// spell the same words.
#[test]
fn the_class_labels_round_trip() {
    for class in [
        ChurnClass::Substantive,
        ChurnClass::Cosmetic,
        ChurnClass::Speculative,
        ChurnClass::CoveragePadding,
        ChurnClass::MegaDiff,
    ] {
        assert_eq!(ChurnClass::from_label(class.as_str()), Some(class));
        assert_eq!(ChurnClass::from_label("nonsense"), None);
    }
}

/// The tests' own limits: a smaller ceiling catches a smaller sweep —
/// the rules read the passed `ChurnLimits`, not constants.
#[test]
fn the_limits_are_data() {
    let limits = ChurnLimits {
        max_files: 2,
        max_lines_changed: 100,
    };
    assert_eq!(
        classify(&summary(3, 10, 0, 0, 0), &limits).class,
        ChurnClass::MegaDiff
    );
}

// ------------------------------------------------------ the stop rule

/// Two consecutive rejected runs park (the default).
#[test]
fn two_late_rejections_park() {
    let history = [
        ChurnClass::Cosmetic,
        ChurnClass::Substantive, // resets — too early
        ChurnClass::Speculative,
        ChurnClass::MegaDiff,
    ];
    assert!(stop_rule(&history, 2));
    assert_eq!(rejected_tail(&history), 2);
}

/// A `Substantive` run in the tail is no rejections — no park.
#[test]
fn a_substantive_tail_never_parks() {
    let history = [
        ChurnClass::Cosmetic,
        ChurnClass::Substantive,
        ChurnClass::MegaDiff,
    ];
    assert!(!stop_rule(&history, 2));
    assert_eq!(rejected_tail(&history), 1);
}

/// Too few runs park nothing, and `park_after == 0` is no rule.
#[test]
fn the_streak_needs_length_and_the_rule_needs_a_bound() {
    assert!(!stop_rule(&[ChurnClass::Cosmetic], 2));
    assert!(!stop_rule(&[], 2));
    assert!(!stop_rule(
        &[ChurnClass::Cosmetic, ChurnClass::Speculative],
        0
    ));
}

/// A skipped (failed-all-models) run is absent from the history: the
/// streak spans the runs the gate actually judged.
#[test]
fn skipped_runs_are_not_history() {
    // The runner's window rule: a rejected run, a run failed before
    // the gate (no verdict), a rejected run — the two verdicts are
    // the whole history, and two consecutive rejections park.
    let history = [ChurnClass::Cosmetic, ChurnClass::CoveragePadding];
    assert!(stop_rule(&history, 2));
}

// -------------------------------------------------------- the spans

/// The `anti_churn` span's shape: kind, route, the class, the five
/// measures and the reason the signature's detail reads.
#[test]
fn the_anti_churn_span_tells_the_class_and_the_measures() {
    let verdict = classify(&summary(4, 300, 12, 1, 2), &ChurnLimits::default());
    let span = anti_churn_span(
        &item(),
        42,
        "agent/issue-180",
        &verdict,
        &summary(4, 300, 12, 1, 2),
        "2026-12-14T09:00:00Z",
        "test-factory",
    );
    assert_eq!(span.kind, "anti_churn");
    assert_eq!(span.run, Some(42));
    assert_eq!(
        span.item,
        Some(item()),
        "the span routes the item (the fold's flip reads it)"
    );
    assert_eq!(
        span.attrs.get("reason"),
        Some(&serde_json::json!("anti-churn"))
    );
    assert_eq!(
        span.attrs.get("class"),
        Some(&serde_json::json!("coverage-padding"))
    );
    assert_eq!(
        span.attrs.get("removed_asserts"),
        Some(&serde_json::json!(2))
    );
    assert_eq!(
        span.attrs.get("note"),
        Some(&serde_json::json!(verdict.reason))
    );
}

/// The park span: kind `parked` — the fold's existing arm — the
/// reason, the recent classes and the streak its note spells.
#[test]
fn the_park_span_folds_parked_carries_the_classes() {
    let history = [ChurnClass::Cosmetic, ChurnClass::Speculative];
    let span = governance_parked_span(
        &item(),
        43,
        "agent/issue-180",
        &history,
        "2026-12-14T09:00:00Z",
        "test-factory",
    );
    assert_eq!(span.kind, "parked");
    assert_eq!(span.run, Some(43));
    assert_eq!(
        span.attrs.get("reason"),
        Some(&serde_json::json!("anti-churn-parked"))
    );
    assert_eq!(
        span.attrs.get("classes"),
        Some(&serde_json::json!(["cosmetic", "speculative"]))
    );
    let note = span
        .attrs
        .get("note")
        .and_then(serde_json::Value::as_str)
        .expect("the park span's note");
    assert!(note.contains("2 churn-rejected runs"), "{note}");
}

// ------------------------------------------------- padding (handoff 4)

/// A diff that only adds test bodies asserting on nothing is
/// coverage-padding — the gate flags it without any deleted coverage
/// (issue #180, handoff 4).
#[test]
fn padding_tests_alone_are_coverage_padding() {
    let padded = DiffSummary {
        files_changed: 1,
        lines_added: 30,
        padding_tests: 1,
        ..DiffSummary::default()
    };
    let verdict = classify(&padded, &ChurnLimits::default());
    assert_eq!(verdict.class, ChurnClass::CoveragePadding);
    assert!(!verdict.accepted);
}

/// The ladder's coverage rule is a disjunction: deleted assertions
/// and padded tests are the same class, either one on its own
/// (issue #180, handoff 4).
#[test]
fn deleted_assertions_and_padded_tests_share_the_class() {
    let both = DiffSummary {
        removed_asserts: 2,
        padding_tests: 3,
        ..DiffSummary::default()
    };
    assert_eq!(
        classify(&both, &ChurnLimits::default()).class,
        ChurnClass::CoveragePadding
    );
    let only_removed = DiffSummary {
        removed_asserts: 1,
        ..DiffSummary::default()
    };
    let only_padding = DiffSummary {
        padding_tests: 1,
        ..DiffSummary::default()
    };
    assert_eq!(
        classify(&only_removed, &ChurnLimits::default()).class,
        ChurnClass::CoveragePadding
    );
    assert_eq!(
        classify(&only_padding, &ChurnLimits::default()).class,
        ChurnClass::CoveragePadding
    );
}

/// The anti-churn span carries the padding count among the measures
/// (issue #180, handoff 4) — the fold, the scorecards and the
/// analysis engine all read the span's numbers.
#[test]
fn the_anti_churn_span_carries_the_padding_count() {
    let summary = DiffSummary {
        files_changed: 4,
        lines_added: 300,
        padding_tests: 2,
        removed_asserts: 1,
        ..DiffSummary::default()
    };
    let verdict = classify(&summary, &ChurnLimits::default());
    let span = anti_churn_span(
        &item(),
        42,
        "agent/issue-180",
        &verdict,
        &summary,
        "2026-12-14T09:00:00Z",
        "test-factory",
    );
    assert_eq!(span.attrs.get("padding_tests"), Some(&serde_json::json!(2)));
}

// ------------------------------------------------------- pillars (3)

/// The pillars are ranked; the selector answers the highest-ranked
/// pillar that still has open work (issue #180, handoff 3).
#[test]
fn the_selector_answers_the_highest_ranked_open_pillar() {
    use spiral_core::governance::{select_pillar, PILLARS};
    let open = [
        ("bounded-slice".to_string(), 4_u64),
        ("coverage".to_string(), 1_u64),
        ("correctness".to_string(), 2_u64),
    ];
    assert_eq!(select_pillar(&open), Some("correctness"));
    // Zero and unknown are neither: a closed pillar is no
    // opportunity, and an unranked name is no pillar.
    let closed = [
        ("correctness".to_string(), 0_u64),
        ("evidence".to_string(), 9_u64),
    ];
    assert_eq!(select_pillar(&closed), Some("evidence"));
    assert_eq!(
        select_pillar(&[("taste".to_string(), 9_u64)]),
        None,
        "taste is not a pillar"
    );
    // Nothing open anywhere: the fleet parks, it does not churn.
    assert_eq!(select_pillar(&[]), None);
    assert_eq!(PILLARS.first(), Some(&"correctness"), "the top pillar");
}

// ------------------------------------------------ intake (handoff 8)

/// The proposal block parse: a full block reads whole — lane,
/// invariants, pillar and the three word fields — and a body without
/// a block parses to `None` (the caller folds nothing to judge into
/// a rejection).
#[test]
fn a_proposal_block_parses_whole() {
    use spiral_core::governance::{parse_proposal, Lane, Proposal};
    let body = "## Improve the fold\n\n\
        <!-- governance-proposal\n\
        lane: budget-raise\n\
        invariants: [G7]\n\
        pillar: correctness\n\
        evidence: panicking_calls 2476 -> 2501 measured by capture\n\
        self-assessment: the verdict carries the count\n\
        gate-report: substantive - 5 files, 210 lines, no churn rule bit\n\
        -->\n";
    let proposal = parse_proposal(body).expect("the block parses");
    assert_eq!(proposal.lane, Lane::BudgetRaise);
    assert_eq!(proposal.invariants, vec!["G7".to_string()]);
    assert_eq!(proposal.pillar, "correctness");
    assert!(proposal.evidence.contains("2476"));
    assert!(!proposal.self_assessment.is_empty());
    assert!(!proposal.gate_report.is_empty());
    assert!(!proposal.mixed_lanes);
    assert_eq!(Proposal::MARKER, "<!-- governance-proposal");
    assert!(parse_proposal("no block here").is_none());
}

/// The intake verdict: a well-formed proposal passes with no reasons;
/// every failure carries its own reason and nothing passes partly
/// (fail closed — issue #180, handoff 8).
#[test]
fn the_intake_verdict_is_fail_closed() {
    use spiral_core::governance::{intake_verdict, parse_proposal, Lane, Proposal};
    let body = "<!-- governance-proposal\n\
        lane: frozen-path\n\
        invariants: [G1]\n\
        pillar: bounded-slice\n\
        evidence: the guard bites on run 700\n\
        self-assessment: one path, one reason, one revert plan\n\
        gate-report: substantive\n\
        -->\n";
    let proposal = parse_proposal(body).expect("the block parses");
    assert!(intake_verdict(&proposal).is_ok(), "a complete pass");
    // The failures, one at a time, each with its own reason.
    let mut missing = proposal.clone();
    missing.evidence = "  ".to_string();
    let verdict = intake_verdict(&missing).expect_err("fail closed");
    assert!(verdict[0].contains("evidence"), "{verdict:?}");
    let mut nopillar = proposal.clone();
    nopillar.pillar = "taste".to_string();
    let verdict = intake_verdict(&nopillar).expect_err("fail closed");
    assert!(verdict[0].contains("pillar"), "{verdict:?}");
    let mut unserved = proposal.clone();
    unserved.invariants.clear();
    let verdict = intake_verdict(&unserved).expect_err("fail closed");
    assert!(verdict[0].contains("G1"), "{verdict:?}");
    let mut mixed = proposal.clone();
    mixed.mixed_lanes = true;
    let verdict = intake_verdict(&mixed).expect_err("fail closed");
    assert!(verdict[0].contains("lane"), "{verdict:?}");
    // A lane whose served invariant is the wrong one: the words name
    // G7 but the lane is frozen-path.
    let mut wrong = proposal.clone();
    wrong.invariants = vec!["G7".to_string()];
    assert!(intake_verdict(&wrong).is_err(), "G7 does not serve G1");
    // The word fields all bite: one empty at a time, one rejection.
    let mut no_words = Proposal {
        lane: Lane::GateConstant,
        invariants: vec!["G5".into()],
        pillar: "substance".into(),
        evidence: String::new(),
        self_assessment: String::new(),
        gate_report: String::new(),
        mixed_lanes: false,
    };
    let first = intake_verdict(&no_words);
    assert!(
        matches!(&first, Err(reasons) if reasons.len() == 3),
        "{first:?}"
    );
    no_words.gate_report = "substantive".into();
    let second = intake_verdict(&no_words);
    assert!(
        matches!(&second, Err(reasons) if reasons.len() == 2),
        "{second:?}"
    );
    assert!(intake_verdict(&no_words).is_err());
}

/// The per-lane served invariants: the protocol's lane table holds —
/// frozen-path serves G1, budget-raise G7, gate-constant any of the
/// constants' gates (issue #180).
#[test]
fn the_lanes_serve_their_own_invariants() {
    use spiral_core::governance::{intake_verdict, Lane, Proposal};
    let mut proposal = Proposal {
        lane: Lane::GateConstant,
        invariants: vec!["G4".into()],
        pillar: "substance".into(),
        evidence: "the sweep bit on run 690".into(),
        self_assessment: "one constant, tests re-run".into(),
        gate_report: "substantive".into(),
        mixed_lanes: false,
    };
    assert!(
        intake_verdict(&proposal).is_ok(),
        "G5's gate moves in its lane"
    );
    proposal.invariants = vec!["G1".into()];
    assert!(
        intake_verdict(&proposal).is_err(),
        "the frozen-path invariant does not serve a constant move"
    );
    proposal.lane = Lane::FrozenPath;
    assert!(intake_verdict(&proposal).is_ok());
}

/// The intake span: kind `governance_intake`, the decision the fold
/// reads (`rejected` flips a `Building` item `Failed` — the
/// anti-churn precedent), the lane and the reasons the report carries.
#[test]
fn the_intake_span_carries_the_verdict() {
    use spiral_core::governance::{intake_span, intake_verdict, Lane, Proposal};
    let mut proposal = Proposal {
        lane: Lane::BudgetRaise,
        invariants: vec!["G7".into()],
        pillar: "correctness".into(),
        evidence: "capture".into(),
        self_assessment: "the count grew".into(),
        gate_report: "substantive".into(),
        mixed_lanes: false,
    };
    let verdict = intake_verdict(&proposal);
    let span = intake_span(
        &item(),
        Some(44),
        &proposal,
        &verdict,
        "2026-12-14T09:00:00Z",
        "test-factory",
    );
    assert_eq!(span.kind, "governance_intake");
    assert_eq!(span.run, Some(44));
    assert_eq!(
        span.attrs.get("decision"),
        Some(&serde_json::json!("accepted"))
    );
    proposal.evidence.clear();
    let rejected = intake_verdict(&proposal);
    let span = intake_span(
        &item(),
        Some(45),
        &proposal,
        &rejected,
        "2026-12-14T09:01:00Z",
        "test-factory",
    );
    assert_eq!(
        span.attrs.get("decision"),
        Some(&serde_json::json!("rejected"))
    );
    let reasons = span
        .attrs
        .get("reasons")
        .and_then(|v| v.as_array())
        .expect("reasons");
    assert_eq!(reasons.len(), 1);
}

/// The intake span's id is the judged record's, never the clock's
/// (ADR-0001 D4): a re-run in a later second is the same span, while
/// another run, another block or another verdict is a new one.
#[test]
fn the_intake_span_id_ignores_the_clock() {
    use spiral_core::governance::{intake_span, Lane, Proposal};
    let proposal = Proposal {
        lane: Lane::BudgetRaise,
        invariants: vec!["G7".into()],
        pillar: "correctness".into(),
        evidence: "capture".into(),
        self_assessment: "the count grew".into(),
        gate_report: "substantive".into(),
        mixed_lanes: false,
    };
    let id = |run, proposal: &Proposal, verdict: &Result<(), Vec<String>>, ts| {
        intake_span(&item(), run, proposal, verdict, ts, "test-factory").id
    };
    let first = id(Some(44), &proposal, &Ok(()), "2026-12-14T09:00:00Z");
    assert_eq!(
        first,
        id(Some(44), &proposal, &Ok(()), "2026-12-14T09:00:01Z"),
        "a second boundary between two runs is not a new record"
    );

    let ts = "2026-12-14T09:00:00Z";
    assert_ne!(first, id(Some(45), &proposal, &Ok(()), ts), "another run");
    assert_ne!(first, id(None, &proposal, &Ok(()), ts), "no run");
    assert_ne!(
        first,
        id(Some(44), &proposal, &Err(vec!["a reason".into()]), ts),
        "another verdict"
    );
    let mut edited = proposal.clone();
    edited.evidence = "a better capture".into();
    assert_ne!(first, id(Some(44), &edited, &Ok(()), ts), "an edited block");
}
