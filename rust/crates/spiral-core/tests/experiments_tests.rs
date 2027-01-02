//! spiral_core::experiment (ADR-0001 D8 H3, issue #38): the ledger's
//! start at the `pr_merged` span, its baseline window, the verdict rules
//! the pending window, the primary metric, the guard metrics with the
//! `guard_delta` slack, the null rules - `can_start`, the revert issue's
//! shape and marker, the ledger spans' identity, and the fold back from
//! spans.

use spiral_core::experiment::{
    can_start, experiment_decision, experiment_kept_span, experiment_reverted_span,
    experiment_start, experiment_started_span, experiment_trial_metrics, experiments_from_spans,
    experiments_started_order, improvement_signature_hash, revert_issue_body, revert_issue_title,
    Decision, Experiment, ExperimentStatus, EXPERIMENT_KEPT, EXPERIMENT_REVERTED,
    EXPERIMENT_STARTED,
};
use spiral_core::factory::Factory;
use spiral_core::metrics::{fleet_metrics, FleetMetrics};
use spiral_core::scorecard::{Outcome, Scorecard};
use spiral_core::serde_json::{json, Map, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use std::collections::BTreeMap;

/// The 16-hex-carrier payload of the improvement issue's signature
/// marker (`<!-- spiral:signature:… -->`).
const SIGNATURE: &str = "abcd1234abcdef01";

/// One item ref by the `owner/repo#n` spelling.
fn item(text: &str) -> ItemRef {
    text.parse::<ItemRef>().expect("a valid item ref")
}

/// One synthetic scorecard - the builder the tests fold their windows
/// from. `finished_ts` `None` pairs with `InFlight` (in flight).
#[allow(clippy::too_many_arguments)]
fn card(
    item_ref: &str,
    factory: &str,
    outcome: Outcome,
    finished_ts: Option<&str>,
    first_pass_ci: Option<bool>,
    verdicts_failed: usize,
    escaped: bool,
    duration_s: Option<f64>,
) -> Scorecard {
    let no_ref = item_ref.is_empty();
    Scorecard {
        cross_run_attachment_attempts: 0,
        attachment_shadow_attempts: 0,
        last_reply: None,
        failure_cause: None,
        reason_class: None,
        item: if no_ref { None } else { Some(item(item_ref)) },
        run: 1,
        factory: factory.to_string(),
        model: None,
        agent: None,
        work_type: None,
        turn: None,
        fallbacks: 0,
        ci_runs: 0,
        ci_red: 0,
        first_pass_ci,
        verdicts_failed,
        action_failures: 0,
        action_ambiguous: 0,
        duration_s,
        time_to_green_s: None,
        outcome,
        classification: spiral_core::scorecard::classify_outcome(outcome),
        finished_ts: finished_ts.map(String::from),
        escaped,
        source_identity: None,
        issue_url: None,
        failure_reason: None,
        failed_step: None,
        runner: None,
        owner: None,
        attribution: None,
        validation_fallback: None,
        model_requested: None,
        model_executed: None,
        reached_sdk: false,
        peak_context_fill: None,
        final_context_fill: None,
        compaction_count: 0,
        sandbox_allocation: None,
        delivered_payload_bytes: 0,
        wake_fold_count: 0,
        digest_count: 0,
        desktop_id: None,
        desktop_disk_bytes: 0,
        desktop_boot_seconds: 0.0,
        principal: None,
        environment: None,
        throughput: None,
        secrets_hardening: None,
    }
}

/// One GitHub fact of the improvement item's trace (`issue_seen`,
/// `pr_merged`, …), the shape ingest writes.
fn fact(ts: &str, item: &ItemRef, stage: Stage, kind: &str, attrs: Map<String, Value>) -> Span {
    Span::new(
        span_id("github", &format!("{kind}:{item}:{ts}")),
        ts.to_string(),
        Some(item.clone()),
        None,
        stage,
        kind,
        "github",
        "fac0",
        attrs,
    )
}

/// The improvement issue's recorded fact: the body that GitHub ingest
/// clipped into `attrs.body`, marker last.
fn issue_fact(ts: &str, item: &ItemRef, body: &str) -> Span {
    fact(
        ts,
        item,
        Stage::Intake,
        "issue_seen",
        json!({"title": "Improve the factory", "body": body})
            .as_object()
            .expect("an object")
            .clone(),
    )
}

/// The merge fact of the improvement item.
fn merged(ts: &str, item: &ItemRef) -> Span {
    fact(
        ts,
        item,
        Stage::Merge,
        "pr_merged",
        json!({"sha": "0123456789abcdef0123456789abcdef01234567"})
            .as_object()
            .expect("an object")
            .clone(),
    )
}

/// The improvement body: the analysis's marker as its last line.
fn improvement_body() -> String {
    format!("## Context\n\nThe verifier outage is fixed by the change.\n\n<!-- spiral:signature:{SIGNATURE} -->")
}

/// The item ref and spans of one merged improvement (issue seen with the
/// marker, then the merge).
fn improvement_spans(merge_ts: &str) -> (ItemRef, Vec<Span>) {
    let id = item("octo/sp#7");
    (
        id.clone(),
        vec![
            issue_fact("2026-12-01T09:00:00Z", &id, &improvement_body()),
            merged(merge_ts, &id),
        ],
    )
}

/// The `[improve]` configuration of the tests.
fn improve(trial_items: u64, guard_delta: f64) -> spiral_core::factory::Improve {
    spiral_core::factory::Improve {
        max_open: 5,
        trial_items,
        min_count: 3,
        window_items: 30,
        every_hours: 24,
        guard_delta,
    }
}

/// One `Trial` experiment by hand, the tests' starting point.
fn trial(id: &str, baseline: FleetMetrics, started_ts: &str) -> Experiment {
    Experiment {
        id: item(id),
        issue: id
            .split('#')
            .next_back()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0),
        signature_hash: SIGNATURE.into(),
        started_ts: started_ts.into(),
        baseline,
        status: ExperimentStatus::Trial,
    }
}

#[test]
fn the_experiment_starts_when_the_improvement_pr_merges() {
    let (id, spans) = improvement_spans("2026-12-05T12:00:00Z");
    // Before the merge there is no experiment at all.
    let pre_merge = spans[0..1].to_vec();
    assert_eq!(experiment_start(&pre_merge, &[], 2), None);
    let experiment = experiment_start(&spans, &[], 2).expect("the merged improvement starts");
    assert_eq!(experiment.id, id);
    assert_eq!(experiment.issue, 7);
    assert_eq!(experiment.signature_hash, SIGNATURE);
    assert_eq!(experiment.started_ts, "2026-12-05T12:00:00Z");
    assert_eq!(experiment.status, ExperimentStatus::Trial);
    // An empty store's baseline is the empty metrics table.
    assert_eq!(experiment.baseline, fleet_metrics(&[]));
}

#[test]
fn an_unmarked_item_starts_no_experiment() {
    let id = item("octo/sp#7");
    let spans = vec![
        issue_fact(
            "2026-12-01T09:00:00Z",
            &id,
            "## Context\n\nNo marker here.\n",
        ),
        merged("2026-12-05T12:00:00Z", &id),
    ];
    assert_eq!(improvement_signature_hash(&spans), None);
    assert_eq!(experiment_start(&spans, &[], 2), None);
}

#[test]
fn the_baseline_is_the_last_trial_items_items_that_finished_before_the_merge() {
    let (_, spans) = improvement_spans("2026-12-05T12:00:00Z");
    // Two items finished before the merge, one after, one still in
    // flight.
    let cards = vec![
        card(
            "octo/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T10:00:00Z"),
            None,
            0,
            false,
            Some(100.0),
        ),
        card(
            "octo/sp#2",
            "F1",
            Outcome::Failed,
            Some("2026-12-04T11:00:00Z"),
            None,
            1,
            false,
            Some(200.0),
        ),
        card(
            "octo/sp#3",
            "F1",
            Outcome::Shipped,
            Some("2026-12-05T13:00:00Z"),
            None,
            0,
            false,
            Some(300.0),
        ),
        card(
            "octo/sp#4",
            "F1",
            Outcome::InFlight,
            None,
            None,
            0,
            false,
            None,
        ),
    ];
    let experiment = experiment_start(&spans, &cards, 2).expect("starts");
    // The window: the last two items that finished before the merge -
    // not the item that finished after, and not the in-flight one.
    assert_eq!(experiment.baseline, fleet_metrics(&cards[0..2]));
    // A wider window finds exactly as many qualifying items as exist.
    let experiment = experiment_start(&spans, &cards, 3).expect("starts");
    assert_eq!(experiment.baseline, fleet_metrics(&cards[0..2]));
}

#[test]
fn a_later_pass_reads_the_same_baseline() {
    let (_, spans) = improvement_spans("2026-12-05T12:00:00Z");
    let before = vec![card(
        "octo/sp#1",
        "F1",
        Outcome::Shipped,
        Some("2026-12-04T10:00:00Z"),
        None,
        0,
        false,
        None,
    )];
    let first = experiment_start(&spans, &before, 2).expect("starts");
    // The trial's items finished after; the merge-day window still reads
    // only the items that finished before the merge.
    let after = vec![card(
        "octo/sp#9",
        "F1",
        Outcome::Shipped,
        Some("2026-12-06T10:00:00Z"),
        None,
        0,
        false,
        None,
    )];
    let mut all = before.clone();
    all.extend(after);
    let later = experiment_start(&spans, &all, 2).expect("starts");
    assert_eq!(later.baseline, first.baseline);
    assert_eq!(later.baseline, fleet_metrics(&before));
}

#[test]
fn the_trial_is_pending_until_the_distinct_items_have_finished() {
    // The baseline: two runs of one item - 2 runs per shipped item, the
    // trial's equal-primary fixture.
    let baseline_cards = vec![
        card(
            "octo/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T10:30:00Z"),
            None,
            0,
            false,
            None,
        ),
    ];
    let experiment = trial(
        "octo/sp#7",
        fleet_metrics(&baseline_cards),
        "2026-12-05T12:00:00Z",
    );
    // One distinct item finished after, even with two runs - pending.
    let window = vec![
        card(
            "octo/sp#9",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#9",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
    ];
    assert_eq!(
        experiment_decision(&experiment, &window, 2, &improve(2, 0.10)),
        Decision::Pending
    );
    // A second distinct item finishes the window: the verdict lands.
    let mut full = window;
    full.push(card(
        "octo/sp#8",
        "F1",
        Outcome::Shipped,
        Some("2026-12-06T12:00:00Z"),
        None,
        0,
        false,
        None,
    ));
    full.push(card(
        "octo/sp#8",
        "F1",
        Outcome::Shipped,
        Some("2026-12-06T12:30:00Z"),
        None,
        0,
        false,
        None,
    ));
    // The trial's 4 runs over its 2 shipped items match the baseline's
    // 2 runs per shipped item: an equal primary keeps at delta 0.
    assert_eq!(
        experiment_decision(&experiment, &full, 2, &improve(2, 0.10)),
        Decision::Keep { delta: Some(0.0) }
    );
    // A run finishing exactly at the merge counts for no window: the
    // trial items here are two, both strictly before the merge - the
    // window has none after, so the trial stays pending.
    let at_merge = vec![
        card(
            "octo/sp#8",
            "F1",
            Outcome::Shipped,
            Some("2026-12-05T12:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#9",
            "F1",
            Outcome::Shipped,
            Some("2026-12-05T12:00:00Z"),
            None,
            0,
            false,
            None,
        ),
    ];
    assert_eq!(
        experiment_decision(&experiment, &at_merge, 2, &improve(2, 0.10)),
        Decision::Pending
    );
    // A `started_ts` the reader cannot place ranks no window.
    let unreadable = trial("octo/sp#7", fleet_metrics(&[]), "not a timestamp");
    assert_eq!(
        experiment_decision(&unreadable, &full, 2, &improve(2, 0.10)),
        Decision::Pending
    );
}

#[test]
fn a_worse_primary_metric_reverts() {
    // Baseline: two items, one shipped run each - 1 run per shipped
    // item.
    let baseline = fleet_metrics(&[
        card(
            "octo/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#2",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
    ]);
    // Trial: two items, two shipped runs each - 2 runs per shipped item,
    // twice the baseline.
    let trial_cards = vec![
        card(
            "octo/sp#9",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#9",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T10:30:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#8",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#8",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T11:30:00Z"),
            None,
            0,
            false,
            None,
        ),
    ];
    let experiment = trial("octo/sp#7", baseline, "2026-12-05T12:00:00Z");
    let decision = experiment_decision(&experiment, &trial_cards, 2, &improve(2, 0.10));
    match decision {
        Decision::Revert { reasons } => {
            assert_eq!(reasons.len(), 1, "one regressed metric, {reasons:?}");
            assert!(
                reasons[0].contains("runs_per_shipped_item"),
                "the reason names the primary metric: {reasons:?}"
            );
            assert!(reasons[0].contains("trial 2") && reasons[0].contains("baseline 1"));
        }
        other => panic!("the worse primary reverts, got {other:?}"),
    }
}

#[test]
fn an_equal_or_better_primary_keeps() {
    // Baseline: two items, two shipped runs each - 2 runs per shipped
    // item.
    let baseline = fleet_metrics(&[
        card(
            "octo/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T10:30:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#2",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#2",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T11:30:00Z"),
            None,
            0,
            false,
            None,
        ),
    ]);
    // Trial: two items, one shipped run each - half the baseline.
    let trial_cards = vec![
        card(
            "octo/sp#9",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#8",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
    ];
    let experiment = trial("octo/sp#7", baseline, "2026-12-05T12:00:00Z");
    assert_eq!(
        experiment_decision(&experiment, &trial_cards, 2, &improve(2, 0.10)),
        Decision::Keep { delta: Some(-1.0) }
    );
}

#[test]
fn a_guard_worse_by_more_than_the_delta_reverts() {
    // Baseline: two items x four shipped runs, all clean - park, fail,
    // escaped at 0, verifier at 1, 2 runs per shipped... 4 runs per
    // item x 2 items: 8 runs, 4 per shipped item... 8 runs over 2
    // shipped items is 4.
    let baseline_cards: Vec<Scorecard> = ["octo/sp#1", "octo/sp#2"]
        .iter()
        .flat_map(|item| {
            (1..=4).map(move |run| {
                card(
                    item,
                    "F1",
                    Outcome::Shipped,
                    Some(&format!("2026-12-04T1{run}:3{run}:00Z")),
                    None,
                    0,
                    false,
                    None,
                )
            })
        })
        .collect();
    let baseline = fleet_metrics(&baseline_cards);
    assert_eq!(baseline.runs, 8);
    assert_eq!(baseline.runs_per_shipped_item, Some(4.0));

    // The trial with three parked runs of eight: park_rate 3/8 =
    // 0.375, beyond the default guard delta.
    let mut trial_cards = baseline_cards
        .iter()
        .map(|card| {
            let mut shifted = card.clone();
            shifted.finished_ts = shifted
                .finished_ts
                .as_ref()
                .map(|ts| ts.replace("2026-12-04", "2026-12-06"));
            shifted
        })
        .collect::<Vec<_>>();
    trial_cards
        .iter_mut()
        .take(3)
        .for_each(|card| card.outcome = Outcome::Parked);
    let experiment = trial("octo/sp#7", baseline, "2026-12-05T12:00:00Z");
    let decision = experiment_decision(&experiment, &trial_cards, 2, &improve(2, 0.10));
    match decision {
        Decision::Revert { reasons } => {
            assert_eq!(reasons.len(), 1, "{reasons:?}");
            assert!(reasons[0].contains("park_rate"), "{reasons:?}");
        }
        other => panic!("the parked trial reverts, got {other:?}"),
    }
}

#[test]
fn a_guard_at_exactly_the_delta_keeps() {
    // Baseline: two items x four shipped runs.
    let baseline_cards: Vec<Scorecard> = ["octo/sp#1", "octo/sp#2"]
        .iter()
        .flat_map(|item| {
            (1..=4).map(move |run| {
                card(
                    item,
                    "F1",
                    Outcome::Shipped,
                    Some(&format!("2026-12-04T1{run}:3{run}:00Z")),
                    None,
                    0,
                    false,
                    None,
                )
            })
        })
        .collect();
    let baseline = fleet_metrics(&baseline_cards);
    // The trial with one parked run of eight: park_rate 1/8 = 0.125,
    // worsened by exactly the 0.125 guard delta - the boundary keeps.
    let mut trial_cards = baseline_cards.clone();
    for card in trial_cards.iter_mut() {
        card.finished_ts = card
            .finished_ts
            .as_ref()
            .map(|ts| ts.replace("2026-12-04", "2026-12-06"));
    }
    trial_cards[0].outcome = Outcome::Parked;
    let experiment = trial("octo/sp#7", baseline, "2026-12-05T12:00:00Z");
    assert_eq!(
        experiment_decision(&experiment, &trial_cards, 2, &improve(2, 0.125)),
        Decision::Keep { delta: Some(0.0) }
    );
    // The same regression with the default 0.1 delta reverts: 0.125 >
    // 0.1.
    let decision = experiment_decision(&experiment, &trial_cards, 2, &improve(2, 0.10));
    match decision {
        Decision::Revert { reasons } => assert!(reasons[0].contains("park_rate")),
        other => panic!("0.125 worsened beyond 0.1 reverts, got {other:?}"),
    }
}

#[test]
fn the_higher_is_better_guards_revert_when_they_fall() {
    // Baseline: two items x four shipped runs, all verifier-clean and
    // first-pass green (so the baseline's `first_pass_ci_rate` is 1.0 -
    // an unset rate would be `null` and so ignored).
    let baseline_cards: Vec<Scorecard> = ["octo/sp#1", "octo/sp#2"]
        .iter()
        .flat_map(|item| {
            (1..=4).map(move |run| {
                card(
                    item,
                    "F1",
                    Outcome::Shipped,
                    Some(&format!("2026-12-04T1{run}:3{run}:00Z")),
                    Some(true),
                    0,
                    false,
                    None,
                )
            })
        })
        .collect();
    let baseline = fleet_metrics(&baseline_cards);
    // The trial: all eight shipped, but three with a failed verdict -
    // verifier_pass_rate 5/8 = 0.625 vs 1.0.
    let mut trial_cards = baseline_cards.clone();
    for card in trial_cards.iter_mut() {
        card.finished_ts = card
            .finished_ts
            .as_ref()
            .map(|ts| ts.replace("2026-12-04", "2026-12-06"));
    }
    trial_cards[0].verdicts_failed = 1;
    trial_cards[1].verdicts_failed = 1;
    trial_cards[2].verdicts_failed = 1;
    let experiment = trial("octo/sp#7", baseline, "2026-12-05T12:00:00Z");
    let decision = experiment_decision(&experiment, &trial_cards, 2, &improve(2, 0.10));
    match decision {
        Decision::Revert { reasons } => {
            assert_eq!(reasons.len(), 1, "{reasons:?}");
            assert!(reasons[0].contains("verifier_pass_rate"), "{reasons:?}");
        }
        other => panic!("the falling verifier reverts, got {other:?}"),
    }
    // The escaped-defect rate is the other lower-is-better guard: one
    // escaped run of eight is 0.125 beyond the default.
    let mut escaped_cards = baseline_cards.clone();
    for card in escaped_cards.iter_mut() {
        card.finished_ts = card
            .finished_ts
            .as_ref()
            .map(|ts| ts.replace("2026-12-04", "2026-12-06"));
    }
    escaped_cards[0].escaped = true;
    let decision = experiment_decision(&experiment, &escaped_cards, 2, &improve(2, 0.10));
    match decision {
        Decision::Revert { reasons } => {
            assert_eq!(reasons.len(), 1, "{reasons:?}");
            assert!(reasons[0].contains("escaped_defect_rate"), "{reasons:?}");
        }
        other => panic!("the escaped defect reverts, got {other:?}"),
    }
    // And `first_pass_ci_rate`: CI green on the first pass is
    // higher-is-better - one red-first run of eight is 0.875 vs 1.0.
    let mut ci_cards = baseline_cards.clone();
    for card in ci_cards.iter_mut() {
        card.finished_ts = card
            .finished_ts
            .as_ref()
            .map(|ts| ts.replace("2026-12-04", "2026-12-06"));
        card.first_pass_ci = Some(true);
    }
    ci_cards[0].first_pass_ci = Some(false);
    let decision = experiment_decision(&experiment, &ci_cards, 2, &improve(2, 0.10));
    match decision {
        Decision::Revert { reasons } => {
            assert_eq!(reasons.len(), 1, "{reasons:?}");
            assert!(reasons[0].contains("first_pass_ci_rate"), "{reasons:?}");
        }
        other => panic!("the red first pass reverts, got {other:?}"),
    }
}

#[test]
fn null_metrics_are_ignored() {
    // `first_pass_ci_rate` with no first-pass data is `null` on both
    // sides: a null-vs-null guard is no regression, the equal primary
    // keeps at delta 0.
    let baseline_cards = vec![
        card(
            "octo/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#2",
            "F1",
            Outcome::Shipped,
            Some("2026-12-04T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
    ];
    let baseline = fleet_metrics(&baseline_cards);
    let trial_cards = vec![
        card(
            "octo/sp#9",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#8",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
    ];
    assert!(baseline.first_pass_ci_rate.is_none());
    let experiment = trial("octo/sp#7", baseline, "2026-12-05T12:00:00Z");
    assert_eq!(
        experiment_decision(&experiment, &trial_cards, 2, &improve(2, 0.10)),
        Decision::Keep { delta: Some(0.0) }
    );
    // The primary null on the trial's side is ignored too: a parked
    // trial ships nothing, its `runs_per_shippped_item` is null - here
    // the parked trial reverts by its guard (the park rate), which is
    // the *guard's* doing, while the primary stays silent.
    let parked = vec![
        card(
            "octo/sp#9",
            "F1",
            Outcome::Parked,
            Some("2026-12-06T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#8",
            "F1",
            Outcome::Parked,
            Some("2026-12-06T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
    ];
    let decision = experiment_decision(&experiment, &parked, 2, &improve(2, 0.0));
    match decision {
        Decision::Revert { reasons } => {
            assert_eq!(reasons.len(), 1, "the park rate alone, {reasons:?}");
            assert!(reasons[0].contains("guard"), "{reasons:?}");
            assert!(reasons[0].contains("park_rate"), "{reasons:?}");
        }
        other => panic!("the parked trial reverts by its guards, got {other:?}"),
    }
    // A null on the baseline's side is ignored the same way: a parked
    // baseline judges a shipped trial by no rate.
    let parked_baseline = fleet_metrics(&[
        card(
            "octo/sp#1",
            "F1",
            Outcome::Parked,
            Some("2026-12-04T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#2",
            "F1",
            Outcome::Parked,
            Some("2026-12-04T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
    ]);
    let shipped_trial = vec![
        card(
            "octo/sp#9",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#8",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T11:00:00Z"),
            None,
            0,
            false,
            None,
        ),
    ];
    let experiment = trial("octo/sp#7", parked_baseline, "2026-12-05T12:00:00Z");
    assert_eq!(
        experiment_decision(&experiment, &shipped_trial, 2, &improve(2, 0.10)),
        Decision::Keep { delta: None }
    );
}

#[test]
fn a_second_regressed_guard_joins_the_reasons() {
    // Baseline: two items x four shipped runs, all clean.
    let baseline_cards: Vec<Scorecard> = ["octo/sp#1", "octo/sp#2"]
        .iter()
        .flat_map(|item| {
            (1..=4).map(move |run| {
                card(
                    item,
                    "F1",
                    Outcome::Shipped,
                    Some(&format!("2026-12-04T1{run}:3{run}:00Z")),
                    None,
                    0,
                    false,
                    None,
                )
            })
        })
        .collect();
    let baseline = fleet_metrics(&baseline_cards);
    // Trial: one parked run and one failed run of eight - two guards
    // beyond the delta, one reason each.
    let mut trial_cards = baseline_cards.clone();
    for card in trial_cards.iter_mut() {
        card.finished_ts = card
            .finished_ts
            .as_ref()
            .map(|ts| ts.replace("2026-12-04", "2026-12-06"));
    }
    trial_cards[0].outcome = Outcome::Parked;
    trial_cards[1].outcome = Outcome::Failed;
    let experiment = trial("octo/sp#7", baseline, "2026-12-05T12:00:00Z");
    let decision = experiment_decision(&experiment, &trial_cards, 2, &improve(2, 0.10));
    match decision {
        Decision::Revert { reasons } => {
            assert_eq!(reasons.len(), 2, "{reasons:?}");
        }
        other => panic!("two regressed guards, got {other:?}"),
    }
}

#[test]
fn start_is_gated_on_one_trial_at_a_time() {
    assert!(can_start(&[]));
    let mut kept = trial("octo/sp#7", fleet_metrics(&[]), "2026-12-01T00:00:00Z");
    kept.status = ExperimentStatus::Kept;
    let mut reverted = trial("octo/sp#6", fleet_metrics(&[]), "2026-12-02T00:00:00Z");
    reverted.status = ExperimentStatus::Reverted;
    // The settled entries gate nothing, one `Trial` does.
    assert!(can_start(&[kept, reverted]));
    let running = trial("octo/sp#5", fleet_metrics(&[]), "2026-12-03T00:00:00Z");
    assert!(!can_start(&[running]));
}

#[test]
fn the_trial_metrics_are_the_trials_window() {
    // Baseline: one shipped run before the merge.
    let baseline_cards = vec![card(
        "octo/sp#1",
        "F1",
        Outcome::Shipped,
        Some("2026-12-04T10:00:00Z"),
        None,
        0,
        false,
        None,
    )];
    // Trial: two items after, with their own metrics.
    let trial_cards = vec![
        card(
            "octo/sp#9",
            "F1",
            Outcome::Shipped,
            Some("2026-12-06T10:00:00Z"),
            None,
            0,
            false,
            None,
        ),
        card(
            "octo/sp#8",
            "F1",
            Outcome::Failed,
            Some("2026-12-06T11:00:00Z"),
            None,
            1,
            false,
            None,
        ),
    ];
    let mut all = baseline_cards.clone();
    all.extend(trial_cards.clone());
    let (_, spans) = improvement_spans("2026-12-05T12:00:00Z");
    let experiment = experiment_start(&spans, &all, 2).expect("starts");
    assert_eq!(experiment.baseline, fleet_metrics(&baseline_cards));
    assert_eq!(
        experiment_trial_metrics(&experiment, &all, 2),
        fleet_metrics(&trial_cards)
    );
}

#[test]
fn the_revert_issue_says_what_reverted_and_what_to_do() {
    let (_, spans) = improvement_spans("2026-12-05T12:00:00Z");
    let experiment = experiment_start(&spans, &[], 2).expect("starts");
    let reasons =
        vec!["primary metric runs_per_shipped_item worsened: trial 4 vs baseline 1".to_string()];
    assert_eq!(
        revert_issue_title(&experiment),
        "Revert factory improvement octo/sp#7"
    );
    let body = revert_issue_body(&experiment, &reasons);
    assert!(body.starts_with("## Context"), "{body:?}");
    assert!(body.contains("## Scope"), "{body:?}");
    assert!(body.contains("## Acceptance criteria"), "{body:?}");
    assert!(
        body.contains("Revert the merge commit of the improvement pull request"),
        "{body:?}"
    );
    assert!(body.contains(reasons[0].as_str()), "{body:?}");
    let last = body.lines().next_back().unwrap_or_default();
    assert_eq!(last, format!("<!-- spiral:revert:{} -->", experiment.id));
}

#[test]
fn the_ledger_spans_carry_the_identity_and_are_at_most_once() {
    let (id, spans) = improvement_spans("2026-12-05T12:00:00Z");
    let experiment = experiment_start(&spans, &[], 2).expect("starts");
    let started = experiment_started_span(&experiment, "2026-12-05T13:00:00Z", "fac0");
    assert_eq!(started.kind, EXPERIMENT_STARTED);
    assert_eq!(started.stage, Stage::Improve);
    assert_eq!(started.source, "spiral");
    assert_eq!(started.item.as_ref(), Some(&id));
    assert_eq!(started.attrs.get("id"), Some(&json!("octo/sp#7")));
    assert_eq!(started.attrs.get("issue"), Some(&json!(7u64)));
    assert_eq!(started.attrs.get("signature_hash"), Some(&json!(SIGNATURE)));
    assert_eq!(
        started.attrs.get("started_ts"),
        Some(&json!("2026-12-05T12:00:00Z"))
    );
    assert!(started.attrs.get("baseline").is_some());
    // The same experiment yields the same span id - the store's dedup
    // makes the fact at-most-once, whatever the pass's ts.
    let again = experiment_started_span(&experiment, "2026-12-05T14:00:00Z", "fac0");
    assert_eq!(started.id, again.id);
    // The verdicts share the item anchor and are per experiment and
    // kind.
    let kept = experiment_kept_span(&experiment, Some(-1.0), "2026-12-08T10:00:00Z", "fac0");
    assert_eq!(kept.kind, EXPERIMENT_KEPT);
    assert_eq!(kept.stage, Stage::Improve);
    assert_eq!(kept.item.as_ref(), Some(&id));
    assert_eq!(kept.attrs.get("delta"), Some(&json!(-1.0)));
    let kept_again = experiment_kept_span(&experiment, Some(2.0), "2026-12-08T11:00:00Z", "fac0");
    assert_eq!(kept.id, kept_again.id, "the same verdict is at most once");
    let trial_metrics = fleet_metrics(&[]);
    let reverted = experiment_reverted_span(
        &experiment,
        &trial_metrics,
        &["primary metric worsened".to_string()],
        "2026-12-08T10:00:00Z",
        "fac0",
    );
    assert_eq!(reverted.kind, EXPERIMENT_REVERTED);
    assert_eq!(
        reverted.attrs.get("trial"),
        serde_json::to_value(&trial_metrics).ok().as_ref()
    );
    assert_eq!(
        reverted.attrs.get("reasons"),
        Some(&json!(["primary metric worsened"]))
    );
    assert_ne!(kept.id, reverted.id, "a kind has its own id");
}

#[test]
fn the_ledger_folds_from_the_spans() {
    let (id, spans) = improvement_spans("2026-12-05T12:00:00Z");
    let experiment = experiment_start(&spans, &baseline_cards_fixture(), 2).expect("starts");
    let mut by_item: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    by_item.insert(id.clone(), vec![]);
    // A trace without a started span carries no experiment.
    let other = item("octo/sp#8");
    by_item.insert(other.clone(), vec![merged("2026-12-05T12:00:00Z", &other)]);
    let ledger = experiments_from_spans(&by_item);
    assert!(ledger.is_empty(), "no started spans, no experiments");

    // The started span alone is a `Trial` with the attrs' identity.
    by_item.insert(
        id.clone(),
        vec![experiment_started_span(
            &experiment,
            "2026-12-05T13:00:00Z",
            "fac0",
        )],
    );
    let ledger = experiments_from_spans(&by_item);
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].status, ExperimentStatus::Trial);
    assert_eq!(ledger[0].id, id);
    assert_eq!(ledger[0].issue, 7);
    assert_eq!(ledger[0].signature_hash, SIGNATURE);
    assert_eq!(ledger[0].started_ts, "2026-12-05T12:00:00Z");
    assert_eq!(ledger[0].baseline, experiment.baseline);

    // The kept span settles it.
    by_item
        .get_mut(&id)
        .expect("the trace")
        .push(experiment_kept_span(
            &experiment,
            Some(0.0),
            "2026-12-08T10:00:00Z",
            "fac0",
        ));
    assert_eq!(
        experiments_from_spans(&by_item)[0].status,
        ExperimentStatus::Kept
    );
    // The reverted span, later, is the last verdict - it wins.
    by_item
        .get_mut(&id)
        .expect("the trace")
        .push(experiment_reverted_span(
            &experiment,
            &experiment.baseline,
            &["worse".to_string()],
            "2026-12-09T10:00:00Z",
            "fac0",
        ));
    assert_eq!(
        experiments_from_spans(&by_item)[0].status,
        ExperimentStatus::Reverted
    );

    // The ledger is in started_ts order, ties by id: the earlier merge
    // sorts first.
    let earlier = experiment_start(&spans, &baseline_cards_fixture(), 2).expect("starts");
    let mut earlier = earlier;
    earlier.started_ts = "2026-12-01T00:00:00Z".into();
    let earlier_id = item("octo/sp#6");
    by_item.insert(
        earlier_id.clone(),
        vec![experiment_started_span(
            &earlier,
            "2026-12-01T01:00:00Z",
            "fac0",
        )],
    );
    let ledger = experiments_from_spans(&by_item);
    assert_eq!(ledger.len(), 2);
    assert_eq!(ledger[0].id, earlier_id, "the earlier merge sorts first");
    assert_eq!(
        experiments_started_order(&ledger[0], &ledger[1]),
        std::cmp::Ordering::Less
    );
}

// A baseline fixture with one shipped run, for the fold test.
fn baseline_cards_fixture() -> Vec<Scorecard> {
    vec![card(
        "octo/sp#1",
        "F1",
        Outcome::Shipped,
        Some("2026-12-04T10:00:00Z"),
        None,
        0,
        false,
        None,
    )]
}

#[test]
fn an_unreadable_baseline_skips_the_ledger_entry() {
    let (id, _spans) = improvement_spans("2026-12-05T12:00:00Z");
    // A started span whose baseline attr is not a metrics table is
    // skipped - reader tolerance.
    let started = Span::new(
        span_id("spiral", &format!("{EXPERIMENT_STARTED}:{id}")),
        "2026-12-05T13:00:00Z".into(),
        Some(id.clone()),
        None,
        Stage::Improve,
        EXPERIMENT_STARTED,
        "spiral",
        "fac0",
        json!({
            "id": id.to_string(),
            "issue": 7u64,
            "signature_hash": SIGNATURE,
            "started_ts": "2026-12-05T12:00:00Z",
            "baseline": "not a metrics table",
        })
        .as_object()
        .expect("an object")
        .clone(),
    );
    let mut by_item: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    by_item.insert(id, vec![started]);
    assert!(experiments_from_spans(&by_item).is_empty());
}

#[test]
fn guard_delta_defaults_to_a_tenth_and_reads_from_the_toml() {
    // The `[improve]` table without `guard_delta`: the default is 0.1,
    // and the file with the defaulted key absent still parses.
    let factory = Factory::parse(
        "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"on\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = [\"x\"]\n",
    )
    .expect("the factory parses");
    assert!(
        (factory.improve.guard_delta - 0.10).abs() < 1e-12,
        "the default guard delta is 0.1, got {}",
        factory.improve.guard_delta
    );
    assert_eq!(factory.improve.min_count, 3);
    // An explicit guard delta reads from the file.
    let factory = Factory::parse(
        "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"on\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\nguard_delta = 0.2\n[frozen]\npaths = [\"x\"]\n",
    )
    .expect("the factory parses");
    assert!(
        (factory.improve.guard_delta - 0.2).abs() < 1e-12,
        "got {}",
        factory.improve.guard_delta
    );
    // Unknown keys stay an error (the `deny_unknown_fields` rule).
    assert!(Factory::parse(
        "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"on\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\nnot_a_key = 1\n[frozen]\npaths = [\"x\"]\n",
    )
    .is_err());
}
