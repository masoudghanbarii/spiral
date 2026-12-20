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

use egui::{Align, Area, Button, CentralPanel, Id, OpenUrl, Order, Panel, ScrollArea, Ui};

use spiral_core::app::{
    block_body_view, block_header, commands, criterion_line, fleet, fleet_by_owner, format_rate,
    github_url, glyph, group_header, omitted_lines_note, palette_matches, relative_time, row_line,
    run_heading, scorecard_line, verdict_line, visible, AppState, FleetRow, GroupBy, InspectorTab,
    ItemDetail, Msg, OwnerFleetRow, Screen, StateGroup, TriggerDraft,
};
use spiral_core::experiment::ExperimentStatus;
use spiral_core::run_summary::SnapshotStatus;
use spiral_core::span::Stage;
use spiral_core::state::ItemView;
use spiral_core::transcript::Block;
use spiral_core::trigger_engine::TriggerAction;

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
    // First-run onboarding (design system D6, issue #50): while the flow
    // holds, its six screens paint the window alone — no top bar, no
    // fleet, no inspector, no palette. Its own screens own the keys
    // ([`crate::onboarding::paint`]).
    if state.onboarding.is_some() {
        return crate::onboarding::paint(state, ui);
    }

    let mut msgs = Vec::new();

    // Key handling is input forwarding, not painting: whichever `Ui` the
    // window hands over reads from the shared context input.
    msgs.extend(keyboard_msgs(state, ui));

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
        msgs.extend(match state.screen {
            Screen::WorkItems => work_items(state, ui),
            Screen::Factory => factory_screen(state, ui),
            Screen::Triggers => triggers_screen(state, ui),
        });
    });

    // The command palette sits over everything ([A5], issue #31), so it
    // paints last; it forwards its own messages.
    msgs.extend(palette_overlay(state, ui));

    msgs
}

/// The keys the palette claims while it is open ([A5], issue #31): the
/// arrows move the row cursor, Enter runs, Escape closes. Cmd+Enter
/// submits a staged comment (its editor owns those keys otherwise), and
/// Cmd+K opens the palette from anywhere — both stay live while an edit
/// field holds the caret. Without the palette (and outside those), the
/// keys belong to a focused text field; otherwise the arrows move the
/// selection and Escape clears it (ADR-0001 A2). Each press becomes one
/// message, and the fold in `spiral_core::app::update` owns what it does.
fn keyboard_msgs(state: &AppState, ui: &Ui) -> Vec<Msg> {
    let palette_open = state.palette.open;
    // Read once, before the input lock: a text edit holding the caret
    // silences the plain keys while the palette is closed (ADR-0001 A2).
    let text_edit_focused = ui.ctx().text_edit_focused();
    ui.ctx().input(|input| {
        // The two global combinations stay live everywhere ([A5], issue
        // #31): Cmd+K opens the palette from anywhere — even over a
        // focused search field — and Cmd+Enter submits a staged comment.
        let command_k = input.key_pressed(egui::Key::K) && input.modifiers.command;
        let command_enter = input.key_pressed(egui::Key::Enter) && input.modifiers.command;

        // While the operator types in a text field the keys belong to the
        // caret — unless the palette is open over it, or the key is one
        // of the two global combinations.
        if !palette_open && !command_k && !command_enter && text_edit_focused {
            return Vec::new();
        }

        let mut msgs = Vec::new();
        if command_k {
            msgs.push(Msg::OpenPalette);
        }
        if palette_open {
            // The palette owns these keys while it shows; the fold ignores
            // the arrows while a comment is staged.
            if input.key_pressed(egui::Key::ArrowDown) {
                msgs.push(Msg::PaletteMove(1));
            }
            if input.key_pressed(egui::Key::ArrowUp) {
                msgs.push(Msg::PaletteMove(-1));
            }
            if input.key_pressed(egui::Key::Enter) {
                msgs.push(Msg::PaletteRun);
            }
            if input.key_pressed(egui::Key::Escape) {
                msgs.push(Msg::ClosePalette);
            }
            // Submit the staged comment, exactly as the editor holds it.
            if command_enter {
                if let Some(draft) = state.palette.pending_text.clone() {
                    msgs.push(Msg::SubmitText(draft));
                }
            }
        } else {
            if input.key_pressed(egui::Key::ArrowDown) {
                msgs.push(Msg::SelectNext);
            }
            if input.key_pressed(egui::Key::ArrowUp) {
                msgs.push(Msg::SelectPrevious);
            }
            if input.key_pressed(egui::Key::Escape) {
                msgs.push(Msg::ClearSelection);
            }
        }
        msgs
    })
}

/// The top bar: the stream health and the time of the last ingest
/// (ADR-0001 A1), plus the last human action's toast while one is up
/// ([A5], issue #31) — ✓ or ✗ by how the action leaned, with the
/// outcome or error text exactly as the worker reported it.
fn top_bar(state: &AppState, ui: &mut Ui) {
    ui.horizontal(|ui| {
        ui.label(format!("Stream: {}", state.health.stream.word()));
        ui.label(format!(
            "Last ingest: {}",
            state.health.last_ingest_ts.as_deref().unwrap_or("none")
        ));
        if let Some(toast) = &state.toast {
            let mark = if toast.ok { "✓" } else { "✗" };
            ui.label(format!("{mark} {}", toast.text));
        }
    });
}

/// The command palette (ADR-0001 A5, issue #31): an overlay area with one
/// field — the query while the rows show, the staged comment's editor
/// once steer is staged — and the rows [`palette_matches`] offers, the
/// cursor row marked `▶`. Painting only: the matching, the ranking and
/// the running all live in the core. Typing forwards a
/// `Msg::PaletteQuery`, a row click is that row's PaletteMove+PaletteRun,
/// and the field takes focus when nothing else has it, so the operator
/// can type the moment the palette opens.
fn palette_overlay(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    if !state.palette.open {
        return Vec::new();
    }
    let mut msgs = Vec::new();
    Area::new(Id::unique("command_palette"))
        .order(Order::Foreground)
        .anchor(egui::Align2::LEFT_TOP, [24.0, 40.0])
        .show(ui.ctx(), |ui| {
            ui.heading("Command palette");

            // One field, two duties: the query, or the staged draft.
            let mut text = state
                .palette
                .pending_text
                .clone()
                .unwrap_or_else(|| state.palette.query.clone());
            let field = ui.add(
                egui::TextEdit::singleline(&mut text)
                    .hint_text(if state.palette.pending_text.is_some() {
                        "Write the comment to post…"
                    } else {
                        "Type a command…"
                    })
                    .desired_width(420.0),
            );
            if field.changed() {
                msgs.push(Msg::PaletteQuery(text));
            }
            // A fresh palette focus is nobody's: take it once, so typing
            // lands here straight after Cmd+K without a click.
            if ui.ctx().memory(|memory| memory.focused().is_none()) {
                field.request_focus();
            }

            if let Some(_draft) = &state.palette.pending_text {
                ui.label("⌘+Enter to comment · Esc to cancel");
            } else {
                let available = commands();
                let rows =
                    palette_matches(&available, &state.palette.query, state.selected.is_some());
                if rows.is_empty() {
                    ui.label("No command matches.");
                }
                for (row, command) in rows.iter().enumerate() {
                    let cursor = row == state.palette.cursor;
                    let label = if cursor {
                        format!("▶ {}", command.title)
                    } else {
                        command.title.to_string()
                    };
                    if ui.selectable_label(cursor, &label).clicked() {
                        msgs.push(Msg::PaletteMove(row as i32));
                        msgs.push(Msg::PaletteRun);
                    }
                }
                ui.label("↑↓ move · Enter run · Esc close");
            }
        });
    msgs
}

/// The left sidebar (ADR-0001 A2): the "All repos" row and one row per
/// repo, painted straight from [`fleet`]. Clicking a row forwards a
/// `Msg::SetRepo`; nothing here filters.
fn fleet_sidebar(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();

    ui.heading("Fleet");

    // The grouping switch (issue #360): status rows per repo, or owner
    // sections. The choice persists through `Settings::group_by` and is
    // validated on load; the fold lives in `spiral_core::app`.
    ui.horizontal(|ui| {
        for group in GroupBy::ALL {
            let on = state.settings.group_by == group;
            if ui.selectable_label(on, group.title()).clicked() && !on {
                // The persisted preference: the shell writes it through
                // `Effect::SaveSettings` when it folds this message.
                msgs.push(Msg::SetGroupBy(group));
            }
        }
    });
    ui.add_space(4.0);

    match state.settings.group_by {
        GroupBy::Status => {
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
        }
        GroupBy::Owner => {
            let rows = fleet_by_owner(&state.items);
            if ui
                .selectable_label(state.filter.owner.is_none(), "All owners")
                .clicked()
            {
                msgs.push(Msg::SetOwner(None));
            }
            for row in &rows {
                let current = state.filter.owner.as_deref() == Some(row.owner.as_str());
                if ui.selectable_label(current, owner_row_label(row)).clicked() {
                    msgs.push(Msg::SetOwner(Some(row.owner.clone())));
                }
            }
            if rows.is_empty() {
                ui.label("No owners loaded yet.");
            }
        }
    }

    // The screens ([A6], issue #39): the Factory and Triggers entries
    // sit at the bottom of the Fleet sidebar and switch the central
    // panel; the lit one names the panel that shows. Returning to the
    // work items is the palette's `show_work_items` command.
    ui.add_space(8.0);
    if ui
        .selectable_label(state.screen == Screen::Factory, "Factory")
        .clicked()
    {
        msgs.push(Msg::ShowScreen(Screen::Factory));
    }
    ui.add_space(2.0);
    if ui
        .selectable_label(state.screen == Screen::Triggers, "Triggers")
        .clicked()
    {
        msgs.push(Msg::ShowScreen(Screen::Triggers));
    }

    msgs
}

/// One owner sidebar row's text (issue #360): the owner's most urgent
/// group's glyph, the owner (the empty-string bucket reads "unnamed"),
/// its per-group counts and its total.
fn owner_row_label(row: &OwnerFleetRow) -> String {
    let glyph = if row.attention > 0 {
        StateGroup::Attention.glyph()
    } else if row.running > 0 {
        StateGroup::Running.glyph()
    } else if row.waiting > 0 {
        StateGroup::Waiting.glyph()
    } else {
        StateGroup::Done.glyph()
    };
    let name = if row.owner.is_empty() {
        "unnamed"
    } else {
        &row.owner
    };
    format!(
        "{glyph} {name} · {} running · {} waiting · {} attention · {} total",
        row.running, row.waiting, row.attention, row.total
    )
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
    manual_run_row(state, detail, ui, &mut msgs);
    ui.add_space(8.0);
    verdict(detail, ui);
    ui.add_space(8.0);
    scorecards(detail, ui);
    ui.add_space(8.0);
    timeline(state, detail, ui, &mut msgs);

    ui.add_space(8.0);
    if ui.button("Open on GitHub").clicked() {
        // The trace's external issue URL (issue #121) wins when the
        // fold carried one; otherwise the item ref's derived URL stands
        // in — absence degrades gracefully either way.
        let url: String = match &detail.view.issue_url {
            Some(url) => url.clone(),
            None => github_url(item),
        };
        ui.ctx().open_url(OpenUrl::new_tab(url));
    }

    msgs
}

/// The manual-run row (issue #141): the operator's force-start control,
/// in the inspector where the item's own trace shows. Everything it
/// paints comes from the same `force_start::status` read the JSON API
/// answers — the rules the backend reads (`state.triggers`) decide
/// visibility, the trace spans decide allowed and disabled — so button
/// and backend cannot disagree. Visible only while the trigger stands
/// and the item is in the invocation window (seen, queued or parked
/// live, plus the in-flight disabled moment); a press forwards
/// `Msg::ForceStart`, the fold's guard decides, and the brief
/// "Force-started ✓" pulse plus the toasts carry success and failure.
fn manual_run_row(state: &AppState, detail: &ItemDetail, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    let Some(item) = detail.view.item.clone() else {
        return;
    };
    let configured = state
        .triggers
        .as_ref()
        .map(|view| spiral_core::force_start::trigger_configured(&view.rules, &item))
        .unwrap_or(false);
    let status = spiral_core::force_start::status(&detail.spans, configured);
    if !status.visible {
        return;
    }
    // The press's brief pulse (issue #141): instant confirmation until
    // the reloaded trace shows the queued manual run; it also keeps the
    // button unpressable until the answer arrives, so a fast double
    // click cannot spend two requests.
    let pulse = state
        .force_start_sent
        .as_ref()
        .filter(|(sent, _)| *sent == item)
        .is_some();
    ui.add_space(6.0);
    let (label, enabled, note) = if pulse {
        (
            "Force-started ✓",
            false,
            "Queued — the intake picks this run up ahead of the line.",
        )
    } else if status.allowed {
        ("Force start", true, "")
    } else {
        (
            "Force start",
            false,
            spiral_core::force_start::reason_words(&status.reason),
        )
    };
    ui.horizontal(|ui| {
        ui.label("Manual run:");
        let response = ui.add_enabled(enabled, Button::new(label));
        if enabled && response.clicked() {
            msgs.push(Msg::ForceStart(item.clone()));
        }
    });
    if !note.is_empty() {
        ui.label(egui::RichText::new(note).weak());
    }
}

/// The pending gate's skeleton note (issue #117).
fn pending_note() -> &'static str {
    "The final summary is landing — the transcript stays withheld until the archived snapshot is consumed."
}

/// The stored summary of a finished run (issue #117): the trace's own
/// `run_finished` words for the shown run — already ingested, trace
/// truth, safe to name while the snapshot's transcript is still pending.
fn stored_run_finished(state: &AppState, run: Option<u64>) -> Option<String> {
    state.detail.as_ref().and_then(|d| {
        d.groups
            .iter()
            .find(|g| g.run == run)
            .and_then(|g| g.rows.iter().find(|r| r.kind == "run_finished"))
            .map(|r| r.summary.clone())
    })
}

/// The Run tab (ADR-0001 A4, issue #30): the latest run's transcript.
/// The heading names the run and the Follow toggle decides whether the
/// view stays pinned to the end; before a log is found the tab says
/// "No transcript for this run.", after, one block per step — each
/// block's header and its body in `block_body_view`'s words, long
/// bodies folded to six lines behind a "Show more". Scrolling up while
/// following pauses the follow (`Msg::ToggleFollow` resumes it).
/// Since issue #117 a finished run's transcript waits behind its
/// snapshot gate: the pending tab names the stored `run_finished`
/// words instead, and the unavailable tab says the snapshot never
/// landed.
fn run_tab(state: &AppState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    let run = &state.run;
    // The display label (issue #117): a custom automation's own name
    // leads the heading whenever the run's metadata named one.
    let label = state
        .detail
        .as_ref()
        .and_then(|d| d.groups.iter().find(|g| g.run == run.run))
        .and_then(|g| g.label.clone());
    let heading = match label {
        Some(name) => format!("{name} · {}", run_heading(run.run)),
        None => run_heading(run.run),
    };
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.heading(heading);
        // The Follow toggle: the checkbox mirrors the fold's state, so
        // a click only forwards what changed.
        let mut follow = run.follow;
        if ui.checkbox(&mut follow, "Follow").changed() && follow != run.follow {
            msgs.push(Msg::ToggleFollow);
        }
    });

    // The finished-run snapshot gate (issue #117): none of a pending
    // (or missing) snapshot's partial replay ever paints. The pending
    // tab still names what the store already knows — the run's stored
    // `run_finished` row, fold-computed, trace truth — as the fallback.
    match run.snapshot {
        Some(SnapshotStatus::Pending) => {
            ui.label(pending_note());
            if let Some(stored) = stored_run_finished(state, run.run) {
                ui.add_space(4.0);
                ui.label(stored);
            }
            return;
        }
        Some(SnapshotStatus::Unavailable) => {
            ui.label("No archived summary for this run — its snapshot never landed in the store.");
            return;
        }
        _ => {}
    }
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

    // The grouping (issue #360): with the owner grouping the rows arrive
    // under collapsible owner sections — the same order the sidebar's
    // owner rows use, first appearance, unnamed bucket last. The status
    // grouping (the default) paints the flat list it always did.
    let grouped_by_owner = state.settings.group_by == GroupBy::Owner;
    let owned_rows: Vec<ItemView> = rows.iter().map(|view| (*view).clone()).collect();
    let owner_rows: Vec<OwnerFleetRow> = if grouped_by_owner {
        fleet_by_owner(&owned_rows)
    } else {
        Vec::new()
    };
    ScrollArea::vertical().show(ui, |ui| {
        if grouped_by_owner {
            for row in &owner_rows {
                let open = !state.collapsed_owners.contains(&row.owner);
                let label = owner_row_label(row);
                let mut section_msgs: Vec<Msg> = Vec::new();
                let response =
                    egui::CollapsingHeader::new(label)
                        .default_open(open)
                        .show(ui, |ui| {
                            for view in &owned_rows {
                                if view.owner.as_deref().unwrap_or("") == row.owner.as_str() {
                                    paint_item_row(state, ui, view, &mut section_msgs);
                                }
                            }
                        });
                if response.header_response.clicked() {
                    section_msgs.push(Msg::ToggleOwnerSection(row.owner.clone()));
                }
                msgs.extend(section_msgs);
            }
        } else {
            for view in &rows {
                paint_item_row(state, ui, view, &mut msgs);
            }
        }
    });

    msgs
}

/// One central item row (ADR-0001 A2, issue #360): glyph, item
/// reference, state, run count, retry count and the relative age of the
/// last activity. Clicking forwards `Msg::Select`. The store drops folds
/// that lost their identity already; this is just paint-side care.
fn paint_item_row(state: &AppState, ui: &mut Ui, view: &ItemView, msgs: &mut Vec<Msg>) {
    let Some(item) = &view.item else { return };
    let selected = state.selected.as_ref() == Some(item);
    let response = ui.selectable_label(selected, row_text(view, state));
    if response.clicked() {
        msgs.push(Msg::Select(item.clone()));
    }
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

/// The central factory view (ADR-0001 A6, issue #39): the factory
/// version, the capability modes with their configured and effective
/// modes and shadow streaks, the budgets, the metrics of the last 30
/// items, the metrics per factory version, the improvement experiments
/// and the top failure signatures — every word straight from the core's
/// [`spiral_core::app::FactoryView`]; nothing here counts. When the
/// factory files could not be read or parsed, the screen shows the
/// validation errors instead. Painting only.
fn factory_screen(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    ui.heading("Factory view");

    if let Some(errors) = &state.factory_errors {
        ui.label("The factory files failed to load:");
        ui.label(errors);
        return Vec::new();
    }
    let Some(view) = &state.factory else {
        ui.label("No factory view yet.");
        return Vec::new();
    };

    ScrollArea::vertical().show(ui, |ui| {
        // The factory version: the one the fleet last acted under.
        ui.add_space(4.0);
        ui.heading("Factory version");
        ui.label(format!("Version: {}", view.version));

        // One row per capability, in `[modes]` order: configured and
        // effective, with the streak the promotion counts.
        ui.add_space(8.0);
        ui.heading("Capability modes");
        egui::Grid::new("factory_modes")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("capability");
                ui.strong("configured");
                ui.strong("effective");
                ui.strong("shadow streak");
                ui.end_row();
                for row in &view.modes {
                    ui.label(row.capability);
                    ui.label(row.configured.to_string());
                    ui.label(row.effective.to_string());
                    ui.label(row.shadow_streak.to_string());
                    ui.end_row();
                }
            });

        // The budgets as `factory.toml` configured them.
        ui.add_space(8.0);
        ui.heading("Budgets");
        ui.label(format!(
            "retries per item: {}",
            view.budgets.retries_per_item
        ));
        ui.label(format!("run minutes: {}", view.budgets.run_minutes));
        ui.label(format!("runs per hour: {}", view.budgets.runs_per_hour));

        // The fleet metrics over the last 30 items' scorecards, rates
        // in `format_rate`'s words (n/a without a rate).
        ui.add_space(8.0);
        ui.heading("Metrics (last 30 items)");
        let metrics = &view.metrics;
        ui.label(format!(
            "{} {} · {} {} · {} {}",
            metrics.runs,
            plural(metrics.runs, "run", "runs"),
            metrics.items,
            plural(metrics.items, "item", "items"),
            metrics.items_shipped,
            plural(metrics.items_shipped, "shipped", "shipped")
        ));
        ui.label(format!(
            "first-pass CI: {}",
            format_rate(metrics.first_pass_ci_rate)
        ));
        ui.label(format!(
            "verifier pass: {}",
            format_rate(metrics.verifier_pass_rate)
        ));
        ui.label(format!("parked: {}", format_rate(metrics.park_rate)));
        ui.label(format!("failed: {}", format_rate(metrics.fail_rate)));
        ui.label(format!(
            "escaped defects: {}",
            format_rate(metrics.escaped_defect_rate)
        ));
        ui.label(format!(
            "runs per shipped item: {}",
            format_rate(metrics.runs_per_shipped_item)
        ));
        ui.label(format!(
            "median duration: {}",
            duration(metrics.median_duration_s)
        ));

        // The metrics per factory version, one row per version.
        ui.add_space(8.0);
        ui.heading("Metrics by factory version");
        if view.by_factory.is_empty() {
            ui.label("No finished runs yet.");
        } else {
            egui::Grid::new("metrics_by_factory")
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("version");
                    ui.strong("runs");
                    ui.strong("shipped");
                    ui.strong("first-pass CI");
                    ui.strong("failed");
                    ui.end_row();
                    for (version, metrics) in &view.by_factory {
                        ui.label(version);
                        ui.label(metrics.runs.to_string());
                        ui.label(metrics.items_shipped.to_string());
                        ui.label(format_rate(metrics.first_pass_ci_rate));
                        ui.label(format_rate(metrics.fail_rate));
                        ui.end_row();
                    }
                });
        }

        // The improvement experiments (issue #38) and their verdicts.
        ui.add_space(8.0);
        ui.heading("Experiments");
        if view.experiments.is_empty() {
            ui.label("No experiments yet.");
        }
        for experiment in &view.experiments {
            ui.label(format!(
                "{} — issue {} — {} — started {}",
                experiment.id,
                experiment.issue,
                status_word(experiment.status),
                experiment.started_ts
            ));
        }

        // The most common failure signatures with their counts.
        ui.add_space(8.0);
        ui.heading("Top failure signatures");
        if view.signatures.is_empty() {
            ui.label("No failure signatures yet.");
        }
        for signature in &view.signatures {
            ui.label(format!(
                "{} — ×{} — {} {}",
                signature.signature,
                signature.count,
                signature.items.len(),
                plural(signature.items.len(), "item", "items")
            ));
        }
    });

    Vec::new()
}

/// The central trigger-rules view (issue #131): the rules table with a
/// delete button per row, the current merge-handoff pointers, the
/// artifact's counts, and the create form (id, event, repo, item,
/// label, target stage, action) whose submit forwards as
/// `Msg::SubmitTriggerDraft` — the fold validates, this only paints.
/// When the rules could not be read, the screen says so; when the
/// artifact is absent it shows the setup hint (`spiral triggers up`).
/// Painting only.
fn triggers_screen(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    ui.heading("Trigger rules");
    let mut msgs = Vec::new();

    let Some(view) = &state.triggers else {
        ui.label("No trigger rules yet.");
        return msgs;
    };
    if !view.present {
        ui.label("The store holds no trigger artifact yet. Run `spiral triggers up` to create it.");
        return msgs;
    }

    ScrollArea::vertical().show(ui, |ui| {
        // The rules table, one row per rule, with its delete button.
        ui.add_space(4.0);
        ui.heading(format!("Rules ({})", view.rules.len()));
        egui::Grid::new("trigger_rules")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("id");
                ui.strong("event");
                ui.strong("repo");
                ui.strong("item");
                ui.strong("label");
                ui.strong("stage");
                ui.strong("action");
                ui.strong("enabled");
                ui.strong("");
                ui.end_row();
                for rule in &view.rules {
                    ui.label(&rule.id);
                    ui.label(rule.event.as_str());
                    ui.label(rule.repo.clone().unwrap_or_default());
                    ui.label(rule.item.clone().unwrap_or_default());
                    ui.label(rule.label.clone().unwrap_or_default());
                    ui.label(
                        rule.target_stage
                            .map(|stage| stage_name(&stage))
                            .unwrap_or_default(),
                    );
                    ui.label(rule_action_name(&rule.action));
                    ui.label(if rule.enabled { "on" } else { "off" });
                    if ui.small_button("delete").clicked() {
                        msgs.push(Msg::DeleteTrigger(rule.id.clone()));
                    }
                    ui.end_row();
                }
            });
        if view.rules.is_empty() {
            ui.label("No rules configured — the default pre-trigger behaviour.");
        }

        // The create form: every field paints the fold's draft.
        ui.add_space(8.0);
        ui.heading("New trigger");
        ui.label("Fires when an ingested fact matches; a pull-request event ships with its PR scope filter automatically.");
        egui::Grid::new("trigger_draft").show(ui, |ui| {
            let mut draft = state.trigger_draft.clone();
            let mut changed = false;
            for (label, key, hint) in [
                ("id", "id", "on-merge"),
                ("event", "event", "pr_merged"),
                ("repo scope", "repo", "owner/name, empty = any"),
                ("item scope", "item", "owner/repo#issue, empty = any"),
                ("label scope", "label", "empty = any"),
                ("target stage", "target_stage", "for move_stage only"),
                ("action", "action", "move_stage or record_only"),
            ] {
                ui.label(label);
                let field = mutable_field(&mut draft, key);
                if ui
                    .add(egui::TextEdit::singleline(field).hint_text(hint))
                    .changed()
                {
                    changed = true;
                }
                ui.end_row();
            }
            if changed {
                msgs.push(Msg::SetTriggerDraft(draft));
            }
        });
        if ui.button("Create trigger").clicked() {
            msgs.push(Msg::SubmitTriggerDraft);
        }

        // The current handoff pointers, one row per work item.
        ui.add_space(8.0);
        ui.heading("Merge handoffs");
        if view.handoffs.is_empty() {
            ui.label("No merges recorded yet.");
        }
        egui::Grid::new("trigger_handoffs")
            .striped(true)
            .show(ui, |ui| {
                for pointer in &view.handoffs {
                    ui.label(&pointer.item);
                    ui.label(format!("PR #{}", pointer.pr));
                    ui.label(&pointer.ts);
                    ui.end_row();
                }
            });

        // The artifact's counts, one line, each count with its word.
        ui.add_space(8.0);
        ui.heading("Artifact counts");
        let counted = [
            (view.counts.rules, "rule", "rules"),
            (view.counts.handoffs, "handoff", "handoffs"),
            (view.counts.stages, "stage", "stages"),
            (view.counts.transitions, "transition", "transitions"),
            (view.counts.dispatches, "dispatch", "dispatches"),
        ];
        ui.label(
            counted
                .iter()
                .map(|(count, one, many)| {
                    format!("{} {}", count, plural(*count, one, many))
                })
                .collect::<Vec<_>>()
                .join(" · "),
        );
    });

    msgs
}

/// One draft field as its editable text — the key names the field.
fn mutable_field<'a>(draft: &'a mut TriggerDraft, key: &str) -> &'a mut String {
    match key {
        "repo" => &mut draft.repo,
        "item" => &mut draft.item,
        "label" => &mut draft.label,
        "target_stage" => &mut draft.target_stage,
        "action" => &mut draft.action,
        "event" => &mut draft.event,
        _ => &mut draft.id,
    }
}

/// One stage's name, how the pipeline's vocabulary names it (issue #131).
fn stage_name(stage: &Stage) -> String {
    match stage {
        Stage::Intake => "intake",
        Stage::Plan => "plan",
        Stage::Improve => "improve",
        Stage::Build => "build",
        Stage::Verify => "verify",
        Stage::Release => "release",
        Stage::Deploy => "deploy",
        Stage::Merge => "merge",
        Stage::Run => "run",
    }
    .to_string()
}

/// One rule action's name, how the create form writes it (issue #131).
fn rule_action_name(action: &TriggerAction) -> String {
    match action {
        TriggerAction::MoveStage => "move_stage",
        TriggerAction::RecordOnly => "record_only",
    }
    .to_string()
}

/// One duration as the metrics paint it ([A6], issue #39): seconds with
/// one decimal, `n/a` while there is none.
fn duration(seconds: Option<f64>) -> String {
    match seconds {
        Some(seconds) => format!("{seconds:.1}s"),
        None => "n/a".to_string(),
    }
}

/// One experiment status's word ([A6], issue #39).
fn status_word(status: ExperimentStatus) -> &'static str {
    match status {
        ExperimentStatus::Trial => "on trial",
        ExperimentStatus::Kept => "kept",
        ExperimentStatus::Reverted => "reverted",
    }
}
