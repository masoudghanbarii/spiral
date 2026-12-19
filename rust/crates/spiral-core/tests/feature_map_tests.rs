//! Structured QA verification regressions (issue #343) — one test per
//! pitfall the issue names, plus the daily-cycle test that runs all four
//! scenarios against one map.
//!
//!   - pitfall 1: a change to code a row covers re-verifies that row, and
//!     a broken assertion files a regression;
//!   - pitfall 2: a row whose assertions cannot execute is recorded
//!     blocked and surfaced, never silently skipped;
//!   - pitfall 3: a row annotated not-defect does not re-file;
//!   - pitfall 4: evidence pinned to a stale code hash is rejected and
//!     the row is re-verified against current code.

use spiral_core::feature_map::{
    apply_outcome, blocked_events, expected_text, is_stale, parse_map, pinned_to, render_map,
    render_regression, render_report, verify_map, FeatureMap, FeatureRow, Outcome, Regression,
    MAP_VERSION,
};

/// A row covering `ui/`, previously verified and passing.
fn passing_row(id: &str, hash: &str) -> FeatureRow {
    let mut row = FeatureRow::new(
        id,
        "UI chips link to the configured host",
        vec!["ui/".to_string()],
    );
    row.assertions.push(spiral_core::feature_map::Assertion {
        claim: "a chip's href points at the configured host".to_string(),
        check: "cargo test -p spiral-ui chips_link_host".to_string(),
    });
    row.outcome = Some(Outcome::Pass);
    row.pinned = Some(hash.to_string());
    row.verified_at = Some("2026-12-19T00:00:00Z".to_string());
    row
}

fn map_with(rows: Vec<FeatureRow>) -> FeatureMap {
    let mut map = FeatureMap::new();
    for row in rows {
        map.rows.insert(row.id.clone(), row);
    }
    map
}

fn changed(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

#[allow(dead_code)]
fn regression(
    feature: &str,
    expected: &str,
    observed: &str,
    baseline: &str,
    current: &str,
) -> Regression {
    Regression {
        feature: feature.to_string(),
        expected: expected.to_string(),
        observed: observed.to_string(),
        baseline: baseline.to_string(),
        current: current.to_string(),
    }
}

/// Pitfall 1: a change to code a row covers re-verifies that row, and a
/// broken assertion produces a filed regression. Without this, a fix to
/// one area silently breaks an unrelated one until a human notices.
#[test]
fn changed_code_reverifies_and_files_regression() {
    let map = map_with(vec![passing_row("ui.chips.link-host", "aaa1111")]);

    // `ui/chips.rs` changed; the row covers `ui/`, so it is re-verified.
    let (next, report) = verify_map(
        &map,
        &changed(&["ui/chips.rs"]),
        "bbb2222",
        "2026-12-19T12:00:00Z",
        &|_row| Outcome::Fail,
    );

    assert_eq!(report.results.len(), 1, "the changed row must re-verify");
    assert!(report.results[0].changed, "the row's code changed");
    assert_eq!(
        report.regressions.len(),
        1,
        "a pass-to-fail is a regression"
    );
    assert_eq!(report.regressions[0].feature, "ui.chips.link-host");
    assert_eq!(
        report.regressions[0].baseline, "aaa1111",
        "the baseline it broke"
    );
    assert_eq!(report.regressions[0].current, "bbb2222");
    assert!(expected_text(map.row("ui.chips.link-host").unwrap()).contains("chips"));

    // The new outcome and the new pin are recorded on the row.
    let row = next.row("ui.chips.link-host").unwrap();
    assert_eq!(row.outcome, Some(Outcome::Fail));
    assert_eq!(pinned_to(row), Some("bbb2222"), "evidence is re-pinned");

    // The filing carries everything a reader needs without the map.
    let body = render_regression(&report.regressions[0]);
    assert!(body.contains("ui.chips.link-host"));
    assert!(body.contains("aaa1111"), "the filing names the baseline");
    assert!(
        body.contains("bbb2222"),
        "the filing names the current state"
    );
}

/// Pitfall 1, the other half: a row whose code did *not* change is left
/// alone, so the daily pass stays bounded to what could have moved.
#[test]
fn untouched_rows_are_not_reverified() {
    let map = map_with(vec![passing_row("ui.chips.link-host", "aaa1111")]);

    let (_, report) = verify_map(
        &map,
        &changed(&["engine/scheduler.rs"]),
        "aaa1111",
        "2026-12-19T12:00:00Z",
        &|_row| Outcome::Fail,
    );

    assert!(report.results.is_empty(), "nothing covered changed");
    assert!(!report.has_regressions());
}

/// Pitfall 1: a regression is filed once. A row already recorded as
/// failing is not filed again on the next run, or every daily pass would
/// re-open the same issue forever.
#[test]
fn an_already_failing_row_is_not_refiled() {
    let mut row = passing_row("ui.chips.link-host", "bbb2222");
    row.outcome = Some(Outcome::Fail);
    let map = map_with(vec![row]);

    let (_, report) = verify_map(
        &map,
        &changed(&["ui/chips.rs"]),
        "ccc3333",
        "2026-12-19T12:00:00Z",
        &|_row| Outcome::Fail,
    );

    assert!(!report.has_regressions(), "already on the books");
    assert!(
        report.results[0].suppressed.is_some(),
        "and the reason is kept"
    );
}

/// Pitfall 2: a row whose assertions cannot execute (missing binary,
/// missing environment) is recorded blocked and surfaced — never
/// silently skipped. A skipped test is a coverage hole wearing a green
/// light.
#[test]
fn missing_dependency_is_blocked_not_skipped() {
    let map = map_with(vec![passing_row("intake.webhook.signature", "aaa1111")]);

    let (next, report) = verify_map(
        &map,
        &changed(&["intake/webhook.rs"]),
        "bbb2222",
        "2026-12-19T12:00:00Z",
        &|_row| Outcome::Blocked,
    );

    assert_eq!(report.blocked, vec!["intake.webhook.signature".to_string()]);
    assert!(report.has_blocked(), "the report must surface the hole");
    assert!(
        !report.has_regressions(),
        "a blocked row is not a regression"
    );

    // The row is surfaced, not dropped from the map.
    let row = next.row("intake.webhook.signature").unwrap();
    assert_eq!(row.outcome, Some(Outcome::Blocked));

    // Blocked rows are listed by the map and rendered into the report.
    assert_eq!(next.blocked_rows().len(), 1);
    let rendered = render_report(&report);
    assert!(rendered.contains("Blocked"), "the report names the section");
    assert!(rendered.contains("intake.webhook.signature"));

    // And as structured trace events, which is what the dashboard reads.
    let events = blocked_events(&report, &next);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["feature"], "intake.webhook.signature");
    assert_eq!(events[0]["outcome"], "blocked");
}

/// Pitfall 2, the pin half: a blocked row measured nothing, so its
/// evidence is *not* re-pinned. The old pin stays, the row stays stale,
/// and the next run still has to deal with it.
#[test]
fn a_blocked_row_does_not_move_its_pin() {
    let map = map_with(vec![passing_row("ui.chips.link-host", "aaa1111")]);

    let (next, _) = verify_map(
        &map,
        &changed(&["ui/chips.rs"]),
        "bbb2222",
        "2026-12-19T12:00:00Z",
        &|_row| Outcome::Blocked,
    );

    assert_eq!(
        pinned_to(next.row("ui.chips.link-host").unwrap()),
        Some("aaa1111"),
        "nothing was measured, so the pin must not move"
    );
}

/// Pitfall 3: a row annotated not-defect does not produce a regression
/// filing, now or on later runs. Known-by-design behavior would otherwise
/// waste triage time forever.
#[test]
fn not_defect_suppresses_regression_filing() {
    let map = map_with(vec![passing_row("ui.chips.link-host", "aaa1111")]);

    let (next, report) = verify_map(
        &map,
        &changed(&["ui/chips.rs"]),
        "bbb2222",
        "2026-12-19T12:00:00Z",
        &|_row| Outcome::NotDefect {
            rationale: "chips intentionally link to the origin, not the host".to_string(),
        },
    );

    assert!(!report.has_regressions(), "by design, so nothing to file");
    assert_eq!(
        next.row("ui.chips.link-host").unwrap().outcome,
        Some(Outcome::NotDefect {
            rationale: "chips intentionally link to the origin, not the host".to_string(),
        })
    );

    // A later run sees the annotation already on the row and files
    // nothing either — the operator classifies a row once.
    let (_, again) = verify_map(
        &next,
        &changed(&["ui/chips.rs"]),
        "bbb2222",
        "2026-12-19T13:00:00Z",
        &|_row| Outcome::Fail,
    );
    assert!(
        !again.has_regressions(),
        "a row classified by design is never re-filed"
    );
}

/// Pitfall 3 at the state-machine level: the annotation itself carries
/// its rationale, and the reason a fail was not filed is recorded.
#[test]
fn not_defect_carries_its_rationale() {
    let row = passing_row("ui.chips.link-host", "aaa1111");
    let applied = apply_outcome(
        &row,
        Some(&Outcome::Pass),
        Outcome::NotDefect {
            rationale: "https://example.test/adr/7".to_string(),
        },
        expected_text(&row),
        "observed".to_string(),
        "aaa1111".to_string(),
        "bbb2222".to_string(),
    );
    assert!(applied.regression.is_none());
    assert!(applied.outcome.is_not_defect());
    assert_eq!(
        applied.outcome.rationale(),
        Some("https://example.test/adr/7")
    );
    assert_eq!(
        Outcome::NotDefect {
            rationale: String::new()
        }
        .as_str(),
        "not-defect"
    );
}

/// Pitfall 4: evidence pinned to a stale code hash is rejected, and the
/// row is re-verified against current code. Without the pin, evidence
/// drifts from the code under test and regression detection is unreliable.
#[test]
fn stale_baseline_evidence_is_rejected() {
    let map = map_with(vec![passing_row("ui.chips.link-host", "aaa1111")]);
    let row = map.row("ui.chips.link-host").unwrap();

    assert!(is_stale(row, "bbb2222"), "the pin does not match the tree");
    assert!(!is_stale(row, "aaa1111"));
    assert_eq!(pinned_to(row), Some("aaa1111"));

    // A row whose code did not change but whose pin is stale is still
    // re-verified: trusting the old outcome would be the failure.
    let (_, report) = verify_map(
        &map,
        &changed(&[]),
        "bbb2222",
        "2026-12-19T12:00:00Z",
        &|_row| Outcome::Pass,
    );
    assert_eq!(report.reverified, vec!["ui.chips.link-host".to_string()]);
    assert_eq!(report.results.len(), 1, "stale evidence forces a run");
    assert!(report.results[0].was_stale);
    assert!(render_report(&report).contains("Re-verified"));

    // And the stale rows are enumerable before the run.
    assert_eq!(map.stale_rows("bbb2222").len(), 1);
    assert!(
        map.stale_rows("aaa1111").is_empty(),
        "current pin, nothing stale"
    );
}

/// A row that was never verified is unverified, not stale: it has no
/// evidence to drift, but it still has to run.
#[test]
fn an_unverified_row_runs_and_pins() {
    let mut row = FeatureRow::new(
        "engine.retry.backoff",
        "retries back off",
        vec!["engine/".into()],
    );
    row.outcome = None;
    let map = map_with(vec![row]);

    let (next, report) = verify_map(
        &map,
        &changed(&[]),
        "aaa1111",
        "2026-12-19T12:00:00Z",
        &|_row| Outcome::Pass,
    );

    assert_eq!(report.results.len(), 1, "an unverified row still runs");
    assert!(
        report.reverified.is_empty(),
        "no pin means no drift, so it is not a stale-evidence case"
    );
    assert!(!report.results[0].was_stale, "never verified, not drifted");
    assert_eq!(
        pinned_to(next.row("engine.retry.backoff").unwrap()),
        Some("aaa1111"),
        "the first real evidence pins the row"
    );
}

/// The map file round-trips: what the daily run writes is what the next
/// run reads, including the outcome, the rationale and the pin.
#[test]
fn map_file_round_trips() {
    let mut row = passing_row("ui.chips.link-host", "aaa1111");
    row.stack = Some("docker compose up".to_string());
    row.outcome = Some(Outcome::NotDefect {
        rationale: "by design: see ADR-0007".to_string(),
    });
    let map = map_with(vec![row]);

    let text = render_map(&map);
    let parsed = parse_map(&text).expect("the rendered map must parse");

    assert_eq!(parsed.version, MAP_VERSION);
    let row = parsed.row("ui.chips.link-host").unwrap();
    assert_eq!(row.description, "UI chips link to the configured host");
    assert_eq!(row.paths, vec!["ui/".to_string()]);
    assert_eq!(row.assertions.len(), 1);
    assert_eq!(
        row.assertions[0].check,
        "cargo test -p spiral-ui chips_link_host"
    );
    assert_eq!(row.stack.as_deref(), Some("docker compose up"));
    assert_eq!(pinned_to(row), Some("aaa1111"));
    assert_eq!(
        row.outcome,
        Some(Outcome::NotDefect {
            rationale: "by design: see ADR-0007".to_string()
        })
    );
}

/// A map at another schema version is refused, not half-read: rows that
/// did not parse would otherwise look like rows that passed.
#[test]
fn an_unsupported_map_version_is_refused() {
    let err = parse_map("version: 99\nrows: {}\n").unwrap_err();
    assert!(
        format!("{err}").contains("99"),
        "the error names the version"
    );

    let err = parse_map("version: not-a-number\nrows: {}\n").unwrap_err();
    assert!(format!("{err}").contains("version") || format!("{err}").contains("malformed"));
}

/// Acceptance criterion 12: one daily maintenance cycle against a map
/// holding a known regression, a known blocked scenario and a known
/// not-defect behavior — and every outcome lands in the right bucket.
#[test]
fn full_daily_cycle_classifies_every_scenario() {
    let mut regressed = passing_row("ui.chips.link-host", "aaa1111");
    regressed.paths = vec!["ui/".to_string()];

    let mut blocked = passing_row("intake.webhook.signature", "aaa1111");
    blocked.paths = vec!["intake/".to_string()];

    let mut by_design = passing_row("ui.chips.label-case", "aaa1111");
    by_design.paths = vec!["ui/".to_string()];

    let mut healthy = passing_row("engine.retry.backoff", "aaa1111");
    healthy.paths = vec!["engine/".to_string()];

    let map = map_with(vec![regressed, blocked, by_design, healthy]);

    // One run, four rows whose code all moved, four different outcomes.
    let (next, report) = verify_map(
        &map,
        &changed(&["ui/chips.rs", "intake/webhook.rs", "engine/retry.rs"]),
        "bbb2222",
        "2026-12-19T12:00:00Z",
        &|row| match row.id.as_str() {
            "ui.chips.link-host" => Outcome::Fail,
            "intake.webhook.signature" => Outcome::Blocked,
            "ui.chips.label-case" => Outcome::NotDefect {
                rationale: "labels are intentionally lowercased".to_string(),
            },
            _ => Outcome::Pass,
        },
    );

    // Pitfall 1: the regression is filed, with its baseline.
    assert_eq!(report.regressions.len(), 1);
    assert_eq!(report.regressions[0].feature, "ui.chips.link-host");
    assert_eq!(report.regressions[0].baseline, "aaa1111");

    // Pitfall 2: the blocked row is surfaced, not skipped.
    assert_eq!(report.blocked, vec!["intake.webhook.signature".to_string()]);
    assert_eq!(next.blocked_rows().len(), 1);
    assert_eq!(blocked_events(&report, &next).len(), 1);

    // Pitfall 3: the by-design deviation filed nothing.
    assert!(
        !report
            .regressions
            .iter()
            .any(|r| r.feature == "ui.chips.label-case"),
        "by design, so nothing filed"
    );

    // Pitfall 4: every row was pinned to aaa1111 and the tree moved, so
    // all four were re-verified against the current state.
    assert_eq!(report.reverified.len(), 4);
    assert_eq!(report.passed(), vec!["engine.retry.backoff"]);

    // The map on disk reflects the run: fresh pins, recorded outcomes.
    assert_eq!(
        pinned_to(next.row("ui.chips.link-host").unwrap()),
        Some("bbb2222")
    );
    assert_eq!(
        pinned_to(next.row("intake.webhook.signature").unwrap()),
        Some("aaa1111")
    );

    // The rendered report names every scenario, including the hole.
    let rendered = render_report(&report);
    assert!(rendered.contains("Regressions filed"));
    assert!(rendered.contains("Blocked"));
    assert!(rendered.contains("Re-verified"));
}

/// A retired row is kept as history but never re-verified: the map is a
/// record of what the factory believed, not only of what it believes now.
#[test]
fn a_retired_row_is_not_reverified() {
    let mut row = passing_row("ui.chips.link-host", "aaa1111");
    row.active = false;
    let map = map_with(vec![row]);

    let (_, report) = verify_map(
        &map,
        &changed(&["ui/chips.rs"]),
        "bbb2222",
        "2026-12-19T12:00:00Z",
        &|_row| Outcome::Fail,
    );

    assert!(report.results.is_empty(), "a retired row stays retired");
    assert!(map.blocked_rows().is_empty());
    assert!(map.failing_rows().is_empty());
}

/// A duplicate identifier in the map file is an error, not a silent
/// overwrite: two rows claiming one id would hide one of them.
#[test]
fn a_duplicate_row_id_is_refused() {
    let text = "version: 1\nrows:\n  ui.chips:\n    description: a\n    paths: []\n    assertions: []\n    active: true\n  ui.chips:\n    description: b\n    paths: []\n    assertions: []\n    active: true\n";
    let err = parse_map(text).unwrap_err();
    assert!(format!("{err}").contains("ui.chips"));
}

/// An empty map renders and parses, so a repository can adopt the map
/// without seeding it.
#[test]
fn an_empty_map_round_trips() {
    let map = FeatureMap::new();
    let parsed = parse_map(&render_map(&map)).expect("an empty map must parse");
    assert!(parsed.rows.is_empty());
    assert_eq!(parsed.version, MAP_VERSION);
}
