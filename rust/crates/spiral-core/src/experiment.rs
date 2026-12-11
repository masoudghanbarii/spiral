//! spiral_core::experiment — the experiment ledger of the hill-climbing
//! loop (ADR-0001 D8/H3, issue #38). Every factory improvement is an
//! experiment: when the improvement issue's pull request merges, the
//! experiment starts with a baseline — the fleet metrics over the last
//! `improve.trial_items` items that finished before the merge — and after
//! `trial_items` distinct items have finished in the trial window, the
//! metrics decide one of two outcomes with no person approving either:
//!
//!   - `Keep` — the primary metric (`runs_per_shipped_item`, lower is
//!     better) did not worsen and no guard metric regressed by more than
//!     `improve.guard_delta`;
//!   - `Revert` — otherwise; the reactor opens the revert issue.
//!
//! The pieces, all pure:
//!
//!   - [`Experiment`], one improvement's ledger entry, and
//!     [`ExperimentStatus`], its `Trial`/`Kept`/`Reverted` state;
//!   - [`improvement_signature_hash`], how a work item's spans say the
//!     item is a factory improvement (`<!-- spiral:signature:… -->`,
//!     the analysis's marker, issue #37);
//!   - [`experiment_start`], the start of one improvement's experiment —
//!     `None` before its `pr_merged` span, the baseline afterwards; the
//!     windows are read against the merge timestamp, so starting the
//!     ledger entry on a later pass (an experiment waits while another is
//!     in trial) still measures the same window;
//!   - [`Decision`] and [`experiment_decision`], the trial's verdict;
//!   - [`experiment_trial_metrics`], the trial window the verdict read;
//!   - [`can_start`], the one-trial-at-a-time gate `spiral analyze`
//!     consults;
//!   - [`revert_issue_title`] and [`revert_issue_body`], the revert
//!     issue's text, ending in the `<!-- spiral:revert:<id> -->` marker;
//!   - the span constructors [`experiment_started_span`],
//!     [`experiment_kept_span`] and [`experiment_reverted_span`] — the
//!     facts the ledger folds back from by [`experiments_from_spans`], and
//!     whose ids are per experiment, not per pass, so the store's own
//!     dedup makes every fact at-most-once.
//!
//! A metric that is `null` on either side of a comparison is ignored: a
//! window without a denominator for the rate judges nothing.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The GitHub effect, the store and the agent live in
//! spiral-exec and spiral-cli.

use crate::factory::Improve;
use crate::metrics::{fleet_metrics, FleetMetrics};
use crate::scorecard::Scorecard;
use crate::signatures::marker_hash;
use crate::span::{span_id, ts_key, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// The span kind of an experiment's start (issue #38): the `attrs` carry
/// the experiment's fields with its baseline.
pub const EXPERIMENT_STARTED: &str = "experiment_started";
/// The span kind of a trial's `Keep` outcome (issue #38), with the
/// primary metric's delta.
pub const EXPERIMENT_KEPT: &str = "experiment_kept";
/// The span kind of a trial's `Revert` outcome (issue #38), with the
/// trial metrics and the reasons.
pub const EXPERIMENT_REVERTED: &str = "experiment_reverted";

/// The revert marker's prefix, `<!-- spiral:revert:` — the last line of a
/// revert issue's body, carrying the experiment's item reference.
pub const REVERT_MARKER_PREFIX: &str = "<!-- spiral:revert:";
/// The marker line's suffix, ` -->`.
pub const REVERT_MARKER_SUFFIX: &str = " -->";

/// The chronological sort key [`ts_key`] hands out, named so the
/// windows' ranking tables stay readable.
type TsKey = (u64, u64, u64, u64, u64, u64, u64);

/// The state of one experiment's ledger entry (issue #38), serialised in
/// snake_case. `Trial` runs until the trial window fills and the
/// [`experiment_decision`] verdict lands as a span; `Kept` and `Reverted`
/// are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentStatus {
    /// The trial window is still filling.
    Trial,
    /// The trial kept the improvement.
    Kept,
    /// The trial reverted the improvement.
    Reverted,
}

/// One improvement's ledger entry (issue #38). `id` is the improvement
/// issue's item reference — the issue the factory implemented and merged
/// — and the fields fold from the item's `experiment_started` and
/// decision spans ([`experiments_from_spans`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Experiment {
    /// The improvement issue's item reference (`owner/repo#n`); also the
    /// revert issue's marker payload.
    pub id: ItemRef,
    /// The improvement issue's number, again by itself for the callers
    /// that only want the number.
    pub issue: u64,
    /// The `signature_hash` of the improvement this issue fixed —
    /// [`improvement_signature_hash`] of the item's spans.
    pub signature_hash: String,
    /// The `pr_merged` span's `ts` the experiment started at.
    pub started_ts: String,
    /// The baseline: [`fleet_metrics`] over the last `trial_items` items
    /// that finished before `started_ts`.
    pub baseline: FleetMetrics,
    /// Where the trial ended — or [`ExperimentStatus::Trial`] while it
    /// still runs.
    pub status: ExperimentStatus,
}

/// One trial's verdict (issue #38). `Keep` carries the primary metric's
/// delta (trial minus baseline; a negative delta improved) and `Revert`
/// the reasons — one per metric that regressed, each naming it.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// The trial window has not filled yet.
    Pending,
    /// The trial kept the improvement.
    Keep { delta: Option<f64> },
    /// The trial reverted the improvement.
    Revert { reasons: Vec<String> },
}

/// The signature hash an improvement item's spans carry (issue #38): the
/// payload of the `<!-- spiral:signature:<hash> -->` marker in the
/// earliest recorded `body` attribute — the improvement issue's body as
/// GitHub ingest recorded it. `None` when the spans carry no such line:
/// the ledger tracks only the improvements it can name.
pub fn improvement_signature_hash(spans: &[Span]) -> Option<String> {
    let mut ordered: Vec<&Span> = spans.iter().collect();
    ordered.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
    ordered.iter().find_map(|span| {
        span.attrs
            .get("body")
            .and_then(Value::as_str)
            .and_then(marker_hash)
    })
}

/// The start of one improvement's experiment (issue #38): when the
/// improvement item has a `pr_merged` span, the experiment starts at that
/// span's timestamp, its baseline the [`fleet_metrics`] over the last
/// `trial_items` items that finished before it. `None` before the merge,
/// or when the spans carry no signature marker
/// ([`improvement_signature_hash`]) — a work item that is no named
/// improvement starts no experiment.
///
/// The windows read against the merge `ts`, so calling this on a later
/// pass (the caller defers starts while another experiment is in trial)
/// yields the same baseline the merge day would have.
pub fn experiment_start(
    improvement_item_spans: &[Span],
    all_scorecards: &[Scorecard],
    trial_items: usize,
) -> Option<Experiment> {
    let signature_hash = improvement_signature_hash(improvement_item_spans)?;
    // The item ref: the traces' carries the item on every span; the
    // first one with it wins.
    let id = improvement_item_spans
        .iter()
        .find_map(|span| span.item.clone())?;
    // The merge: the earliest `pr_merged` span starts the experiment.
    let merged = improvement_item_spans
        .iter()
        .filter(|span| span.kind == "pr_merged")
        .min_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)))?;
    let baseline = fleet_metrics(&items_window(
        all_scorecards,
        merged.ts_key(),
        false,
        trial_items,
    ));
    Some(Experiment {
        issue: id.issue,
        id,
        signature_hash,
        started_ts: merged.ts.clone(),
        baseline,
        status: ExperimentStatus::Trial,
    })
}

/// The last `n` items' scorecards whose latest `finished_ts` sits before
/// (`after` false — the baseline window) or after (`after` true — the
/// trial window) the cutoff timestamp's sort key: the
/// [`crate::metrics::last_n_items`] shape with a cutoff. The selection is
/// by item, so every run of a selected item is kept and the metrics drop
/// the in-flight ones; a finished run without an item ref is not
/// selectable. `n` 0, no cutoff, or no qualifying item gives none.
fn items_window(
    scorecards: &[Scorecard],
    cutoff: Option<TsKey>,
    after: bool,
    n: usize,
) -> Vec<Scorecard> {
    if n == 0 {
        return Vec::new();
    }
    let Some(cutoff) = cutoff else {
        return Vec::new();
    };
    // The latest qualifying finish per item label (owned, so the ranking
    // owns nothing from `scorecards`).
    let mut latest: BTreeMap<String, Option<TsKey>> = BTreeMap::new();
    for card in scorecards {
        let Some(item) = &card.item else {
            continue;
        };
        let entry = latest.entry(item.to_string()).or_insert(None);
        if let Some(finish) = card.finished_ts.as_deref().and_then(ts_key) {
            let qualifies = if after {
                finish > cutoff
            } else {
                finish < cutoff
            };
            if qualifies && entry.map(|seen| finish > seen).unwrap_or(true) {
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

/// How many distinct work items the scorecards belong to — a finished
/// run without a ref counts for none.
fn distinct_items(scorecards: &[Scorecard]) -> usize {
    scorecards
        .iter()
        .filter_map(|card| card.item.as_ref())
        .map(|item| item.to_string())
        .collect::<BTreeSet<_>>()
        .len()
}

/// One trial's verdict (issue #38): `Pending` until `trial_items`
/// distinct items have finished after `started_ts`, then the trial
/// metrics — [`fleet_metrics`] over those items — judge the experiment.
///
///   - the primary metric `runs_per_shipped_item` is lower-is-better: a
///     worse trial value reverts, with a reason naming it;
///   - the guard metrics `first_pass_ci_rate` and `verifier_pass_rate`
///     are higher-is-better, `park_rate`, `fail_rate` and
///     `escaped_defect_rate` lower-is-better: a worsening above
///     `improve.guard_delta` (an absolute difference) reverts, with a
///     reason naming the metric;
///   - a metric that is `null` on either side is ignored.
///
/// Every other case keeps. A `started_ts` the reader cannot place ranks
/// no window and stays `Pending`.
pub fn experiment_decision(
    experiment: &Experiment,
    all_scorecards: &[Scorecard],
    trial_items: usize,
    cfg: &Improve,
) -> Decision {
    let Some(start_key) = ts_key(&experiment.started_ts) else {
        return Decision::Pending;
    };
    let trial = items_window(all_scorecards, Some(start_key), true, trial_items);
    if distinct_items(&trial) < trial_items {
        return Decision::Pending;
    }
    let trial_metrics = fleet_metrics(&trial);
    let baseline = &experiment.baseline;

    let delta = delta_of(
        trial_metrics.runs_per_shipped_item,
        baseline.runs_per_shipped_item,
    );
    let mut reasons = Vec::new();
    if let (Some(trial), Some(base)) = (
        trial_metrics.runs_per_shipped_item,
        baseline.runs_per_shipped_item,
    ) {
        if trial > base {
            reasons.push(format!(
                "primary metric runs_per_shipped_item worsened: trial {trial} vs baseline {base}"
            ));
        }
    }
    // The guards: `true` for the higher-is-better rates, `false` for the
    // lower-is-better failure rates, in the issue's order.
    let guards = [
        (
            "first_pass_ci_rate",
            trial_metrics.first_pass_ci_rate,
            baseline.first_pass_ci_rate,
            true,
        ),
        (
            "verifier_pass_rate",
            trial_metrics.verifier_pass_rate,
            baseline.verifier_pass_rate,
            true,
        ),
        (
            "park_rate",
            trial_metrics.park_rate,
            baseline.park_rate,
            false,
        ),
        (
            "fail_rate",
            trial_metrics.fail_rate,
            baseline.fail_rate,
            false,
        ),
        (
            "escaped_defect_rate",
            trial_metrics.escaped_defect_rate,
            baseline.escaped_defect_rate,
            false,
        ),
    ];
    for (name, trial, base, higher_is_better) in guards {
        let (Some(trial), Some(base)) = (trial, base) else {
            continue;
        };
        let worsened_by = if higher_is_better {
            base - trial
        } else {
            trial - base
        };
        if worsened_by > cfg.guard_delta {
            reasons.push(format!(
                "guard metric {name} worsened by {worsened_by}, beyond guard_delta {}: \
                 trial {trial} vs baseline {base}",
                cfg.guard_delta
            ));
        }
    }
    if reasons.is_empty() {
        Decision::Keep { delta }
    } else {
        Decision::Revert { reasons }
    }
}

/// The primary metric's delta between the trial and the baseline
/// (trial minus baseline: negative is an improvement, `None` when either
/// side is `null`).
fn delta_of(trial: Option<f64>, baseline: Option<f64>) -> Option<f64> {
    match (trial, baseline) {
        (Some(trial), Some(base)) => Some(trial - base),
        _ => None,
    }
}

/// The trial window's metrics ([`fleet_metrics`] over the last
/// `trial_items` items that finished after `started_ts`) — the numbers
/// the verdict read. The reverted span's `attrs.trial` carries them
/// (issue #38).
pub fn experiment_trial_metrics(
    experiment: &Experiment,
    all_scorecards: &[Scorecard],
    trial_items: usize,
) -> FleetMetrics {
    fleet_metrics(&items_window(
        all_scorecards,
        ts_key(&experiment.started_ts),
        true,
        trial_items,
    ))
}

/// Whether another experiment may start (issue #38): false while any
/// experiment in `experiments` is in `Trial` — only one experiment can be
/// in trial at a time, so the metrics judge one change at a time.
pub fn can_start(experiments: &[Experiment]) -> bool {
    !experiments
        .iter()
        .any(|experiment| experiment.status == ExperimentStatus::Trial)
}

/// The revert issue's title (issue #38): `Revert …`, so GitHub ingest
/// reads the revert's own merge as the item-less `revert_merged` fact
/// (issue #35).
pub fn revert_issue_title(experiment: &Experiment) -> String {
    format!("Revert factory improvement {}", experiment.id)
}

/// The revert issue's body (issue #38): `## Context` (the experiment and
/// the reasons), `## Scope` (revert the merge commit of the improvement
/// pull request in a new pull request), `## Acceptance criteria` as a
/// task list, ending with the marker line
/// `<!-- spiral:revert:<id> -->`.
pub fn revert_issue_body(experiment: &Experiment, reasons: &[String]) -> String {
    let mut body = String::new();
    let _ = writeln!(
        body,
        "## Context\n\nImprovement experiment `{id}` (signature hash `{hash}`) started at \
         {started}. The trial window's metrics regressed:\n",
        id = experiment.id,
        hash = experiment.signature_hash,
        started = experiment.started_ts,
    );
    for reason in reasons {
        let _ = writeln!(body, "- {reason}");
    }
    let _ = writeln!(
        body,
        "\n## Scope\n\nRevert the merge commit of the improvement pull request of {id} in a \
         new pull request. The revert restores the metrics the trial judged against the \
         baseline.",
        id = experiment.id,
    );
    let _ = writeln!(body, "\n## Acceptance criteria\n");
    let _ = writeln!(
        body,
        "- [ ] The revert pull request merges, undoing the merge commit of {id}.",
        id = experiment.id,
    );
    let _ = writeln!(
        body,
        "- [ ] The improvement issue {id} is closed once the revert lands.",
        id = experiment.id,
    );
    let _ = write!(
        body,
        "\n{}{}{}",
        REVERT_MARKER_PREFIX, experiment.id, REVERT_MARKER_SUFFIX
    );
    body
}

/// The `experiment_started` fact of one experiment (issue #38): stage
/// `improve`, source `spiral`, on the improvement item's trace, the
/// experiment's identity and baseline in `attrs`. The id is unique per
/// experiment, so the store's dedup makes the fact at-most-once — a
/// repeated (or re-passed) attempt appends nothing.
pub fn experiment_started_span(experiment: &Experiment, now: &str, factory_version: &str) -> Span {
    let mut attrs = identity_attrs(experiment);
    if let Ok(baseline) = serde_json::to_value(&experiment.baseline) {
        attrs.insert("baseline".into(), baseline);
    }
    ledger_span(EXPERIMENT_STARTED, experiment, attrs, now, factory_version)
}

/// The `experiment_kept` fact of one trial (issue #38): the `Keep`
/// verdict carries the primary metric's delta, `null` when either side
/// of the comparison was `null`.
pub fn experiment_kept_span(
    experiment: &Experiment,
    delta: Option<f64>,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = identity_attrs(experiment);
    attrs.insert(
        "delta".into(),
        delta.map(Value::from).unwrap_or(Value::Null),
    );
    ledger_span(EXPERIMENT_KEPT, experiment, attrs, now, factory_version)
}

/// The `experiment_reverted` fact of one trial (issue #38): the `Revert`
/// verdict carries the trial metrics ([`experiment_trial_metrics`]) and
/// the reasons verbatim.
pub fn experiment_reverted_span(
    experiment: &Experiment,
    trial: &FleetMetrics,
    reasons: &[String],
    now: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = identity_attrs(experiment);
    if let Ok(trial) = serde_json::to_value(trial) {
        attrs.insert("trial".into(), trial);
    }
    attrs.insert("reasons".into(), json!(reasons));
    ledger_span(EXPERIMENT_REVERTED, experiment, attrs, now, factory_version)
}

/// The attrs every experiment fact carries: the ledger identity.
fn identity_attrs(experiment: &Experiment) -> Map<String, Value> {
    let mut attrs = Map::new();
    attrs.insert("id".into(), json!(experiment.id.to_string()));
    attrs.insert("issue".into(), json!(experiment.issue));
    attrs.insert("signature_hash".into(), json!(experiment.signature_hash));
    attrs.insert("started_ts".into(), json!(experiment.started_ts));
    attrs
}

/// One ledger fact: the kind on the improvement item's trace, the id
/// per experiment and kind (at-most-once by the store's dedup).
fn ledger_span(
    kind: &str,
    experiment: &Experiment,
    attrs: Map<String, Value>,
    now: &str,
    factory_version: &str,
) -> Span {
    Span::new(
        span_id("spiral", &format!("{kind}:{}", experiment.id)),
        now.to_string(),
        Some(experiment.id.clone()),
        None,
        Stage::Improve,
        kind,
        "spiral",
        factory_version,
        attrs,
    )
}

/// The started_ts-then-id order of two experiments (issue #38) — the
/// ledger's listing order, and how [`experiment_start`] windows and the
/// run's one-trial gate pick the earliest merge.
pub fn experiments_started_order(a: &Experiment, b: &Experiment) -> std::cmp::Ordering {
    ts_key(&a.started_ts)
        .cmp(&ts_key(&b.started_ts))
        .then_with(|| a.id.to_string().cmp(&b.id.to_string()))
}

/// Every experiment in the item traces (issue #38), folded from the
/// [`EXPERIMENT_STARTED`] spans and the decision spans after them: a
/// started experiment is `Trial` until an [`EXPERIMENT_KEPT`] or
/// [`EXPERIMENT_REVERTED`] span — the last one in store order wins the
/// status when a trace somehow carries both. The ledger's identity comes
/// from the started span's `attrs` (a `started_ts` the attrs carry is the
/// merge time; the fallback is the fact's own `ts`); a started span with
/// an unreadable baseline is skipped (reader tolerance). Items without a
/// started span carry no experiment — never-started improvements are no
/// ledger entries. Output in `started_ts` order, ties by `id`.
pub fn experiments_from_spans(spans_by_item: &BTreeMap<ItemRef, Vec<Span>>) -> Vec<Experiment> {
    let mut experiments = Vec::new();
    for (item, spans) in spans_by_item {
        let started = spans
            .iter()
            .filter(|span| span.kind == EXPERIMENT_STARTED)
            .min_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
        let Some(started) = started else { continue };
        let baseline = started
            .attrs
            .get("baseline")
            .and_then(|value| serde_json::from_value::<FleetMetrics>(value.clone()).ok());
        let Some(baseline) = baseline else { continue };
        let status = spans
            .iter()
            .filter(|span| span.kind == EXPERIMENT_KEPT || span.kind == EXPERIMENT_REVERTED)
            .max_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)))
            .map(|span| {
                if span.kind == EXPERIMENT_KEPT {
                    ExperimentStatus::Kept
                } else {
                    ExperimentStatus::Reverted
                }
            })
            .unwrap_or(ExperimentStatus::Trial);
        experiments.push(Experiment {
            id: item.clone(),
            issue: started
                .attrs
                .get("issue")
                .and_then(Value::as_u64)
                .unwrap_or(item.issue),
            signature_hash: started
                .attrs
                .get("signature_hash")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            started_ts: started
                .attrs
                .get("started_ts")
                .and_then(Value::as_str)
                .unwrap_or(&started.ts)
                .to_string(),
            baseline,
            status,
        });
    }
    experiments.sort_by(experiments_started_order);
    experiments
}
