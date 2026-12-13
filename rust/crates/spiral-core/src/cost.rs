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
//! Pure: takes data and returns data — no I/O, no clock (ADR-0001 D2).

use crate::span::Span;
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
}
