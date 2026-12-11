//! `spiral_core::release` decision tests (ADR-0001 D7, issue #33): all
//! six conditions hold a `Ship` and report their reasons, together;
//! `next_tag` and `glob_match` behave as the issue names them; a `Ship`
//! carries the tag, the items in order, and the notes. Pure throughout:
//! data in, decision out (ADR-0001 D2 — the crate-wide purity gate in
//! `purity.rs` scans `release.rs` too).

use spiral_core::decide::{Action, Capability};
use spiral_core::factory::Factory;
use spiral_core::release::{
    glob_match, next_tag, release_decision, ReleaseDecision, ReleaseInput, SOAK_PASSED,
};
use spiral_core::span::ItemRef;
use spiral_core::state::{fold, ItemState, ItemView};
use spiral_core::verify::Overall;
use std::collections::BTreeMap;

/// The `now` of the decision tests: `2026-12-11T10:00:00Z`.
const NOW: &str = "2026-12-11T10:00:00Z";

/// The factory the decision tests read: one target (`octo/sp`,
/// `release = "tag"`), the D7 quiet window of five minutes, one soak
/// path. Parsed with `Factory::parse`, so the tests also prove
/// `soak_paths` parses on `[[target]]`.
fn factory() -> Factory {
    let text = r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]
verify = "off"
release = "shadow"
rollback = "off"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10

[improve]
max_open = 5
trial_items = 2

[frozen]
paths = ["scripts/ci.sh"]

[[target]]
repo = "octo/sp"
default_branch = "master"
release = "tag"
cd = false
soak_paths = ["nyx-agent/**"]
"#;
    Factory::parse(text).expect("the test factory parses")
}

/// A view of `item` in the release's candidate shape — `Merged`,
/// unreleased, with the newest verdict read (`None`: none yet).
fn candidate(item: &ItemRef, verdict: Option<Overall>) -> (ItemRef, ItemView) {
    (
        item.clone(),
        ItemView {
            item: Some(item.clone()),
            state: Some(ItemState::Merged),
            unreleased: true,
            verdict,
            ..ItemView::default()
        },
    )
}

/// A merged, unreleased item whose newest verdict is `pass`.
fn merged(item: &str) -> (ItemRef, ItemView) {
    let item: ItemRef = item.parse().expect("owner/repo#issue");
    candidate(&item, Some(Overall::Pass))
}

/// A verdict span: the fold reads `attrs.overall` (issue #33 wires the
/// fold to record it; these tests read views straight, one fold test
/// below checks the wiring).
fn verdict_span(item: &ItemRef, ts: &str, overall: &str) -> spiral_core::span::Span {
    use spiral_core::span::{span_id, Span, Stage};
    let mut attrs = serde_json::Map::new();
    attrs.insert("overall".into(), serde_json::json!(overall));
    Span::new(
        span_id("spiral", &format!("verdict:{overall}")),
        ts.into(),
        Some(item.clone()),
        Some(1),
        Stage::Verify,
        "verdict",
        "spiral",
        "v0",
        attrs,
    )
}

/// A soak_passed span: the fold leaves the state unchanged; the
/// decision reads the kind from the span history (issue #33).
fn soak_span(item: &ItemRef, ts: &str) -> spiral_core::span::Span {
    use spiral_core::span::{span_id, Span, Stage};
    Span::new(
        span_id("spiral", "soak:1"),
        ts.into(),
        Some(item.clone()),
        Some(1),
        Stage::Release,
        SOAK_PASSED,
        "external",
        "v0",
        serde_json::Map::new(),
    )
}

/// An input with the green defaults: CI `success`, no tags, no
/// rollback, no soak paths touched; the caller overrides what it tests.
fn input(views: Vec<(ItemRef, ItemView)>) -> ReleaseInput {
    ReleaseInput {
        target: factory().target[0].clone(),
        views,
        default_branch_ci: "success".into(),
        last_rollback_ts: None,
        changed_files: BTreeMap::new(),
        soaked_items: Vec::new(),
        existing_tags: Vec::new(),
        now: NOW.into(),
    }
}

fn hold_reasons(decision: ReleaseDecision) -> Vec<String> {
    match decision {
        ReleaseDecision::Hold { reasons } => reasons,
        ReleaseDecision::Ship { tag, .. } => panic!("expected a Hold, got {tag}"),
    }
}

fn ship(decision: ReleaseDecision) -> (String, Vec<ItemRef>, String) {
    match decision {
        ReleaseDecision::Ship { tag, items, notes } => (tag, items, notes),
        ReleaseDecision::Hold { reasons } => panic!("expected a Ship, got reasons {reasons:?}"),
    }
}

// -- glob_match -------------------------------------------------------------

#[test]
fn glob_stars_match_one_segment_and_dstars_any() {
    assert!(glob_match("nyx-agent/**", "nyx-agent/src/a.rs"));
    assert!(!glob_match("*.md", "docs/a.md"));
    assert!(glob_match("docs/*.md", "docs/a.md"));
    // `*` stays within its segment.
    assert!(!glob_match("docs/*.md", "docs/sub/a.md"));
    // `**` at the middle, and the empty rest.
    assert!(glob_match("src/**/tests/a.rs", "src/agent/tests/a.rs"));
    assert!(glob_match("src/**/tests/a.rs", "src/tests/a.rs"));
    assert!(glob_match("nyx-agent/**", "nyx-agent"));
    assert!(!glob_match("nyx-agent/**", "other/src/a.rs"));
    // A literal pattern matches itself and nothing else.
    assert!(glob_match("Cargo.toml", "Cargo.toml"));
    assert!(!glob_match("Cargo.toml", "src/Cargo.toml"));
    // `*` eats a whole segment, not just a suffix.
    assert!(glob_match("*", "a.rs"));
    assert!(!glob_match("*", "src/a.rs"));
}

// -- next_tag ---------------------------------------------------------------

#[test]
fn next_tag_starts_at_v0_1_0_and_bumps_the_patch() {
    assert_eq!(next_tag(&[]), "v0.1.0");
    assert_eq!(next_tag(&["v1.2.3".to_string()]), "v1.2.4");
    assert_eq!(next_tag(&["v0.0.0".to_string()]), "v0.0.1");
}

#[test]
fn next_tag_picks_the_highest_by_number_not_by_string() {
    // String order would say "v0.9.0" > "v0.10.0"; number order is not.
    assert_eq!(
        next_tag(&["v0.10.0".to_string(), "v0.9.0".to_string()]),
        "v0.10.1"
    );
    assert_eq!(
        next_tag(&["v1.9.0".to_string(), "v2.0.0".to_string()]),
        "v2.0.1"
    );
}

#[test]
fn next_tag_ignores_other_forms() {
    assert_eq!(
        next_tag(&[
            "v1.2.3".to_string(),
            "v2".to_string(),
            "release-1".to_string(),
            "v0.1".to_string(),
            "v1.2.3-rc1".to_string(),
            "".to_string(),
        ]),
        "v1.2.4"
    );
}

// -- the six conditions ------------------------------------------------------

#[test]
fn hold_when_the_target_policies_release_none() {
    let mut factory = factory();
    factory.target[0].release = "none".into();
    let input = ReleaseInput {
        target: factory.target[0].clone(),
        ..input(vec![merged("octo/sp#7")])
    };
    let reasons = hold_reasons(release_decision(&input, &factory));
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("release = none")),
        "the none-policy reason is named: {reasons:?}"
    );
}

#[test]
fn hold_when_no_item_is_merged_and_unreleased() {
    // Seen only: not a candidate.
    let seen = ItemView {
        state: Some(ItemState::Seen),
        ..ItemView::default()
    };
    let seen_item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
    let input = input(vec![(seen_item, seen)]);
    let reasons = hold_reasons(release_decision(&input, &factory()));
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("no merged and unreleased item")),
        "the no-candidate reason is named: {reasons:?}"
    );
}

#[test]
fn hold_when_an_item_of_another_target_is_the_only_candidate() {
    // `other/repo#7` is merged and unreleased, but the target is
    // `octo/sp`: nothing of its repo waits.
    let input = input(vec![merged("other/repo#7")]);
    let reasons = hold_reasons(release_decision(&input, &factory()));
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("no merged and unreleased item")),
        "another repo's item is not this target's: {reasons:?}"
    );
}

#[test]
fn hold_when_the_default_branch_ci_is_not_success() {
    for (ci, name) in [
        ("failure", "failure"),
        ("pending", "pending"),
        ("unknown", "unknown"),
        ("", "unknown"), // an unreadable answer reads as unknown
    ] {
        let input = ReleaseInput {
            default_branch_ci: ci.into(),
            ..input(vec![merged("octo/sp#7")])
        };
        let reasons = hold_reasons(release_decision(&input, &factory()));
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains(name) && reason.contains("not success")),
            "the CI reason names {name}: {reasons:?}"
        );
    }
}

#[test]
fn hold_when_an_items_latest_verdict_is_not_pass() {
    // A merged but re-broken item: its newest verdict is `fail`.
    let item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
    let input = input(vec![candidate(&item, Some(Overall::Fail))]);
    let reasons = hold_reasons(release_decision(&input, &factory()));
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("latest verdict is fail")),
        "the failing verdict reason is named: {reasons:?}"
    );
}

#[test]
fn hold_when_an_item_has_no_verdict_at_all() {
    let item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
    let input = input(vec![candidate(&item, None)]);
    let reasons = hold_reasons(release_decision(&input, &factory()));
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("no verdict yet")),
        "the no-verdict reason is named: {reasons:?}"
    );
}

#[test]
fn a_skipped_latest_verdict_still_ships() {
    let item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
    let decision = release_decision(
        &input(vec![candidate(&item, Some(Overall::Skipped))]),
        &factory(),
    );
    let (tag, items, notes) = ship(decision);
    assert_eq!(tag, "v0.1.0");
    assert_eq!(items, vec!["octo/sp#7".parse().expect("owner/repo#issue")]);
    assert_eq!(notes, "- octo/sp#7");
}

#[test]
fn hold_while_a_rollback_is_inside_the_quiet_window() {
    // Two minutes before `now` — inside the 5-minute window.
    let input = ReleaseInput {
        last_rollback_ts: Some("2026-12-11T09:58:00Z".into()),
        ..input(vec![merged("octo/sp#7")])
    };
    let reasons = hold_reasons(release_decision(&input, &factory()));
    assert!(
        reasons.iter().any(|reason| reason.contains("quiet")),
        "the quiet-window reason is named: {reasons:?}"
    );
}

#[test]
fn hold_at_exact_quiet_minutes_and_ship_after() {
    let base = input(vec![merged("octo/sp#7")]);
    // Exactly the window's edge is still within it.
    let edge = ReleaseInput {
        last_rollback_ts: Some("2026-12-11T09:55:00Z".into()),
        ..base.clone()
    };
    let reasons = hold_reasons(release_decision(&edge, &factory()));
    assert!(
        reasons.iter().any(|reason| reason.contains("quiet")),
        "the window's edge is inside: {reasons:?}"
    );
    // One second past it ships.
    let past = ReleaseInput {
        last_rollback_ts: Some("2026-12-11T09:54:59Z".into()),
        ..base
    };
    let _ = ship(release_decision(&past, &factory()));
}

#[test]
fn hold_until_the_soaked_item_has_its_soak_passed_span() {
    // The candidate touched a soak path; no soak span yet: hold names
    // the item and the soak.
    let item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
    let mut files = BTreeMap::new();
    files.insert(
        item.clone(),
        vec!["rust/x.rs".to_string(), "nyx-agent/src/a.rs".to_string()],
    );
    let unsoaked = ReleaseInput {
        changed_files: files,
        ..input(vec![merged("octo/sp#7")])
    };
    let reasons = hold_reasons(release_decision(&unsoaked, &factory()));
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("soak") && reason.contains("octo/sp#7")),
        "the soak reason names the item: {reasons:?}"
    );

    // A file that matches no soak path is free of the condition.
    let mut files = BTreeMap::new();
    files.insert(item.clone(), vec!["rust/x.rs".to_string()]);
    let no_soak_touch = ReleaseInput {
        changed_files: files,
        ..input(vec![merged("octo/sp#7")])
    };
    let _ = ship(release_decision(&no_soak_touch, &factory()));

    // Soaked: with the item in `soaked_items` (the edge gathers it from
    // the item's `soak_passed` spans), the same candidate ships —
    // notes and tag intact.
    let mut files = BTreeMap::new();
    files.insert(item.clone(), vec!["nyx-agent/src/a.rs".to_string()]);
    let soaked = ReleaseInput {
        changed_files: files,
        soaked_items: vec![item.clone()],
        ..input(vec![candidate(&item, Some(Overall::Pass))])
    };
    let (tag, items, notes) = ship(release_decision(&soaked, &factory()));
    assert_eq!(tag, "v0.1.0");
    assert_eq!(items, vec![item.clone()]);
    assert_eq!(notes, "- octo/sp#7");
    // The soak span itself never flips the state — only the release
    // does: a merged item's spans with a soak span on top (the wiring
    // the decision's callers gather) still fold to `Merged` +
    // unreleased.
    let merged_before_soak = fold(&[
        verdict_span(&item, "2026-12-10T10:00:00Z", "pass"),
        merged_span(&item, "2026-12-10T11:00:00Z"),
        soak_span(&item, "2026-12-10T12:00:00Z"),
    ]);
    assert_eq!(merged_before_soak.state, Some(ItemState::Merged));
    assert!(merged_before_soak.unreleased);
}

/// A `pr_merged` span — the kind the fold answers `Merged` and the
/// unreleased flag to (the state a release waits on).
fn merged_span(item: &ItemRef, ts: &str) -> spiral_core::span::Span {
    use spiral_core::span::{span_id, Span, Stage};
    Span::new(
        span_id("spiral", "pr_merged:1"),
        ts.into(),
        Some(item.clone()),
        Some(1),
        Stage::Merge,
        "pr_merged",
        "ingest",
        "v0",
        serde_json::Map::new(),
    )
}

// -- all reasons together ----------------------------------------------------

#[test]
fn all_unmet_conditions_report_their_reasons_together() {
    // Four failures at once: the policy is `none`, no CI success, a
    // soak touch without a soak span, and no verdict.
    let item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
    let mut factory = factory();
    factory.target[0].release = "none".into();
    let mut files = BTreeMap::new();
    files.insert(item.clone(), vec!["nyx-agent/src/a.rs".to_string()]);
    let input = ReleaseInput {
        target: factory.target[0].clone(),
        views: vec![(
            item.clone(),
            ItemView {
                state: Some(ItemState::Merged),
                unreleased: true,
                ..ItemView::default()
            },
        )],
        default_branch_ci: "pending".into(),
        last_rollback_ts: None,
        changed_files: files,
        soaked_items: Vec::new(),
        existing_tags: Vec::new(),
        now: NOW.into(),
    };
    let reasons = hold_reasons(release_decision(&input, &factory));
    assert_eq!(reasons.len(), 4, "every unmet condition, together");
    assert!(reasons.iter().any(|r| r.contains("release = none")));
    assert!(reasons.iter().any(|r| r.contains("not success")));
    assert!(reasons.iter().any(|r| r.contains("soak")));
    assert!(reasons.iter().any(|r| r.contains("no verdict yet")));
}

// -- the Ship -----------------------------------------------------------------

#[test]
fn ship_names_the_next_tag_the_items_and_the_notes() {
    let a: ItemRef = "octo/sp#3".parse().expect("owner/repo#issue");
    let b: ItemRef = "octo/sp#11".parse().expect("owner/repo#issue");
    let input = ReleaseInput {
        existing_tags: vec!["v1.2.3".to_string()],
        ..input(vec![merged("octo/sp#11"), merged("octo/sp#3")])
    };
    let (tag, items, notes) = ship(release_decision(&input, &factory()));
    assert_eq!(tag, "v1.2.4");
    // The shipped items are in item order, not view order.
    assert_eq!(items, vec![a, b]);
    // The notes are the items, one per line, as `- owner/repo#n`.
    assert_eq!(notes, "- octo/sp#3\n- octo/sp#11");
}

#[test]
fn the_fold_records_the_latest_verdict_the_decision_reads() {
    // The wiring of issue #33 into the fold: the view's `verdict` is
    // the newest verdict span's overall.
    let item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
    let view = fold(&[
        verdict_span(&item, "2026-12-10T09:00:00Z", "fail"),
        verdict_span(&item, "2026-12-10T10:00:00Z", "pass"),
    ]);
    assert_eq!(view.verdict, Some(Overall::Pass));
    let view = fold(&[verdict_span(&item, "2026-12-10T10:00:00Z", "error")]);
    assert_eq!(view.verdict, Some(Overall::Error));
    // A kindless span list leaves it unset.
    let view = fold(&[]);
    assert_eq!(view.verdict, None);
}

// -- the PublishRelease action ------------------------------------------------

#[test]
fn publish_release_is_a_release_action_with_the_once_tag_key() {
    let first: ItemRef = "octo/sp#3".parse().expect("owner/repo#issue");
    let second: ItemRef = "octo/sp#11".parse().expect("owner/repo#issue");
    let action = Action::PublishRelease {
        repo: "octo/sp".into(),
        tag: "v1.2.4".into(),
        target_sha: "abc123".into(),
        notes: "- octo/sp#3\n- octo/sp#11".into(),
        items: vec![first.clone(), second.clone()],
    };
    assert_eq!(action.capability(), Capability::Release);
    assert_eq!(action.key(), "release:octo/sp:v1.2.4");
    // The trace anchor is the first item, the decision's stable order.
    assert_eq!(action.item(), Some(&first));
}
