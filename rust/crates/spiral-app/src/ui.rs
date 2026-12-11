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

use egui::{Align, CentralPanel, OpenUrl, Panel, ScrollArea, Ui};

use spiral_core::app::{
    block_body_view, block_header, criterion_line, fleet, github_url, glyph, group_header,
    omitted_lines_note, relative_time, row_line, run_heading, scorecard_line, verdict_line,
    visible, AppState, FleetRow, InspectorTab, ItemDetail, Msg, StateGroup,
};
use spiral_core::state::ItemView;
use spiral_core::transcript::Block;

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

/// The right inspector (ADR-0001 A3, issue #28 — and its two tabs from
/// [A4], issue #30): the tab row (`Msg::SetTab`), then whichever half is
/// active — the selected item's trace detail (header, verdicts,
/// scorecards, timeline, two ways out) or the latest run's transcript
/// ([`run_tab`]). Painting only: every word and every grouping comes
/// from `spiral_core::app`; which tab is open, what a click means and
/// what the transcript folds all live in the core.
fn inspector(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();

    ui.heading("Inspector");
    let Some(item) = &state.selected else {
        return msgs;
    };
    ui.label(format!("{item}"));
    ui.horizontal(|ui| {
        if ui.button("Close").clicked() {
            msgs.push(Msg::ClearSelection);
        }
        if ui
            .selectable_label(state.tab == InspectorTab::Detail, "Detail")
            .clicked()
        {
            msgs.push(Msg::SetTab(InspectorTab::Detail));
        }
        if ui
            .selectable_label(state.tab == InspectorTab::Run, "Run")
            .clicked()
        {
            msgs.push(Msg::SetTab(InspectorTab::Run));
        }
    });

    let Some(detail) = &state.detail else {
        ui.label("The detail arrives from the store.");
        return msgs;
    };

    if state.tab == InspectorTab::Run {
        run_tab(state, ui, &mut msgs);
        return msgs;
    }

    ui.add_space(6.0);
    header(detail, ui);
    ui.add_space(8.0);
    verdict(detail, ui);
    ui.add_space(8.0);
    scorecards(detail, ui);
    ui.add_space(8.0);
    timeline(state, detail, ui, &mut msgs);

    ui.add_space(8.0);
    if ui.button("Open on GitHub").clicked() {
        ui.ctx().open_url(OpenUrl::new_tab(github_url(item)));
    }

    msgs
}

/// The Run tab (ADR-0001 A4, issue #30): the latest run's transcript.
/// The heading names the run and the Follow toggle decides whether the
/// view stays pinned to the end; before a log is found the tab says
/// "No transcript for this run.", after, one block per step — each
/// block's header and its body in `block_body_view`'s words, long
/// bodies folded to six lines behind a "Show more". Scrolling up while
/// following pauses the follow (`Msg::ToggleFollow` resumes it).
fn run_tab(state: &AppState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    let run = &state.run;
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.heading(run_heading(run.run));
        // The Follow toggle: the checkbox mirrors the fold's state, so
        // a click only forwards what changed.
        let mut follow = run.follow;
        if ui.checkbox(&mut follow, "Follow").changed() && follow != run.follow {
            msgs.push(Msg::ToggleFollow);
        }
    });

    if !run.found {
        ui.label("No transcript for this run.");
        return;
    }
    if run.blocks.is_empty() {
        ui.label("The transcript arrives with the log's first lines.");
        return;
    }

    ScrollArea::vertical().show(ui, |ui| {
        for (index, block) in run.blocks.iter().enumerate() {
            run_block(state, run.run_block_id(index), block, ui, msgs);
        }
        // Following stays pinned at the end of the run (ADR-0001 A4);
        // an upward wheel scroll over the transcript pauses it. The pin
        // only engages once the transcript actually overflows the tab:
        // while it fits, every line is already visible and there is
        // nothing to scroll.
        if run.follow {
            if ui.ui_contains_pointer() && ui.input(|input| input.smooth_scroll_delta.y > 0.0) {
                msgs.push(Msg::ToggleFollow);
            }
            if ui.min_rect().height() > ui.max_rect().height() {
                ui.scroll_to_cursor(Some(Align::BOTTOM));
            }
        }
    });
}

/// One transcript block (ADR-0001 A4): the header `block_header` chose
/// (none for a `text` block — its body speaks), then the body and its
/// fold button as `block_body_view` decided, forwarding
/// `Msg::ToggleRunBlockExpanded`.
fn run_block(state: &AppState, id: u64, block: &Block, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    ui.add_space(2.0);
    if let Some(header) = block_header(block) {
        ui.strong(header);
    }
    let (body, fold) = block_body_view(&block.body, state.run.expanded.contains(&id));
    if !body.is_empty() {
        ui.monospace(&body);
    }
    if let Some((label, hidden)) = fold {
        ui.label(omitted_lines_note(hidden));
        if ui.button(label).clicked() {
            msgs.push(Msg::ToggleRunBlockExpanded(id));
        }
    }
}

/// The item's header line (ADR-0001 A3): the item's house glyph and
/// state, and its pull request number, straight from the detail's fold.
fn header(detail: &ItemDetail, ui: &mut Ui) {
    let view = &detail.view;
    let state_word = view
        .state
        .map(|state| format!("{} {state:?}", glyph(state)))
        .unwrap_or_else(|| "unknown".into());
    let pr = view
        .pr
        .map(|pr| format!("PR #{pr}"))
        .unwrap_or_else(|| "no PR".into());
    ui.horizontal(|ui| {
        ui.label(state_word);
        ui.label(pr);
    });
}

/// The verdict section (ADR-0001 A3): the latest verdict's passed/total
/// and one line per criterion with its ✓/✗ mark and the verifier's
/// evidence. A trace without a verdict says so.
fn verdict(detail: &ItemDetail, ui: &mut Ui) {
    ui.heading("Verdict");
    if detail.criteria_results.is_empty() {
        ui.label("No verdict yet.");
        return;
    }
    ui.label(verdict_line(&detail.criteria_results));
    for result in &detail.criteria_results {
        ui.label(criterion_line(result));
    }
}

/// The scorecard table (ADR-0001 A3, issue #17): one row per run, the
/// run number next to the line `spiral_core::app::scorecard_line`
/// decided. A runless trace says so.
fn scorecards(detail: &ItemDetail, ui: &mut Ui) {
    ui.heading("Scorecards");
    if detail.scorecards.is_empty() {
        ui.label("No scorecards yet.");
        return;
    }
    egui::Grid::new("scorecards").striped(true).show(ui, |ui| {
        for card in &detail.scorecards {
            ui.label(format!("Run {}", card.run));
            ui.label(scorecard_line(card));
            ui.end_row();
        }
    });
}

/// The timeline section (ADR-0001 A3): one strong header per run group —
/// `group_header` decided its words, the run and its outcome — then the
/// group's rows in `row_line`'s words, the failures carrying their mark.
/// Clicking a row folds open its `attrs` JSON, laid out by the core; a
/// second click folds it away.
fn timeline(state: &AppState, detail: &ItemDetail, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    ui.heading("Timeline");
    if detail.groups.is_empty() {
        ui.label("No timeline yet.");
        return;
    }
    ScrollArea::vertical().show(ui, |ui| {
        for group in &detail.groups {
            ui.strong(group_header(group, &detail.scorecards));
            for row in &group.rows {
                let response = ui.selectable_label(false, row_line(row));
                if response.clicked() {
                    msgs.push(Msg::ToggleRowExpanded(row.id.clone()));
                }
                if state.expanded.contains(&row.id) {
                    ui.monospace(&row.attrs_json);
                }
            }
        }
    });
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
