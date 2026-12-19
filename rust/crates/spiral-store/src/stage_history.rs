//! spiral_store::stage_history — the file-side half of stage-scoped run
//! visibility (issue #103). The spans are already first-class staged
//! (each carries the `stage` column of ADR-0001 D4); this module scans
//! the trace store, hands them to the pure
//! `spiral_core::stage_history` layer and answers one stage query:
//!
//!   - [`scan_rows`], the whole store as plain spans (per-item files
//!     sorted owner/repo/issue and by `ts`, then the item-less fleet
//!     days sorted) with the scan's `parse_errors`;
//!   - [`stage_history`], one stage → its runs (status, text and cursor
//!     parameters applied), plus each run's predecessor chain with an
//!     explicit truncation flag;
//!   - [`StageHistoryPage`], the response shape.
//!
//! The store is always scanned live (a full read is cheap at this
//! volume, ADR-0001 D4): stage-scoped queries read the authoritative
//! spans, so the visibility layer never serves a stale index.
//! File I/O only here; folding, filtering, ordering and pagination are
//! pure (ADR-0001 D2).

use crate::trace::TraceStore;
use spiral_core::span::Stage;
use spiral_core::stage_history::{
    fill_chains, page_entries, run_chains, stage_rows, Cursor, RunStatus, StageRun,
};
use std::io;

/// One stage-scoped query's answer. `runs` is the page (already
/// ordered), `total` the full filtered count (all pages together), and
/// `next_cursor` the resume token — `None` at the tail.
#[derive(Debug, Clone, PartialEq)]
pub struct StageHistoryPage {
    /// The stage the query scoped to.
    pub stage: Stage,
    /// The status filter applied (`None` for every status).
    pub status_filter: Option<RunStatus>,
    /// The text filter applied (`None` for an unfiltered list).
    pub query: Option<String>,
    /// Every filtered run across all pages.
    pub total: usize,
    /// The page bound the query used.
    pub limit: usize,
    /// The cursor of the next page, or `None` when the list ended.
    pub next_cursor: Option<String>,
    /// Malformed lines the store skipped while scanning.
    pub parse_errors: usize,
    /// The page's rows.
    pub runs: Vec<StageRun>,
}

/// The whole store as plain spans, in a deterministic scan order (the
/// per-item files sorted owner/repo/issue, each file's spans in the
/// usual `ts`-then-`id` order, then the item-less fleet days sorted)
/// and with the scan's `parse_errors`. The store's readers never fail
/// on one bad line (ADR-0001 D4), so only the listing itself can error.
pub fn scan_rows(store: &TraceStore) -> io::Result<(Vec<spiral_core::span::Span>, usize)> {
    let mut rows = Vec::new();
    let mut parse_errors = 0usize;
    // The batch fetch (issue #179): one bulk pass over every item's
    // trace — the same reader-ordered spans the per-item loop produced,
    // in the same canonical order, minus the per-item queries.
    let batch = store.read_all_items()?;
    let (spans_by_item, item_errors) = batch.into_spans();
    parse_errors += item_errors;
    for spans in spans_by_item.into_values() {
        rows.extend(spans);
    }
    for date in store.fleet_dates() {
        let trace = store.read_fleet(&date);
        parse_errors += trace.parse_errors;
        rows.extend(trace.spans);
    }
    Ok((rows, parse_errors))
}

/// One stage-scoped run query (issue #103): every run whose spans touch
/// `stage`, narrowed by the optional [`RunStatus`] and text filters,
/// paged with the encoded [`Cursor`] (timestamp key + row-identifier
/// tiebreaker). Each row carries its predecessor chain, walked to
/// `chain_depth` steps with an explicit truncation flag rather than a
/// silent cut.
pub fn stage_history(
    store: &TraceStore,
    stage: Stage,
    status: Option<RunStatus>,
    query: Option<&str>,
    cursor: Option<&str>,
    limit: usize,
    chain_depth: usize,
) -> io::Result<StageHistoryPage> {
    let (rows, parse_errors) = scan_rows(store)?;
    let chains = run_chains(&rows);
    let mut entries = stage_rows(&rows, stage, status, query);
    fill_chains(&mut entries, &chains, chain_depth);
    let total = entries.len();
    let cursor = cursor.filter(|c| !c.is_empty()).and_then(Cursor::decode);
    let (runs, next_cursor) = page_entries(&entries, cursor.as_ref(), limit);
    Ok(StageHistoryPage {
        stage,
        status_filter: status,
        query: query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_string),
        total,
        limit,
        next_cursor,
        parse_errors,
        runs,
    })
}
