//! `spiral experiment list` — the experiment ledger read out (issue #38,
//! ADR-0001 D8 H3). The hill-climbing loop keeps one ledger entry per
//! factory improvement ([`spiral_core::experiment`] folds it from the
//! store's `experiment_started` / `experiment_kept` /
//! `experiment_reverted` spans); this command prints it.
//!
//! One JSON line: `{"experiments": [...]}`, one entry per improvement —
//! `id`, `issue`, `signature_hash`, `started_ts`, `baseline` (the fleet
//! metrics table), `status` (`trial` / `kept` / `reverted`) — in
//! `started_ts` order, the same list GET `/api/experiments` returns for
//! the same store. Read-only: unlike `spiral score` the command appends
//! no span.

use spiral_core::experiment::experiments_from_spans;
use spiral_core::span::{ItemRef, Span};
use spiral_store::trace::{spiral_home, TraceStore};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Run the command; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    if flags.len() != 1 || flags[0] != "list" {
        eprintln!("spiral: usage: spiral experiment list");
        return 2;
    }
    println!("{}", experiments_payload(""));
    0
}

/// Every experiment of the trace store under `home` (`""` is the default
/// home), as `{"experiments": [...]}` in `started_ts` order, ties by id
/// ([`spiral_core::experiment::experiments_started_order`]) — one list,
/// the command's stdout and the dashboard route's body alike. A store
/// that cannot be read is `{"experiments": [], "error": …}`.
pub fn experiments_payload(home: &str) -> serde_json::Value {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    let on_error = |message: String| {
        serde_json::json!({
            "experiments": [],
            "error": message.chars().take(200).collect::<String>(),
        })
    };
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral experiment: could not open the trace store: {e}");
            return on_error(format!("trace store: {e}"));
        }
    };
    let items = match store.list_items() {
        Ok(list) => list,
        Err(e) => {
            eprintln!("spiral experiment: could not list work items: {e}");
            return on_error(format!("trace store listing: {e}"));
        }
    };
    // The bulk read (issue #179): one batched store pass builds the
    // ledger's spans-by-item map.
    let spans_by_item: BTreeMap<ItemRef, Vec<Span>> = store
        .read_items(&items)
        .into_iter()
        .map(|(item, trace)| (item, trace.spans))
        .collect();
    serde_json::json!({
        "experiments": experiments_from_spans(&spans_by_item),
    })
}
