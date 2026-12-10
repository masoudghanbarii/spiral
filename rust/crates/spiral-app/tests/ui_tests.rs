//! Headless UI tests for the Spiral app shell (ADR-0001 A1): an
//! `egui_kittest` harness paints `spiral_app::ui::paint` against a literal
//! `AppState` and queries the resulting accessibility tree. No GPU, no
//! window, no trace store — the worker thread is never involved here.

use egui_kittest::kittest::{By, Queryable};
use egui_kittest::Harness;

use spiral_app::ui;
use spiral_core::app::{update, AppState, ReactorHealth, StreamHealth};
use spiral_core::span::ItemRef;
use spiral_core::state::{ItemState, ItemView};

/// Paint the app exactly the way the window does, applying every message
/// the paint releases through the pure `update`, so clicks move state the
/// way they would in the shell.
fn harness(state: AppState) -> Harness<'static, AppState> {
    Harness::builder()
        .with_size(egui::vec2(1024.0, 768.0))
        // The house glyphs (● ○ ✓ ⚡) come from the operating system's
        // fonts in the real app (eframe's system_fonts); this headless
        // harness has only egui's bundled Ubuntu-Light, which draws none
        // of them. The accessibility tree carries the full label text
        // either way, so the tests read tofu boxes and everything else
        // exactly as the window would lay them out.
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, state: &mut AppState| {
                for msg in ui::paint(state, ui) {
                    // No reader thread in these tests: the paint never
                    // produces a Tick, so `update` returns no effects.
                    let _ = update(state, msg);
                }
            },
            state,
        )
}

/// `owner/repo#issue`, parsed so a bad test id fails loudly here.
fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).unwrap_or_else(|e| panic!("test item {text:?} does not parse: {e}"))
}

/// One folded view for a test row: identity, state, and a fixed
/// `last_ts` so the view is non-trivially complete.
fn view(ref_: &str, state: ItemState) -> ItemView {
    ItemView {
        item: Some(item(ref_)),
        state: Some(state),
        last_ts: Some("2026-12-01T10:00:00Z".into()),
        ..ItemView::default()
    }
}

/// The three-item fleet with one item in each of three glyph groups: `●`
/// running, `○` waiting, `⚡` needs attention.
fn three_items() -> Vec<ItemView> {
    vec![
        view("masoudghanbarii/spiral#24", ItemState::Building),
        view("masoudghanbarii/spiral#11", ItemState::Queued),
        view("masoudghanbarii/acme#5", ItemState::Failed),
    ]
}

/// A state builder: the given items, the given selection, and a
/// well-formed health so the top bar has something to paint.
fn state_with(items: Vec<ItemView>, selected: Option<ItemRef>) -> AppState {
    AppState {
        items,
        selected,
        filter: None,
        health: ReactorHealth {
            last_ingest_ts: Some("2026-12-01T10:00:00Z".into()),
            stream: StreamHealth::Up,
        },
        now: 0,
        last_load: 0,
    }
}

#[test]
fn empty_state_says_no_traces_yet() {
    let harness = harness(state_with(Vec::new(), None));

    // The exact hint text of ADR-0001 A1.
    let hint = harness.query_all(By::new().label_contains("No traces yet"));
    assert_eq!(hint.count(), 1);

    // The count is zero and the top bar painted the placeholders.
    harness.get_by_label("0 items");
    harness.get_by_label("Stream: up");
    harness.get_by_label("Last ingest: 2026-12-01T10:00:00Z");

    // And the sidebar placeholder headings exist.
    harness.get_by_label("Fleet");
    harness.get_by_label("Work items");
}

#[test]
fn three_items_show_their_count_and_rows() {
    let harness = harness(state_with(three_items(), None));

    // The central panel states the count …
    harness.get_by_label("3 items");

    // … and one row per item, each with its house glyph: running ●,
    // waiting ○, attention ⚡.
    harness.get_by_label("● masoudghanbarii/spiral#24");
    harness.get_by_label("○ masoudghanbarii/spiral#11");
    harness.get_by_label("⚡ masoudghanbarii/acme#5");
}

#[test]
fn inspector_is_absent_when_nothing_is_selected() {
    let harness = harness(state_with(three_items(), None));
    let inspectors = harness.query_all(By::new().label("Inspector"));
    assert_eq!(
        inspectors.count(),
        0,
        "the inspector must not exist while nothing is selected"
    );
}

#[test]
fn inspector_appears_when_an_item_is_selected() {
    let harness = harness(state_with(
        three_items(),
        Some(item("masoudghanbarii/spiral#24")),
    ));

    harness.get_by_label("Inspector");
    harness.get_by_label("masoudghanbarii/spiral#24");

    // … plus the only way out of the inspector.
    harness.get_by_label("Close");
}

#[test]
fn clicking_an_item_selects_it() {
    let mut harness = harness(state_with(three_items(), None));

    harness.get_by_label("⚡ masoudghanbarii/acme#5").click();
    harness.run();

    assert_eq!(
        harness.state().selected,
        Some(item("masoudghanbarii/acme#5")),
        "the click must select the clicked item"
    );

    // And the inspector is now on screen for that item.
    harness.get_by_label("Inspector");

    // Closing it returns to the no-selection state.
    harness.get_by_label("Close").click();
    harness.run();
    assert_eq!(harness.state().selected, None);
    let inspectors = harness.query_all(By::new().label("Inspector"));
    assert_eq!(inspectors.count(), 0);
}
