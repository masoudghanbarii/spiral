//! Stuck-work-item detector tests (issue #241): one regression per
//! pitfall — the mergeable-but-unmerged flag, the blocked-state
//! first-class threshold, stale-item detection, the aggregate reporting
//! and the alert cooldown. Pure fakes only: timestamps are hand-stamped
//! and the eval is deterministic.

use serde_json::json;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState, ItemView};
use spiral_core::stuck::{
    aggregate_json, cooldown_allows, detect_stuck, stuck_alert_span, StuckConfig, StuckReason,
    DEFAULT_COOLDOWN_MINUTES, DEFAULT_STALENESS_MINUTES, DEFAULT_THRESHOLD_MINUTES,
};

const ITEM: &str = "masoudghanbarii/spiral#241";

fn item_ref() -> ItemRef {
    ITEM.parse().expect("item ref")
}

/// One span of the test item with a timestamp + kind + attrs.
fn sp(ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().unwrap()),
        Some(11),
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// Fold a trace into the view the detector consumes.
fn view_of(spans: &[Span]) -> Vec<ItemView> {
    vec![fold(spans)]
}

fn cfg() -> StuckConfig {
    StuckConfig::default()
}

// ── pitfall 1: mergeable-but-unmerged ────────────────────────────────────

/// Verifying is a transient state: CI passed (pr_opened → verifier span),
/// but the merge never lands — the threshold fires when it elapses, and
/// NOT before.
#[test]
fn verifying_item_pasts_threshold_is_flagged_after_but_not_before() {
    let spans = vec![
        sp("2026-12-12T09:00:00Z", "queued", json!({})),
        sp(
            "2026-12-12T09:01:00Z",
            "pr_opened",
            json!({"pr": 71, "sha": "abc123"}),
        ),
    ];
    // Threshold is 120m by default; the sweep runs 2h30m after the merge
    // entered verifying.
    let view = view_of(&spans);
    let before = detect_stuck(&view, &cfg(), "2026-12-12T10:00:00Z");
    assert!(
        before.flagged.is_empty(),
        "under the threshold: nothing flags (got {:?})",
        before.flagged
    );

    let after = detect_stuck(&view, &cfg(), "2026-12-12T11:34:00Z");
    let hit = after
        .flagged
        .iter()
        .find(|f| f.item.to_string() == ITEM)
        .expect("the mergeable-but-unmerged item flags past the threshold");
    assert_eq!(hit.state, "verifying");
    assert_eq!(hit.reason, StuckReason::ThresholdExceeded);
    assert_eq!(
        hit.threshold_seconds,
        (DEFAULT_THRESHOLD_MINUTES * 60) as i64
    );
    assert!(hit.elapsed_seconds > hit.threshold_seconds);
    // A fresh item is NOT flagged (the pre-threshold branch also covered).
    assert!(before.flagged.is_empty());
}

// ── pitfall 2: blocked state is first-class ─────────────────────────────

/// ReviewPending (the human review gate) is its own transient state with
/// its own threshold: the detector flags it after the review threshold
/// elapses — even though CI passed long before.
#[test]
fn review_pending_block_is_first_class_and_flags() {
    let spans = vec![
        sp("2026-12-11T00:00:00Z", "queued", json!({})),
        sp(
            "2026-12-11T00:01:00Z",
            "pr_opened",
            json!({"pr": 72, "sha": "dd01"}),
        ),
        {
            // The fold reads review state only from `spiral`-source spans.
            let span = sp(
                "2026-12-11T00:10:00Z",
                "review_requested",
                json!({"sha": "dd01", "reviewer": "ada", "token": "r1-dd01"}),
            );
            let mut span = span;
            span.source = "spiral".into();
            span
        },
    ];
    // An explicit per-state threshold: 60 minutes for review_pending.
    let cfg = StuckConfig {
        building_minutes: None,
        verifying_minutes: None,
        review_pending_minutes: Some(60),
        staleness_minutes: None,
        cooldown_minutes: None,
        pr_stall_minutes: None,
        pr_grace_minutes: None,
    };
    // 90 minutes in review-pending: flags (the explicit threshold applies).
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::ReviewPending));
    let report = detect_stuck(&view_of(&spans), &cfg, "2026-12-11T01:30:00Z");
    assert!(report.flagged.iter().any(|f| f.state == "review_pending"));

    // 30 minutes in: silent.
    let early = detect_stuck(&view_of(&spans), &cfg, "2026-12-11T00:40:00Z");
    assert!(early.flagged.is_empty(), "below the explicit threshold");
}

// ── pitfall 3: stale item flags even under the threshold ────────────────

/// A building item whose newest activity is older than the staleness
/// window but whose state threshold has NOT elapsed (a short building
/// threshold + long staleness? No — staleness is the LONGER window by
/// contract; the stale pitfall is the inverse layout: an explicit LONG
/// building threshold with a SHORT staleness window).
#[test]
fn stale_item_flags_with_explicit_long_threshold_and_short_window() {
    let spans = vec![
        sp("2026-12-12T08:00:00Z", "queued", json!({})),
        sp("2026-12-12T08:02:00Z", "run_started", json!({})),
    ];
    // Building threshold 24h (long), staleness window 30m (short): an item
    // 1h old is below the threshold but PAST the staleness window.
    let cfg = StuckConfig {
        building_minutes: Some(24 * 60),
        verifying_minutes: None,
        review_pending_minutes: None,
        staleness_minutes: Some(30),
        cooldown_minutes: None,
        pr_stall_minutes: None,
        pr_grace_minutes: None,
    };
    let report = detect_stuck(&view_of(&spans), &cfg, "2026-12-12T09:00:00Z");
    let hit = report.flagged.first().expect("the stale item flags");
    assert_eq!(hit.reason, StuckReason::Stale);
    assert_eq!(hit.state, "building");
    // The staleness window is what the item crossed: elapsed past it, but
    // still below the state threshold (the pitfall's shape). The flagged
    // `threshold_seconds` is the window itself — what the item actually
    // crossed.
    assert!(hit.elapsed_seconds >= hit.threshold_seconds);
    assert!(hit.threshold_seconds == cfg.staleness_seconds());
    assert!(hit.elapsed_seconds < cfg.threshold_seconds(&ItemState::Building));
}

// ── pitfall 4: aggregate reporting ───────────────────────────────────────

/// Multiple stalled items: the aggregates count by state, and the JSON
/// exposes flagged/by_state/by_bucket the API and dashboard read.
#[test]
fn aggregate_report_counts_by_state_and_bucket() {
    let mk = |name: &str, ts: &str| {
        let t = name.parse::<ItemRef>().expect("ref");
        vec![
            Span::new(
                span_id("daemon", &format!("{t}:{ts}")),
                ts.into(),
                Some(t.clone()),
                Some(11),
                Stage::Intake,
                "queued",
                "daemon",
                "3fa9c1e2b7d0",
                Default::default(),
            ),
            Span::new(
                span_id("daemon", &format!("{t}:{ts}:pr")),
                ts.into(),
                Some(t),
                Some(11),
                Stage::Intake,
                "pr_opened",
                "daemon",
                "3fa9c1e2b7d0",
                json!({"pr": 1, "sha": "aa"}).as_object().cloned().unwrap(),
            ),
        ]
    };
    let a = mk("masoudghanbarii/spiral#91", "2026-12-12T09:00:00Z"); // verifying, long past
    let b = mk("masoudghanbarii/spiral#92", "2026-12-12T10:00:00Z"); // verifying, 1h+ past
    let mut views = view_of(&a);
    views.extend(view_of(&b));

    let report = detect_stuck(&views, &cfg(), "2026-12-12T12:01:00Z");
    assert_eq!(report.flagged.len(), 2);
    assert_eq!(report.by_state.get("verifying"), Some(&2));
    // Bucketing: item A is 1h+ past its threshold (≤3h), item B ≤1h.
    assert!(report.by_bucket.contains_key("<=1h"));
    assert!(report.by_bucket.contains_key("<=3h"));

    // The JSON the API exposes carries all three shapes.
    let json = aggregate_json(&report);
    assert_eq!(json["flagged"], json!(2));
    assert_eq!(json["by_state"]["verifying"], json!(2));
}

// ── pitfall 5: alert fatigue (cooldown dedup) ────────────────────────────

/// The cooldown suppresses re-alerts inside the window: the same item sweep
/// twice inside the cooldown records ONE alert (the id repeats and the
/// store dedups; also the cooldown_allows gate denies the second emit).
#[test]
fn cooldown_dedups_realerts_inside_the_window() {
    // A verifying item stuck for 3h; cooldown 4h.
    let spans = vec![
        sp("2026-12-12T09:00:00Z", "queued", json!({})),
        sp(
            "2026-12-12T09:05:00Z",
            "pr_opened",
            json!({"pr": 73, "sha": "f00d"}),
        ),
    ];
    let report = detect_stuck(&view_of(&spans), &cfg(), "2026-12-12T12:10:00Z");
    let hit = report.flagged.first().expect("the stuck item");

    // First sweep: the alert span stamps.
    // Sweep epochs: 12:10, 13:10 (+1h), 17:10 (+5h).
    let e1 = spiral_core::watch::ts_epoch("2026-12-12T12:10:00Z").unwrap();
    let e2 = spiral_core::watch::ts_epoch("2026-12-12T13:10:00Z").unwrap();
    let e3 = spiral_core::watch::ts_epoch("2026-12-12T17:10:00Z").unwrap();
    let first = stuck_alert_span(
        &item_ref(),
        hit,
        cfg().cooldown_seconds(),
        e1,
        "2026-12-12T12:10:00Z",
        "v1",
    );
    // Second sweep 1h later: same id → the store's id dedup treats it as a
    // duplicate (the bucket key repeats inside the window).
    let second = stuck_alert_span(
        &item_ref(),
        hit,
        cfg().cooldown_seconds(),
        e2,
        "2026-12-12T13:10:00Z",
        "v1",
    );
    assert_eq!(first.id, second.id, "same id inside the cooldown bucket");

    // Outside the window (5h later, cooldown 4h): a fresh id → fresh alert.
    let third = stuck_alert_span(
        &item_ref(),
        hit,
        cfg().cooldown_seconds(),
        e3,
        "2026-12-12T17:10:00Z",
        "v1",
    );
    assert_ne!(
        first.id, third.id,
        "outside the window a fresh alert stamps"
    );

    // The gate agrees: denied inside, allowed outside.
    assert!(!cooldown_allows(
        Some("2026-12-12T12:10:00Z"),
        cfg().cooldown_seconds(),
        "2026-12-12T13:10:00Z"
    ));
    assert!(cooldown_allows(
        Some("2026-12-12T12:10:00Z"),
        cfg().cooldown_seconds(),
        "2026-12-12T17:10:00Z"
    ));
    // Unreadable prior ts fails open (never suppress on missing data).
    assert!(cooldown_allows(
        Some("garbage"),
        cfg().cooldown_seconds(),
        "2026-12-12T12:11:00Z"
    ));
    // The default cooldown is 4h.
    assert_eq!(DEFAULT_COOLDOWN_MINUTES, 240);
    // The default staleness window is 3h.
    assert_eq!(DEFAULT_STALENESS_MINUTES, 180);
    // The default threshold is 2h.
    assert_eq!(DEFAULT_THRESHOLD_MINUTES, 120);
}

// ── issue #212: the PR stall (mergeable-but-unmerged, fleet level) ──────

use spiral_core::stuck::{detect_pr_stall, pr_stall_alert_span, StallVerdict};

/// No open PR → nothing to flag: an empty trace, a resolved PR and a
/// PR-less trace all read None.
#[test]
fn no_open_pr_is_no_stall() {
    let empty: Vec<Span> = Vec::new();
    assert!(detect_pr_stall(&empty, 3600, 900, "2026-12-14T12:00:00Z").is_none());

    // A PR opened and merged: resolved, not a stall whatever its age.
    let merged = vec![
        sp(
            "2026-12-14T09:00:00Z",
            "pr_opened",
            json!({"pr": 71, "sha": "abc123"}),
        ),
        sp(
            "2026-12-14T09:10:00Z",
            "ci_completed",
            json!({"pr": 71, "sha": "abc123", "conclusion": "success"}),
        ),
        sp("2026-12-14T10:00:00Z", "pr_merged", json!({"pr": 71})),
    ];
    assert!(detect_pr_stall(&merged, 3600, 900, "2026-12-15T12:00:00Z").is_none());

    // A PR closed instead of merged.
    let closed = vec![
        sp(
            "2026-12-14T09:00:00Z",
            "pr_opened",
            json!({"pr": 71, "sha": "abc123"}),
        ),
        sp("2026-12-14T10:00:00Z", "pr_closed", json!({"pr": 71})),
    ];
    assert!(detect_pr_stall(&closed, 3600, 900, "2026-12-15T12:00:00Z").is_none());
}

/// No mergeable moment AFTER the PR opened → the clock never starts:
/// a green check from an OLDER PR of the item, or only red facts, are
/// not this PR's green gate.
#[test]
fn no_green_gate_after_the_open_is_no_stall() {
    // A green check that precedes the PR open (an older PR's gate).
    let older_green = vec![
        sp(
            "2026-12-14T08:00:00Z",
            "ci_completed",
            json!({"pr": 70, "sha": "old_sha", "conclusion": "success"}),
        ),
        sp(
            "2026-12-14T10:00:00Z",
            "pr_opened",
            json!({"pr": 71, "sha": "abc123"}),
        ),
    ];
    assert!(detect_pr_stall(&older_green, 3600, 900, "2026-12-14T23:00:00Z").is_none());

    // Only red checks: the PR is red-or-pending, not mergeable.
    let red_only = vec![
        sp(
            "2026-12-14T10:00:00Z",
            "pr_opened",
            json!({"pr": 71, "sha": "abc123"}),
        ),
        sp(
            "2026-12-14T10:05:00Z",
            "ci_completed",
            json!({"pr": 71, "sha": "abc123", "conclusion": "failure"}),
        ),
    ];
    assert!(detect_pr_stall(&red_only, 3600, 900, "2026-12-14T23:00:00Z").is_none());
}

/// Mergeable but under the threshold → silent, exactly like every
/// other state detector's ramp.
#[test]
fn under_the_threshold_the_pr_is_silent() {
    let spans = vec![
        sp(
            "2026-12-14T10:00:00Z",
            "pr_opened",
            json!({"pr": 71, "sha": "abc123"}),
        ),
        sp(
            "2026-12-14T10:30:00Z",
            "ci_completed",
            json!({"pr": 71, "sha": "abc123", "conclusion": "success"}),
        ),
    ];
    // 30 minutes after the green: under the 1h threshold.
    assert!(detect_pr_stall(&spans, 3600, 900, "2026-12-14T11:00:00Z").is_none());
    // 2h after: flagged, with the clock at the green's instant.
    let stall = detect_pr_stall(&spans, 3600, 900, "2026-12-14T12:31:00Z")
        .expect("past the threshold the PR flags");
    assert_eq!(stall.pr, 71);
    assert_eq!(stall.sha.as_deref(), Some("abc123"));
    assert_eq!(stall.elapsed_seconds, 2 * 3600 + 60);
    assert_eq!(stall.threshold_seconds, 3600);
}

/// Mergeable-and-unmerged with the green gate as the newest signal (its
/// age grows with the elapsed wait) → STUCK: the silent wait the issue
/// names.
#[test]
fn mergeable_only_wait_is_stuck() {
    let spans = vec![
        sp(
            "2026-12-14T10:00:00Z",
            "pr_opened",
            json!({"pr": 71, "sha": "abc123"}),
        ),
        sp(
            "2026-12-14T10:30:00Z",
            "ci_completed",
            json!({"pr": 71, "sha": "abc123", "conclusion": "success"}),
        ),
    ];
    let stall =
        detect_pr_stall(&spans, 3600, 900, "2026-12-14T12:31:00Z").expect("past the threshold");
    assert_eq!(stall.verdict, StallVerdict::Stuck);
    assert_eq!(
        stall.newest_signal.as_ref().map(|(kind, _)| kind.as_str()),
        Some("ci_completed"),
        "the gate itself is the newest signal",
    );
}

/// A passing verdict starts the clock too (the review-mergeable shape):
/// a PR whose only facts are the open and the pass verdict, no green
/// check at all, still stalls.
#[test]
fn a_passing_verdict_starts_the_clock() {
    let spans = vec![
        sp(
            "2026-12-14T10:00:00Z",
            "pr_opened",
            json!({"pr": 72, "sha": "def456"}),
        ),
        sp(
            "2026-12-14T10:10:00Z",
            "verdict",
            json!({"overall": "pass"}),
        ),
    ];
    let stall = detect_pr_stall(&spans, 3600, 900, "2026-12-14T12:30:00Z")
        .expect("the verdict is a mergeable moment");
    assert_eq!(stall.pr, 72);
    assert_eq!(stall.elapsed_seconds, 2 * 3600 + 20 * 60);
    // No post-clock movement signal of the moving kinds at all.
    assert_eq!(stall.newest_signal, None);
    assert_eq!(stall.verdict, StallVerdict::Stuck);
}

/// Fresh movement inside the grace window → TRANSIENT: the fix loop is
/// working, the wait is not the paged stall.
#[test]
fn fresh_movement_is_transient() {
    let spans = vec![
        sp(
            "2026-12-14T10:00:00Z",
            "pr_opened",
            json!({"pr": 71, "sha": "abc123"}),
        ),
        sp(
            "2026-12-14T10:30:00Z",
            "ci_completed",
            json!({"pr": 71, "sha": "abc123", "conclusion": "success"}),
        ),
        // A re-run reported 5 minutes ago: work is happening.
        sp("2026-12-14T12:26:00Z", "run_started", json!({})),
    ];
    let stall = detect_pr_stall(&spans, 3600, 900, "2026-12-14T12:31:00Z")
        .expect("past the threshold the PR flags");
    assert_eq!(stall.verdict, StallVerdict::Transient);
    assert_eq!(
        stall.newest_signal.as_ref().map(|(kind, _)| kind.as_str()),
        Some("run_started"),
        "the freshest movement is the flag",
    );
}

/// The alert span: cooldown-bucketed id (re-alerts inside the window
/// collapse), the verdict and the signals ride the attrs.
#[test]
fn the_pr_stall_alert_span_dedups_and_names_the_verdict() {
    let spans = vec![
        sp(
            "2026-12-14T10:00:00Z",
            "pr_opened",
            json!({"pr": 71, "sha": "abc123"}),
        ),
        sp(
            "2026-12-14T10:30:00Z",
            "ci_completed",
            json!({"pr": 71, "sha": "abc123", "conclusion": "success"}),
        ),
    ];
    let stall =
        detect_pr_stall(&spans, 3600, 900, "2026-12-14T12:31:00Z").expect("past the threshold");
    let e1 = spiral_core::watch::ts_epoch("2026-12-14T12:31:00Z").unwrap();
    let first = pr_stall_alert_span(&item_ref(), &stall, 3600, e1, "2026-12-14T12:31:00Z", "v1");
    // Five minutes later, same cooldown bucket → the same id, the dedup
    // drop the store gives it.
    let second = pr_stall_alert_span(
        &item_ref(),
        &stall,
        3600,
        e1 + 300,
        "2026-12-14T12:36:00Z",
        "v1",
    );
    assert_eq!(
        first.id, second.id,
        "same bucket inside the cooldown window"
    );

    // The attrs name the PR, the verdict and the wait.
    assert_eq!(first.attrs.get("pr"), Some(&json!(71)));
    assert_eq!(first.attrs.get("verdict"), Some(&json!("stuck")));
    assert_eq!(
        first.attrs.get("elapsed_s"),
        Some(&json!(stall.elapsed_seconds))
    );
    assert_eq!(first.attrs.get("signal"), Some(&json!("ci_completed")));

    // One cooldown window later → a fresh id, a fresh alert.
    let later = pr_stall_alert_span(
        &item_ref(),
        &stall,
        3600,
        e1 + 3600,
        "2026-12-14T13:31:00Z",
        "v1",
    );
    assert_ne!(
        first.id, later.id,
        "outside the window a fresh alert stamps"
    );
}
