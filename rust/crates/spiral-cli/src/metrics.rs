//! `spiral metrics` - the fleet-metrics command (ADR-0001 D8.2, issue
//! #36).
//!
//! `spiral metrics [--last <n>] [--by-factory]` reads every item of the
//! trace store, folds its runs into scorecards and prints one JSON
//! object - the hill-climbing loop's numbers over the finished runs
//! only:
//!
//!   - `{"metrics": {...}}` - the [`FleetMetrics`] of the whole fleet,
//!   - with `--by-factory`, one object per factory version under
//!     `"by_factory"`: `{"factory": …, "runs": …, …}`, in chronological
//!     order of each version's earliest finished run.
//!
//! `--last <n>` narrows the window to the `n` items that finished most
//! recently (by item, not by run - every run of a selected item counts).
//! `GET /api/metrics` (issue #36) returns exactly
//! `{"metrics": {...}, "by_factory": [...]}` for the same store - the
//! same numbers, computed here once for both surfaces. The command is
//! read-only: unlike `spiral score` it appends no spans.

use serde_json::{Map, Value};
use spiral_core::cost::{aggregate_by_model, UsageEntry};
use spiral_core::metrics::{
    by_factory, by_source, by_work_type, factory_entry, fleet_metrics, last_n_items, source_entry,
};
use spiral_core::scorecard::scorecards;
use spiral_core::scorecard::Scorecard;
use spiral_store::trace::{spiral_home, TraceStore};

/// Run one metrics pass; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    let mut last = None;
    let mut include_by_factory = false;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--last" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => match value.parse::<usize>() {
                        Ok(n) => last = Some(n),
                        Err(_) => {
                            eprintln!("spiral: --last expects a number of items, not {value:?}");
                            return 2;
                        }
                    },
                    None => {
                        eprintln!("spiral: --last requires a value");
                        return 2;
                    }
                }
            }
            "--by-factory" => include_by_factory = true,
            other => match other.strip_prefix("--last=") {
                Some(value) => match value.parse::<usize>() {
                    Ok(n) => last = Some(n),
                    Err(_) => {
                        eprintln!("spiral: --last expects a number of items, not {value:?}");
                        return 2;
                    }
                },
                None => {
                    eprintln!("spiral: unrecognized flag: {other}");
                    return 2;
                }
            },
        }
        i += 1;
    }

    match metrics_payload(&spiral_home().to_string_lossy(), last, include_by_factory) {
        Ok(payload) => {
            println!("{payload}");
            0
        }
        Err(e) => {
            eprintln!("spiral metrics: {e}");
            1
        }
    }
}

/// The metrics payload (issue #36) the CLI prints and
/// `GET /api/metrics` returns: `{"metrics": {...}}`, plus
/// `{"by_factory": [...]}` with `--by-factory`, and the always-present
/// `{"by_source": [...]}` (issue #106 - the parity contract of
/// `metrics_contract` pins CLI and API to the same object, so the
/// source dimension is unconditional like `delivery_quality`) and
/// `{"delivery_quality": ...}`. `last` is the `--last`
/// window (`None`: the whole trace store). A store problem is an
/// error - the caller presents it (the CLI exits 1, the API answers
/// with an `error` key).
pub fn metrics_payload(
    home: &str,
    last: Option<usize>,
    include_by_factory: bool,
) -> Result<Value, String> {
    let cards = collect_scorecards(home)?;
    let window = match last {
        Some(n) => last_n_items(&cards, n),
        None => cards,
    };
    let mut metrics = Map::new();
    let fleet = fleet_metrics(&window);
    metrics.insert(
        "metrics".into(),
        serde_json::to_value(&fleet).unwrap_or(Value::Null),
    );
    if include_by_factory {
        let entries: Vec<Value> = by_factory(&window)
            .iter()
            .map(|(factory, metrics)| factory_entry(factory, metrics))
            .collect();
        metrics.insert("by_factory".into(), Value::Array(entries));
    }
    // The intake-source segmentation (issue #106): every finished run
    // grouped by its item's first-carried `source_identity`,
    // pre-attribution history under the migration's `unknown` bucket.
    let entries: Vec<Value> = by_source(&window)
        .iter()
        .map(|(source, metrics)| source_entry(source, metrics))
        .collect();
    metrics.insert("by_source".into(), Value::Array(entries));
    let grouped = by_work_type(&window);
    if !grouped.is_empty() {
        metrics.insert("by_work_type".into(), Value::Array(grouped));
    }

    // Per-source pricing awareness (issue #356): aggregate usage by
    // model name, preserving unpriced flags through grouping. This
    // allows the usage panel to warn operators when any model group
    // contains at least one unpriced entry.
    let usage_entries = extract_usage_entries(&window);
    let model_groups = aggregate_by_model(&usage_entries);
    let usage_groups: Vec<Value> = model_groups
        .iter()
        .map(|group| serde_json::to_value(group).unwrap_or(Value::Null))
        .collect();
    metrics.insert("usage_by_model".into(), Value::Array(usage_groups));

    // Issue #93: the delivery-quality distribution from the sweep's spans.
    let store = TraceStore::open(if home.is_empty() {
        spiral_home()
    } else {
        std::path::PathBuf::from(home)
    })
    .map_err(|e| format!("trace store: {e}"))?;
    // The batch fetch (issue #179): the whole fleet in one pass - the
    // same spans in the same order, minus the per-item queries.
    let spans = match store.read_all_items() {
        Ok(batch) => batch
            .into_spans()
            .0
            .into_values()
            .flatten()
            .collect::<Vec<_>>(),
        Err(e) => return Err(format!("trace store listing: {e}")),
    };
    let rows = spiral_core::delivery::delivery_quality_rows(&spans);
    let summary = spiral_core::delivery::delivery_quality_summary(&rows);
    metrics.insert("delivery_quality".into(), summary);
    // The session-cache hit/miss rows (issue #1777): the CLI prints an
    // empty array - it holds no cache, so the parity contract's
    // `cache` key is present and equal on both surfaces.
    metrics.insert("cache".into(), serde_json::json!([]));
    Ok(Value::Object(metrics))
}

/// The session-cache hit/miss rows for the JSON metrics surface (issue
/// #1777): the serve side passes the live cache's rows; the CLI has no
/// cache and gets the empty array. Both surfaces carry the key, so the
/// parity contract's compare never trips over it.
pub fn cache_stats_payload(cache: Option<&spiral_store::session_cache::SessionCache>) -> Value {
    match cache {
        Some(cache) => serde_json::to_value(cache.stats()).unwrap_or(Value::Null),
        None => serde_json::json!([]),
    }
}

/// Score every item of the trace store - one [`Scorecard`] per run, the
/// store file's item ref authoritative (the spans of a run may include
/// runless ones that carry no ref). Every run, in flight included: the
/// metrics drop them.
fn collect_scorecards(home: &str) -> Result<Vec<Scorecard>, String> {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        std::path::PathBuf::from(home)
    };
    let store = TraceStore::open(&home).map_err(|e| format!("trace store: {e}"))?;
    // The batch fetch (issue #179): the whole fleet in one pass; the
    // store file's item ref stays authoritative for runless cards.
    let batch = store
        .read_all_items()
        .map_err(|e| format!("trace store listing: {e}"))?;
    let (spans_by_item, _) = batch.into_spans();
    let mut cards: Vec<Scorecard> = Vec::new();
    for (item, spans) in &spans_by_item {
        for mut card in scorecards(spans) {
            if card.item.is_none() {
                card.item = Some(item.clone());
            }
            cards.push(card);
        }
    }
    Ok(cards)
}

/// Extract usage entries from scorecards for per-source pricing
/// awareness (issue #356). Each scorecard's runs are converted to usage
/// entries with their source identity and model information. The pricing
/// status is resolved for each source-model pair.
fn extract_usage_entries(scorecards: &[Scorecard]) -> Vec<UsageEntry> {
    let mut entries = Vec::new();

    for card in scorecards {
        // Skip in-flight runs - they have no final usage data.
        if card.outcome == spiral_core::scorecard::Outcome::InFlight {
            continue;
        }

        // Get the source identity (or "unknown" if not present).
        let source_id = card
            .source_identity
            .as_deref()
            .unwrap_or("unknown")
            .to_string();

        // Get the model name (or "unknown" if not present).
        let model = card.model.as_deref().unwrap_or("unknown").to_string();

        // For now, we don't have actual cost/token data in the scorecard.
        // In a real implementation, this would come from the run's usage
        // records. We create a placeholder entry with zero cost/tokens.
        // The pricing status is resolved based on source and model.
        let priced = spiral_core::cost::resolve_pricing(&source_id, &model);

        entries.push(UsageEntry {
            source_id,
            model,
            cost: 0.0, // Placeholder - real implementation would extract from spans
            tokens: 0, // Placeholder - real implementation would extract from spans
            priced,
        });
    }

    entries
}
