//! spiral_core::quality — the code-quality budget (spiral #116): a
//! ratcheting baseline of static quality metrics.
//!
//! A factory may carry an optional `[quality_budget]` table in
//! `factory/factory.toml`: a list of named metrics, each with a numeric
//! `limit` (the largest value the metric may reach without failing the
//! check) and a `since` timestamp of when the limit was last set. The
//! baseline is captured from the codebase once (`spiral verify quality
//! capture`) and stored in the configuration, so it is versioned by the
//! factory version (ADR-0001 D9) — any budget change changes the version
//! stamped on every span.
//!
//! The ratchet policy (spiral #116): a budget may be lowered or kept to
//! match a measured baseline without ceremony, but raising a limit needs
//! the explicit override (`--allow-raise` on the capture command) and is
//! logged as a `quality_budget_raised` span with the old value, the new
//! value and the timestamp.
//!
//!   - [`QualityMetric`], [`QualityBudget`], the `[quality_budget]`
//!     section as data (optional on `Factory` — absent means no gate);
//!   - [`Measurement`], [`check`], [`MetricCheck`] and [`QualityReport`],
//!     the enforcement comparison: one pass/fail per metric with the
//!     current value, the budget and the delta;
//!   - [`ratchet`], [`RatchetChange`] and [`RatchetDecision`], the
//!     lowered-never-raised policy between an old and a new budget;
//!   - [`refresh_proposals`] and [`RefreshProposal`], the drift guard:
//!     metrics measured strictly below their limit are proposed for
//!     lowering, so the baseline stays tight as the code improves;
//!   - [`quality_budget_errors`], the configuration problems
//!     [`crate::factory::validate`] folds into its report;
//!   - [`KNOWN_METRICS`], the measurable metric vocabulary (the counter
//!     implementations live in spiral-cli's quality module — the same
//!     method serves capture and check).
//!
//! Pure: takes data and returns data. No file is read here; the file and
//! codebase side lives in spiral-cli (ADR-0001 D2).

use crate::span::{span_id, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map};
use std::fmt;

/// The metrics the checker knows how to measure (spiral #116). A budget
/// naming anything else is rejected by [`quality_budget_errors`], so a
/// typo can never silently pass. The unit of every metric is a count over
/// the workspace's `.rs` files; the counters are text-pattern counts in
/// spiral-cli (one consistent method for capture and check).
pub const KNOWN_METRICS: [&str; 4] = [
    "lint_suppressions",
    "panicking_calls",
    "unsafe_blocks",
    "todo_marks",
];

/// One metric budget (spiral #116): a `[quality_budget.metrics]` entry of
/// `factory.toml` — the metric's `name`, the largest value `limit` it may
/// reach, and `since`, the timestamp the limit was last set (optional;
/// the capture always writes it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityMetric {
    pub name: String,
    pub limit: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

/// The `[quality_budget]` table of `factory.toml` (spiral #116): the
/// scope the metrics are measured over (a directory relative to the
/// checkout root, default `rust/crates`) and the metric limits. Optional
/// on `Factory`; absent means no quality gate is configured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default)]
    pub metrics: Vec<QualityMetric>,
}

/// One measured metric: the metric `name` and its measured `value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Measurement {
    pub name: String,
    pub value: u64,
}

/// One per-metric result of [`check`] (spiral #116): pass/fail with the
/// current `value`, the budget `limit` and the signed `delta`
/// (`value - limit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricCheck {
    pub name: String,
    pub value: u64,
    pub limit: u64,
    pub delta: i64,
    pub pass: bool,
}

/// The enforcement report of [`check`] (spiral #116): every budget
/// metric's result, and `ok` — `false` when any metric exceeds its
/// budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityReport {
    pub ok: bool,
    pub entries: Vec<MetricCheck>,
}

impl fmt::Display for QualityReport {
    /// The failure summary: one line per regressed metric.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for entry in self.entries.iter().filter(|entry| !entry.pass) {
            writeln!(
                f,
                "quality budget: {} is {}, above the budget {} (+{})",
                entry.name, entry.value, entry.limit, entry.delta
            )?;
        }
        Ok(())
    }
}

/// How a ratchet step changes one metric's limit (spiral #116),
/// serialised in lowercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RatchetAction {
    /// The new limit is lower: always accepted.
    Lowered,
    /// The limit is unchanged.
    Kept,
    /// The limit is higher: accepted only with the explicit override.
    Raised,
    /// A metric the old budget did not budget: accepted.
    Added,
    /// A metric dropped from the budget: accepted.
    Removed,
}

/// One metric's ratchet step (spiral #116). Either bound may be absent —
/// `new_limit` `None` only on a [`RatchetAction::Removed`], `old_limit`
/// `None` only on an [`RatchetAction::Added`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatchetChange {
    pub name: String,
    pub old_limit: Option<u64>,
    pub new_limit: Option<u64>,
    pub action: RatchetAction,
}

/// The result of [`ratchet`] (spiral #116): `accepted` is `false` exactly
/// when [`RatchetDecision::declines`] is non-empty (a raise without the
/// override), and the accepted steps are in `changes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatchetDecision {
    pub accepted: bool,
    pub changes: Vec<RatchetChange>,
    pub declines: Vec<String>,
}

/// One lowering proposal of [`refresh_proposals`] (spiral #116): the
/// metric, its `measured` value, the `limit` it sits below, and the
/// `proposed_limit` the baseline should ratchet down to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshProposal {
    pub name: String,
    pub measured: u64,
    pub limit: u64,
    pub proposed_limit: u64,
}

/// One `[quality_budget]` section to embed in `factory.toml`, read back
/// out of its TOML text ([`QualityBudget::parse_section`]).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetSection {
    #[serde(rename = "quality_budget")]
    quality_budget: QualityBudget,
}

impl QualityBudget {
    /// The `[quality_budget]` section text as a [`QualityBudget`]. The
    /// section is read from `quality_budget = { … }` TOML (the whole
    /// table form), so the message names the key; unknown keys are an
    /// error.
    pub fn parse_section(text: &str) -> Result<QualityBudget, String> {
        toml::from_str::<BudgetSection>(text)
            .map(|section| section.quality_budget)
            .map_err(|e| format!("quality_budget: {e}"))
    }

    /// The budget as the TOML section text `factory.toml` embeds:
    /// `[quality_budget]` followed by one `[[quality_budget.metrics]]`
    /// table per metric, in list order. The render is deterministic —
    /// the same budget always renders the same bytes.
    pub fn to_section(&self) -> String {
        let mut text = String::from("[quality_budget]\n");
        if let Some(scope) = &self.scope {
            text.push_str(&format!("scope = {scope:?}\n"));
        }
        for metric in &self.metrics {
            text.push_str("[[quality_budget.metrics]]\n");
            text.push_str(&format!("name = {:?}\n", metric.name));
            text.push_str(&format!("limit = {}\n", metric.limit));
            if let Some(since) = &metric.since {
                text.push_str(&format!("since = {since:?}\n"));
            }
        }
        text
    }
}

/// The enforcement comparison (spiral #116): measure against budget.
/// Every budget metric must have a measurement — a metric without one is
/// a measurement inconsistency, an error, never a silent skip — and the
/// metric passes when its value is at or below its `limit`. Metrics
/// measured but not budgeted are ignored. The report is ordered like the
/// budget.
pub fn check(
    budget: &QualityBudget,
    measurements: &[Measurement],
) -> Result<QualityReport, String> {
    let mut entries = Vec::new();
    for metric in &budget.metrics {
        let value = measurements
            .iter()
            .find(|m| m.name == metric.name)
            .map(|m| m.value)
            .ok_or_else(|| format!("quality budget: no measurement for metric {}", metric.name))?;
        let delta = value as i64 - metric.limit as i64;
        entries.push(MetricCheck {
            name: metric.name.clone(),
            value,
            limit: metric.limit,
            delta,
            pass: value <= metric.limit,
        });
    }
    let ok = entries.iter().all(|entry| entry.pass);
    Ok(QualityReport { ok, entries })
}

/// The ratchet policy (spiral #116): between an old and a new set of
/// budget metrics, a limit may be lowered or kept, a metric may be added
/// or dropped, and a limit may rise only when `allow_raise` is set — the
/// explicit override the capture command carries as `--allow-raise`. The
/// decision lists one [`RatchetChange`] per step in `new`-then-removal
/// order and one decline per disallowed raise; `accepted` is false
/// exactly when a decline exists (accepting would otherwise silently
/// loosen the guard).
pub fn ratchet(old: &[QualityMetric], new: &[QualityMetric], allow_raise: bool) -> RatchetDecision {
    let mut changes = Vec::new();
    let mut declines = Vec::new();
    for metric in new {
        let old_limit = old.iter().find(|o| o.name == metric.name).map(|o| o.limit);
        let action = match old_limit {
            Some(before) if metric.limit < before => RatchetAction::Lowered,
            Some(before) if metric.limit == before => RatchetAction::Kept,
            Some(before) => {
                if allow_raise {
                    RatchetAction::Raised
                } else {
                    declines.push(format!(
                        "quality budget: {} would rise from {before} to {}; raising a budget \
                         requires the --allow-raise override",
                        metric.name, metric.limit
                    ));
                    RatchetAction::Raised
                }
            }
            None => RatchetAction::Added,
        };
        changes.push(RatchetChange {
            name: metric.name.clone(),
            old_limit,
            new_limit: Some(metric.limit),
            action,
        });
    }
    for metric in old {
        if !new.iter().any(|n| n.name == metric.name) {
            changes.push(RatchetChange {
                name: metric.name.clone(),
                old_limit: Some(metric.limit),
                new_limit: None,
                action: RatchetAction::Removed,
            });
        }
    }
    RatchetDecision {
        accepted: declines.is_empty(),
        changes,
        declines,
    }
}

/// The drift guard (spiral #116): every budget metric measured strictly
/// below its limit proposes lowering the limit to the measured value, so
/// an improved codebase tightens the budget instead of leaving the stale
/// baseline loose. Order follows the budget.
pub fn refresh_proposals(
    measurements: &[Measurement],
    budget: &QualityBudget,
) -> Vec<RefreshProposal> {
    let mut proposals = Vec::new();
    for metric in &budget.metrics {
        if let Some(measurement) = measurements.iter().find(|m| m.name == metric.name) {
            if measurement.value < metric.limit {
                proposals.push(RefreshProposal {
                    name: metric.name.clone(),
                    measured: measurement.value,
                    limit: metric.limit,
                    proposed_limit: measurement.value,
                });
            }
        }
    }
    proposals
}

/// The configuration problems of one budget (spiral #116): the empty
/// names, the duplicates, the unknown metric names, and an empty budget
/// (a `[quality_budget]` table with no metrics is a mistake — the gate
/// would pass vacuously). Each message names the key, prefixed the way
/// the factory validator's messages are.
pub fn quality_budget_errors(budget: &QualityBudget) -> Vec<String> {
    let mut errors = Vec::new();
    if budget.metrics.is_empty() {
        errors
            .push("factory.toml: quality_budget.metrics must list at least one metric".to_string());
    }
    if let Some(scope) = &budget.scope {
        if scope.is_empty() {
            errors.push("factory.toml: quality_budget.scope must not be empty".to_string());
        }
    }
    let mut seen = Vec::new();
    for (index, metric) in budget.metrics.iter().enumerate() {
        if metric.name.is_empty() {
            errors.push(format!(
                "factory.toml: quality_budget.metrics[{index}].name is empty"
            ));
        } else if !KNOWN_METRICS.contains(&metric.name.as_str()) {
            errors.push(format!(
                "factory.toml: quality_budget.metrics[{index}].name {:?} is not a known metric ({})",
                metric.name,
                KNOWN_METRICS.join(", ")
            ));
        }
        if seen.contains(&metric.name) {
            errors.push(format!(
                "factory.toml: quality_budget.metrics[{index}].name {:?} appears more than once",
                metric.name
            ));
        }
        seen.push(metric.name.clone());
    }
    errors
}

/// The raise log line as a span (spiral #116): one `quality_budget_raised`
/// span per overridden raise, carrying the metric, the old value, the new
/// value and the override flag. The id is derived from the event's data,
/// so the same raise logged twice is one span.
pub fn quality_budget_raised_span(
    ts: &str,
    factory_version: &str,
    metric: &str,
    old: u64,
    new: u64,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("metric".to_string(), json!(metric));
    attrs.insert("old".to_string(), json!(old));
    attrs.insert("new".to_string(), json!(new));
    attrs.insert("override".to_string(), json!(true));
    Span::new(
        span_id(
            "quality_budget_raised",
            &format!("{metric}:{old}->{new}:{ts}"),
        ),
        ts.to_string(),
        None,
        None,
        Stage::Verify,
        "quality_budget_raised",
        "spiral",
        factory_version,
        attrs,
    )
}
