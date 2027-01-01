//! spiral_core::metrics - the fleet metrics of the hill-climbing loop
//! (ADR-0001 D8.2, issue #36). They decide whether a factory change is
//! kept or reverted, so their definitions are exact:
//!
//!   - the window is the finished runs only - a scorecard whose outcome
//!     is not `in_flight`; in-flight runs are excluded from every field.
//!     The interrupted runs of issue #257 are no window exclusion: an
//!     interrupted run left in flight forever and would otherwise hide
//!     from every rate, so it stays in the window as a non-failure stop;
//!   - an item counts as shipped when one of its runs has outcome
//!     `shipped`;
//!   - a rate with a zero denominator is `null`.
//!
//! [`by_factory`] splits the fleet per `factory` version - the version
//! a `run_started` was stamped with (ADR-0001 D9) - so a factory change
//! is judged against the window of the version that produced it.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::attribution::SOURCE_UNKNOWN;
use crate::scorecard::{Outcome, Scorecard};
use crate::span::{ts_key, ItemRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

/// Chronological sort key of a span timestamp - the tuple [`ts_key`]
/// returns (an alias for the bookkeeping here).
type TsKey = (u64, u64, u64, u64, u64, u64, u64);

/// The fleet metrics over one window of scorecards (ADR-0001 D8.2, issue
/// #36). The field order here is the serialisation order - one JSON
/// object per metrics value, on the CLI and on `/api/metrics` alike.
/// A rate with a zero denominator is `null`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FleetMetrics {
    /// Number of finished runs in the window.
    pub runs: usize,
    /// Number of distinct items in the window, identified by their item
    /// ref; a finished run without a ref is no item and counts here for
    /// none.
    pub items: usize,
    /// Number of distinct items that at least one finished run shipped.
    pub items_shipped: usize,
    /// Finished runs with `first_pass_ci == true` over the finished runs
    /// where `first_pass_ci` is set.
    pub first_pass_ci_rate: Option<f64>,
    /// Shipped runs with `verdicts_failed == 0` over the shipped runs.
    pub verifier_pass_rate: Option<f64>,
    /// Finished runs with outcome `parked` over the finished runs.
    pub park_rate: Option<f64>,
    /// Finished runs with outcome `failed` over the finished runs -
    /// real failures only (issue #257): interrupted and
    /// no-change-needed runs are stops the classifier never calls a
    /// failure, so they do not inflate this rate.
    pub fail_rate: Option<f64>,
    /// Finished runs with outcome `no_change_needed` over the finished
    /// runs (issue #257): the measured no-ops - runs whose only stop
    /// reason was the empty-run gate - a separate bucket beside the
    /// failures, the way interrupted runs have been separated from
    /// in-flight ones.
    pub no_change_rate: Option<f64>,
    /// Runs with outcome `interrupted` over every outcome but
    /// in-flight (issue #257): the runs whose agent left without a
    /// recorded finish - the scorecards' own spelling of the
    /// `stale_restart` population the run-record view flags - shown so
    /// a restart's loss is visible instead of silently excluded.
    pub interrupted_rate: Option<f64>,
    /// Finished runs with outcome `split` over the finished runs
    /// (issue #217): the agent-marked partial runs - work divided
    /// across multiple runs - a stop bucket of their own, never
    /// failures.
    pub split_rate: Option<f64>,
    /// Shipped runs with `escaped == true` over the shipped runs. A
    /// missing `escaped` field deserialises as false (the scorecard
    /// carries `serde(default)`), so old scorecards rate as unescaped.
    pub escaped_defect_rate: Option<f64>,
    /// Finished runs per shipped item.
    pub runs_per_shipped_item: Option<f64>,
    /// The median `duration_s` over the shipped runs; an even number of
    /// values gives the mean of the two middle ones (issue #36). Shipped
    /// runs without a duration are out of the median.
    pub median_duration_s: Option<f64>,
    /// Warm allocations over the runs that recorded an allocation
    /// (issue #328): the pool's hit rate - finished runs whose newest
    /// sandbox rode in warm, over the finished runs that recorded a
    /// sandbox allocation at all. A run that never had a sandbox or
    /// predates #328 is out of both numerator and denominator - the
    /// rate reads the runs the fleet actually sandboxed, never an
    /// invented baseline. `null` with no recorded allocation.
    pub pool_hit_rate: Option<f64>,
    /// Cold allocations over the runs that recorded an allocation
    /// (issue #328): the cold-start frequency - the complement of the
    /// pool hit rate over the same recorded-allocation window. A
    /// `cold` allocation is a fresh provision: the sandbox the run
    /// waited for was made for it, not taken from the pool's
    /// inventory. `null` with no recorded allocation.
    pub cold_start_rate: Option<f64>,
}

/// The fleet metrics over the finished runs of `scorecards` (issue #36):
/// in-flight scorecards are excluded from every field, and an item is
/// shipped once one of its runs has outcome `shipped`. Every rate is
/// `null` on empty input, and no division by zero can occur.
pub fn fleet_metrics(scorecards: &[Scorecard]) -> FleetMetrics {
    let cards: Vec<&Scorecard> = scorecards.iter().collect();
    fleet_metrics_of(&cards)
}

/// The body of [`fleet_metrics`] over cards by reference - shared with
/// [`by_factory`], which hands it one factory's window. The in-flight
/// cards are dropped here: they are excluded from every field, wherever
/// the callers got their cards from.
fn fleet_metrics_of(cards: &[&Scorecard]) -> FleetMetrics {
    let cards: Vec<&Scorecard> = cards
        .iter()
        .copied()
        .filter(|card| card.outcome != Outcome::InFlight)
        .collect();
    let runs = cards.len();
    let items: BTreeSet<&ItemRef> = cards.iter().filter_map(|c| c.item.as_ref()).collect();
    let shipped: Vec<&Scorecard> = cards
        .iter()
        .copied()
        .filter(|card| card.outcome == Outcome::Shipped)
        .collect();
    let shipped_items: BTreeSet<&ItemRef> = shipped
        .iter()
        .filter_map(|card| card.item.as_ref())
        .collect();

    let mut first_pass = (0usize, 0usize); // (true, set)
    let mut parked = 0usize;
    let mut failed = 0usize;
    let mut no_change = 0usize;
    let mut interrupted = 0usize;
    let mut split = 0usize;
    let mut verifier_ok = 0usize;
    let mut escaped = 0usize;
    let mut durations: Vec<f64> = Vec::new();
    // The sandbox allocation counts (issue #328): warm and cold over the
    // finished runs that recorded an allocation - a run without one
    // (no sandbox, or a pre-#328 trace) is out of both, never defaulted.
    let mut warm = 0usize;
    let mut cold = 0usize;
    for card in cards {
        match card.first_pass_ci {
            Some(true) => {
                first_pass.1 += 1;
                first_pass.0 += 1;
            }
            Some(false) => first_pass.1 += 1,
            None => {}
        }
        if card.outcome == Outcome::Parked {
            parked += 1;
        }
        // The classifier (issue #257, called through its #217
        // `classify_outcome` form): only a real failure counts - the
        // non-failure stops (interrupted, split, no-change-needed)
        // bucket into their own rates instead. This is the metrics
        // aggregation path's production call site of the classifier.
        if crate::scorecard::classify_outcome(card.outcome).is_failure {
            failed += 1;
        }
        if card.outcome == Outcome::NoChangeNeeded {
            no_change += 1;
        }
        if card.outcome == Outcome::Interrupted {
            interrupted += 1;
        }
        if card.outcome == Outcome::Split {
            split += 1;
        }
        match card.sandbox_allocation {
            Some(crate::factory::SandboxAllocation::Warm) => warm += 1,
            Some(crate::factory::SandboxAllocation::Cold) => cold += 1,
            // Unknown and absent: neither the pool's hit nor a fresh
            // provision - the run is out of the allocation window
            // entirely (an `unknown` event is the pool saying it
            // doesn't know, not a warm or cold reading).
            _ => {}
        }
    }
    for card in &shipped {
        if card.verdicts_failed == 0 {
            verifier_ok += 1;
        }
        if card.escaped {
            escaped += 1;
        }
        if let Some(duration) = card.duration_s {
            durations.push(duration);
        }
    }

    FleetMetrics {
        runs,
        items: items.len(),
        items_shipped: shipped_items.len(),
        first_pass_ci_rate: rate(first_pass.0, first_pass.1),
        verifier_pass_rate: rate(verifier_ok, shipped.len()),
        park_rate: rate(parked, runs),
        fail_rate: rate(failed, runs),
        no_change_rate: rate(no_change, runs),
        // The interrupted denominator is every non-in-flight card
        // (`runs` already is), so an interrupted share never hides
        // behind an empty finished-run window.
        interrupted_rate: rate(interrupted, runs),
        split_rate: rate(split, runs),
        escaped_defect_rate: rate(escaped, shipped.len()),
        runs_per_shipped_item: rate(runs, shipped_items.len()),
        median_duration_s: median(&mut durations),
        // The allocation rates over the recorded window only: warm +
        // cold is the denominator (the `unknown` events are the pool
        // admitting it doesn't know, and stay out of both).
        pool_hit_rate: rate(warm, warm + cold),
        cold_start_rate: rate(cold, warm + cold),
    }
}

/// `numerator / denominator`, `None` when the denominator is zero - no
/// division by zero can occur.
fn rate(numerator: usize, denominator: usize) -> Option<f64> {
    if denominator == 0 {
        return None;
    }
    Some(numerator as f64 / denominator as f64)
}

/// The median of `values` (sorted in place): the middle value, or the
/// mean of the two middle ones on an even count; `None` on no values.
fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let mid = values.len() / 2;
    if values.is_empty() {
        None
    } else if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

/// The scorecards of the `n` items that finished most recently (issue
/// #36). The selection is by item, not by run: one item's finish time is
/// its latest `finished_ts`, and every run of a selected item is kept -
/// an in-flight run of a selected item is kept too (the metrics drop it).
/// A finished run without an item ref belongs to no item and is not
/// selectable. The output keeps the input order; `n` 0 gives none.
pub fn last_n_items(scorecards: &[Scorecard], n: usize) -> Vec<Scorecard> {
    if n == 0 {
        return Vec::new();
    }
    // The latest finished_ts per item label (owned, so the ranking owns
    // nothing from `scorecards`).
    let mut latest: BTreeMap<String, Option<TsKey>> = BTreeMap::new();
    for card in scorecards {
        let item = match &card.item {
            Some(item) => item,
            None => continue,
        };
        let entry = latest.entry(item.to_string()).or_insert(None);
        if let Some(finish) = card.finished_ts.as_deref().and_then(ts_key) {
            if entry.map(|seen| finish > seen).unwrap_or(true) {
                *entry = Some(finish);
            }
        }
    }
    let mut ranked: Vec<(TsKey, String)> = latest
        .into_iter()
        .filter_map(|(item, finish)| finish.map(|key| (key, item)))
        .collect();
    // Newest finish first; ties by item label for a stable order.
    ranked
        .sort_by(|(a_ts, a_item), (b_ts, b_item)| b_ts.cmp(a_ts).then_with(|| a_item.cmp(b_item)));
    let selected: BTreeSet<String> = ranked.into_iter().take(n).map(|(_, item)| item).collect();
    scorecards
        .iter()
        .filter(|card| {
            card.item
                .as_ref()
                .is_some_and(|item| selected.contains(&item.to_string()))
        })
        .cloned()
        .collect()
}

/// One `(factory, metrics)` pair per factory version found in
/// `scorecards` (issue #36), in chronological order - by the earliest
/// `finished_ts` of each group, ties by factory name. A version whose
/// runs are all in flight has no finished run to be ordered by and no
/// metric defined over it: it gets no entry. The metrics of a group run
/// over that group's scorecards only - in-flight runs excluded.
pub fn by_factory(scorecards: &[Scorecard]) -> Vec<(String, FleetMetrics)> {
    let mut groups: BTreeMap<String, Vec<&Scorecard>> = BTreeMap::new();
    for card in scorecards {
        groups.entry(card.factory.clone()).or_default().push(card);
    }
    let mut rows: Vec<(TsKey, &String)> = groups
        .iter()
        .filter_map(|(factory, cards)| {
            cards
                .iter()
                .filter_map(|card| card.finished_ts.as_deref())
                .filter_map(ts_key)
                .min()
                .map(|earliest| (earliest, factory))
        })
        .collect();
    rows.sort_by(|(a_ts, a_name), (b_ts, b_name)| a_ts.cmp(b_ts).then_with(|| a_name.cmp(b_name)));
    rows.into_iter()
        .map(|(_, factory)| {
            let metrics = fleet_metrics_of(&groups[factory]);
            (factory.clone(), metrics)
        })
        .collect()
}

/// The serialisation shape of one [`by_factory`] entry in the CLI and
/// `/api/metrics` payloads (issue #36): the factory version first, then
/// the metrics fields flattened into the same object -
/// `{"factory": …, "runs": …, …}`. `Value`-shaped so the caller embeds
/// it as is; a non-object metrics serialisation (impossible today)
/// passes through untouched.
pub fn factory_entry(factory: &str, metrics: &FleetMetrics) -> Value {
    grouped_entry("factory", factory, metrics)
}

/// One `(source, metrics)` pair per intake source found in `scorecards`
/// (issue #106), in the same order [`by_factory`] uses - chronological
/// by each group's earliest finished run, ties by the group's name. A
/// card without a `source_identity` (pre-attribution history the
/// forward migration has not touched, or an item whose spans never
/// carried one) groups under the forward migration's `"unknown"`
/// bucket, so every query answers the same way the backfilled data
/// does. The metrics of a group run over that group's scorecards only -
/// in-flight runs excluded.
pub fn by_source(scorecards: &[Scorecard]) -> Vec<(String, FleetMetrics)> {
    let mut groups: BTreeMap<String, Vec<&Scorecard>> = BTreeMap::new();
    for card in scorecards {
        let source = card
            .source_identity
            .clone()
            .unwrap_or_else(|| SOURCE_UNKNOWN.to_string());
        groups.entry(source).or_default().push(card);
    }
    let mut rows: Vec<(TsKey, &String)> = groups
        .iter()
        .filter_map(|(source, cards)| {
            cards
                .iter()
                .filter_map(|card| card.finished_ts.as_deref())
                .filter_map(ts_key)
                .min()
                .map(|earliest| (earliest, source))
        })
        .collect();
    rows.sort_by(|(a_ts, a_name), (b_ts, b_name)| a_ts.cmp(b_ts).then_with(|| a_name.cmp(b_name)));
    rows.into_iter()
        .map(|(_, source)| {
            let metrics = fleet_metrics_of(&groups[source]);
            (source.clone(), metrics)
        })
        .collect()
}

/// The serialisation shape of one [`by_source`] entry (issue #106): the
/// source identity first, then the metrics fields flattened into the
/// same object - `{"source": …, "runs": …, …}`, the same shape
/// [`factory_entry`] spells with `"factory"`.
pub fn source_entry(source: &str, metrics: &FleetMetrics) -> Value {
    grouped_entry("source", source, metrics)
}

/// The finished runs grouped by work type (issue #4972), unclassified
/// ones under their own name; empty while no run is classified.
pub fn by_work_type(scorecards: &[Scorecard]) -> Vec<Value> {
    if scorecards.iter().all(|card| card.work_type.is_none()) {
        return Vec::new();
    }
    let mut groups: BTreeMap<&str, Vec<&Scorecard>> = BTreeMap::new();
    for card in scorecards
        .iter()
        .filter(|card| card.outcome != Outcome::InFlight)
    {
        let name = card.work_type.map_or("unclassified", |kind| kind.as_str());
        groups.entry(name).or_default().push(card);
    }
    groups
        .iter()
        .map(|(name, cards)| grouped_entry("work_type", name, &fleet_metrics_of(cards)))
        .collect()
}

/// [`factory_entry`]/[`source_entry`]'s body: one label key with
/// `label`, then the metrics fields flattened into the same object.
fn grouped_entry(label_key: &str, label: &str, metrics: &FleetMetrics) -> Value {
    let mut entry = Value::Object(serde_json::Map::new());
    entry
        .as_object_mut()
        .expect("fresh map")
        .insert(label_key.into(), Value::String(label.to_string()));
    let fields = serde_json::to_value(metrics).unwrap_or(Value::Null);
    if let (Some(target), Some(source)) = (entry.as_object_mut(), fields.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    entry
}
