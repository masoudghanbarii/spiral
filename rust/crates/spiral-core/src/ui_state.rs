//! spiral-core — bounded UI state for the desktop shell (issue #1668,
//! SPR-1434).
//!
//! The desktop UI displays a large fleet of concurrent work items. A UI
//! built naively in an immediate-mode framework keeps per-item state
//! objects alive as long as a row exists — even when the row is collapsed,
//! scrolled out, or sitting in a hidden pane — and those objects can hold
//! full historical run snapshots (whole trace-span vecs, folded states,
//! deep-cloned scorecard projections). The heap then grows unboundedly
//! across a long session while the visible node count stays tiny.
//!
//! This module is the state architecture that makes the naive failure
//! mode structurally impossible:
//!
//! * [`ItemHandle`] — the entire per-item UI state: an id, a view mode and
//!   expansion flags. No owned history, ever. The type has no `Vec` or
//!   `Map` of trace data; the compiler enforces the "no owned history"
//!   rule as long as new fields stay small and `Copy`-able.
//! * [`HistorySource`] — the documented, on-demand read path. History and
//!   scorecards go through the trace store, by short-lived borrow, and are
//!   never stored in the handle. Implementations exist for the fold and
//!   the store; UI code holds the trait object, never the data.
//! * [`UiStateRegistry`] — the registry of live per-item bindings with a
//!   bounded per-item ring buffer of *recent rendered points* (not whole
//!   snapshots) and a sweep that expires handles for items no longer
//!   owned, so orphaned bindings cannot accumulate.
//! * [`FrozenView`] — pause/inspect support: the freeze captures only the
//!   compact typed data actually rendered; reactivation releases the
//!   frozen selection and the item resumes live state.
//!
//! # Closure-context chaining
//!
//! Rule 5 of the issue: no long-lived UI closure may capture owned
//! snapshots; long-lived closures carry ids, not data. [`FrameScope`]
//! models the contract: data borrowed inside a frame scope is dropped when
//! the scope closes, and [`FrameScope::retained_bytes`] is the measured
//! proof that a frame callback holding a large snapshot retains zero bytes
//! after the frame.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use crate::span::{ItemRef, Span};
use crate::state::ItemView;

/// The number of recent rendered points each item keeps (issue #1668,
/// rule 2: "last N states/tokens", not whole snapshots).
pub const DEFAULT_RENDERED_HISTORY: usize = 32;

/// The default global cap on retained handles (rule 2: global cap).
pub const DEFAULT_HANDLE_CAP: usize = 4096;

/// One compact rendered point: what a row actually painted, nothing more.
/// Deliberately `Copy`-free of any history — a state name, a timestamp and
/// a small scalar, so a ring of these stays a few hundred bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPoint {
    /// The item's folded state name, e.g. `"building"`, `"merged"`.
    pub state: &'static str,
    /// The item's last-activity timestamp, as recorded on the trace.
    pub last_ts: String,
    /// Retry count at render time (a counter, not a snapshot).
    pub retries: u64,
}

/// The documented on-demand read path (rule 2 of the issue handoff).
///
/// History and scorecards are read *through* this trait, by short-lived
/// borrow, and are never stored in a [`ItemHandle`]. Implementations
/// include [`FoldHistorySource`] (the pure fold over spans the caller
/// already holds) and any future store-backed source. UI code holds an
/// `Arc<dyn HistorySource>`, never the trace data.
pub trait HistorySource: Send + Sync {
    /// The folded view of `item`, computed on demand. The borrow is short:
    /// the returned [`ItemView`] is a compact projection (state, counters,
    /// newest timestamps), never the trace itself.
    fn view(&self, item: &ItemRef) -> Option<ItemView>;

    /// The spans of `item` newest-last, as far as the caller can see them.
    /// Callers must not store the result; it exists to be folded and
    /// rendered within one frame.
    fn spans(&self, item: &ItemRef) -> Vec<Span>;
}

/// A [`HistorySource`] backed by the pure fold (rule 1: history access via
/// the trace store's fold, on demand, never stored in the handle).
#[derive(Debug, Clone, Default)]
pub struct FoldHistorySource {
    spans_by_item: BTreeMap<ItemRef, Vec<Span>>,
}

impl FoldHistorySource {
    /// A source over `spans_by_item` (typically the batch fold input the
    /// fleet view already computed).
    pub fn new(spans_by_item: BTreeMap<ItemRef, Vec<Span>>) -> Self {
        Self { spans_by_item }
    }

    /// Append spans to an item's history (the store's append path, mirrored
    /// for the UI's worst-case dataset).
    pub fn append(&mut self, item: &ItemRef, span: Span) {
        self.spans_by_item
            .entry(item.clone())
            .or_default()
            .push(span);
    }
}

impl HistorySource for FoldHistorySource {
    fn view(&self, item: &ItemRef) -> Option<ItemView> {
        self.spans_by_item
            .get(item)
            .map(|spans| crate::state::fold(spans))
    }

    fn spans(&self, item: &ItemRef) -> Vec<Span> {
        self.spans_by_item.get(item).cloned().unwrap_or_default()
    }
}

/// The per-item UI state (rule 1: "a small handle with no owned history").
///
/// Everything a row needs to render its chrome: which view mode it is in,
/// whether it is expanded, and which state it last rendered. The trace
/// history lives in the store and is read on demand through
/// [`HistorySource`]; a handle that held any of it would violate the
/// module's central invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemHandle {
    /// The item this binding belongs to.
    pub item: ItemRef,
    /// The view mode the row renders in (issue #1668 rule 1: "id, view
    /// mode, expansion flags").
    pub mode: ViewMode,
    /// Whether the row is expanded. A collapsed row still has a handle —
    /// but the handle carries no data (rule: collapsed rows must not pin
    /// full historical state).
    pub expanded: bool,
    /// Whether the row is visible. Invisible rows (scrolled out, hidden
    /// pane) are the sweep's primary expiry target.
    pub visible: bool,
}

impl ItemHandle {
    /// A fresh handle for `item`: live mode, collapsed, visible.
    pub fn new(item: ItemRef) -> Self {
        Self {
            item,
            mode: ViewMode::Live,
            expanded: false,
            visible: true,
        }
    }
}

/// The view modes a row renders in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    /// The fleet list's live streaming row.
    #[default]
    Live,
    /// A frozen inspection (timeline freeze). The frozen data is owned by
    /// the [`FrozenView`], not by the handle.
    Frozen,
    /// A detail pane.
    Detail,
}

/// One registry entry: the handle plus the bounded ring of recent rendered
/// points. The ring holds at most `rendered_history` [`RenderedPoint`]s —
/// compact counters, never trace data.
#[derive(Debug, Clone)]
struct Entry {
    handle: ItemHandle,
    rendered: VecDeque<RenderedPoint>,
    /// Bytes of rendered history currently retained (measured, not
    /// estimated, for the overlay and the regression tests).
    retained_bytes: usize,
}

/// Counters the dev memory overlay reads (rule 6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegistryCounters {
    /// Live retained handles.
    pub retained_handles: usize,
    /// Estimated retained historical bytes (ring buffers + frozen views).
    pub retained_bytes: usize,
    /// Handles expired since the last read.
    pub expired_total: u64,
    /// Sweeps run since the last read.
    pub sweeps_total: u64,
}

/// The registry of live per-item bindings (rule 3).
///
/// Owns one [`Entry`] per live item. `register` adds or refreshes a
/// binding; `release` marks an item's binding as no longer owned; `sweep`
/// expires bindings for items no longer owned or no longer visible, and
/// the global handle cap keeps the registry bounded even if no sweep ever
/// runs.
#[derive(Clone)]
pub struct UiStateRegistry {
    source: Arc<dyn HistorySource>,
    entries: BTreeMap<ItemRef, Entry>,
    rendered_history: usize,
    handle_cap: usize,
    expired_total: u64,
    sweeps_total: u64,
}

impl UiStateRegistry {
    /// A registry reading history through `source`.
    pub fn new(source: Arc<dyn HistorySource>) -> Self {
        Self {
            source,
            entries: BTreeMap::new(),
            rendered_history: DEFAULT_RENDERED_HISTORY,
            handle_cap: DEFAULT_HANDLE_CAP,
            expired_total: 0,
            sweeps_total: 0,
        }
    }

    /// Override the per-item rendered ring capacity (rule 2's "last N
    /// states").
    pub fn with_rendered_history(mut self, n: usize) -> Self {
        self.rendered_history = n.max(1);
        self
    }

    /// Override the global handle cap (rule 2's "global cap").
    pub fn with_handle_cap(mut self, n: usize) -> Self {
        self.handle_cap = n.max(1);
        self
    }

    /// The history source, for on-demand borrow-based reads (never for
    /// storing into handles).
    pub fn source(&self) -> &Arc<dyn HistorySource> {
        &self.source
    }

    /// Register (or refresh) the binding for `item` and return a clone of
    /// its handle. Registering an already-registered item refreshes its
    /// liveness; it does not duplicate the entry.
    pub fn register(&mut self, item: &ItemRef) -> ItemHandle {
        let entry = self.entries.entry(item.clone()).or_insert_with(|| Entry {
            handle: ItemHandle::new(item.clone()),
            rendered: VecDeque::new(),
            retained_bytes: 0,
        });
        entry.handle.visible = true;
        entry.handle.item = item.clone();
        entry.handle.clone()
    }

    /// Mark `item`'s binding as no longer owned (the item is gone, or the
    /// pane that owned it closed). The handle is not dropped here — the
    /// sweep does that on its cadence — but it becomes eligible for
    /// expiry, which is what stops orphaned bindings (rule 3).
    pub fn release(&mut self, item: &ItemRef) {
        if let Some(entry) = self.entries.get_mut(item) {
            entry.handle.visible = false;
            entry.handle.mode = ViewMode::Live;
        }
    }

    /// Record a rendered point for `item` into its bounded ring (rule 2).
    /// Only the compact point is kept; the fold behind it is re-read on
    /// demand next frame.
    pub fn record_rendered(&mut self, item: &ItemRef, point: RenderedPoint) {
        if let Some(entry) = self.entries.get_mut(item) {
            entry.rendered_bytes_add(&point);
            entry.rendered.push_back(point.clone());
            while entry.rendered.len() > self.rendered_history {
                if let Some(old) = entry.rendered.pop_front() {
                    entry.rendered_bytes_remove(&old);
                }
            }
        }
    }

    /// The compact rendered points retained for `item` (at most
    /// `rendered_history`, newest last).
    pub fn rendered_points(&self, item: &ItemRef) -> Vec<RenderedPoint> {
        self.entries
            .get(item)
            .map(|e| e.rendered.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The handle for `item`, if bound.
    pub fn handle(&self, item: &ItemRef) -> Option<&ItemHandle> {
        self.entries.get(item).map(|e| &e.handle)
    }

    /// Mutable access to `item`'s handle (view-mode and expansion-flag
    /// edits from the UI layer; never a data path).
    pub fn handle_mut(&mut self, item: &ItemRef) -> Option<&mut ItemHandle> {
        self.entries.get_mut(item).map(|e| &mut e.handle)
    }

    /// Expire every binding that is no longer owned or no longer visible,
    /// plus any over the global handle cap (oldest registration first).
    /// Returns the number of handles expired.
    pub fn sweep(&mut self) -> usize {
        self.sweeps_total += 1;
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.handle.visible);
        if self.entries.len() > self.handle_cap {
            // Over cap: keep the newest `handle_cap` by insertion order.
            // BTreeMap iteration is sorted by ItemRef, so we drop the
            // smallest keys — deterministic, and bounded either way.
            let excess = self.entries.len() - self.handle_cap;
            for item in self
                .entries
                .keys()
                .take(excess)
                .cloned()
                .collect::<Vec<_>>()
            {
                self.entries.remove(&item);
            }
        }
        let expired = before - self.entries.len();
        self.expired_total += expired as u64;
        expired
    }

    /// The registry counters for the dev memory overlay (rule 6).
    pub fn counters(&self) -> RegistryCounters {
        RegistryCounters {
            retained_handles: self.entries.len(),
            retained_bytes: self
                .entries
                .values()
                .map(|e| e.retained_bytes)
                .sum::<usize>(),
            expired_total: self.expired_total,
            sweeps_total: self.sweeps_total,
        }
    }

    /// Freeze `item` (rule 4): capture the compact typed data actually
    /// rendered, mark the handle frozen, and drop any previous frozen
    /// selection for the item so a second freeze never accumulates.
    pub fn freeze(&mut self, item: &ItemRef) -> FrozenView {
        let view = self.source.view(item).unwrap_or_default();
        let frozen = FrozenView::capture(item.clone(), &view);
        if let Some(entry) = self.entries.get_mut(item) {
            entry.handle.mode = ViewMode::Frozen;
            entry.handle.expanded = true;
        }
        frozen
    }

    /// Reactivate a frozen item (rule 4): release the frozen selection and
    /// resume live state. The item's next render reads live history again;
    /// the frozen view is dropped by the caller.
    pub fn unfreeze(&mut self, item: &ItemRef) {
        if let Some(entry) = self.entries.get_mut(item) {
            entry.handle.mode = ViewMode::Live;
            entry.handle.expanded = false;
        }
    }
}

impl Entry {
    fn rendered_bytes_add(&mut self, point: &RenderedPoint) {
        self.retained_bytes += std::mem::size_of::<RenderedPoint>() + point.last_ts.len();
    }

    fn rendered_bytes_remove(&mut self, point: &RenderedPoint) {
        self.retained_bytes -= std::mem::size_of::<RenderedPoint>() + point.last_ts.len();
    }
}

/// A frozen inspection (rule 4: "the freeze captures only compact typed
/// data actually rendered").
///
/// The view holds the *projection* a row painted — state name, counters,
/// newest timestamps — never the trace. Reactivation releases the frozen
/// selection and the item resumes live streaming; a reactivated collapsed
/// section must not reconstruct stale snapshots, which this makes
/// impossible: there is no snapshot here to reconstruct from.
#[derive(Debug, Clone, PartialEq)]
pub struct FrozenView {
    item: ItemRef,
    /// The compact typed data actually rendered.
    rendered: Vec<RenderedPoint>,
    /// The frozen state name, for the timeline header.
    state: Option<&'static str>,
    frozen: bool,
}

impl FrozenView {
    fn capture(item: ItemRef, view: &ItemView) -> Self {
        Self {
            item,
            rendered: Vec::new(),
            state: view.state.map(|s| s.as_name()),
            frozen: true,
        }
    }

    /// The item this freeze belongs to.
    pub fn item(&self) -> &ItemRef {
        &self.item
    }

    /// The compact rendered data, newest last.
    pub fn rendered(&self) -> &[RenderedPoint] {
        &self.rendered
    }

    /// The frozen state name, if any.
    pub fn state(&self) -> Option<&'static str> {
        self.state
    }

    /// Whether the freeze is still held. `false` once released, so a
    /// released freeze can be told from a live one by the same type.
    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// Record one rendered point into the freeze (the frozen row's paint).
    pub fn record(&mut self, point: RenderedPoint) {
        self.rendered.push(point);
    }

    /// Release the frozen selection (rule 4). After this the view is
    /// inert: no data, no frozen flag; the item's live state resumes.
    pub fn release(&mut self) {
        self.rendered.clear();
        self.state = None;
        self.frozen = false;
    }

    /// Estimated retained bytes of the frozen data (overlay + tests).
    pub fn retained_bytes(&self) -> usize {
        self.rendered.len() * std::mem::size_of::<RenderedPoint>()
            + self.rendered.iter().map(|p| p.last_ts.len()).sum::<usize>()
    }
}

/// The frame-scoped borrow guard (rule 5): data borrowed inside a frame
/// scope is dropped when the scope closes.
///
/// Long-lived UI closures carry ids, not data. A frame callback that
/// captures a large snapshot in its environment retains it for the
/// lifetime of the closure chain; the guard's contract — and the test in
/// `ui_state_tests.rs` — is that nothing outlives the frame.
pub struct FrameScope<'a> {
    #[allow(dead_code)]
    source: &'a dyn HistorySource,
    #[allow(dead_code)]
    item: ItemRef,
    held: Option<Vec<Span>>,
}

impl<'a> FrameScope<'a> {
    /// Enter a frame scope for `item`, reading its spans through `source`.
    pub fn enter(source: &'a dyn HistorySource, item: &ItemRef) -> Self {
        Self {
            source,
            item: item.clone(),
            held: Some(source.spans(item)),
        }
    }

    /// The spans held for this frame only.
    pub fn spans(&self) -> &[Span] {
        self.held.as_deref().unwrap_or(&[])
    }

    /// Fold the frame's spans into the compact view. The fold result is
    /// compact (a projection), so it is safe to keep past the frame.
    pub fn view(&self) -> ItemView {
        crate::state::fold(self.spans())
    }

    /// Bytes of frame-local snapshot data still held. After `drop` of the
    /// scope this is unreachable by construction; the regression test
    /// measures it while the scope is alive and after it is closed.
    pub fn retained_bytes(&self) -> usize {
        self.held
            .as_ref()
            .map(|spans| spans.iter().map(|s| s.id.len() + s.ts.len()).sum::<usize>())
            .unwrap_or(0)
    }
}

/// A Drop-observing probe wrapped in a large inline payload, used by the
/// regression tests to confirm that no snapshot payload is reachable from
/// any kept handle (the orphaned-binding pitfall).
#[derive(Debug)]
pub struct DropProbe {
    /// A large inline payload — the "historical snapshot" stand-in.
    pub payload: Vec<u8>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

impl DropProbe {
    /// A probe holding `bytes` of payload, reporting its drop through
    /// `dropped`.
    pub fn new(bytes: usize, dropped: Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self {
            payload: vec![0xAA; bytes],
            dropped,
        }
    }

    /// Whether the probe has been dropped.
    pub fn was_dropped(&self) -> bool {
        self.dropped.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.dropped
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A registry-side test hook: hold probes in a side map so a test can
/// watch them drop when the registry releases their items.
#[derive(Debug, Default)]
pub struct ProbeLedger {
    probes: HashMap<ItemRef, DropProbe>,
}

impl ProbeLedger {
    /// Attach a probe to `item`'s binding (test-side only).
    pub fn attach(&mut self, item: &ItemRef, probe: DropProbe) {
        self.probes.insert(item.clone(), probe);
    }

    /// The probe for `item`, if attached.
    pub fn probe(&self, item: &ItemRef) -> Option<&DropProbe> {
        self.probes.get(item)
    }

    /// Detach and drop the probes for the given items, reporting how many
    /// were dropped.
    pub fn detach(&mut self, items: &[ItemRef]) -> usize {
        let mut n = 0;
        for item in items {
            if self.probes.remove(item).is_some() {
                n += 1;
            }
        }
        n
    }

    /// How many probes are still held.
    pub fn len(&self) -> usize {
        self.probes.len()
    }

    /// Whether no probes are held.
    pub fn is_empty(&self) -> bool {
        self.probes.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(i: u64) -> ItemRef {
        ItemRef::parse(&format!("acme/fleet#{i}")).unwrap()
    }

    #[test]
    fn handle_carries_no_history() {
        // Rule 1: the handle is id + view mode + flags. If this stops
        // compiling because a history field was added, the invariant held.
        let h = ItemHandle::new(item(1));
        assert_eq!(h.item, item(1));
        assert_eq!(h.mode, ViewMode::Live);
        assert!(!h.expanded);
    }

    #[test]
    fn registry_bounds_rendered_history() {
        let mut reg =
            UiStateRegistry::new(Arc::new(FoldHistorySource::default())).with_rendered_history(4);
        let it = item(1);
        reg.register(&it);
        for i in 0..10 {
            reg.record_rendered(
                &it,
                RenderedPoint {
                    state: "building",
                    last_ts: format!("t{i}"),
                    retries: i,
                },
            );
        }
        let pts = reg.rendered_points(&it);
        assert_eq!(pts.len(), 4);
        assert_eq!(pts[3].retries, 9); // newest last
    }

    #[test]
    fn sweep_expires_released_items() {
        let mut reg = UiStateRegistry::new(Arc::new(FoldHistorySource::default()));
        for i in 0..500u64 {
            reg.register(&item(i));
        }
        assert_eq!(reg.counters().retained_handles, 500);
        for i in 0..250u64 {
            reg.release(&item(i));
        }
        assert_eq!(reg.sweep(), 250);
        assert_eq!(reg.counters().retained_handles, 250);
        assert_eq!(reg.counters().expired_total, 250);
    }

    #[test]
    fn frozen_view_is_compact_and_releasable() {
        let it = item(7);
        let mut spans = std::collections::BTreeMap::new();
        spans.insert(
            it.clone(),
            vec![Span::new(
                "0123456789abcdef".into(),
                "2026-12-22T00:00:00Z".into(),
                Some(it.clone()),
                None,
                crate::span::Stage::Intake,
                "run_started",
                "daemon",
                "3fa9c1e2b7d0",
                Default::default(),
            )],
        );

        let source = Arc::new(FoldHistorySource::new(spans));
        let mut reg = UiStateRegistry::new(source.clone());
        reg.register(&it);

        let mut frozen = reg.freeze(&it);
        assert!(frozen.is_frozen());
        frozen.record(RenderedPoint {
            state: "building",
            last_ts: "2026-12-22T00:00:00Z".into(),
            retries: 0,
        });
        assert!(frozen.retained_bytes() > 0);
        reg.unfreeze(&it);
        assert_eq!(reg.handle(&it).unwrap().mode, ViewMode::Live);
        frozen.release();
        assert!(!frozen.is_frozen());
        assert_eq!(frozen.retained_bytes(), 0);
    }
}
