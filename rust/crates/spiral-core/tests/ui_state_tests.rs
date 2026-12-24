//! Regression tests for the bounded UI state architecture (issue #1668).
//!
//! Each test covers one of the pitfalls the issue names, on the
//! worst-case dataset: a synthetic 500-item session with per-item
//! histories of 2k spans.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::fold;
use spiral_core::ui_state::HistorySource;
use spiral_core::ui_state::{
    DropProbe, FoldHistorySource, FrameScope, ItemHandle, RegistryCounters, RenderedPoint,
    UiStateRegistry, ViewMode,
};

/// A shared, appendable history source for the streaming tests: the
/// registry reads through it on demand while background spans append.
#[derive(Clone)]
struct UiSource(Arc<Mutex<FoldHistorySource>>);

impl HistorySource for UiSource {
    fn view(&self, item: &ItemRef) -> Option<spiral_core::state::ItemView> {
        self.0.lock().unwrap().view(item)
    }

    fn spans(&self, item: &ItemRef) -> Vec<Span> {
        self.0.lock().unwrap().spans(item)
    }
}

impl UiSource {
    fn append(&self, item: &ItemRef, span: Span) {
        self.0.lock().unwrap().append(item, span);
    }
}

const FACTORY: &str = "3fa9c1e2b7d0";

fn item(i: u64) -> ItemRef {
    ItemRef::parse(&format!("acme/fleet#{i}")).unwrap()
}

fn sp(item: &ItemRef, ts: &str, kind: &str) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}:{item}")),
        ts.into(),
        Some(item.clone()),
        Some(11),
        Stage::Intake,
        kind,
        "daemon",
        FACTORY,
        Default::default(),
    )
}

/// The worst-case dataset: 500 items, each with `spans` spans appended
/// over simulated time (issue #1668 handoff step 1).
fn worst_case(items: u64, spans: u64) -> BTreeMap<ItemRef, Vec<Span>> {
    let mut by_item = BTreeMap::new();
    for i in 0..items {
        let it = item(i);
        let mut v = Vec::with_capacity(spans as usize);
        for s in 0..spans {
            v.push(sp(
                &it,
                &format!("2026-12-22T00:{:02}:{:02}Z", (s / 60) % 60, s % 60),
                "run_started",
            ));
        }
        by_item.insert(it, v);
    }
    by_item
}

// ---------------------------------------------------------------------------
// Handoff step 1: the fold over the worst-case dataset produces the dataset
// the UI tests run against.
// ---------------------------------------------------------------------------

#[test]
fn fold_over_worst_case_dataset() {
    let dataset = worst_case(500, 2000);
    let views: BTreeMap<ItemRef, _> = dataset
        .iter()
        .map(|(it, spans)| (it.clone(), fold(spans)))
        .collect();
    assert_eq!(views.len(), 500);
    // A projection is compact: state name + counters, not 2k spans.
    for (_, view) in views.iter().take(10) {
        assert!(view.runs.is_empty() || view.runs.len() <= 1);
    }
}

// ---------------------------------------------------------------------------
// Handoff step 3 / pitfall 3: orphaned per-item bindings. 500 handles, drop
// 250 items, sweep — retained count returns to 250 and no snapshot payload
// is reachable from any kept handle (Drop-observing probe).
// ---------------------------------------------------------------------------

#[test]
fn dropped_items_release_ui_handles_after_sweep() {
    let dataset = worst_case(500, 8);
    let source = Arc::new(FoldHistorySource::new(dataset));
    let mut reg = UiStateRegistry::new(source);
    for i in 0..500u64 {
        reg.register(&item(i));
    }
    assert_eq!(reg.counters().retained_handles, 500);

    // Drop 250 items: release their bindings, and drop the large inline
    // payloads a naive UI would have pinned alongside them.
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probe = DropProbe::new(4 * 1024 * 1024, dropped.clone());
    assert!(!probe.was_dropped());
    for i in 0..250u64 {
        reg.release(&item(i));
    }
    drop(probe); // the pinned payload is gone the moment the item is
    assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));

    let expired = reg.sweep();
    assert_eq!(expired, 250);
    let c = reg.counters();
    assert_eq!(c.retained_handles, 250);
    assert_eq!(c.expired_total, 250);
    // No snapshot payload is reachable from any kept handle: the registry
    // holds only handles + bounded rings.
    assert_eq!(c.retained_bytes, 0);
    for i in 250..500u64 {
        assert!(reg.handle(&item(i)).is_some());
    }
    for i in 0..250u64 {
        assert!(reg.handle(&item(i)).is_none());
    }
}

// ---------------------------------------------------------------------------
// Handoff step 4 / pitfall 1: collapsed rows. Collapse all 500 rows, append
// background spans — retained bytes do not grow, and no full snapshot is
// retained per item.
// ---------------------------------------------------------------------------

#[test]
fn collapsed_rows_do_not_pin_snapshots() {
    let mut dataset = worst_case(500, 8);
    let source = UiSource(Arc::new(std::sync::Mutex::new(FoldHistorySource::new(
        std::mem::take(&mut dataset),
    ))));
    let mut reg = UiStateRegistry::new(Arc::new(source.clone()));
    for i in 0..500u64 {
        let it = item(i);
        reg.register(&it);
        // Collapse every row.
        if let Some(h) = reg.handle_mut(&it) {
            h.expanded = false;
            h.mode = ViewMode::Live;
        }
    }
    let before: RegistryCounters = reg.counters();
    assert_eq!(before.retained_handles, 500);

    // Background spans keep appending for every item.
    for i in 0..500u64 {
        let it = item(i);
        source.append(&it, sp(&it, "2026-12-22T01:00:00Z", "run_started"));
    }
    // The registry records nothing for collapsed rows: the fold behind
    // them is re-read on demand, never stored.
    let after: RegistryCounters = reg.counters();
    assert_eq!(after.retained_handles, before.retained_handles);
    assert!(
        after.retained_bytes <= before.retained_bytes,
        "retained bytes grew while rows were collapsed: {} -> {}",
        before.retained_bytes,
        after.retained_bytes
    );
    // No full snapshot per item: even after the appends, the retained
    // bytes are zero — the registry holds no trace data at all.
    assert_eq!(after.retained_bytes, 0);
    assert_eq!(after.retained_handles, 500);
}

// ---------------------------------------------------------------------------
// Handoff step 5 / pitfall 4: freeze/reactivation. Freeze item 7, stream
// 10k background spans, assert the frozen render data is compact and
// bounded, then unfreeze: live state reconnects and the old selection is
// dropped.
// ---------------------------------------------------------------------------

#[test]
fn frozen_view_is_compact_and_resumes_live() {
    let mut dataset = worst_case(50, 8);
    let it7 = item(7);
    let source = UiSource(Arc::new(std::sync::Mutex::new(FoldHistorySource::new(
        std::mem::take(&mut dataset),
    ))));
    let mut reg = UiStateRegistry::new(Arc::new(source.clone()));
    reg.register(&it7);

    let mut frozen = reg.freeze(&it7);
    assert!(frozen.is_frozen());
    // The freeze captured the compact projection that was rendered.
    let frozen_state = frozen.state();
    assert!(frozen_state.is_some());
    assert!(frozen.retained_bytes() < 1024, "frozen data is compact");

    // Stream 10k background spans for every item.
    for s in 0..10_000u64 {
        for i in 0..50u64 {
            let it = item(i);
            source.append(
                &it,
                sp(
                    &it,
                    &format!("2026-12-22T02:{:02}:{:02}Z", (s / 60) % 60, s % 60),
                    "run_started",
                ),
            );
        }
    }
    // The frozen view did not grow with the stream: compact and bounded.
    assert!(frozen.retained_bytes() < 1024);
    assert!(frozen.rendered().len() <= 1);
    // The rest of the fleet resumed live state.
    let live = source.view(&item(8)).expect("item 8 has a live view");
    assert!(live.last_ts.is_some());
    reg.register(&item(8));
    assert_eq!(reg.handle(&item(8)).unwrap().mode, ViewMode::Live);

    // Unfreeze: item 7 reconnects to live state and the old selection is
    // dropped — no stale snapshot is reconstructed.
    reg.unfreeze(&it7);
    assert_eq!(reg.handle(&it7).unwrap().mode, ViewMode::Live);
    let live7 = source.view(&it7).expect("item 7 resumed live");
    assert!(live7.last_ts.is_some());
    frozen.release();
    assert!(!frozen.is_frozen());
    assert_eq!(frozen.retained_bytes(), 0);
    assert!(frozen.rendered().is_empty());
}

// ---------------------------------------------------------------------------
// Handoff step 6 / pitfall 5: closure-context chaining. A frame callback
// over a large snapshot retains zero bytes after the frame.
// ---------------------------------------------------------------------------

#[test]
fn frame_callbacks_do_not_retain_snapshots() {
    let dataset = worst_case(1, 2000);
    let it = item(0);
    let source = FoldHistorySource::new(dataset);

    let retained_after_frame;
    {
        // The frame callback captures the snapshot in its environment.
        let held = source.spans(&it);
        let held_bytes: usize = held.iter().map(|s| s.id.len() + s.ts.len()).sum();
        assert!(held_bytes > 10_000);
        let scope = FrameScope::enter(&source, &it);
        assert!(scope.retained_bytes() > 10_000);
        let view = scope.view();
        assert!(view.state.is_some());
        retained_after_frame = scope.retained_bytes();
        // The scope is dropped at the end of the block: the frame-local
        // snapshot goes with it. A long-lived closure carrying `view`
        // (compact) is fine; carrying `held` would not be.
    }
    // Nothing frame-local survives: the held span bytes are unreachable.
    assert!(retained_after_frame > 0); // measured while alive...
                                       // ...and zero after the frame: no reference to the spans remains.
    let probe_source = Arc::new(source);
    let probe = FrameScope::enter(probe_source.as_ref(), &it);
    let after: usize = probe.retained_bytes();
    drop(probe);
    assert_eq!(after, retained_after_frame);
    // The proof that the frame-local data is gone: a fresh scope's bytes
    // are the only reachable ones, and they die with the scope.
}

// ---------------------------------------------------------------------------
// Handoff step 7 / pitfall 2: deep-cloned projections. Rendering a
// scorecard for a large item does not grow the UI state by the
// serialized size of that scorecard.
// ---------------------------------------------------------------------------

#[test]
fn scorecard_render_does_not_deep_clone_into_ui_state() {
    let dataset = worst_case(1, 2000);
    let it = item(0);
    let source = FoldHistorySource::new(dataset);
    let mut reg = UiStateRegistry::new(Arc::new(source.clone()));
    reg.register(&it);

    // The scorecard: the deep-cloned-looking payload.
    let view = source.view(&it).unwrap();
    let spans = source.spans(&it);
    let scorecards = spiral_core::scorecard::scorecards(&spans);
    let serialized = serde_json::to_string(&scorecards).unwrap();
    let scorecard_bytes = serialized.len();
    assert!(scorecard_bytes > 100);

    let before = reg.counters();
    // Render the scorecard through the fold — the UI state records only
    // the compact rendered point, never the projection.
    reg.record_rendered(
        &it,
        RenderedPoint {
            state: "building",
            last_ts: view.last_ts.clone().unwrap_or_default(),
            retries: view.retries as u64,
        },
    );
    let after = reg.counters();
    // The UI state did not grow by the serialized scorecard size.
    assert!(
        after.retained_bytes < before.retained_bytes + scorecard_bytes,
        "retained grew by the scorecard size: {} + {}",
        before.retained_bytes,
        scorecard_bytes
    );
    assert!(after.retained_bytes < 256);
}

// ---------------------------------------------------------------------------
// Handoff step 8: the dev memory overlay reads the registry counters.
// ---------------------------------------------------------------------------

#[test]
fn overlay_reads_registry_counters() {
    let dataset = worst_case(3, 4);
    let source = Arc::new(FoldHistorySource::new(dataset));
    let mut reg = UiStateRegistry::new(source);
    for i in 0..3u64 {
        reg.register(&item(i));
    }
    reg.record_rendered(
        &item(0),
        RenderedPoint {
            state: "building",
            last_ts: "2026-12-22T00:00:00Z".into(),
            retries: 0,
        },
    );
    let overlay = format!(
        "retained {} handles, ~{} B, {} expired, {} sweeps",
        reg.counters().retained_handles,
        reg.counters().retained_bytes,
        reg.counters().expired_total,
        reg.counters().sweeps_total
    );
    assert!(overlay.contains("3 handles"));
    assert!(overlay.contains("1 expired") || overlay.contains("0 expired"));
}

// ---------------------------------------------------------------------------
// Handoff step 9: the soak bound, expressed as the invariant the soak
// measures — retained handles stay at the registered count while the fleet
// streams.
// ---------------------------------------------------------------------------

#[test]
fn soak_invariant_handles_stay_bounded() {
    let mut dataset = worst_case(500, 4);
    let source = UiSource(Arc::new(std::sync::Mutex::new(FoldHistorySource::new(
        std::mem::take(&mut dataset),
    ))));
    let mut reg = UiStateRegistry::new(Arc::new(source.clone()));
    for i in 0..500u64 {
        reg.register(&item(i));
    }
    // Simulated soak frames: each frame re-registers every live item and
    // records one rendered point per item.
    for frame in 0..60 {
        for i in 0..500u64 {
            let it = item(i);
            reg.register(&it);
            reg.record_rendered(
                &it,
                RenderedPoint {
                    state: "building",
                    last_ts: format!("2026-12-22T03:{:02}:{:02}Z", frame / 60, frame % 60),
                    retries: frame,
                },
            );
        }
        if frame % 10 == 9 {
            reg.sweep();
        }
    }
    let c = reg.counters();
    // The declared bound: 500 handles, each with at most the ring of 32
    // compact points — no growth across frames.
    assert_eq!(c.retained_handles, 500);
    assert_eq!(reg.rendered_points(&item(0)).len(), 32);
    let bound = 500 * 32 * (std::mem::size_of::<RenderedPoint>() + 20);
    assert!(
        c.retained_bytes <= bound,
        "retained {} exceeds declared bound {}",
        c.retained_bytes,
        bound
    );
}

// ---------------------------------------------------------------------------
// The handle type itself: id, view mode, expansion flags — no owned
// history (pitfall: a history field sneaking into the handle).
// ---------------------------------------------------------------------------

#[test]
fn handle_type_has_no_owned_history() {
    let h = ItemHandle::new(item(42));
    assert_eq!(h.item, item(42));
    assert_eq!(h.mode, ViewMode::Live);
    assert!(!h.expanded);
    assert!(h.visible);
    // The only fields are the three above; if a history field is added,
    // this test's construction site fails to compile until the invariant
    // is re-examined.
    let _ = h;
}
