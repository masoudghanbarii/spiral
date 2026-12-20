//! spiral_core::cost — usage-cost scoping (issue #106). When one run
//! produces several work items (children the run spawned), the run's
//! usage cost must be counted once, at the scope the run record
//! declares — never duplicated across the items or dropped onto
//! whichever item a query happened to touch first.
//!
//! The run record carries the `cost_scope` field (`workspace` by
//! default, `item` when a deployment records item-scoped costs); figures
//! ride the record's `usage_cost` attribute. Every query here is keyed
//! on that declared scope: a workspace-scoped cost answers at the run
//! level only, and a per-work-item query over such records reads zero —
//! the cost-misattribution pitfall of issue #106, pinned by a regression
//! test in this crate.
//!
//! Per-source pricing awareness (issue #356): when multiple sources
//! report usage against the same model name, each source may have a
//! different pricing status. This module now tracks whether a price was
//! resolved for each usage entry, preserves that status through
//! aggregation by model name, and exposes the unpriced flag so the
//! usage panel can warn operators when any grouped bucket contains at
//! least one unpriced entry. Zero-cost zero-token entries are treated
//! as legitimate no-ops and never trigger the unpriced warning.
//!
//! Pure: takes data and returns data — no I/O, no clock (ADR-0001 D2).

use crate::span::Span;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `cost_scope` of costs that are not per work item (issue #106):
/// the run record's default, read wherever a run record carries no
/// explicit scope.
pub const COST_SCOPE_WORKSPACE: &str = "workspace";

/// The `cost_scope` of costs a deployment records per work item — the
/// only scope a per-item query counts (issue #106).
pub const COST_SCOPE_ITEM: &str = "item";

/// The attr key a run record's usage figure rides (issue #106). The
/// daemon snapshot records none today; the contract is what a
/// deployment that records usage spells.
pub const USAGE_COST_ATTR: &str = "usage_cost";

/// One usage entry with per-source pricing status (issue #356). Each
/// entry records whether a price was successfully resolved for this
/// entry's source ID and model combination. Entries with zero cost and
/// zero tokens are treated as no-ops and are never marked unpriced,
/// regardless of whether a price lookup would have succeeded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageEntry {
    /// The source ID that produced this usage entry (e.g., a GitHub
    /// sender identity or intake channel identifier).
    pub source_id: String,
    /// The model name used for this usage (e.g., "gpt-4", "claude-3").
    pub model: String,
    /// The usage cost in the deployment's currency (USD by convention).
    pub cost: f64,
    /// The number of tokens consumed (input + output).
    pub tokens: u64,
    /// Whether a price was successfully resolved for this source ID and
    /// model combination. `true` when priced, `false` when unpriced.
    /// Zero-cost zero-token entries are always `true` (not unpriced),
    /// as they represent legitimate no-op usage rather than missing
    /// pricing data.
    pub priced: bool,
}

/// One model group in the usage aggregation (issue #356). When multiple
/// usage entries share the same model name but come from different
/// sources, they are grouped by model. The group's `unpriced` flag is
/// `true` if at least one entry in the group is unpriced (i.e., has
/// `priced == false` and is not a zero-cost zero-token no-op).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelGroup {
    /// The model name that defines this group.
    pub model: String,
    /// The total cost across all entries in this group.
    pub total_cost: f64,
    /// The total tokens across all entries in this group.
    pub total_tokens: u64,
    /// Whether any entry in this group is unpriced. `true` means at
    /// least one entry lacks a resolved price and contributes to the
    /// total without a known cost — the operator should see this
    /// warning to avoid underestimating actual spend.
    pub unpriced: bool,
    /// The number of entries in this group.
    pub entry_count: usize,
}

/// The scope a run record's costs are accounted at: the record's
/// `cost_scope` field, `workspace` where unset — costs were workspace-
/// scoped before the field existed (issue #106), and old records must
/// not silently turn item-scoped. A query counts `item`-spelled records
/// per item ([`item_cost`]); every other spelling is not item-scoped.
pub fn cost_scope_of(record: &Span) -> &str {
    record
        .cost_scope
        .as_deref()
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
        .unwrap_or(COST_SCOPE_WORKSPACE)
}

/// Aggregate usage entries by model name, preserving per-source pricing
/// status through grouping (issue #356). When multiple entries share the
/// same model name but come from different sources, this function groups
/// them and sets the `unpriced` flag on the group if at least one entry
/// is unpriced.
///
/// Zero-cost zero-token entries are treated as legitimate no-ops and do
/// not trigger the unpriced flag, even if they lack a resolved price.
/// This prevents false-positive warnings for usage that represents no
/// actual work.
pub fn aggregate_by_model(entries: &[UsageEntry]) -> Vec<ModelGroup> {
    use std::collections::BTreeMap;

    let mut groups: BTreeMap<String, ModelGroup> = BTreeMap::new();

    for entry in entries {
        // A zero-cost zero-token entry is a no-op: it never triggers
        // the unpriced flag, regardless of its `priced` status.
        let is_noop = entry.cost == 0.0 && entry.tokens == 0;
        let effective_priced = if is_noop { true } else { entry.priced };

        let group = groups
            .entry(entry.model.clone())
            .or_insert_with(|| ModelGroup {
                model: entry.model.clone(),
                total_cost: 0.0,
                total_tokens: 0,
                unpriced: false,
                entry_count: 0,
            });

        group.total_cost += entry.cost;
        group.total_tokens += entry.tokens;
        group.entry_count += 1;

        // Propagate the unpriced flag: if any entry in the group is
        // unpriced (and not a no-op), the group is unpriced.
        if !effective_priced {
            group.unpriced = true;
        }
    }

    groups.into_values().collect()
}

/// Determine whether a usage entry should be marked as priced for a
/// given source ID and model combination (issue #356). This is a
/// placeholder for the actual price lookup logic that would consult a
/// pricing table or external service.
///
/// Returns `true` if a price is found, `false` if no price exists for
/// the given source and model. The caller is responsible for handling
/// zero-cost zero-token no-ops (which should always be treated as
/// priced, not unpriced).
pub fn resolve_pricing(source_id: &str, model: &str) -> bool {
    // Placeholder implementation: in a real deployment, this would
    // consult a pricing table (e.g., model pricing database, API
    // response from a pricing service, or configuration file).
    // For now, we assume all known models are priced, and unknown
    // sources are unpriced.
    !source_id.is_empty() && !model.is_empty()
}

/// One run's usage cost out of its records, `None` when none of them
/// carries a figure (issue #106). The last figure spelled wins — a run
/// may reach the store through the runner's span and the daemon's ledger
/// row, each possibly restating the same total: *summing would double
/// count*, and the last restatement in the (ts-ordered) slice is the one
/// the run ended with. This is the "once at the run scope" half of the
/// cost-misattribution pitfall.
pub fn run_cost(records: &[Span]) -> Option<f64> {
    let mut latest: Option<f64> = None;
    for record in records {
        if let Some(cost) = record.attrs.get(USAGE_COST_ATTR).and_then(as_f64) {
            latest = Some(cost);
        }
    }
    latest
}

/// One work item's usage cost out of all its spans (issue #106): every
/// figure that carries the item itself as its scope. Costs recorded at
/// the workspace scope contribute nothing here — a workspace-scoped run
/// cost is never split across the items the run produced, so a per-item
/// query over such records reads zero (the cost-misattribution pitfall).
pub fn item_cost(spans: &[Span]) -> f64 {
    let mut total = 0.0;
    for span in spans {
        if cost_scope_of(span) != COST_SCOPE_ITEM {
            continue;
        }
        if let Some(cost) = span.attrs.get(USAGE_COST_ATTR).and_then(as_f64) {
            // Item-scoped figures are per-item by declaration; repeats
            // are the item's own additional records.
            total += cost;
        }
    }
    total
}

/// The figure of a `usage_cost` attr: a JSON number, or one spelled as a
/// numeric string — the daemon's usual double / number-string spellings.
fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{span_id, Stage};
    use serde_json::json;

    /// A run record carrying a usage figure, the shape the ledger
    /// conversion and the runner produce.
    fn run_record(ts_order: u64, cost_scope: Option<&str>, cost: Option<f64>) -> Span {
        let mut span = Span::new(
            span_id("ledger", &format!("r{ts_order}")),
            format!("2026-12-01T00:00:0{ts_order}Z"),
            None,
            Some(1),
            Stage::Build,
            "ledger_run",
            "daemon",
            "test",
            serde_json::Map::new(),
        );
        span.cost_scope = cost_scope.map(str::to_string);
        if let Some(cost) = cost {
            span.attrs.insert("usage_cost".into(), json!(cost));
        }
        span
    }

    #[test]
    fn workspace_scoped_run_cost_answers_at_the_run_level() {
        let records = vec![run_record(1, None, Some(1.5))];
        assert_eq!(run_cost(&records), Some(1.5));
        // The same records, queried per item: zero — costs stay scoped to
        // the run (issue #106).
        assert_eq!(item_cost(&records), 0.0);
    }

    #[test]
    fn a_run_cost_restated_by_a_later_record_is_not_double_counted() {
        let records = vec![
            run_record(1, Some("workspace"), Some(1.5)),
            run_record(2, Some("workspace"), Some(2.25)),
        ];
        // The later restatement wins; the sum would be fiction.
        assert_eq!(run_cost(&records), Some(2.25));
    }

    #[test]
    fn item_scoped_costs_are_the_only_ones_a_per_item_query_counts() {
        let spans = vec![
            run_record(1, Some("workspace"), Some(9.0)),
            run_record(2, Some("item"), Some(0.5)),
        ];
        assert_eq!(
            run_cost(&spans),
            Some(0.5),
            "run-level query reads run records"
        );
        assert_eq!(item_cost(&spans), 0.5);
    }

    #[test]
    fn no_figures_means_no_cost() {
        let records = vec![run_record(1, Some("workspace"), None)];
        assert_eq!(run_cost(&records), None);
        assert_eq!(item_cost(&records), 0.0);
    }

    #[test]
    fn cost_scope_of_defaults_to_workspace() {
        let record = run_record(1, None, Some(1.0));
        assert_eq!(cost_scope_of(&record), "workspace");
        assert_eq!(cost_scope_of(&run_record(2, Some("item"), None)), "item");
    }

    /// A work-item span of one run: routed to the item and the run, no
    /// figure of its own — the shape a run's touched items carry.
    fn item_span(ts_order: u64, item_ref: &str, run: u64) -> Span {
        Span::new(
            span_id("daemon", &format!("s{ts_order}")),
            format!("2026-12-01T00:0{ts_order}:00Z"),
            Some(item_ref.parse().expect("item ref")),
            Some(run),
            Stage::Run,
            "run_started",
            "daemon",
            "test",
            serde_json::Map::new(),
        )
    }

    #[test]
    fn a_run_creating_three_items_counts_its_cost_once_at_the_run_scope() {
        let records = vec![
            // The run's record: workspace-scoped, one usage figure.
            run_record(1, Some("workspace"), Some(10.0)),
            // Three work items the run created, each with its own spans.
            item_span(2, "masoudghanbarii/spiral#101", 1),
            item_span(3, "masoudghanbarii/spiral#102", 1),
            item_span(4, "masoudghanbarii/spiral#103", 1),
        ];
        // Run level: the full cost, exactly once.
        assert_eq!(run_cost(&records), Some(10.0));
        // Per item: zero — the workspace-scoped run cost never splits
        // across the items (a per-item sum would triple-count).
        for issue in [101, 102, 103] {
            let spans: Vec<Span> = records
                .iter()
                .filter(|record| {
                    record.item.as_ref().is_some_and(|item| {
                        item.to_string() == format!("masoudghanbarii/spiral#{issue}")
                    })
                })
                .cloned()
                .collect();
            assert_eq!(spans.len(), 1, "the item's spans are there");
            assert_eq!(item_cost(&spans), 0.0, "issue {issue} carries no run cost");
        }
    }

    /// An `item`-scoped run record flips the accounting: the record's
    /// cost moves to the item it is routed to, and no sibling item of
    /// the same run picks any of it up (issue #106: costs are never
    /// misassigned when one run creates several work items).
    #[test]
    fn an_item_scoped_record_accounts_its_cost_per_item() {
        let mut scoped = run_record(5, Some("item"), Some(2.0));
        scoped.item = Some("masoudghanbarii/spiral#104".parse().unwrap());
        scoped.run = Some(2);
        let records = vec![
            scoped,
            // Two other items the same run produced: no figure moves to them.
            item_span(6, "masoudghanbarii/spiral#105", 2),
            item_span(7, "masoudghanbarii/spiral#106", 2),
        ];
        assert_eq!(
            item_cost(&records),
            2.0,
            "the item-scoped item carries the cost"
        );
        let sibling: Vec<Span> = records
            .iter()
            .filter(|record| {
                record
                    .item
                    .as_ref()
                    .is_some_and(|item| item.to_string() == "masoudghanbarii/spiral#105")
            })
            .cloned()
            .collect();
        assert_eq!(item_cost(&sibling), 0.0, "a sibling item carries none");
    }

    /// Regression test for pitfall 1 (issue #356): when two usage
    /// entries share the same model name but come from different sources,
    /// and one source has a known price while the other does not, the
    /// aggregated group must be flagged as unpriced. Summing costs before
    /// checking for unpriced entries would hide the fact that some usage
    /// has no associated cost.
    #[test]
    fn pitfall_1_summing_before_checking_hides_unpriced_entries() {
        let entries = vec![
            UsageEntry {
                source_id: "github-user-123".to_string(),
                model: "gpt-4".to_string(),
                cost: 1.50,
                tokens: 1000,
                priced: true, // This source has a known price
            },
            UsageEntry {
                source_id: "condenser-service".to_string(),
                model: "gpt-4".to_string(),
                cost: 0.75,
                tokens: 500,
                priced: false, // This source lacks a price entry
            },
        ];

        let groups = aggregate_by_model(&entries);
        assert_eq!(groups.len(), 1, "both entries should group under gpt-4");

        let group = &groups[0];
        assert_eq!(group.model, "gpt-4");
        assert_eq!(group.total_cost, 2.25, "total cost is the sum");
        assert_eq!(group.total_tokens, 1500);
        assert_eq!(group.entry_count, 2);
        assert!(
            group.unpriced,
            "group must be flagged unpriced because one entry lacks pricing"
        );
    }

    /// Regression test for pitfall 2 (issue #356): a zero-cost zero-token
    /// entry with no matching price should NOT trigger the unpriced
    /// warning. This represents legitimate no-op usage (e.g., a model call
    /// that returned no results) rather than missing pricing data.
    #[test]
    fn pitfall_2_zero_cost_zero_token_does_not_trigger_warning() {
        let entries = vec![UsageEntry {
            source_id: "unknown-source".to_string(),
            model: "claude-3".to_string(),
            cost: 0.0,
            tokens: 0,
            priced: false, // No price found, but it's a no-op
        }];

        let groups = aggregate_by_model(&entries);
        assert_eq!(groups.len(), 1);

        let group = &groups[0];
        assert_eq!(group.model, "claude-3");
        assert_eq!(group.total_cost, 0.0);
        assert_eq!(group.total_tokens, 0);
        assert_eq!(group.entry_count, 1);
        assert!(
            !group.unpriced,
            "zero-cost zero-token no-op must NOT trigger unpriced warning"
        );
    }

    /// Mixed scenario regression test (issue #356): three entries sharing
    /// a model name — two priced, one unpriced — plus one zero-cost
    /// zero-token entry. The group should be flagged unpriced due to the
    /// one genuinely unpriced entry, but the zero-cost entry alone would
    /// not have triggered the flag.
    #[test]
    fn mixed_scenario_partial_pricing_with_noop() {
        let entries = vec![
            UsageEntry {
                source_id: "source-a".to_string(),
                model: "gpt-4".to_string(),
                cost: 2.00,
                tokens: 1500,
                priced: true, // Priced
            },
            UsageEntry {
                source_id: "source-b".to_string(),
                model: "gpt-4".to_string(),
                cost: 1.25,
                tokens: 800,
                priced: true, // Priced
            },
            UsageEntry {
                source_id: "source-c".to_string(),
                model: "gpt-4".to_string(),
                cost: 0.50,
                tokens: 300,
                priced: false, // Unpriced — this triggers the warning
            },
            UsageEntry {
                source_id: "source-d".to_string(),
                model: "gpt-4".to_string(),
                cost: 0.0,
                tokens: 0,
                priced: false, // No-op — should NOT trigger the warning
            },
        ];

        let groups = aggregate_by_model(&entries);
        assert_eq!(groups.len(), 1, "all four entries group under gpt-4");

        let group = &groups[0];
        assert_eq!(group.model, "gpt-4");
        assert_eq!(group.total_cost, 3.75, "sum of all costs");
        assert_eq!(group.total_tokens, 2600);
        assert_eq!(group.entry_count, 4);
        assert!(
            group.unpriced,
            "group is flagged unpriced due to source-c's genuinely unpriced entry"
        );

        // Verify that the zero-cost entry alone would not trigger the flag
        let noop_only = vec![entries[3].clone()];
        let noop_groups = aggregate_by_model(&noop_only);
        assert!(
            !noop_groups[0].unpriced,
            "zero-cost entry alone is not unpriced"
        );
    }

    /// Test that resolve_pricing returns true for known sources and models,
    /// and false for unknown ones (placeholder implementation).
    #[test]
    fn resolve_pricing_placeholder_behavior() {
        assert!(resolve_pricing("github-user-123", "gpt-4"));
        assert!(resolve_pricing("condenser-service", "claude-3"));
        assert!(!resolve_pricing("", "gpt-4"), "empty source is unpriced");
        assert!(!resolve_pricing("source", ""), "empty model is unpriced");
    }

    /// Test that aggregate_by_model correctly handles empty input.
    #[test]
    fn aggregate_by_model_empty_input() {
        let groups = aggregate_by_model(&[]);
        assert_eq!(groups.len(), 0);
    }

    /// Test that aggregate_by_model preserves unpriced status when
    /// multiple unpriced entries exist in the same group.
    #[test]
    fn aggregate_by_model_multiple_unpriced_entries() {
        let entries = vec![
            UsageEntry {
                source_id: "source-x".to_string(),
                model: "llama-2".to_string(),
                cost: 0.10,
                tokens: 100,
                priced: false,
            },
            UsageEntry {
                source_id: "source-y".to_string(),
                model: "llama-2".to_string(),
                cost: 0.20,
                tokens: 200,
                priced: false,
            },
        ];

        let groups = aggregate_by_model(&entries);
        assert_eq!(groups.len(), 1);
        assert!(
            groups[0].unpriced,
            "group with multiple unpriced entries is unpriced"
        );
        assert_eq!(groups[0].entry_count, 2);
    }
}
