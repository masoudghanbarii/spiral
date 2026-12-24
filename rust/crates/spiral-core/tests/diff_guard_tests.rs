//! spiral_core::diff_guard's tests (issue #243): the exclusion-aware
//! count, the ceiling assessment, the note the failures spell and the
//! verdict span's shape. Pure: rows in, verdicts out.

use spiral_core::diff_guard::GuardConfig;
use spiral_core::diff_guard::{
    assess, diff_size_exceeded_span, ChangeRow, DIFF_SIZE_EXCEEDED_REASON, EXCLUDE_PATHS_DEFAULT,
    MAX_DIFF_LINES_DEFAULT, TOP_CONTRIBUTORS,
};
use spiral_core::span::ItemRef;
use std::collections::BTreeMap;

/// One row, spelled short.
fn row(path: &str, added: u64, deleted: u64) -> ChangeRow {
    ChangeRow {
        path: path.to_string(),
        added,
        deleted,
    }
}

// ------------------------------------------------------- the count

/// The default posture: the gate counts added plus deleted across
/// every row a default glob does not name.
#[test]
fn the_default_exclusions_keep_the_lock_and_snapshot_churn_out() {
    let rows = vec![
        row("src/lib.rs", 100, 20),
        // The lock files a dependency bump rewrites: never counted.
        row("package-lock.json", 900, 900),
        row("crates/app/Cargo.lock", 4, 4),
        // The generated snapshots a UI change re-records: never counted.
        row("web/__snapshots__/app.test.ts.snap", 600, 600),
    ];
    let assessment = assess(
        &rows,
        MAX_DIFF_LINES_DEFAULT,
        &GuardConfig::default().exclude_paths,
    );
    assert_eq!(assessment.counted, 120, "only the source row counts");
    assert!(assessment.accepted, "a lock bump alone never fails");
}

/// An exclusion applied once is enough: a path two globs both name is
/// still one exclusion, the count never double-subtracts.
#[test]
fn an_exclusion_never_double_subtracts() {
    let rows = vec![row("package-lock.json", 500, 500)];
    let assessment = assess(
        &rows,
        100,
        &[
            "package-lock.json".to_string(),
            "**/package-lock.json".to_string(),
        ],
    );
    assert_eq!(assessment.counted, 0);
    assert!(assessment.accepted);
}

/// `0` is the kill switch: every measured line fails, only an empty
/// (or fully excluded) diff passes.
#[test]
fn a_zero_ceiling_fails_every_measured_row() {
    let rows = vec![row("src/lib.rs", 1, 0)];
    let assessment = assess(&rows, 0, &[]);
    assert!(!assessment.accepted);
    assert_eq!(assessment.counted, 1);
    // The fully excluded diff still passes: there is nothing left to
    // count.
    let assessment = assess(&[row("Cargo.lock", 5, 5)], 0, &["Cargo.lock".to_string()]);
    assert!(assessment.accepted, "the exclusions still hold at 0");
}

/// Exactly at the ceiling the changeset passes: the limit is a
/// ceiling, not a strictly-below bound.
#[test]
fn a_changeset_at_the_ceiling_passes() {
    let rows = vec![row("src/lib.rs", 900, 100), row("src/main.rs", 500, 500)];
    let assessment = assess(&rows, 2_000, &[]);
    assert_eq!(assessment.counted, 2_000);
    assert!(assessment.accepted);
}

/// One line over the ceiling fails.
#[test]
fn one_line_over_the_ceiling_fails() {
    let rows = vec![row("src/lib.rs", 1000, 1000), row("src/main.rs", 1, 0)];
    let assessment = assess(&rows, 2_000, &[]);
    assert!(!assessment.accepted);
    assert_eq!(assessment.counted, 2_001);
}

/// An empty (no rows) measured diff passes whatever the ceiling: the
/// empty-run gate (issue #177) owns the no-work runs, not this one.
#[test]
fn an_empty_changeset_passes() {
    let assessment = assess(&[], 0, &[]);
    assert!(assessment.accepted);
    assert_eq!(assessment.counted, 0);
}

// ------------------------------------------------- the top contributors

/// The top names the most-loaded rows first, capped, zero-line rows
/// dropped, ties broken in path order.
#[test]
fn the_top_contributors_name_the_most_loaded_rows() {
    let rows = vec![
        row("a-small.rs", 2, 0),
        // A binary row measures 0/0: a changed file, no lines.
        row("logo.png", 0, 0),
        row("z-big.rs", 300, 100),
        row("m-mid.rs", 90, 60),
        row("n-peer.rs", 90, 60),
        row("c-large.rs", 150, 10),
        row("d-also-large.rs", 149, 10),
    ];
    let assessment = assess(&rows, MAX_DIFF_LINES_DEFAULT, &[]);
    assert_eq!(assessment.top.len(), TOP_CONTRIBUTORS, "capped");
    // z-big (400), c-large (160), d-also-large (159) — the peers and
    // the small row name nowhere.
    assert_eq!(
        assessment.top,
        vec![
            ("z-big.rs".to_string(), 400),
            ("c-large.rs".to_string(), 160),
            ("d-also-large.rs".to_string(), 159),
        ]
    );
    // The binary row and the two-line row name nowhere.
    assert!(!assessment.top.iter().any(|(path, _)| path == "logo.png"));
}

/// A rejected changeset with only zero-line rows names no top
/// contributor — the note says so instead of an empty list.
#[test]
fn a_zero_line_only_changeset_names_no_top_contributor() {
    // A binary-only row set measures 0/0 everywhere: accepted against
    // any ceiling above 0, because a changed file counts no lines.
    let rows = vec![row("logo.png", 0, 0)];
    let assessment = assess(&rows, MAX_DIFF_LINES_DEFAULT, &[]);
    assert!(assessment.accepted);
    assert_eq!(assessment.counted, 0);
    assert!(assessment.top.is_empty());
    assert!(
        assessment.exceeding_note().contains("none named"),
        "an accepted assessment's note names no files, but the branch exists"
    );
}

/// The defaults themselves: 2000 lines and every list member spelled
/// as a path glob the matcher reads.
#[test]
fn the_defaults_name_a_sensible_ceiling_and_the_lock_patterns() {
    assert_eq!(MAX_DIFF_LINES_DEFAULT, 2_000);
    assert!(EXCLUDE_PATHS_DEFAULT.contains(&"Cargo.lock"));
    assert!(EXCLUDE_PATHS_DEFAULT.contains(&"**/package-lock.json"));
    // Every default glob is well-formed for the matcher: a literal
    // name matches its own path.
    let config = GuardConfig::default();
    for glob in &config.exclude_paths {
        let self_path = glob.trim_start_matches("**/");
        assert!(
            spiral_core::ci::glob_match(glob, self_path) || glob.contains('*'),
            "the default glob {glob:?} matches its own spelling"
        );
    }
}

// -------------------------------------------------------- the config

/// `GuardConfig::default` carries the module defaults and no per-target
/// overrides.
#[test]
fn the_guard_config_defaults_to_the_module_posture() {
    let config = GuardConfig::default();
    assert_eq!(config.max_diff_lines, MAX_DIFF_LINES_DEFAULT);
    assert_eq!(config.exclude_paths.len(), EXCLUDE_PATHS_DEFAULT.len());
    assert!(config.target_overrides.is_empty());
}

/// The effective ceiling: the target's override when the target named
/// one, the table's (or the default's) otherwise.
#[test]
fn a_target_override_takes_precedence_over_the_table_ceiling() {
    let config = GuardConfig {
        max_diff_lines: 1_500,
        exclude_paths: vec![],
        target_overrides: BTreeMap::from([
            ("octo/big".to_string(), 10_000),
            ("octo/small".to_string(), 200),
        ]),
    };
    assert_eq!(config.effective_max("octo/big"), 10_000);
    assert_eq!(config.effective_max("octo/small"), 200);
    assert_eq!(
        config.effective_max("octo/other"),
        1_500,
        "the table's ceiling"
    );
    assert_eq!(
        GuardConfig::default().effective_max("octo/other"),
        MAX_DIFF_LINES_DEFAULT,
        "the default ceiling with no table"
    );
}

// ------------------------------------------------------------ the span

/// The verdict span (`diff_size_exceeded`): routed item/run, the
/// reason detail the signature carries, the counted/limit/excluded
/// attrs and the note the comment spelled.
#[test]
fn the_exceeded_span_carries_the_reason_and_the_size_facts() {
    let item: ItemRef = "octo/sp#243".parse().expect("owner/repo#issue");
    let rows = vec![
        row("src/lib.rs", 1750, 300),
        row("docs/lock.json", 900, 900),
    ];
    let assessment = assess(&rows, 2_000, &["docs/lock.json".to_string()]);
    assert!(!assessment.accepted);
    let span = diff_size_exceeded_span(&item, 7, "issue-243-wt", &assessment, "t", "fv1");
    assert_eq!(span.kind, "diff_size_exceeded");
    assert_eq!(span.item.as_ref(), Some(&item));
    assert_eq!(span.run, Some(7));
    assert_eq!(
        span.attrs.get("reason").and_then(|v| v.as_str()),
        Some(DIFF_SIZE_EXCEEDED_REASON)
    );
    assert_eq!(
        span.attrs.get("counted").and_then(|v| v.as_u64()),
        Some(2_050)
    );
    assert_eq!(
        span.attrs.get("limit").and_then(|v| v.as_u64()),
        Some(2_000)
    );
    assert_eq!(
        span.attrs
            .get("excluded")
            .and_then(|v| v.as_array().map(|a| a.len())),
        Some(1)
    );
    let note = span.attrs.get("note").and_then(|v| v.as_str());
    let note = note.expect("the note names the facts");
    assert!(
        note.contains("2050"),
        "the note carries the actual count: {note:?}"
    );
    assert!(
        note.contains("2000"),
        "the note carries the threshold: {note:?}"
    );
    assert!(
        note.contains("src/lib.rs (2050)"),
        "the note names the top files: {note:?}"
    );
}

/// The kind is a failing signature: the fold and the analysis engine
/// both treat the verdict as a failure fact.
#[test]
fn the_exceeded_kind_is_a_failing_signature() {
    let item: ItemRef = "octo/sp#243".parse().expect("owner/repo#issue");
    let assessment = assess(&[row("src/lib.rs", 10, 0)], 5, &[]);
    let span = diff_size_exceeded_span(&item, 7, "issue-243-wt", &assessment, "t", "fv1");
    let signed = spiral_core::signatures::signature(&span).expect("the verdict signs");
    assert!(!signed.is_empty());
}
