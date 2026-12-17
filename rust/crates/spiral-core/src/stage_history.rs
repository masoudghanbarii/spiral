//! spiral_core::stage_history — stage-scoped run visibility (issue #103)
//! ADR-0001 D2).
//!
//! Spans already carry a first-class `stage` (ADR-0001 D4), and ingest
//! stamps every record with one — but no view groups runs by the stage
//! they touched: the state fold (`state::fold`) tracks flat transitions
//! and the scorecards are item-wide. This module is the pure stage-scoped
//! query layer between the store scan and the server:
//!
//!   - [`RunStatus`], the status vocabulary a stage-scoped run list
//!     filters on (`in_flight`, `success`, `failed`);
//!   - [`StageRun`], one run's pass through one stage (first/last touch,
//!     status, predecessor chain);
//!   - [`stage_rows`], spans → the [`StageRun`] list for one stage
//!     (optional status and text filters), timestamp descending;
//!   - [`Cursor`] / [`page_entries`], keyset pagination whose cursor
//!     encodes BOTH the timestamp key and the tiebreaker row identifier,
//!     so runs sharing a timestamp never skip or duplicate;
//!   - [`walk_parents`], a run's predecessor chain, with an explicit
//!     truncation flag when the depth limit cuts it;
//!   - [`latest_run_status`]/[`run_statuses`], the per-item card context
//!     the pipeline board surfaces.
//!
//! The pagination tiebreaker is the span's `id` — the FNV-1a row
//! identifier of the source record (`span::span_id`), stable across
//! scans (unlike a scan position, which appends shift). It plays the
//! monotonic-row-identifier role keyset pagination needs.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::{ts_key, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// The default depth of a parent-run chain walk (issue #103): how many
/// predecessor runs a stage reply traces back through an item's chain
/// before it says so with [`StageRun::chain_truncated`].
pub const CHAIN_DEPTH: usize = 8;

/// The status of one run as a stage-scoped view needs it: derived from
/// the run's `run_finished` spans (the latest by timestamp, then id)
/// — `success` on an `attrs.status` of `success`, the non-failure
/// stops on their own spellings (issue #217: `interrupted` — the
/// `timeout` spelling reads the same — `split`, `no_change_needed`),
/// `failed` on any other readable finish, and [`RunStatus::InFlight`]
/// while the run has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// No `run_finished` span yet.
    InFlight,
    /// The latest `run_finished` says `attrs.status == "success"`.
    Success,
    /// The latest `run_finished` says the run was killed (timeout or
    /// signal) — the legacy `timeout` spelling reads the same.
    Interrupted,
    /// The latest `run_finished` names the agent's partial mark
    /// (issue #217): the run published only its portion of a split.
    Split,
    /// The latest `run_finished` names the agent's no-change-needed
    /// determination (issue #217).
    NoChangeNeeded,
    /// The latest `run_finished` names the agent's mid-step checkpoint
    /// (issue #160): the run paused for human input, the pause
    /// resumes in a later run.
    Checkpoint,
    /// The latest `run_finished` readable status is anything else.
    Failed,
}

impl RunStatus {
    /// The query-string spelling of a status filter: `in_flight` (the
    /// `in-flight` alias accepted), `success`, and the non-failure
    /// stops (`interrupted` — the legacy `timeout` alias accepted,
    /// `split`, `no_change_needed`, `checkpoint`), `failed`.
    pub fn parse(text: &str) -> Option<RunStatus> {
        match text.trim() {
            "in_flight" | "in-flight" => Some(RunStatus::InFlight),
            "success" => Some(RunStatus::Success),
            "interrupted" | "timeout" => Some(RunStatus::Interrupted),
            "split" => Some(RunStatus::Split),
            "no_change_needed" => Some(RunStatus::NoChangeNeeded),
            "checkpoint" => Some(RunStatus::Checkpoint),
            "failed" => Some(RunStatus::Failed),
            _ => None,
        }
    }
}

/// One run's pass through one stage (issue #103) — the row of the
/// stage-scoped run list. A run "touches" a stage when any of its spans
/// carries that stage; first/last timestamps and the touches count come
/// from those spans, the status from the run as a whole (any stage).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageRun {
    /// The work item; `None` for item-less (fleet-level) runs.
    pub item: Option<ItemRef>,
    /// The run number.
    pub run: u64,
    /// The stage the entry is scoped to.
    pub stage: Stage,
    /// The `ts` of the run's earliest span in this stage.
    pub first_ts: String,
    /// The `ts` of the run's latest span in this stage.
    pub last_ts: String,
    /// How many spans of this stage the run carries.
    pub touches: usize,
    /// The run's status across all stages (see [`RunStatus`]).
    pub status: RunStatus,
    /// The kind of the run's latest span in this stage.
    pub last_kind: String,
    /// The pagination tiebreaker: the id of the run's latest span in
    /// this stage (by `ts`, then id) — the row identifier keyset pages
    /// resume from.
    pub row_id: String,
    /// The run's predecessor chain: earlier runs of the same item,
    /// newest first, up to a caller's depth limit.
    pub chain: Vec<u64>,
    /// The chain was cut at the depth limit — more predecessors exist
    /// than the response returns (never silently truncated, issue #103).
    pub chain_truncated: bool,
    /// The scope the run's usage costs are accounted at (issue #106),
    /// from the run's record (`ledger_run` or `run_started`): `workspace`
    /// — the default — or `item`. Unset on pre-#106 records; the API
    /// omits it then (`skip_serializing_if`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_scope: Option<String>,
}

/// The keyset-pagination cursor (issue #103): the sort key of one
/// [`StageRun`] — the timestamp key of its `first_ts` plus the row
/// identifier tiebreaker. Encoding both parts is what keeps runs that
/// share a timestamp from being skipped or duplicated across pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    /// The chronological sort key of the timestamp (`span::ts_key`).
    pub ts: (u64, u64, u64, u64, u64, u64, u64),
    /// The row identifier (a span id: 16 lowercase hex characters).
    pub row: String,
}

impl Cursor {
    /// Encode to a query-safe token: only digits, `-` and lowercase
    /// hex — `v1-<ts…-ts>-<row>`. Infallible.
    pub fn encode(&self) -> String {
        let (a, b, c, d, e, f, g) = self.ts;
        format!("v1-{a}-{b}-{c}-{d}-{e}-{f}-{g}-{}", self.row)
    }

    /// Decode an encoded cursor. `None` for anything not exactly an
    /// encoded one (a corrupt cursor is a fresh page-1 request, never a
    /// crash — the store's readers never fail on bad input, ADR-0001 D4).
    /// The row identifier must be lowercase hex and non-empty, like the
    /// span ids it is cut from.
    pub fn decode(text: &str) -> Option<Cursor> {
        let mut parts: Vec<&str> = text.split('-').collect();
        if parts.len() != 9 || parts.first() != Some(&"v1") {
            return None;
        }
        let row = parts.pop().expect("checked length").to_string();
        let ts = (
            parts[1].parse().ok()?,
            parts[2].parse().ok()?,
            parts[3].parse().ok()?,
            parts[4].parse().ok()?,
            parts[5].parse().ok()?,
            parts[6].parse().ok()?,
            parts[7].parse().ok()?,
        );
        let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
        if row.is_empty() || !row.chars().all(hex) {
            return None;
        }
        Some(Cursor { ts, row })
    }
}

/// The pipeline stage a query names (`parse_stage`): the lowercase
/// serialisation of [`Stage`], the same spelling the API accepts.
pub fn parse_stage(text: &str) -> Option<Stage> {
    match text.trim() {
        "intake" => Some(Stage::Intake),
        "plan" => Some(Stage::Plan),
        "build" => Some(Stage::Build),
        "verify" => Some(Stage::Verify),
        "merge" => Some(Stage::Merge),
        "release" => Some(Stage::Release),
        "deploy" => Some(Stage::Deploy),
        "run" => Some(Stage::Run),
        "improve" => Some(Stage::Improve),
        _ => None,
    }
}

/// The status of one run from its spans, any stage: the `run_finished`
/// span with the greatest (timestamp key, id) decides — `attrs.status`
/// of `success` is [`RunStatus::Success`], the non-failure stops on
/// their own spellings (issue #217: `interrupted` — the legacy
/// `timeout` spelling reads the same — `split`, `no_change_needed`),
/// any other finish (readable status or none) is [`RunStatus::Failed`]
/// — and no finish at all is [`RunStatus::InFlight`].
pub fn run_status(spans: &[&Span]) -> RunStatus {
    let mut winner: Option<&Span> = None;
    for span in spans {
        if span.kind != "run_finished" {
            continue;
        }
        let better = match winner {
            None => true,
            Some(best) => match (best.ts_key(), span.ts_key()) {
                (Some(best_key), Some(key)) => (key, &span.id[..]) > (best_key, &best.id[..]),
                // A keyed ts beats an unreadable one; two keyless ts
                // compare by id only.
                (None, Some(_)) => true,
                (Some(_), None) => false,
                (None, None) => span.id[..] > best.id[..],
            },
        };
        if better {
            winner = Some(span);
        }
    }
    match winner {
        Some(span) => match span.attrs.get("status").and_then(Value::as_str) {
            Some("success") => RunStatus::Success,
            Some("interrupted") | Some("timeout") => RunStatus::Interrupted,
            Some("split") => RunStatus::Split,
            Some("no_change_needed") => RunStatus::NoChangeNeeded,
            Some("checkpoint") => RunStatus::Checkpoint,
            _ => RunStatus::Failed,
        },
        None => RunStatus::InFlight,
    }
}

/// Per-run statuses of one work item's spans (run number → status).
pub fn run_statuses(spans: &[Span]) -> BTreeMap<u64, RunStatus> {
    let mut by_run: BTreeMap<u64, Vec<&Span>> = BTreeMap::new();
    for span in spans {
        if let Some(run) = span.run {
            by_run.entry(run).or_default().push(span);
        }
    }
    by_run
        .into_iter()
        .map(|(run, spans)| (run, run_status(&spans)))
        .collect()
}

/// The status of an item's latest run (the highest run number), the
/// "latest run status" a pipeline-board card shows. `None` for spans
/// without a run number.
pub fn latest_run_status(spans: &[Span]) -> Option<(u64, RunStatus)> {
    run_statuses(spans).into_iter().next_back()
}

/// One run-entry accumulator while folding spans into rows.
struct RunAcc {
    item_ref: Option<ItemRef>,
    stage_rows: Vec<Span>,
    finished: Vec<Span>,
    /// The scope the run's record declares for its usage costs (issue
    /// #106): the first span carrying one, run scope, wins.
    cost_scope: Option<String>,
}

/// The stage-scoped rows of one stage: a [`StageRun`] per (item, run)
/// whose spans touch `stage`, optionally narrowed to one
/// [`RunStatus`] and to rows whose item ref (or run number) contains
/// `query`. Ordered newest first — `first_ts` timestamp descending, ties
/// broken by the row identifier descending — which is the order
/// [`page_entries`] pages.
pub fn stage_rows(
    spans: &[Span],
    stage: Stage,
    status: Option<RunStatus>,
    query: Option<&str>,
) -> Vec<StageRun> {
    let mut accs: BTreeMap<(Option<String>, u64), RunAcc> = BTreeMap::new();
    for span in spans {
        let Some(run) = span.run else { continue };
        let key = (span.item.as_ref().map(|item| item.to_string()), run);
        let acc = accs.entry(key).or_insert_with(|| RunAcc {
            item_ref: span.item.clone(),
            stage_rows: Vec::new(),
            finished: Vec::new(),
            cost_scope: None,
        });
        if span.stage == stage {
            acc.stage_rows.push(span.clone());
        }
        if span.kind == "run_finished" {
            acc.finished.push(span.clone());
        }
        if acc.cost_scope.is_none() {
            acc.cost_scope = span.cost_scope.clone();
        }
    }
    let needle = query
        .map(|q| q.trim().to_lowercase())
        .filter(|q| !q.is_empty());
    let mut entries: Vec<StageRun> = Vec::new();
    for ((item, run), acc) in accs {
        if acc.stage_rows.is_empty() {
            continue; // the run never touched this stage
        }
        let status_of_run = run_status(&acc.finished.iter().collect::<Vec<_>>());
        if let Some(wanted) = status {
            if status_of_run != wanted {
                continue;
            }
        }
        // Stage spans in (ts, id) ascending order, so first_ts/last_ts
        // and the row id (the tiebreaker) fall out of the ends.
        let mut acc = acc;
        acc.stage_rows
            .sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
        let first = acc.stage_rows.first().expect("non-empty above");
        let last = acc.stage_rows.last().expect("non-empty above");
        if let Some(needle) = &needle {
            let item_text = item.clone().unwrap_or_default().to_lowercase();
            if !item_text.contains(needle) && !run.to_string().contains(needle) {
                continue;
            }
        }
        entries.push(StageRun {
            item: acc.item_ref.clone(),
            run,
            stage,
            first_ts: first.ts.clone(),
            last_ts: last.ts.clone(),
            touches: acc.stage_rows.len(),
            status: status_of_run,
            last_kind: last.kind.clone(),
            row_id: last.id.clone(),
            chain: Vec::new(),
            chain_truncated: false,
            cost_scope: acc.cost_scope.clone(),
        });
    }
    // Newest first, ties by the row identifier descending — the stage
    // scan's stable, deterministic order.
    entries.sort_by(|a, b| {
        (ts_key(&b.first_ts), b.row_id.as_str()).cmp(&(ts_key(&a.first_ts), a.row_id.as_str()))
    });
    // Keyless timestamps cannot hold a keyset key: they sort after all
    // keyed rows (last within the equal class by row id, already done).
    // The order above already puts an unordered ts (None) last, because
    // None < Some(_).
    entries
}

/// The predecessor chains of every item the spans mention:
/// (item label, or `None` for item-less runs) → the distinct run
/// numbers, descending. [`walk_parents`] slices a chain out of one.
pub fn run_chains(spans: &[Span]) -> BTreeMap<Option<String>, Vec<u64>> {
    let mut chains: BTreeMap<Option<String>, Vec<u64>> = BTreeMap::new();
    for span in spans {
        let key = span.item.as_ref().map(|item| item.to_string());
        let chain = chains.entry(key).or_default();
        if let Some(run) = span.run {
            if !chain.contains(&run) {
                chain.push(run);
            }
        }
    }
    for chain in chains.values_mut() {
        chain.sort_unstable();
        chain.reverse();
    }
    chains
}

/// Fill the predecessor chain of every entry: earlier runs of the same
/// item, newest first, walked up to `depth` steps — with
/// [`StageRun::chain_truncated`] said (never implied) when more
/// predecessors exist than the depth admits (issue #103).
pub fn fill_chains(
    entries: &mut [StageRun],
    chains: &BTreeMap<Option<String>, Vec<u64>>,
    depth: usize,
) {
    for entry in entries.iter_mut() {
        let key = entry.item.as_ref().map(|item| item.to_string());
        let (chain, truncated) = match chains.get(&key) {
            Some(preds) => walk_parents(preds, entry.run, depth),
            None => walk_parents(&[], entry.run, depth),
        };
        entry.chain = chain;
        entry.chain_truncated = truncated;
    }
}

/// Walk one run's predecessor chain: `runs` are the (any-order) run
/// numbers of one item; the walk returns the predecessors of `from_run`
/// — every run below it — newest first, at most `depth` of them, plus
/// the explicit truncation flag (`true` when the walk cut predecessors
/// the caller asked for but the depth hid).
pub fn walk_parents(runs: &[u64], from_run: u64, depth: usize) -> (Vec<u64>, bool) {
    let mut preds: Vec<u64> = runs.iter().copied().filter(|run| *run < from_run).collect();
    preds.sort_unstable();
    preds.dedup();
    preds.reverse();
    let truncated = preds.len() > depth;
    preds.truncate(depth);
    (preds, truncated)
}

/// One page of a stage-scoped run list (issue #103). `entries` arrive
/// in [`stage_rows`]' order (timestamp descending, row id descending).
/// `cursor` resumes with a page-1 [`Cursor::encode`] token; `limit`
/// bounds the page (the caller clamps theirs). Returns the page plus
/// the next cursor when more entries follow — `None` at the tail.
///
/// A corrupt or expired cursor decodes to `None`, which reads as page
/// 1: pagination restarts, it never errors.
pub fn page_entries(
    entries: &[StageRun],
    cursor: Option<&Cursor>,
    limit: usize,
) -> (Vec<StageRun>, Option<String>) {
    let limit = limit.max(1);
    // The rows past the cursor: keyed rows strictly beyond the cursor
    // sort key, then any keyless (unorderable) rows, which only a
    // cursor-less page lists.
    let past: Vec<&StageRun> = match cursor {
        None => entries.iter().collect(),
        Some(cursor) => entries
            .iter()
            .filter(|entry| match ts_key(&entry.first_ts) {
                Some(ts) => (ts, entry.row_id.as_str()) < (cursor.ts, cursor.row.as_str()),
                None => true,
            })
            .collect(),
    };
    if limit >= past.len() {
        return (past.into_iter().cloned().collect(), None);
    }
    let page: Vec<StageRun> = past.iter().take(limit).map(|e| (*e).clone()).collect();
    // Last row's sort key becomes the next cursor — unless the page
    // already reached the unorderable tail (no keyed row behind to
    // encode, and nothing follows it).
    let last = page.last().expect("limit >= 1 above");
    // The page ends in the keyless tail: there may be no more rows behind
    // it, so end pagination rather than emit a cursor no row can claim.
    let next_cursor = ts_key(&last.first_ts).map(|ts| {
        Cursor {
            ts,
            row: last.row_id.clone(),
        }
        .encode()
    });
    (page, next_cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::span_id;
    use serde_json::{json, Map};

    /// The spans of the shared fixtures: one item, 3 runs, run 2 with a
    /// failed finish, run 1 success, run 3 in flight — all at `base_ts`
    /// so identical-timestamp cases are the default here.
    fn span(item: &str, run: u64, stage: Stage, ts: &str, kind: &str) -> Span {
        Span::new(
            span_id("daemon", &format!("{item}{run}{ts}{kind}{stage:?}")),
            ts.into(),
            Some(item.parse().expect("item")),
            Some(run),
            stage,
            kind,
            "daemon",
            "3fa9c1e2b7d0",
            Map::new(),
        )
    }

    #[test]
    fn identical_timestamps_paginate_exactly_once() {
        let item = "masoudghanbarii/spiral#103";
        let ts = "2026-12-13T10:00:00Z";
        let rows: Vec<Span> = (1..=7)
            .map(|run| {
                let mut s = span(item, run, Stage::Build, ts, "run_started");
                s.id = format!("{run:016x}"); // id ascending with the run number
                s
            })
            .collect();
        let entries = stage_rows(&rows, Stage::Build, None, None);
        assert_eq!(entries.len(), 7);
        let mut seen: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..10 {
            let (page, next) = page_entries(
                &entries,
                cursor.as_deref().and_then(Cursor::decode).as_ref(),
                3,
            );
            for entry in &page {
                seen.push(format!("{}", entry.run));
            }
            match next {
                Some(token) => cursor = Some(token),
                None => break,
            }
        }
        let mut sorted = seen.clone();
        sorted.sort_by_key(|r| r.parse::<u64>().unwrap());
        sorted.reverse();
        assert_eq!(seen.len(), 7, "every run exactly once: {seen:?}");
        assert_eq!(seen, sorted, "descending order: {seen:?}");
    }

    #[test]
    fn a_group_of_runs_counts_itself_run_by_run_per_stage() {
        // Regression (issue #117, the stage-badge trap): one item whose
        // runs touch several stages is one card on the board, but one
        // [`StageRun`] per (stage, run) in the stage lists. Each
        // stage's list counts exactly the runs that touched it — never
        // the item's whole run set, never the group.
        let item = "masoudghanbarii/spiral#117";
        let rows = vec![
            // Run 11: build only.
            span(
                item,
                11,
                Stage::Build,
                "2026-12-13T10:00:00Z",
                "run_started",
            ),
            // Run 12: both stages.
            span(
                item,
                12,
                Stage::Build,
                "2026-12-13T10:01:00Z",
                "run_started",
            ),
            span(
                item,
                12,
                Stage::Verify,
                "2026-12-13T10:02:00Z",
                "ci_completed",
            ),
            // Run 13: verify only.
            span(
                item,
                13,
                Stage::Verify,
                "2026-12-13T10:03:00Z",
                "run_started",
            ),
        ];
        let build = stage_rows(&rows, Stage::Build, None, None);
        let verify = stage_rows(&rows, Stage::Verify, None, None);
        let build_runs: Vec<u64> = build.iter().map(|entry| entry.run).collect();
        let verify_runs: Vec<u64> = verify.iter().map(|entry| entry.run).collect();
        assert_eq!(
            build_runs,
            vec![12, 11],
            "build's list sees exactly the two runs that touched it, newest first"
        );
        assert_eq!(
            verify_runs,
            vec![13, 12],
            "verify's list sees exactly the two runs that touched it, newest first"
        );
        // Every entry counts its own stage's spans, one each here.
        for entry in build.iter().chain(verify.iter()) {
            assert_eq!(
                entry.touches, 1,
                "run {} in stage {:?}",
                entry.run, entry.stage
            );
        }
        // Nothing was lost or double-counted across the group: the
        // per-stage lists together hold every span exactly once.
        let counted: usize = build.iter().chain(verify.iter()).map(|e| e.touches).sum();
        assert_eq!(
            counted,
            rows.len(),
            "every span counts once, in its own stage"
        );
    }

    #[test]
    fn cursor_round_trip_and_corrupt_input() {
        let cursor = Cursor {
            ts: (2026, 12, 13, 10, 0, 0, 0),
            row: "a1b2c3d4e5f60718".into(),
        };
        let encoded = cursor.encode();
        assert_eq!(cursor, Cursor::decode(&encoded).expect("decodes"));
        assert_eq!(Cursor::decode("v1-bad"), None);
        assert_eq!(Cursor::decode(""), None);
        assert_eq!(Cursor::decode("v2-1-2-3-4-5-6-7-8"), None); // foreign version
        assert_eq!(Cursor::decode("v1-1-2-3-4-5-6-7-zzzz"), None); // non-hex row
        assert_eq!(Cursor::decode("v1-1-2-3-4-5-6-7-8-"), None); // empty row
    }

    #[test]
    fn chain_walk_truncates_explicitly() {
        let runs: Vec<u64> = (1..=12).collect();
        // Default depth: 8 predecessors, cut — and the flag says so.
        let (chain, truncated) = walk_parents(&runs, 11, CHAIN_DEPTH);
        assert_eq!(chain, vec![10, 9, 8, 7, 6, 5, 4, 3]);
        assert!(truncated);
        // Short chain: no truncation, flag stays false.
        let (chain, truncated) = walk_parents(&[1, 2], 3, CHAIN_DEPTH);
        assert_eq!(chain, vec![2, 1]);
        assert!(!truncated);
        // Depth 0: explicitly empty and explicitly truncated.
        let (chain, truncated) = walk_parents(&[1, 2], 3, 0);
        assert!(chain.is_empty() && truncated);
    }

    #[test]
    fn status_filters_and_card_context() {
        let item = "masoudghanbarii/spiral#103";
        let ok = span(
            item,
            1,
            Stage::Build,
            "2026-12-13T10:00:01Z",
            "run_finished",
        );
        let mut attrs = Map::new();
        attrs.insert("status".into(), json!("success"));
        let ok = Span { attrs, ..ok };
        let fail = span(
            item,
            2,
            Stage::Build,
            "2026-12-13T10:00:02Z",
            "run_finished",
        );
        let mut attrs = Map::new();
        attrs.insert("status".into(), json!("failed"));
        let fail = Span { attrs, ..fail };
        let rows = vec![
            span(item, 1, Stage::Build, "2026-12-13T09:00:00Z", "run_started"),
            ok,
            span(item, 2, Stage::Build, "2026-12-13T09:00:01Z", "run_started"),
            fail,
            span(item, 3, Stage::Build, "2026-12-13T09:00:02Z", "run_started"),
        ];
        let statuses = run_statuses(&rows);
        assert_eq!(statuses.get(&1), Some(&RunStatus::Success));
        assert_eq!(statuses.get(&2), Some(&RunStatus::Failed));
        assert_eq!(statuses.get(&3), Some(&RunStatus::InFlight));
        let failed = stage_rows(&rows, Stage::Build, Some(RunStatus::Failed), None);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].run, 2);
        let latest = latest_run_status(&rows);
        assert_eq!(latest, Some((3, RunStatus::InFlight)));
    }

    /// The issue #217 statuses: the query filter parses them (the
    /// legacy `timeout` alias included) and `run_status` reads them off
    /// the finish attrs in the same vocabulary the runner spells.
    #[test]
    fn the_stop_statuses_parse_and_fold_from_the_finish() {
        assert_eq!(
            RunStatus::parse("interrupted"),
            Some(RunStatus::Interrupted)
        );
        assert_eq!(RunStatus::parse("timeout"), Some(RunStatus::Interrupted));
        assert_eq!(RunStatus::parse("split"), Some(RunStatus::Split));
        assert_eq!(
            RunStatus::parse("no_change_needed"),
            Some(RunStatus::NoChangeNeeded)
        );
        assert_eq!(RunStatus::parse("in-flight"), Some(RunStatus::InFlight));
        assert_eq!(RunStatus::parse("nope"), None);

        let item = "masoudghanbarii/spiral#217";
        for (spelling, expected) in [
            ("success", RunStatus::Success),
            ("interrupted", RunStatus::Interrupted),
            ("timeout", RunStatus::Interrupted),
            ("split", RunStatus::Split),
            ("no_change_needed", RunStatus::NoChangeNeeded),
            ("failed", RunStatus::Failed),
        ] {
            let mut finish = span(
                item,
                20,
                Stage::Build,
                "2026-12-13T10:00:03Z",
                "run_finished",
            );
            let mut attrs = Map::new();
            attrs.insert("status".into(), json!(spelling));
            finish.attrs = attrs;
            let statuses = run_statuses(&[
                span(
                    item,
                    20,
                    Stage::Build,
                    "2026-12-13T10:00:00Z",
                    "run_started",
                ),
                finish,
            ]);
            assert_eq!(statuses.get(&20), Some(&expected), "{spelling}");
        }
    }
}
