//! spiral-app::ui — the three app regions (ADR-0001 A1): the top bar, the
//! left **Fleet** sidebar, the central **Work items** panel and the right
//! **Inspector**, which exists only while an item is selected. Everything
//! here paints [`AppState`] and forwards input as messages; nothing in
//! this module mutates state, and no filtering, sorting, grouping or
//! counting logic lives here (ADR-0001 D15): [`visible`], [`fleet`] and
//! [`relative_time`] in `spiral_core::app` decide what the panels show,
//! and the panels only paint it and return the messages the interaction
//! produced.
//!
//! [`paint`] is also the seam the headless tests render: the same regions
//! paint into the real window (called from [`crate::shell`]) and into a
//! `egui_kittest` harness, where panels attach with `show` on whatever
//! `Ui` they receive.

use egui::{CentralPanel, Panel, ScrollArea, Ui};

use spiral_core::app::{fleet, glyph, relative_time, visible, AppState, FleetRow, Msg, StateGroup};
use spiral_core::state::ItemView;

/// The four group toggles, in the ADR-0001 A2 order.
const GROUPS: [StateGroup; 4] = [
    StateGroup::Running,
    StateGroup::Waiting,
    StateGroup::Done,
    StateGroup::Attention,
];

/// Paint the whole window: top bar, sidebar, inspector (only when an item
/// is selected) and the central panel. Returns the messages the
/// interaction produced, for [`spiral_core::app::update`].
pub fn paint(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();

    // Key handling is input forwarding, not painting: whichever `Ui` the
    // window hands over reads from the shared context input.
    msgs.extend(keyboard_msgs(ui));

    Panel::top("top_bar").show(ui, |ui| top_bar(state, ui));
    Panel::left("fleet_sidebar").show(ui, |ui| {
        msgs.extend(fleet_sidebar(state, ui));
    });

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

/// The arrow keys move the selection (ADR-0001 A2), Escape clears it.
/// While the operator types in the search field the keys belong to the
/// caret, so the shortcuts stay silent; otherwise each press becomes one
/// message, and the fold in `spiral_core::app::update` owns what it does.
fn keyboard_msgs(ui: &Ui) -> Vec<Msg> {
    if ui.ctx().text_edit_focused() {
        return Vec::new();
    }
    ui.ctx().input(|input| {
        let mut msgs = Vec::new();
        if input.key_pressed(egui::Key::ArrowDown) {
            msgs.push(Msg::SelectNext);
        }
        if input.key_pressed(egui::Key::ArrowUp) {
            msgs.push(Msg::SelectPrevious);
        }
        if input.key_pressed(egui::Key::Escape) {
            msgs.push(Msg::ClearSelection);
        }
        msgs
    })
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

/// The left sidebar (ADR-0001 A2): the "All repos" row and one row per
/// repo, painted straight from [`fleet`]. Clicking a row forwards a
/// `Msg::SetRepo`; nothing here filters.
fn fleet_sidebar(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();

    ui.heading("Fleet");
    let rows = fleet(&state.items);

    if ui
        .selectable_label(state.filter.repo.is_none(), "All repos")
        .clicked()
    {
        msgs.push(Msg::SetRepo(None));
    }

    for row in &rows {
        let current = state.filter.repo.as_deref() == Some(row.repo.as_str());
        if ui.selectable_label(current, row_label(row)).clicked() {
            msgs.push(Msg::SetRepo(Some(row.repo.clone())));
        }
    }

    if rows.is_empty() {
        ui.label("No repos loaded yet.");
    }

    msgs
}

/// One sidebar row's text (ADR-0001 A2): the repo's most urgent glyph
/// (attention, then running, then waiting, then done), the repo, its
/// per-group counts and its total.
fn row_label(row: &FleetRow) -> String {
    format!(
        "{} {} · {} running · {} waiting · {} attention · {} total",
        row.glyph(),
        row.repo,
        row.running,
        row.waiting,
        row.attention,
        row.total
    )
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

/// The central panel (ADR-0001 A2): the search field, the four group
/// toggles, and the rows [`visible`] selects — each with its house glyph,
/// item reference, state, run count, retry count and relative age.
/// Clicking a row forwards a `Msg::Select`, typing forwards a
/// `Msg::SetQuery`, a toggle forwards a `Msg::SetGroup`; nothing here
/// filters, sorts or counts.
fn work_items(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();

    ui.heading("Work items");

    // The search field: every keystroke is forwarded as a message and
    // comes back folded into `state.filter.query` for the next frame.
    let mut query = state.filter.query.clone();
    let field = ui.add(
        egui::TextEdit::singleline(&mut query)
            .hint_text("Search (owner/repo#12)")
            .desired_width(240.0),
    );
    if field.changed() {
        msgs.push(Msg::SetQuery(query));
    }

    // The four group toggles; clicking a lit one turns it off again.
    for group in GROUPS {
        let on = state.filter.group == Some(group);
        if ui.selectable_label(on, group.word()).clicked() {
            let turned = if on { None } else { Some(group) };
            msgs.push(Msg::SetGroup(turned));
        }
    }

    if state.items.is_empty() {
        ui.label("0 items");
        ui.label("No traces yet. Run `spiral ingest`.");
        return msgs;
    }

    // What the current filter's scope is. This panel paints the rows; the
    // repo and group filtering, the search and the newest-first order all
    // happened in `spiral_core::app`.
    let rows = visible(&state.items, &state.filter);
    ui.label(format!("{} items", rows.len()));
    if rows.is_empty() {
        ui.label("No items match.");
        return msgs;
    }

    ScrollArea::vertical().show(ui, |ui| {
        for view in rows {
            // The store drops folds that lost their identity already;
            // this is just paint-side care.
            let Some(item) = &view.item else { continue };
            let selected = state.selected.as_ref() == Some(item);
            let response = ui.selectable_label(selected, row_text(view, state));
            if response.clicked() {
                msgs.push(Msg::Select(item.clone()));
            }
        }
    });

    msgs
}

/// One central row's whole text (ADR-0001 A2): glyph, item reference,
/// state, run count, retry count and the relative age of the last
/// activity, counted against `state.now`.
fn row_text(view: &ItemView, state: &AppState) -> String {
    let item = view
        .item
        .as_ref()
        .map(|item| item.to_string())
        .unwrap_or_default();
    let runs = view.runs.len();
    format!(
        "{} {} · {} · {} {} · {} {} · {}",
        view.state.map(glyph).unwrap_or("·"),
        item,
        view.state
            .map_or_else(|| "unknown".into(), |s| format!("{s:?}")),
        runs,
        plural(runs, "run", "runs"),
        view.retries,
        plural(view.retries, "retry", "retries"),
        relative_time(view.last_ts.as_deref(), state.now),
    )
}

/// "1 run" but "2 runs"; a row's smallest words. The words are always
/// literals, so the choice returns a `&'static str` either way.
fn plural(count: usize, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 {
        one
    } else {
        many
    }
}
