//! spiral_core::continuation — post-settle continuation runs and deferred
//! finalization (issue #3075).
//!
//! A run's settle response is not the end of the agent's work: background
//! tasks can report back and the agent can self-resume. This module owns
//! the pure model that keeps such a run non-terminal until post-settle
//! activity has actually drained:
//!
//! - [`POST_SETTLE_KIND`] (`post_settle_activity`): emitted whenever the
//!   agent produces output after its settle response.
//! - [`CONTINUATION_OPEN_KIND`] (`continuation_opened`): opens a linked
//!   continuation run (`attrs.parent_run` links it to the parent run).
//! - [`CONTINUATION_FINALIZED_KIND`] (`continuation_finalized`): closes a
//!   continuation run, or the parent's continuation window, once the
//!   window expires with no further activity (`reason = window_expired`),
//!   the factory budget is exhausted (`reason = budget_exhausted`), or a
//!   close was requested for another explicit reason.
//! - [`AGENT_SETTLED_KIND`] (`agent_settled`): the agent's settle response,
//!   opening the continuation window (`attrs.window_secs`).
//! - [`AGENT_FINAL_KIND`] (`agent_final_completed`): the agent's explicit
//!   final completion signal — closes every continuation of the parent at
//!   once.
//!
//! The state fold ([`crate::state::fold`]) is clock-free, so window expiry
//! enters the fold as a recorded `continuation_finalized` span (emitted by
//! the runner/daemon when [`window_expired_at`] says the quiet window has
//! elapsed). Until then [`ContinuationTracker::window_open`] holds and the
//! fold never emits a terminal state.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::span::{span_id, ItemRef, Span, Stage};

/// Span kind emitted whenever the agent produces output after its settle response.
pub const POST_SETTLE_KIND: &str = "post_settle_activity";
/// Span kind opening a linked continuation run for a parent run.
pub const CONTINUATION_OPEN_KIND: &str = "continuation_opened";
/// Span kind recording that a continuation run or window has finalized.
pub const CONTINUATION_FINALIZED_KIND: &str = "continuation_finalized";
/// Span kind for the agent's settle response (turn finished, background may continue).
pub const AGENT_SETTLED_KIND: &str = "agent_settled";
/// Span kind for the agent's explicit final completion signal.
pub const AGENT_FINAL_KIND: &str = "agent_final_completed";
/// Span kind recording that a session/sandbox teardown was refused or deferred.
pub const TEARDOWN_DEFERRED_KIND: &str = "session_teardown_deferred";

/// Attribute linking a continuation span to its parent run number.
pub const PARENT_RUN_ATTR: &str = "parent_run";
/// Attribute naming the continuation run of a post-settle span.
pub const CONTINUATION_RUN_ATTR: &str = "continuation_run";
/// Attribute naming the continuation window duration in seconds.
pub const WINDOW_SECS_ATTR: &str = "window_secs";
/// Attribute naming the chain depth of a continuation run (1 = first continuation).
pub const CHAIN_DEPTH_ATTR: &str = "chain_depth";
/// Attribute naming why a continuation finalized.
pub const REASON_ATTR: &str = "reason";

/// Window expired with no further activity — normal deferred drain.
pub const REASON_WINDOW_EXPIRED: &str = "window_expired";
/// The agent explicitly signalled final completion.
pub const REASON_EXPLICIT_FINAL: &str = "explicit_final";
/// A factory budget (wall-clock run budget or max chained continuations) closed it.
pub const REASON_BUDGET_EXHAUSTED: &str = "budget_exhausted";
/// A newer root run superseded this parent's continuation window.
pub const REASON_SUPERSEDED: &str = "superseded";

/// Default continuation window duration (seconds) when none is configured.
pub const DEFAULT_CONTINUATION_WINDOW_SECS: u64 = 30;
/// Default maximum chained continuations per parent run.
pub const DEFAULT_MAX_CHAINED_CONTINUATIONS: u64 = 3;

fn source() -> &'static str {
    crate::runner::RUNNER_SOURCE
}

fn base_span(
    item: Option<&ItemRef>,
    run: Option<u64>,
    kind: &str,
    ts: &str,
    factory_version: &str,
    attrs: Map<String, Value>,
) -> Span {
    let mut span = Span::new(
        span_id(source(), &format!("{kind}:{ts}:{}", run.unwrap_or(0))),
        ts.to_string(),
        item.cloned(),
        run,
        Stage::Run,
        kind,
        source(),
        factory_version,
        attrs,
    );
    if let Some(item) = span.item.clone() {
        span.origin_ticket = Some(item.to_string());
    }
    span
}

/// Span emitted when the agent produces output after its settle response.
/// `run` on the span is the linked continuation run's number; `attrs.parent_run`
/// is the parent run it continues.
#[allow(clippy::too_many_arguments)]
pub fn post_settle_span(
    item: Option<&ItemRef>,
    parent_run: u64,
    continuation_run: u64,
    model: Option<&str>,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert(PARENT_RUN_ATTR.into(), json!(parent_run));
    attrs.insert(CONTINUATION_RUN_ATTR.into(), json!(continuation_run));
    if let Some(model) = model {
        attrs.insert("model".into(), json!(model));
    }
    base_span(
        item,
        Some(continuation_run),
        POST_SETTLE_KIND,
        ts,
        factory_version,
        attrs,
    )
}

/// Span opening a linked continuation run of `parent_run`.
#[allow(clippy::too_many_arguments)]
pub fn continuation_open_span(
    item: Option<&ItemRef>,
    parent_run: u64,
    continuation_run: u64,
    window_secs: u64,
    chain_depth: u64,
    model: Option<&str>,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert(PARENT_RUN_ATTR.into(), json!(parent_run));
    attrs.insert(CONTINUATION_RUN_ATTR.into(), json!(continuation_run));
    attrs.insert(WINDOW_SECS_ATTR.into(), json!(window_secs));
    attrs.insert(CHAIN_DEPTH_ATTR.into(), json!(chain_depth.max(1)));
    if let Some(model) = model {
        attrs.insert("model".into(), json!(model));
    }
    base_span(
        item,
        Some(continuation_run),
        CONTINUATION_OPEN_KIND,
        ts,
        factory_version,
        attrs,
    )
}

/// Span closing a continuation run (when `continuation_run` is `Some`) or the
/// parent's whole continuation window (when `None`).
pub fn continuation_finalized_span(
    item: Option<&ItemRef>,
    parent_run: u64,
    continuation_run: Option<u64>,
    reason: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert(PARENT_RUN_ATTR.into(), json!(parent_run));
    if let Some(cr) = continuation_run {
        attrs.insert(CONTINUATION_RUN_ATTR.into(), json!(cr));
    }
    attrs.insert(REASON_ATTR.into(), json!(reason));
    base_span(
        item,
        continuation_run.or(Some(parent_run)),
        CONTINUATION_FINALIZED_KIND,
        ts,
        factory_version,
        attrs,
    )
}

/// Span recording the agent's settle response and opening the continuation window.
pub fn agent_settled_span(
    item: Option<&ItemRef>,
    run: u64,
    window_secs: u64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert(WINDOW_SECS_ATTR.into(), json!(window_secs));
    base_span(
        item,
        Some(run),
        AGENT_SETTLED_KIND,
        ts,
        factory_version,
        attrs,
    )
}

/// Span recording the agent's explicit final completion signal for a run.
pub fn agent_final_span(item: Option<&ItemRef>, run: u64, ts: &str, factory_version: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert(PARENT_RUN_ATTR.into(), json!(run));
    base_span(
        item,
        Some(run),
        AGENT_FINAL_KIND,
        ts,
        factory_version,
        attrs,
    )
}

/// Span recording that session/sandbox teardown was held back because a
/// continuation run or window is still open.
pub fn teardown_deferred_span(
    item: Option<&ItemRef>,
    run: u64,
    parent_runs: &[u64],
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("parent_runs".into(), json!(parent_runs));
    attrs.insert(PARENT_RUN_ATTR.into(), json!(run));
    attrs.insert("reason".into(), json!("continuation_open"));
    base_span(
        item,
        Some(run),
        TEARDOWN_DEFERRED_KIND,
        ts,
        factory_version,
        attrs,
    )
}

/// The parent run a continuation span belongs to: explicit `attrs.parent_run`
/// first, falling back to the span's own `run` number.
pub fn parent_run_of(span: &Span) -> Option<u64> {
    span.attrs
        .get(PARENT_RUN_ATTR)
        .and_then(Value::as_u64)
        .or(span.run)
}

fn continuation_number_of(span: &Span, parent_run: u64) -> Option<u64> {
    if let Some(cr) = span
        .attrs
        .get(CONTINUATION_RUN_ATTR)
        .and_then(Value::as_u64)
    {
        return Some(cr);
    }
    match span.run {
        Some(r) if r != parent_run => Some(r),
        _ => None,
    }
}

fn reason_of(span: &Span) -> String {
    span.attrs
        .get(REASON_ATTR)
        .and_then(Value::as_str)
        .unwrap_or(REASON_WINDOW_EXPIRED)
        .to_string()
}

/// One linked continuation run, aggregated across every burst that chained
/// into it. A long quiet gap followed by resumed activity updates this same
/// entry (`last_activity_ts`, `activity_count`) rather than spawning another.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContinuationRun {
    /// The continuation run's own run number.
    pub run: u64,
    /// The parent run this continuation continues.
    pub parent_run: u64,
    /// The model the continuation ran on, when recorded.
    pub model: Option<String>,
    /// 1 for the first continuation of the parent, +1 per explicit chain link.
    pub chain_depth: u64,
    /// Timestamp when this continuation opened.
    pub started_ts: String,
    /// Timestamp of the most recent activity in this continuation.
    pub last_activity_ts: String,
    /// Count of recorded post-settle activity spans in this continuation.
    pub activity_count: usize,
    /// Whether the continuation run is still open (not yet finalized).
    pub open: bool,
    /// The reason it finalized, when `open` is false.
    pub finalized_reason: Option<String>,
}

impl ContinuationRun {
    /// The epoch deadline of this continuation's quiet window, when timestamps parse.
    pub fn window_deadline_epoch(&self, window_secs: u64) -> Option<f64> {
        crate::scorecard::rfc3339_utc_to_epoch(&self.last_activity_ts)
            .map(|epoch| epoch + window_secs as f64)
    }
}

/// The compact link stored on [`crate::state::ItemView`] so list views (the
/// desktop fleet list) can render continuation runs linked to their parent
/// without re-reading spans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuationRunRef {
    pub run: u64,
    pub parent_run: u64,
    pub open: bool,
    pub chain_depth: u64,
}

/// Derive all linked continuation runs of an item's spans, grouping by
/// `(parent_run, continuation_run)`. Post-settle activity that names no new
/// continuation run chains into the parent's open (or latest) continuation
/// run — never a new run per quiet gap.
pub fn continuation_runs(spans: &[Span]) -> Vec<ContinuationRun> {
    let mut ordered: Vec<&Span> = spans.iter().collect();
    ordered.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));

    // Internal keys: (parent_run, explicit cr number) or (parent_run, 0) for
    // activity that named no continuation run of its own.
    let mut slots: BTreeMap<(u64, u64), ContinuationRun> = BTreeMap::new();
    let mut explicit_final: BTreeSet<u64> = BTreeSet::new();
    let mut order: Vec<(u64, u64)> = Vec::new();

    fn touch_slot(
        slots: &mut BTreeMap<(u64, u64), ContinuationRun>,
        order: &mut Vec<(u64, u64)>,
        key: (u64, u64),
        cr_run: u64,
        parent_run: u64,
        ts: &str,
    ) {
        use std::collections::btree_map::Entry;
        if let Entry::Vacant(v) = slots.entry(key) {
            v.insert(ContinuationRun {
                run: cr_run,
                parent_run,
                model: None,
                chain_depth: 1,
                started_ts: ts.to_string(),
                last_activity_ts: ts.to_string(),
                activity_count: 0,
                open: true,
                finalized_reason: None,
            });
            order.push(key);
        }
    }

    for span in ordered {
        match span.kind.as_str() {
            AGENT_FINAL_KIND => {
                if let Some(p) = parent_run_of(span) {
                    explicit_final.insert(p);
                    for ((pp, _), cr) in slots.iter_mut() {
                        if *pp == p && cr.open {
                            cr.open = false;
                            cr.finalized_reason = Some(REASON_EXPLICIT_FINAL.to_string());
                            cr.last_activity_ts = span.ts.clone();
                        }
                    }
                }
            }
            CONTINUATION_OPEN_KIND => {
                let Some(p) = parent_run_of(span) else {
                    continue;
                };
                if explicit_final.contains(&p) {
                    continue;
                }
                let cr_run = continuation_number_of(span, p).unwrap_or_else(|| {
                    slots
                        .keys()
                        .filter(|(pp, k)| *pp == p && *k != 0)
                        .map(|(_, k)| *k)
                        .max()
                        .map(|m| m + 1)
                        .unwrap_or(p + 1)
                });
                let key = (p, cr_run);
                let depth = span
                    .attrs
                    .get(CHAIN_DEPTH_ATTR)
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| {
                        (slots.iter().filter(|((pp, _), _)| *pp == p).count() as u64).max(1)
                    });
                touch_slot(&mut slots, &mut order, key, cr_run, p, &span.ts);
                if let Some(entry) = slots.get_mut(&key) {
                    entry.open = true;
                    entry.finalized_reason = None;
                    entry.chain_depth = depth.max(1);
                    entry.model = span
                        .attrs
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    entry.last_activity_ts = span.ts.clone();
                }
            }
            POST_SETTLE_KIND => {
                let Some(p) = parent_run_of(span) else {
                    continue;
                };
                if explicit_final.contains(&p) {
                    continue;
                }
                // Chain into an explicit continuation run named on the span,
                // or into the parent's currently open continuation run, or
                // its most recent one — never a fresh run per quiet gap.
                let named = continuation_number_of(span, p);
                let target_key = match named {
                    Some(cr_run) => (p, cr_run),
                    None => slots
                        .iter()
                        .filter(|((pp, _), cr)| *pp == p && cr.open)
                        .map(|(k, _)| *k)
                        .last()
                        .or_else(|| {
                            slots
                                .iter()
                                .filter(|((pp, _), _)| *pp == p)
                                .map(|(k, _)| *k)
                                .last()
                        })
                        .unwrap_or((p, 0)),
                };
                let cr_run =
                    named.unwrap_or_else(|| slots.get(&target_key).map(|c| c.run).unwrap_or(p));
                touch_slot(&mut slots, &mut order, target_key, cr_run, p, &span.ts);
                if let Some(entry) = slots.get_mut(&target_key) {
                    entry.open = true;
                    entry.activity_count += 1;
                    entry.last_activity_ts = span.ts.clone();
                    if let Some(m) = span.attrs.get("model").and_then(Value::as_str) {
                        entry.model = Some(m.to_string());
                    }
                }
            }
            CONTINUATION_FINALIZED_KIND => {
                let Some(p) = parent_run_of(span) else {
                    continue;
                };
                let named_cr =
                    continuation_number_of(span, p).filter(|cr| slots.contains_key(&(p, *cr)));
                let reason = reason_of(span);
                match named_cr {
                    Some(cr_run) => {
                        if let Some(entry) = slots.get_mut(&(p, cr_run)) {
                            entry.open = false;
                            entry.finalized_reason = Some(reason);
                        }
                    }
                    None => {
                        for ((pp, _), cr) in slots.iter_mut() {
                            if *pp == p && cr.open {
                                cr.open = false;
                                cr.finalized_reason = Some(reason.clone());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut out: Vec<ContinuationRun> = order
        .into_iter()
        .filter_map(|k| slots.get(&k).cloned())
        .collect();
    out.sort_by_key(|cr| cr.run);
    out
}

/// The continuation links for [`crate::state::ItemView`], linked to parent run.
pub fn continuation_run_refs(spans: &[Span]) -> Vec<ContinuationRunRef> {
    continuation_runs(spans)
        .into_iter()
        .map(|cr| ContinuationRunRef {
            run: cr.run,
            parent_run: cr.parent_run,
            open: cr.open,
            chain_depth: cr.chain_depth,
        })
        .collect()
}

/// Incremental, clock-free tracker the state fold drives one span at a time.
/// `window_open()` is true while any parent run of this item has an open
/// continuation window or open continuation run.
#[derive(Debug, Default, Clone)]
pub struct ContinuationTracker {
    open_windows: BTreeSet<u64>,
    explicit_final: BTreeSet<u64>,
}

impl ContinuationTracker {
    pub fn observe(&mut self, span: &Span) {
        match span.kind.as_str() {
            AGENT_FINAL_KIND => {
                if let Some(p) = parent_run_of(span) {
                    self.explicit_final.insert(p);
                    self.open_windows.remove(&p);
                }
            }
            AGENT_SETTLED_KIND => {
                if let Some(p) = parent_run_of(span) {
                    let is_final = span.attrs.get("final").and_then(Value::as_bool) == Some(true);
                    if is_final {
                        self.explicit_final.insert(p);
                        self.open_windows.remove(&p);
                    } else if !self.explicit_final.contains(&p) {
                        self.open_windows.insert(p);
                    }
                }
            }
            CONTINUATION_OPEN_KIND => {
                if let Some(p) = parent_run_of(span) {
                    if !self.explicit_final.contains(&p) {
                        self.open_windows.insert(p);
                    }
                }
            }
            POST_SETTLE_KIND => {
                if let Some(p) = parent_run_of(span) {
                    if !self.explicit_final.contains(&p) {
                        self.open_windows.insert(p);
                    }
                }
            }
            CONTINUATION_FINALIZED_KIND => {
                if let Some(p) = parent_run_of(span) {
                    // A close span ends the parent's continuation window; the
                    // per-run detail of which run closed lives in `continuation_runs`.
                    self.open_windows.remove(&p);
                }
            }
            "run_started" => {
                // A fresh root run supersedes older continuation windows; a
                // continuation run's own start (carrying `parent_run`) does not.
                if span.attrs.get(PARENT_RUN_ATTR).is_none() {
                    self.open_windows.clear();
                }
            }
            _ => {}
        }
    }

    /// Whether any continuation window is open for this item.
    pub fn window_open(&self) -> bool {
        !self.open_windows.is_empty()
    }
}

/// Parent run numbers with an open continuation run or continuation window.
/// Clock-aware when `now` is `Some`: a settle window with no open continuation
/// run expires at `settle_ts + window_secs`, whereas a window with an open
/// continuation run stays open until that continuation run is finalized (or
/// explicit final completion arrives). With `now: None` windows close only on
/// recorded close spans (the pure fold semantics).
pub fn open_parent_runs(spans: &[Span], now: Option<f64>, default_window_secs: u64) -> Vec<u64> {
    let mut ordered: Vec<&Span> = spans.iter().collect();
    ordered.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));

    let runs = continuation_runs(spans);
    let mut settle_windows: BTreeMap<u64, (Option<f64>, u64)> = BTreeMap::new();

    for span in ordered {
        match span.kind.as_str() {
            AGENT_SETTLED_KIND => {
                if let Some(p) = parent_run_of(span) {
                    let is_final = span.attrs.get("final").and_then(Value::as_bool) == Some(true);
                    if is_final {
                        settle_windows.remove(&p);
                    } else {
                        let secs = span
                            .attrs
                            .get(WINDOW_SECS_ATTR)
                            .and_then(Value::as_u64)
                            .unwrap_or(default_window_secs);
                        settle_windows
                            .insert(p, (crate::scorecard::rfc3339_utc_to_epoch(&span.ts), secs));
                    }
                }
            }
            AGENT_FINAL_KIND | CONTINUATION_FINALIZED_KIND => {
                if let Some(p) = parent_run_of(span) {
                    // Only close the settle-only window when the whole window
                    // (not a single named parallel run) was closed.
                    if span.kind == AGENT_FINAL_KIND || continuation_number_of(span, p).is_none() {
                        settle_windows.remove(&p);
                    }
                }
            }
            _ => {}
        }
    }

    let mut open: BTreeSet<u64> = BTreeSet::new();
    for cr in &runs {
        if cr.open {
            open.insert(cr.parent_run);
        }
    }
    for (p, (start_epoch, secs)) in &settle_windows {
        // Only keep a settle-only window open if there is no open continuation
        // run already covering it (avoids a stale settle deadline closing
        // before explicit drain while still reporting open below).
        let expired_by_clock = match (now, start_epoch) {
            (Some(now), Some(start)) => now >= *start + *secs as f64,
            _ => false,
        };
        if !expired_by_clock || open.contains(p) {
            open.insert(*p);
        }
    }
    open.into_iter().collect()
}

/// Epoch deadline of the parent's continuation window after its latest settle
/// or post-settle activity (`ts + window_secs`), capped by an optional factory
/// budget deadline. `None` when the window is closed or timestamps do not parse.
pub fn window_deadline_epoch(
    spans: &[Span],
    parent_run: u64,
    window_secs: u64,
    budget_deadline_epoch: Option<f64>,
) -> Option<f64> {
    let mut latest: Option<f64> = None;
    for span in spans {
        if span.kind != POST_SETTLE_KIND && span.kind != AGENT_SETTLED_KIND {
            continue;
        }
        if parent_run_of(span) != Some(parent_run) {
            continue;
        }
        if let Some(epoch) = crate::scorecard::rfc3339_utc_to_epoch(&span.ts) {
            if latest.is_none_or(|prev| epoch >= prev) {
                latest = Some(epoch);
            }
        }
    }
    let window_end = latest.map(|epoch| epoch + window_secs as f64)?;
    Some(match budget_deadline_epoch {
        Some(cap) => window_end.min(cap),
        None => window_end,
    })
}

/// Whether the continuation window has expired with no further activity by
/// `now` (unix seconds): deadline reached and no continuation run still open.
/// Open continuation runs are closed explicitly (final drain) or by budget,
/// never cut off mid-run by a quiet timer alone.
pub fn window_expired_at(
    spans: &[Span],
    parent_run: u64,
    now: f64,
    window_secs: u64,
    budget_deadline_epoch: Option<f64>,
) -> bool {
    if !open_parent_runs(spans, None, window_secs).contains(&parent_run) {
        return false;
    }
    window_deadline_epoch(spans, parent_run, window_secs, budget_deadline_epoch)
        .is_some_and(|deadline| now >= deadline)
}

/// The pure drain decision the runner/daemon runs on a clock tick (issue #3075):
/// for each parent run whose continuation window is open, emit one
/// `continuation_finalized` span closing the parent's window when either the
/// shared factory run budget is reached (`reason = budget_exhausted`) or the
/// quiet window has elapsed with no further activity (`reason = window_expired`).
/// "Quiet" for a window with open continuation runs means every open run has
/// had no post-settle activity for a full `window_secs` — activity chains into
/// that one run while it is active, never spawning a run per quiet gap.
/// Explicit final completion still comes from an `agent_final_completed` span.
pub fn drain_due_spans(
    spans: &[Span],
    now: f64,
    window_secs: u64,
    budget_deadline_epoch: Option<f64>,
    factory_version: &str,
) -> Vec<Span> {
    let mut due: Vec<Span> = Vec::new();
    let open_parents = open_parent_runs(spans, None, window_secs);
    let runs = continuation_runs(spans);
    for p in open_parents {
        let item = spans
            .iter()
            .filter(|s| parent_run_of(s) == Some(p))
            .find_map(|s| s.item.clone());
        let ts = crate::lifecycle::iso(Some(now)).unwrap_or_default();
        if budget_deadline_epoch.is_some_and(|cap| now >= cap) {
            due.push(continuation_finalized_span(
                item.as_ref(),
                p,
                None,
                REASON_BUDGET_EXHAUSTED,
                &ts,
                factory_version,
            ));
            continue;
        }
        // A window is quiet-drained when no continuation run is still active
        // and the settle window passed, OR when every open continuation run
        // of this parent has itself been quiet past `window_secs` (no new
        // post-settle activity arrived inside the window).
        let open_runs: Vec<&ContinuationRun> = runs
            .iter()
            .filter(|cr| cr.parent_run == p && cr.open)
            .collect();
        let all_open_runs_quiet = open_runs.iter().all(|cr| {
            cr.window_deadline_epoch(window_secs)
                .is_some_and(|deadline| now >= deadline)
        });
        if open_runs.is_empty() {
            if window_expired_at(spans, p, now, window_secs, budget_deadline_epoch) {
                due.push(continuation_finalized_span(
                    item.as_ref(),
                    p,
                    None,
                    REASON_WINDOW_EXPIRED,
                    &ts,
                    factory_version,
                ));
            }
        } else if all_open_runs_quiet {
            due.push(continuation_finalized_span(
                item.as_ref(),
                p,
                None,
                REASON_WINDOW_EXPIRED,
                &ts,
                factory_version,
            ));
        }
    }
    due
}

/// Factory continuation settings derived from `factory.toml` budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuationConfig {
    pub window_secs: u64,
    pub max_continuations: u64,
}

impl ContinuationConfig {
    pub fn from_budgets(budgets: &crate::factory::Budgets) -> Self {
        Self {
            window_secs: budgets.continuation_window_seconds,
            max_continuations: budgets.max_chained_continuations,
        }
    }
}

impl Default for ContinuationConfig {
    fn default() -> Self {
        Self {
            window_secs: DEFAULT_CONTINUATION_WINDOW_SECS,
            max_continuations: DEFAULT_MAX_CHAINED_CONTINUATIONS,
        }
    }
}

/// Why an explicit chained continuation could not open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContinuationLimit {
    MaxChainedContinuations { max: u64 },
    BudgetExhausted,
}

impl fmt::Display for ContinuationLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ContinuationLimit::MaxChainedContinuations { max } => {
                write!(f, "maximum chained continuations ({max}) reached")
            }
            ContinuationLimit::BudgetExhausted => {
                write!(f, "factory run budget exhausted for continuation chain")
            }
        }
    }
}

impl std::error::Error for ContinuationLimit {}

/// The factory run-budget deadline for a run starting at `run_started_ts`
/// (`run_minutes` of wall-clock budget, shared across the whole continuation chain).
pub fn budget_deadline_epoch(run_started_ts: &str, run_minutes: u64) -> Option<f64> {
    crate::scorecard::rfc3339_utc_to_epoch(run_started_ts)
        .map(|start| start + (run_minutes.saturating_mul(60)) as f64)
}

/// Chain post-settle activity at `activity_ts` into `runs` for `parent_run`:
/// returns the continuation run's `run` number. Long thinking gaps inside the
/// same continuation chain **the same continuation run** (never spawning a new
/// run per gap). When `budget_deadline_epoch` is given, activity past the budget
/// is refused with [`ContinuationLimit::BudgetExhausted`].
pub fn chain_activity_into(
    runs: &mut Vec<ContinuationRun>,
    parent_run: u64,
    activity_ts: &str,
    budget_deadline_epoch: Option<f64>,
) -> Result<u64, ContinuationLimit> {
    if let (Some(now), Some(cap)) = (
        crate::scorecard::rfc3339_utc_to_epoch(activity_ts),
        budget_deadline_epoch,
    ) {
        if now > cap {
            for cr in runs.iter_mut().filter(|cr| cr.parent_run == parent_run) {
                cr.open = false;
                cr.finalized_reason = Some(REASON_BUDGET_EXHAUSTED.to_string());
            }
            return Err(ContinuationLimit::BudgetExhausted);
        }
    }
    let pos = runs
        .iter()
        .rposition(|cr| cr.parent_run == parent_run && cr.open)
        .or_else(|| runs.iter().rposition(|cr| cr.parent_run == parent_run));
    if let Some(idx) = pos {
        let existing = &mut runs[idx];
        existing.finalized_reason = None;
        existing.last_activity_ts = activity_ts.to_string();
        existing.activity_count += 1;
        return Ok(existing.run);
    }
    let cr_run = runs
        .iter()
        .map(|cr| cr.run)
        .max()
        .map(|m| m.max(parent_run) + 1)
        .unwrap_or_else(|| parent_run + 1);
    runs.push(ContinuationRun {
        run: cr_run,
        parent_run,
        model: None,
        chain_depth: 1,
        started_ts: activity_ts.to_string(),
        last_activity_ts: activity_ts.to_string(),
        activity_count: 1,
        open: true,
        finalized_reason: None,
    });
    Ok(cr_run)
}

/// Explicitly open a new chained continuation run (chain depth = count + 1),
/// enforcing `cfg.max_continuations` and the shared factory run budget.
pub fn open_chained_continuation(
    runs: &mut Vec<ContinuationRun>,
    parent_run: u64,
    continuation_run: u64,
    ts: &str,
    cfg: &ContinuationConfig,
    budget_deadline_epoch: Option<f64>,
) -> Result<usize, ContinuationLimit> {
    if let (Some(now), Some(cap)) = (
        crate::scorecard::rfc3339_utc_to_epoch(ts),
        budget_deadline_epoch,
    ) {
        if now > cap {
            return Err(ContinuationLimit::BudgetExhausted);
        }
    }
    let count = runs.iter().filter(|cr| cr.parent_run == parent_run).count() as u64;
    if count >= cfg.max_continuations {
        return Err(ContinuationLimit::MaxChainedContinuations {
            max: cfg.max_continuations,
        });
    }
    runs.push(ContinuationRun {
        run: continuation_run,
        parent_run,
        model: None,
        chain_depth: count + 1,
        started_ts: ts.to_string(),
        last_activity_ts: ts.to_string(),
        activity_count: 0,
        open: true,
        finalized_reason: None,
    });
    Ok(runs.len() - 1)
}

/// A refusal to close/teardown a session because post-settle continuation
/// work is still open on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTeardownRefused {
    pub parent_runs: Vec<u64>,
}

impl fmt::Display for SessionTeardownRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "session teardown refused: continuation run open for parent run(s) {:?}",
            self.parent_runs
        )
    }
}

impl std::error::Error for SessionTeardownRefused {}

/// Session teardown gate: refused (`Err`) while a continuation run or
/// continuation window is open — even when the parent run already reported
/// settle/`run_finished` and looks idle. `Ok(())` only once continuation runs
/// have drained or explicit final completion has been recorded.
pub fn session_teardown_check(
    spans: &[Span],
    now: Option<f64>,
    window_secs: u64,
) -> Result<(), SessionTeardownRefused> {
    let open = open_parent_runs(spans, now, window_secs);
    if open.is_empty() {
        Ok(())
    } else {
        Err(SessionTeardownRefused { parent_runs: open })
    }
}

/// The timestamp a finalized continuation closed at (the latest
/// `continuation_finalized` or `agent_final_completed` for `parent_run`), used
/// by scorecards to measure the full activity window. `None` while still open.
pub fn finalized_end_ts(spans: &[Span], parent_run: u64) -> Option<String> {
    if open_parent_runs(spans, None, DEFAULT_CONTINUATION_WINDOW_SECS).contains(&parent_run) {
        return None;
    }
    let mut best: Option<(f64, String)> = None;
    for span in spans {
        if span.kind != CONTINUATION_FINALIZED_KIND && span.kind != AGENT_FINAL_KIND {
            continue;
        }
        if parent_run_of(span) != Some(parent_run) {
            continue;
        }
        if let Some(epoch) = crate::scorecard::rfc3339_utc_to_epoch(&span.ts) {
            if best.as_ref().is_none_or(|(prev, _)| epoch >= *prev) {
                best = Some((epoch, span.ts.clone()));
            }
        }
    }
    best.map(|(_, ts)| ts)
}

/// Whether a span belongs to `parent_run`'s continuation activity (its own
/// continuation span or a span explicitly tagged `parent_run`).
pub fn is_continuation_of(span: &Span, parent_run: u64) -> bool {
    matches!(
        span.kind.as_str(),
        POST_SETTLE_KIND
            | CONTINUATION_OPEN_KIND
            | CONTINUATION_FINALIZED_KIND
            | AGENT_SETTLED_KIND
            | AGENT_FINAL_KIND
    ) && span.attrs.get(PARENT_RUN_ATTR).and_then(Value::as_u64) == Some(parent_run)
}

/// Convenience map of parent run -> open continuation runs (open only).
pub fn open_continuation_runs_by_parent(spans: &[Span]) -> BTreeMap<u64, Vec<u64>> {
    let mut map: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for cr in continuation_runs(spans) {
        if cr.open {
            map.entry(cr.parent_run).or_default().push(cr.run);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;

    fn item() -> ItemRef {
        ItemRef::parse("owner/repo#3075").expect("item ref")
    }

    fn span(ts: &str, run: Option<u64>, kind: &str, attrs: serde_json::Value) -> Span {
        Span::new(
            span_id("test", &format!("{ts}:{kind}:{}", run.unwrap_or(0))),
            ts.to_string(),
            Some(item()),
            run,
            Stage::Run,
            kind,
            "test",
            "test",
            serde_json::from_value(attrs).expect("map"),
        )
    }

    #[test]
    fn long_quiet_gap_chains_into_one_continuation_run() {
        let mut runs = Vec::new();
        let first = chain_activity_into(&mut runs, 7, "2027-01-02T00:00:10Z", None).expect("first");
        let second =
            chain_activity_into(&mut runs, 7, "2027-01-02T00:45:10Z", None).expect("second");
        let third = chain_activity_into(&mut runs, 7, "2027-01-02T02:00:00Z", None).expect("third");
        assert_eq!(first, second);
        assert_eq!(second, third);
        assert_eq!(runs.len(), 1, "one continuation run, not one per gap");
        assert_eq!(runs[0].activity_count, 3);
        assert_eq!(runs[0].parent_run, 7);
        assert_eq!(runs[0].chain_depth, 1);
    }

    #[test]
    fn span_derived_continuation_runs_chain_bursts_and_link_parent() {
        let spans = vec![
            continuation_open_span(
                Some(&item()),
                5,
                6,
                30,
                1,
                Some("m"),
                "2027-01-02T00:00:05Z",
                "f",
            ),
            post_settle_span(Some(&item()), 5, 6, Some("m"), "2027-01-02T00:00:06Z", "f"),
            post_settle_span(Some(&item()), 5, 6, Some("m"), "2027-01-02T00:05:00Z", "f"),
        ];
        let runs = continuation_runs(&spans);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].run, 6);
        assert_eq!(runs[0].parent_run, 5);
        assert_eq!(runs[0].activity_count, 2);
        assert!(runs[0].open);
    }

    #[test]
    fn budgets_cap_chain_depth_and_wall_clock_window() {
        let mut runs = Vec::new();
        let cfg = ContinuationConfig {
            window_secs: 10,
            max_continuations: 2,
        };
        open_chained_continuation(&mut runs, 1, 2, "2027-01-02T00:00:00Z", &cfg, None).expect("1");
        open_chained_continuation(&mut runs, 1, 3, "2027-01-02T00:00:05Z", &cfg, None).expect("2");
        let err = open_chained_continuation(&mut runs, 1, 4, "2027-01-02T00:00:06Z", &cfg, None)
            .expect_err("max chained continuations enforced");
        assert_eq!(err, ContinuationLimit::MaxChainedContinuations { max: 2 });

        let cap = budget_deadline_epoch("2027-01-02T00:00:00Z", 1); // 60s budget
        let err = chain_activity_into(&mut runs, 1, "2027-01-02T00:02:00Z", cap)
            .expect_err("run budget applies across chained continuations");
        assert_eq!(err, ContinuationLimit::BudgetExhausted);
    }

    #[test]
    fn teardown_refused_while_continuation_open_even_after_run_finished() {
        let mut spans = vec![
            span("2027-01-02T00:00:00Z", Some(1), "run_started", json!({})),
            span(
                "2027-01-02T00:00:10Z",
                Some(1),
                "run_finished",
                json!({"status": "success"}),
            ),
            continuation_open_span(
                Some(&item()),
                1,
                2,
                30,
                1,
                None,
                "2027-01-02T00:00:11Z",
                "f",
            ),
        ];
        assert_eq!(
            crate::state::fold(&spans).state,
            Some(crate::state::ItemState::Settling)
        );
        assert!(session_teardown_check(&spans, Some(100.0), 30).is_err());

        spans.push(continuation_finalized_span(
            Some(&item()),
            1,
            None,
            REASON_WINDOW_EXPIRED,
            "2027-01-02T00:00:50Z",
            "f",
        ));
        assert_eq!(
            crate::state::fold(&spans).state,
            Some(crate::state::ItemState::Answered)
        );
        assert!(session_teardown_check(&spans, Some(60.0), 30).is_ok());
    }

    #[test]
    fn explicit_final_completion_closes_open_continuation_immediately() {
        let spans = vec![
            span("2027-01-02T00:00:00Z", Some(3), "run_started", json!({})),
            post_settle_span(Some(&item()), 3, 4, None, "2027-01-02T00:00:05Z", "f"),
            agent_final_span(Some(&item()), 3, "2027-01-02T00:00:20Z", "f"),
        ];
        assert_eq!(
            crate::state::fold(&spans).state,
            Some(crate::state::ItemState::Answered)
        );
        assert!(session_teardown_check(&spans, Some(20.0), 30).is_ok());
    }

    #[test]
    fn factory_budget_knobs_default_and_parse() {
        let factory =
            crate::factory::Factory::parse(include_str!("../../../../factory/factory.toml"))
                .expect("parse factory/factory.toml");
        assert_eq!(factory.budgets.continuation_window_seconds, 30);
        assert_eq!(factory.budgets.max_chained_continuations, 3);
        let cfg = ContinuationConfig::from_budgets(&factory.budgets);
        assert_eq!(
            cfg,
            ContinuationConfig {
                window_secs: 30,
                max_continuations: 3
            }
        );
    }

    #[test]
    fn fresh_root_run_supersedes_older_window() {
        let spans = vec![
            post_settle_span(Some(&item()), 1, 2, None, "2027-01-02T00:00:05Z", "f"),
            span("2027-01-02T00:01:00Z", Some(9), "run_started", json!({})),
        ];
        assert_eq!(
            crate::state::fold(&spans).state,
            Some(crate::state::ItemState::Building)
        );
    }
}
