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
