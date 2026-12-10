//! spiral-app::ui — the three app regions (ADR-0001 A1): the top bar, the
//! left **Fleet** sidebar, the central **Work items** panel and the right
//! **Inspector**, which exists only while an item is selected. Everything
//! here paints [`AppState`] and forwards input as messages; nothing in
//! this module mutates state or touches the trace store — [`paint`] takes
//! the state read-only and returns the messages it produced.
//!
//! [`paint`] is also the seam the headless tests render: the same regions
//! paint into the real window (called from [`crate::shell`]) and into a
//! `egui_kittest` harness, where panels attach with
//! `show`/`show_inside` on whatever `Ui` they receive.

use egui::{CentralPanel, Panel, ScrollArea, Ui};

use spiral_core::app::{glyph, AppState, Msg};

/// Paint the whole window: top bar, sidebar, inspector (only when an item
/// is selected) and the central panel. Returns the messages the
/// interaction produced, for [`spiral_core::app::update`].
pub fn paint(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();

    Panel::top("top_bar").show(ui, |ui| top_bar(state, ui));
    Panel::left("fleet_sidebar").show(ui, |ui| fleet(state, ui));

    // The inspector only exists when something is selected; the panel is
    // absent otherwise, not merely empty (ADR-0001 A1).
    if state.selected.is_some() {
        Panel::right("inspector").show(ui, |ui| {
            msgs.extend(inspector(state, ui));
        });
    }

    CentralPanel::default().show(ui, |ui| {
        msgs.extend(work_items(state, ui));
    });

    msgs
}

/// The top bar: the stream health and the time of the last ingest
/// (ADR-0001 A1).
fn top_bar(state: &AppState, ui: &mut Ui) {
    ui.horizontal(|ui| {
        ui.label(format!("Stream: {}", state.health.stream.word()));
        ui.label(format!(
            "Last ingest: {}",
            state.health.last_ingest_ts.as_deref().unwrap_or("none")
        ));
    });
}

/// The left sidebar. Placeholder content until [A2] fills it with the
/// fleet rows.
fn fleet(_state: &AppState, ui: &mut Ui) {
    ui.heading("Fleet");
    ui.label("No repos loaded yet. [A2] fills the fleet sidebar.");
}

/// The right inspector: placeholders around the selected item's identity;
/// the real timeline arrives with [A3]. Also offers the only way to close
/// the inspector — the `Msg::ClearSelection` button.
fn inspector(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();

    ui.heading("Inspector");
    if let Some(item) = &state.selected {
        ui.label(format!("{item}"));
    }
    ui.label("The timeline and detail arrive with [A3].");
    if ui.button("Close").clicked() {
        msgs.push(Msg::ClearSelection);
    }

    msgs
}

/// The central panel: the placeholder heading, the item count, and either
/// the "no traces yet" hint or the item rows, newest scope last until
/// [A3] brings the real timeline.
fn work_items(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();

    ui.heading("Work items");
    ui.label(format!("{} items", state.items.len()));

    if state.items.is_empty() {
        ui.label("No traces yet. Run `spiral ingest`.");
        return msgs;
    }

    ScrollArea::vertical().show(ui, |ui| {
        for view in &state.items {
            let Some(item) = &view.item else { continue };
            let glyph = view.state.map(glyph).unwrap_or("·");
            let selected = state.selected.as_ref() == Some(item);
            let response = ui.selectable_label(selected, format!("{glyph} {item}"));
            if response.clicked() {
                msgs.push(Msg::Select(item.clone()));
            }
        }
    });

    msgs
}
