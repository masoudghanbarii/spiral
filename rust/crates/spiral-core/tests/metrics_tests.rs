//! `spiral_core::metrics` (ADR-0001 D8.2, issue #36): one test per field
//! of the `FleetMetrics` table, the null rules, the in-flight exclusion,
//! the even-count median, and the window/group helpers.

use spiral_core::attribution::SOURCE_UNKNOWN;
use spiral_core::factory::SandboxAllocation;
use spiral_core::metrics::{
    by_factory, by_source, factory_entry, fleet_metrics, last_n_items, source_entry,
};
use spiral_core::scorecard::{Outcome, Scorecard};
use spiral_core::span::ItemRef;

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
        throughput: None,
        secrets_hardening: None,
        principal: None,
        environment: None,
    }
}

/// In flight: never finished, no duration, no first pass.
fn inflight(item_ref: &str, factory: &str) -> Scorecard {
    card(
        item_ref,
        factory,
        Outcome::InFlight,
        None,
        None,
        0,
        false,
        None,
    )
}

fn near(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

/// A window with every outcome of the table's fields: two shipping runs
/// of `a/sp#1` (one escaped), a failed run, a parked run, an answered
/// run of `a/sp#2`, and one more failed run of `b/sp#3`.
fn window() -> Vec<Scorecard> {
    vec![
        // a/sp#1 run A: shipped, clean and green, escaped, 1000 s.
        card(
            "a/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-01T10:00:00Z"),
            Some(true),
            0,
            true,
            Some(1000.0),
        ),
        // a/sp#1 run B: shipped again, one failed verdict, 500 s.
        card(
            "a/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-01T11:00:00Z"),
            Some(false),
            1,
            false,
            Some(500.0),
        ),
        // a/sp#1 run C: shipped once more, 300 s - the newest of the item.
        card(
            "a/sp#1",
            "F2",
            Outcome::Shipped,
            Some("2026-12-01T12:00:00Z"),
            Some(true),
            0,
            false,
            Some(300.0),
        ),
        // a/sp#2: failed, first pass red, 100 s.
        card(
            "a/sp#2",
            "F2",
            Outcome::Failed,
            Some("2026-12-01T13:00:00Z"),
            Some(false),
            2,
            false,
            Some(100.0),
        ),
        // a/sp#2 second run: parked (no CI data at all).
        card(
            "a/sp#2",
            "F1",
            Outcome::Parked,
            Some("2026-12-01T14:00:00Z"),
            None,
            0,
            false,
            Some(50.0),
        ),
        // b/sp#3: answered (finished, no PR), first pass green, 40 s.
        card(
            "b/sp#3",
            "F2",
            Outcome::Answered,
            Some("2026-12-01T15:00:00Z"),
            Some(true),
            0,
            false,
            Some(40.0),
        ),
    ]
}

/// Every field of the table (issue #36) over a window with every
/// outcome; also the serialisation order of the object.
#[test]
fn fleet_metrics_computes_every_field() {
    let metrics = fleet_metrics(&window());

    // 6 finished runs, 3 distinct items; all three shipped runs belong
    // to a/sp#1 - the single shipped item.
    assert_eq!(metrics.runs, 6);
    assert_eq!(metrics.items, 3);
    assert_eq!(metrics.items_shipped, 1);

    // first_pass_ci: 3 green of the 5 runs where it is set.
    assert!(
        near(metrics.first_pass_ci_rate.expect("rate set"), 3.0 / 5.0),
        "first_pass_ci_rate"
    );
    // verifier pass: shipped runs with no failed verdict → 2 of 3.
    assert!(
        near(metrics.verifier_pass_rate.expect("rate set"), 2.0 / 3.0),
        "verifier_pass_rate"
    );
    // park: 1 parked of 6.
    assert!(
        near(metrics.park_rate.expect("rate set"), 1.0 / 6.0),
        "park_rate"
    );
    // fail: 1 failed of 6.
    assert!(
        near(metrics.fail_rate.expect("rate set"), 1.0 / 6.0),
        "fail_rate"
    );
    // no change and interrupted (issue #257): the window has neither
    // class yet - both rates are defined and zero, never hidden behind
    // a null.
    assert_eq!(metrics.no_change_rate, Some(0.0));
    assert_eq!(metrics.interrupted_rate, Some(0.0));
    // escaped: 1 escaped shipped run of 3.
    assert!(
        near(metrics.escaped_defect_rate.expect("rate set"), 1.0 / 3.0),
        "escaped_defect_rate"
    );
    // runs per shipped item: 6 runs over the one shipped item.
    assert_eq!(metrics.runs_per_shipped_item, Some(6.0));
    // median of the shipped durations [1000, 500, 300] → 500.
    assert_eq!(metrics.median_duration_s, Some(500.0));
    // The sandbox allocation rates (issue #328): the window records
    // none - every card is pre-#328-shaped - so both are `null`
    // (never a defaulted zero), matching the no-sandbox window.
    assert_eq!(metrics.pool_hit_rate, None);
    assert_eq!(metrics.cold_start_rate, None);

    // The serialisation keeps the table's field order (issue #36).
    let keys: Vec<String> = serde_json::to_value(&metrics)
        .expect("values")
        .as_object()
        .expect("object")
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        keys,
        vec![
            "runs",
            "items",
            "items_shipped",
            "first_pass_ci_rate",
            "verifier_pass_rate",
            "park_rate",
            "fail_rate",
            "no_change_rate",
            "interrupted_rate",
            "split_rate",
            "escaped_defect_rate",
            "runs_per_shipped_item",
            "median_duration_s",
            "pool_hit_rate",
            "cold_start_rate",
        ]
    );
}

/// Every rate is `null` on empty input and the counts are zero (no
/// division by zero can occur).
#[test]
fn empty_input_has_null_rates() {
    let metrics = fleet_metrics(&[]);
    assert_eq!(metrics.runs, 0);
    assert_eq!(metrics.items, 0);
    assert_eq!(metrics.items_shipped, 0);
    assert_eq!(metrics.first_pass_ci_rate, None);
    assert_eq!(metrics.verifier_pass_rate, None);
    assert_eq!(metrics.park_rate, None);
    assert_eq!(metrics.fail_rate, None);
    assert_eq!(metrics.no_change_rate, None);
    assert_eq!(metrics.interrupted_rate, None);
    assert_eq!(metrics.split_rate, None);
    assert_eq!(metrics.escaped_defect_rate, None);
    assert_eq!(metrics.runs_per_shipped_item, None);
    assert_eq!(metrics.median_duration_s, None);
    assert_eq!(metrics.pool_hit_rate, None);
    assert_eq!(metrics.cold_start_rate, None);
}

/// The sandbox allocation rates (issue #328) over a window that records
/// allocations: warm and cold over the recorded window only. A run
/// without a recorded allocation is out of both numerator and
/// denominator, and `unknown` events stay out of both too.
#[test]
fn pool_hit_and_cold_start_rate_over_recorded_allocations() {
    let mut recorded = window();
    // Three of the six runs recorded an allocation: two warm, one cold.
    recorded[0].sandbox_allocation = Some(SandboxAllocation::Warm);
    recorded[1].sandbox_allocation = Some(SandboxAllocation::Warm);
    recorded[3].sandbox_allocation = Some(SandboxAllocation::Cold);
    let metrics = fleet_metrics(&recorded);
    // 2 warm of the 3 recorded (the other three runs never recorded -
    // out of both rates, never defaulted to cold).
    assert!(
        near(metrics.pool_hit_rate.expect("rate set"), 2.0 / 3.0),
        "pool_hit_rate"
    );
    assert!(
        near(metrics.cold_start_rate.expect("rate set"), 1.0 / 3.0),
        "cold_start_rate"
    );

    // An `unknown` event is the pool admitting it doesn't know: it
    // joins neither rate's numerator. The recorded window is still the
    // three warm/cold runs (unknown is out of the denominator too).
    recorded[4].sandbox_allocation = Some(SandboxAllocation::Unknown);
    let metrics = fleet_metrics(&recorded);
    assert!(
        near(metrics.pool_hit_rate.expect("rate set"), 2.0 / 3.0),
        "pool_hit_rate with unknown"
    );
    assert!(
        near(metrics.cold_start_rate.expect("rate set"), 1.0 / 3.0),
        "cold_start_rate with unknown"
    );

    // No recorded allocation at all: both `null`, never a zero.
    let mut none_window = window();
    for card in &mut none_window {
        card.sandbox_allocation = None;
    }
    let metrics = fleet_metrics(&none_window);
    assert_eq!(metrics.pool_hit_rate, None);
    assert_eq!(metrics.cold_start_rate, None);
}

/// Zero denominators are `null`; a live non-shipped window still rates
/// what it can (park over a single run is defined, 0.0).
#[test]
fn zero_denominator_rates_are_null() {
    // Only failed runs: nothing shipped, no CI data.
    let cards = vec![card(
        "a/sp#1",
        "F1",
        Outcome::Failed,
        Some("2026-12-01T10:00:00Z"),
        None,
        0,
        false,
        Some(10.0),
    )];
    let metrics = fleet_metrics(&cards);
    assert_eq!(metrics.verifier_pass_rate, None);
    assert_eq!(metrics.escaped_defect_rate, None);
    assert_eq!(metrics.runs_per_shipped_item, None);
    assert_eq!(metrics.median_duration_s, None);
    assert_eq!(metrics.first_pass_ci_rate, None);
    assert_eq!(metrics.fail_rate, Some(1.0), "the failed run over itself");
    assert_eq!(metrics.park_rate, Some(0.0));
    assert_eq!(metrics.no_change_rate, Some(0.0));
    assert_eq!(metrics.interrupted_rate, Some(0.0));

    // A shipped run with no verdict data: verifier rate is defined (0
    // failed verdicts), the escaped rate is defined (0.0), the CI rate
    // is not (no `first_pass_ci`).
    let cards = vec![card(
        "a/sp#1",
        "F1",
        Outcome::Shipped,
        Some("2026-12-01T10:00:00Z"),
        None,
        0,
        false,
        Some(10.0),
    )];
    let metrics = fleet_metrics(&cards);
    assert_eq!(metrics.verifier_pass_rate, Some(1.0));
    assert_eq!(metrics.escaped_defect_rate, Some(0.0));
    assert_eq!(metrics.runs_per_shipped_item, Some(1.0));
    assert_eq!(metrics.first_pass_ci_rate, None);
}

/// In-flight runs are excluded from every field - counts, rates and the
/// median alike (issue #36).
#[test]
fn in_flight_runs_are_excluded_from_every_field() {
    let mut cards = window();
    // Two in-flight runs of a new item, finished later than everything
    // (their `finished_ts` is not even set).
    cards.push(inflight("c/sp#9", "F1"));
    cards.push(inflight("d/sp#9", "F2"));
    let metrics = fleet_metrics(&cards);
    assert_eq!(metrics.runs, 6, "only the finished runs");
    assert_eq!(metrics.items, 3, "the in-flight items count for none");
    assert_eq!(metrics.items_shipped, 1);
    assert_eq!(metrics.verifier_pass_rate, Some(2.0 / 3.0));
    assert_eq!(metrics.median_duration_s, Some(500.0));

    // All in flight: the same as an empty input.
    let only_inflight = vec![inflight("c/sp#9", "F1"), inflight("c/sp#9", "F1")];
    assert_eq!(fleet_metrics(&only_inflight), fleet_metrics(&[]));
}

/// The issue #257 classes are non-failure stops: interrupted and
/// no-change-needed runs stay in the window (an interrupted run "in
/// flight" forever would hide from every rate) but never count as
/// failures - they bucket into their own rates instead.
#[test]
fn interrupted_and_no_change_are_stops_never_failures() {
    // Two interrupted runs, one no-change run: three window runs, no
    // failure anywhere, both stops visible in their own rates.
    let cards = vec![
        card(
            "a/sp#1",
            "F1",
            Outcome::Interrupted,
            None,
            None,
            0,
            false,
            None,
        ),
        card(
            "a/sp#2",
            "F1",
            Outcome::Interrupted,
            None,
            None,
            0,
            false,
            None,
        ),
        card(
            "b/sp#3",
            "F2",
            Outcome::NoChangeNeeded,
            Some("2026-12-01T10:00:00Z"),
            None,
            0,
            false,
            Some(60.0),
        ),
    ];
    let metrics = fleet_metrics(&cards);
    assert_eq!(metrics.runs, 3, "the stops are window members");
    assert_eq!(metrics.fail_rate, Some(0.0), "a stop is not a failure");
    assert!(metrics.no_change_rate.is_some_and(|r| near(r, 1.0 / 3.0)));
    assert!(metrics.interrupted_rate.is_some_and(|r| near(r, 2.0 / 3.0)));

    // An interrupted-only window is rated - never the empty-input shape
    // an in-flight-only window is.
    let only_interrupted = vec![inflight("c/sp#9", "F1"), cards[0].clone()];
    let metrics = fleet_metrics(&only_interrupted);
    assert_eq!(metrics.runs, 1);
    assert_eq!(metrics.interrupted_rate, Some(1.0));
    assert_eq!(metrics.fail_rate, Some(0.0));
}

/// The split class (issue #217) mirrors the interrupted one: splits
/// stay in the window, never count as failures, and bucket into their
/// own `split_rate` beside the issue #257 rates.
#[test]
fn splits_are_stops_never_failures_and_rate_on_their_own() {
    let cards = vec![
        card(
            "a/sp#1",
            "F1",
            Outcome::Split,
            Some("2026-12-01T10:00:00Z"),
            None,
            0,
            false,
            Some(120.0),
        ),
        card(
            "a/sp#2",
            "F2",
            Outcome::Split,
            Some("2026-12-01T11:00:00Z"),
            None,
            0,
            false,
            Some(90.0),
        ),
        card(
            "b/sp#3",
            "F2",
            Outcome::Failed,
            Some("2026-12-01T12:00:00Z"),
            Some(false),
            1,
            false,
            Some(100.0),
        ),
    ];
    let metrics = fleet_metrics(&cards);
    assert_eq!(metrics.runs, 3, "the split stays a window member");
    assert!(metrics.fail_rate.is_some_and(|r| near(r, 1.0 / 3.0)));
    assert!(metrics.split_rate.is_some_and(|r| near(r, 2.0 / 3.0)));

    // A split-only window is rated too - the rate never reads as the
    // empty-input shape.
    let only_split = vec![cards[0].clone()];
    let metrics = fleet_metrics(&only_split);
    assert_eq!(metrics.runs, 1);
    assert_eq!(metrics.split_rate, Some(1.0));
    assert_eq!(metrics.fail_rate, Some(0.0));
}

/// The median of an even number of values is the mean of the two middle
/// ones; odd counts take the middle; unsorted input sorts.
#[test]
fn even_median_is_the_mean_of_the_middle_two() {
    let cards: Vec<Scorecard> = [10.0, 41.0, 30.0, 20.0]
        .iter()
        .enumerate()
        .map(|(i, duration)| {
            card(
                &format!("a/sp#{i}"),
                "F1",
                Outcome::Shipped,
                Some("2026-12-01T10:00:00Z"),
                Some(true),
                0,
                false,
                Some(*duration),
            )
        })
        .collect();
    let metrics = fleet_metrics(&cards);
    assert_eq!(metrics.median_duration_s, Some(25.0), "mean of 20 and 30");

    // Odd count drops the extra value: [10, 20, 30, 41, 50] → 30.
    let mut cards = cards;
    cards.push(card(
        "a/sp#9",
        "F1",
        Outcome::Shipped,
        Some("2026-12-01T10:00:00Z"),
        Some(true),
        0,
        false,
        Some(50.0),
    ));
    assert_eq!(fleet_metrics(&cards).median_duration_s, Some(30.0));
}

/// A missing `escaped` field deserialises as false (the acceptance
/// wording) - old scorecards without the field rate as unescaped.
#[test]
fn missing_escaped_field_treated_as_false() {
    let without_escaped = serde_json::json!({
        "item": "a/sp#1", "run": 1, "factory": "F1", "model": null,
        "fallbacks": 0, "ci_runs": 1, "ci_red": 0, "first_pass_ci": true,
        "verdicts_failed": 0, "duration_s": 10.0, "time_to_green_s": 5.0,
        "outcome": "shipped",
        "finished_ts": "2026-12-01T10:00:00Z",
    });
    let card: Scorecard =
        serde_json::from_str(without_escaped.to_string().as_str()).expect("the old shape parses");
    assert!(!card.escaped);
    let metrics = fleet_metrics(&[card]);
    assert_eq!(metrics.escaped_defect_rate, Some(0.0));
    assert_eq!(metrics.items_shipped, 1);
}

/// A pre-#217 scorecard (no `classification` field) parses too (issue
/// #217): the missing field deserialises as the neutral in-flight
/// default - never a fabricated failure - while a re-folded card always
/// writes the real one.
#[test]
fn missing_classification_field_treated_as_neutral() {
    let without_classification = serde_json::json!({
        "item": "a/sp#1", "run": 1, "factory": "F1", "model": null,
        "fallbacks": 0, "ci_runs": 1, "ci_red": 0, "first_pass_ci": true,
        "verdicts_failed": 0, "duration_s": 10.0, "time_to_green_s": 5.0,
        "outcome": "shipped", "escaped": false,
        "finished_ts": "2026-12-01T10:00:00Z",
    });
    let card: Scorecard = serde_json::from_str(without_classification.to_string().as_str())
        .expect("the pre-#217 shape parses");
    assert_eq!(
        card.classification,
        spiral_core::scorecard::OutcomeClassification {
            is_failure: false,
            is_terminal: false,
            category: spiral_core::scorecard::OutcomeCategory::InProgress,
        },
        "the neutral default, never a fabricated failure"
    );
}

/// `last_n_items` selects by item, not by run: every run of a selected
/// item is kept, an in-flight run of it included; the never-finished
/// item is not selectable; the input order survives.
#[test]
fn last_n_items_selects_by_item() {
    let mut cards = window(); // a/sp#1 finishes at 12:00, a/sp#2 at 14:00,
                              // b/sp#3 at 15:00 - newest items first: b/sp#3, a/sp#2, a/sp#1.
    cards.push(inflight("c/sp#9", "F1")); // never finishes

    // The last 2 items: b/sp#3 and a/sp#2 (with both its runs), and no
    // run of a/sp#1 or c/sp#9 - in input order.
    let window = last_n_items(&cards, 2);
    let labels: Vec<String> = window
        .iter()
        .map(|card| card.item.as_ref().expect("labeled").to_string())
        .collect();
    assert_eq!(labels, vec!["a/sp#2", "a/sp#2", "b/sp#3"]);

    // A wider window selects a/sp#1 too - every run of every selected
    // item - but never the never-finished c/sp#9.
    let wide = last_n_items(&cards, 4);
    assert_eq!(wide.len(), cards.len() - 1, "the unfinished item is out");

    // n = 0 is none.
    assert!(last_n_items(&cards, 0).is_empty());
    // n beyond the fleet is every selectable item - the finished ones;
    // the never-finished item stays out.
    assert_eq!(last_n_items(&cards, 9).len(), cards.len() - 1);
}

/// An item ranks by its latest finish, not its earliest: an item whose
/// newer run finished after another's beats it into the window.
#[test]
fn last_n_items_ranks_by_latest_finish() {
    let cards = vec![
        // a/sp#1: finished at 10:00 and again at 16:00 - the latest of
        // everything here.
        card(
            "a/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-01T10:00:00Z"),
            Some(true),
            0,
            false,
            Some(1.0),
        ),
        card(
            "a/sp#1",
            "F1",
            Outcome::Shipped,
            Some("2026-12-01T16:00:00Z"),
            Some(true),
            0,
            false,
            Some(2.0),
        ),
        // b/sp#2: finished at 12:00.
        card(
            "b/sp#2",
            "F1",
            Outcome::Failed,
            Some("2026-12-01T12:00:00Z"),
            Some(false),
            1,
            false,
            Some(3.0),
        ),
        // c/sp#3: finished at 14:00.
        card(
            "c/sp#3",
            "F1",
            Outcome::Parked,
            Some("2026-12-01T14:00:00Z"),
            None,
            0,
            false,
            Some(4.0),
        ),
    ];
    // The last 2 items by latest finish: a/sp#1 (16:00) and c/sp#3
    // (14:00) - b/sp#2's single run is out despite its older finish.
    let window = last_n_items(&cards, 2);
    let labels: Vec<String> = window
        .iter()
        .map(|card| card.item.as_ref().expect("labeled").to_string())
        .collect();
    assert_eq!(labels, vec!["a/sp#1", "a/sp#1", "c/sp#3"]);

    // …and over that window the metrics see exactly 2 items and 3 runs.
    let metrics = fleet_metrics(&last_n_items(&cards, 2));
    assert_eq!(metrics.runs, 3);
    assert_eq!(metrics.items, 2);
    assert_eq!(metrics.items_shipped, 1);
}

/// `by_factory` returns one entry per factory version, in chronological
/// order of each group's earliest finished_ts, and its metrics count
/// that group only.
#[test]
fn by_factory_is_chronological_and_grouped() {
    let pairs = by_factory(&window());
    // F2's earliest finish is 12:00 and F1's is 10:00 - F1 first, both
    // entries carry the factory's own fleet (F1: 3 runs, F2: 3 runs).
    assert_eq!(pairs.len(), 2, "one entry per factory version");
    assert_eq!(pairs[0].0, "F1");
    assert_eq!(pairs[1].0, "F2");
    // F1: the two shipped runs of a/sp#1 and the parked run of a/sp#2 -
    // finished runs: 3.
    assert_eq!(pairs[0].1.runs, 3);
    assert_eq!(pairs[0].1.items, 2);
    assert_eq!(pairs[0].1.items_shipped, 1, "a/sp#1 twice, a/sp#2 parked");
    assert_eq!(pairs[0].1.park_rate, Some(1.0 / 3.0));
    assert_eq!(pairs[0].1.fail_rate, Some(0.0));
    assert_eq!(pairs[0].1.verifier_pass_rate, Some(1.0 / 2.0));
    assert_eq!(pairs[0].1.escaped_defect_rate, Some(1.0 / 2.0));
    assert_eq!(
        pairs[0].1.median_duration_s,
        Some(750.0),
        "mean of 500, 1000"
    );
    // F2: shipped run of a/sp#1, failed run of a/sp#2 and answered run
    // of b/sp#3 - 3 runs, 3 items, the one shipped item.
    assert_eq!(pairs[1].1.runs, 3);
    assert_eq!(pairs[1].1.items, 3);
    assert_eq!(pairs[1].1.items_shipped, 1);
    assert_eq!(pairs[1].1.fail_rate, Some(1.0 / 3.0));
    assert_eq!(pairs[1].1.park_rate, Some(0.0));
    assert_eq!(pairs[1].1.verifier_pass_rate, Some(1.0));
    assert_eq!(pairs[1].1.escaped_defect_rate, Some(0.0));
}

/// A factory whose runs are all in flight gets no entry at all: no
/// finished run means no metric and no chronological order to keep.
#[test]
fn by_factory_in_flight_only_group_has_no_entry() {
    let cards = vec![
        card(
            "a/sp#1",
            "F2",
            Outcome::Shipped,
            Some("2026-12-01T10:00:00Z"),
            Some(true),
            0,
            false,
            Some(1.0),
        ),
        card(
            "a/sp#2",
            "F1",
            Outcome::Failed,
            Some("2026-12-01T11:00:00Z"),
            Some(false),
            1,
            false,
            Some(2.0),
        ),
        // Two in-flight-only factories - and the in-flight run of F2's
        // item: every in-flight card stays out of every entry.
        inflight("b/sp#3", "F9"),
        inflight("b/sp#4", "F7"),
        inflight("c/sp#5", "F2"),
    ];
    let pairs = by_factory(&cards);
    let names: Vec<&str> = pairs.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, vec!["F2", "F1"]);
    assert_eq!(pairs[0].1.runs, 1, "the in-flight F2 run is out");
    assert_eq!(pairs[1].1.runs, 1);
}

/// `factory_entry` shapes the payload entry: the factory first, then the
/// metrics fields flattened into one object (issue #36).
#[test]
fn factory_entry_flattens_the_metrics_after_the_factory() {
    let metrics = fleet_metrics(&[]);
    let entry = factory_entry("F1", &metrics);
    let keys: Vec<String> = entry.as_object().expect("object").keys().cloned().collect();
    assert_eq!(keys[0], "factory");
    assert_eq!(entry["factory"], serde_json::json!("F1"));
    assert_eq!(keys[1..3], ["runs", "items"][..]);
    assert_eq!(entry["runs"], serde_json::json!(0));
    assert_eq!(entry["median_duration_s"], serde_json::json!(null));
}

// ------------------------------------------------- by_source (#106)

/// A synthetic scorecard carrying the intake identity its item's spans
/// first carried (issue #106); everything else like [`card`].
fn sourced_card(
    item_ref: &str,
    source: Option<&str>,
    outcome: Outcome,
    finished_ts: Option<&str>,
) -> Scorecard {
    let mut one = card(
        item_ref,
        "F1",
        outcome,
        finished_ts,
        Some(true),
        0,
        false,
        Some(1.0),
    );
    one.source_identity = source.map(String::from);
    one
}

/// Finished runs group by the item's `source_identity`; every
/// unattributed run (pre-#106 history the migration has not touched)
/// lands in the migration's `unknown` bucket, so the query answers the
/// same over raw and backfilled stores.
#[test]
fn by_source_groups_by_identity_and_buckets_the_rest_under_unknown() {
    let cards = vec![
        sourced_card(
            "a/sp#1",
            Some("github-bot-42"),
            Outcome::Shipped,
            Some("2026-12-01T10:00:00Z"),
        ),
        sourced_card(
            "b/sp#2",
            None,
            Outcome::Failed,
            Some("2026-12-01T11:00:00Z"),
        ),
        sourced_card(
            "b/sp#3",
            None,
            Outcome::Shipped,
            Some("2026-12-01T12:00:00Z"),
        ),
    ];
    let pairs = by_source(&cards);
    assert_eq!(pairs.len(), 2, "one bucket per distinct identity");
    assert_eq!(
        pairs[0].0, "github-bot-42",
        "identity first by its earliest finish"
    );
    assert_eq!(pairs[1].0, SOURCE_UNKNOWN);
    assert_eq!(pairs[0].1.runs, 1);
    assert_eq!(pairs[0].1.items_shipped, 1);
    assert_eq!(pairs[1].1.runs, 2, "both unattributed runs under `unknown`");
    assert_eq!(pairs[1].1.fail_rate, Some(0.5));
}

/// A card whose runs are all in flight gets no entry, exactly like
/// `by_factory` (issue #36): the source dimension adds no row for a
/// group with nothing finished to measure.
#[test]
fn by_source_in_flight_only_group_has_no_entry() {
    let cards = vec![
        sourced_card("a/sp#1", None, Outcome::InFlight, None),
        sourced_card("b/sp#2", Some("github-user-7"), Outcome::InFlight, None),
    ];
    assert_eq!(
        by_source(&cards),
        vec![] as Vec<(String, spiral_core::metrics::FleetMetrics)>
    );
}

/// The rename regression at the segmentation level (issue #106): a
/// renamed automation keeps classifying under the same stable identity -
/// its runs (old and post-rename) land in one bucket, though any label
/// the identity may have carried at ingestion never names the bucket.
#[test]
fn by_source_keeps_a_renamed_automation_in_one_bucket() {
    let cards = vec![
        sourced_card(
            "a/sp#1",
            Some("github-bot-42"),
            Outcome::Shipped,
            Some("2026-12-01T10:00:00Z"),
        ),
        sourced_card(
            "a/sp#2",
            Some("github-bot-42"),
            Outcome::Shipped,
            Some("2026-12-02T10:00:00Z"),
        ),
    ];
    let pairs = by_source(&cards);
    assert_eq!(pairs.len(), 1, "one identity before and after the rename");
    assert_eq!(pairs[0].0, "github-bot-42");
    assert_eq!(pairs[0].1.runs, 2);
    assert_eq!(pairs[0].1.items, 2);
    assert_eq!(pairs[0].1.items_shipped, 2);
}

/// `source_entry` shapes the payload entry like `factory_entry` does:
/// the source identity first, then the metrics fields flat in one
/// object.
#[test]
fn source_entry_flattens_the_metrics_after_the_source() {
    let metrics = fleet_metrics(&[]);
    let entry = source_entry(SOURCE_UNKNOWN, &metrics);
    let keys: Vec<String> = entry.as_object().expect("object").keys().cloned().collect();
    assert_eq!(keys[0], "source");
    assert_eq!(entry["source"], serde_json::json!(SOURCE_UNKNOWN));
    assert_eq!(entry["runs"], serde_json::json!(0));
    assert_eq!(entry["median_duration_s"], serde_json::json!(null));
}
