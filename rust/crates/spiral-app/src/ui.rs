//! spiral-app::ui - the three app regions (ADR-0001 A1): the top bar, the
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
    block_body_view, block_header, commands, criterion_line, display_label, fleet, fleet_by_owner,
    format_rate, github_url, glyph, group_header, omitted_lines_note, palette_matches,
    relative_time, row_line, run_heading, scorecard_line, verdict_line, visible, AppState,
    DiffFile, FleetRow, GroupBy, InspectorTab, ItemDetail, MergeGateOutcome, MergeGateRuleView,
    Msg, OwnerFleetRow, PendingKind, Screen, StateGroup, TriggerDraft,
};
use spiral_core::experiment::ExperimentStatus;
use spiral_core::grouping::{fleet_tree_active, group_tree, GroupNode};
use spiral_core::run_control::ControlAction;
use spiral_core::run_summary::SnapshotStatus;
use spiral_core::sidebar_scope::{resolve_sidebar_scope, ResolvedScope, ScopeKey};
use spiral_core::span::{ItemRef, Stage};
use spiral_core::state::{ItemState, ItemView};
use spiral_core::transcript::Block;
use spiral_core::trigger_engine::TriggerAction;
use spiral_core::turn_activity::Activity;

use crate::theme::tokens;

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
    // holds, its six screens paint the window alone - no top bar, no
    // fleet, no inspector, no palette. Its own screens own the keys
    // ([`crate::onboarding::paint`]).
    if state.onboarding.is_some() {
        return crate::onboarding::paint(state, ui);
    }

    let mut msgs = Vec::new();

    // Key handling is input forwarding, not painting: whichever `Ui` the
    // window hands over reads from the shared context input.
    msgs.extend(keyboard_msgs(state, ui));

    Panel::top("top_bar").show(ui, |ui| {
        msgs.extend(top_bar(state, ui));
    });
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
            Screen::Memory => memory_screen(state, ui),
            Screen::MergeGate => merge_gate_screen(state, ui),
            Screen::Dora => dora_screen(state, ui),
            Screen::Integrations => integrations_screen(state, ui),
            Screen::Pipelines => pipelines_screen(state, ui),
            Screen::Automations => automations_screen(state, ui),
        });
    });

    // The command palette sits over everything ([A5], issue #31), so it
    // paints last; it forwards its own messages. The agent sheet (issue
    // #1709) sits over the palette - it is the more specific surface.
    msgs.extend(palette_overlay(state, ui));
    msgs.extend(agent_sheet_overlay(state, ui));
    msgs.extend(worktree_removal_overlay(state, ui));

    msgs
}

/// The guarded worktree-removal confirmation dialog (issue #3546). Sits
/// over every other surface because it is the most specific, destructive
/// decision on screen. Paint only: renders the core's
/// `WorktreeRemovalDialog` state — including every affected path and its
/// change nature from `WorktreeConfirmation::lines()` and the unknown
/// warning — and returns the operator's messages without deciding
/// anything here.
fn worktree_removal_overlay(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    use spiral_core::worktree_guard::WorktreeRemovalDialog;

    let mut msgs = Vec::new();
    match &state.worktree_removal {
        WorktreeRemovalDialog::Closed => return msgs,
        WorktreeRemovalDialog::Inspecting { path } => {
            let mut open = true;
            egui::Window::new("Checking worktree")
                .open(&mut open)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .resizable(false)
                .collapsible(false)
                .show(ui.ctx(), |ui| {
                    ui.label(format!(
                        "Checking {} for uncommitted, staged, untracked and submodule changes…",
                        path.display()
                    ));
                    if ui.button("Cancel").clicked() {
                        msgs.push(Msg::CancelWorktreeRemoval);
                    }
                });
            if !open {
                msgs.push(Msg::CancelWorktreeRemoval);
            }
        }
        WorktreeRemovalDialog::Confirm(conf) => {
            let mut open = true;
            egui::Window::new(conf.title.as_str())
                .open(&mut open)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .resizable(true)
                .collapsible(false)
                .default_width(560.0)
                .show(ui.ctx(), |ui| {
                    ui.label(conf.warning.as_str());
                    if !conf.changes.is_empty() {
                        ui.add_space(6.0);
                        ui.strong(format!("What will be lost ({} paths):", conf.changes.len()));
                        ScrollArea::vertical()
                            .id_salt("worktree_removal_loss_paths")
                            .max_height(280.0)
                            .show(ui, |ui| {
                                for line in conf.lines() {
                                    ui.label(line);
                                }
                            });
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Confirm removal").clicked() {
                            msgs.push(Msg::ConfirmWorktreeRemoval);
                        }
                        if ui.button("Cancel").clicked() {
                            msgs.push(Msg::CancelWorktreeRemoval);
                        }
                    });
                });
            if !open {
                msgs.push(Msg::CancelWorktreeRemoval);
            }
        }
        WorktreeRemovalDialog::Failed { path, message } => {
            let mut open = true;
            egui::Window::new("Worktree removal failed")
                .open(&mut open)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .resizable(true)
                .collapsible(false)
                .show(ui.ctx(), |ui| {
                    ui.label(format!("Could not remove {}: {message}", path.display()));
                    if ui.button("Close").clicked() {
                        msgs.push(Msg::CancelWorktreeRemoval);
                    }
                });
            if !open {
                msgs.push(Msg::CancelWorktreeRemoval);
            }
        }
    }
    msgs
}

/// The keys the app answers to (issue #1707): one egui key press is
/// resolved against the declarative registry in
/// [`crate::keybindings`] - the palette owns its keys while it shows,
/// the agent sheet owns Escape while it shows (issue #1709), the arrows
/// move the selection and Escape clears it (ADR-0001 A2), and the
/// global combos (⌘K, ⌘Enter, the MRU tab walks) ride the window scope.
/// Each press becomes the messages the registry's resolution produced;
/// the fold in `spiral_core::app::update` owns what they do.
fn keyboard_msgs(state: &AppState, ui: &Ui) -> Vec<Msg> {
    // Read once, before the input lock: a text edit holding the caret
    // silences the plain keys while the palette is closed (ADR-0001 A2).
    let text_edit_focused = ui.ctx().text_edit_focused();
    let macos = cfg!(target_os = "macos");
    ui.ctx().input(|input| {
        let mut msgs = Vec::new();
        // The registry resolves every key the app answers to; a press
        // nothing claims (or one a focused text edit owns) produces no
        // message, and egui's own handling keeps it. The per-event
        // modifiers are the state at the press, not the frame's - a
        // ⌘⇧T resolved with the frame's flags would miss the shift.
        for event in &input.events {
            if let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = event
            {
                msgs.extend(crate::keybindings::resolve_press(
                    state,
                    *key,
                    modifiers,
                    text_edit_focused,
                    macos,
                ));
            }
        }
        msgs
    })
}

/// The top bar: the stream health and the time of the last ingest
/// (ADR-0001 A1), the live active-agent count (issue #1709), and the
/// last human action's toast while one is up ([A5], issue #31) - ✓ or
/// ✗ by how the action leaned, with the outcome or error text exactly as
/// the worker reported it.
///
/// The count indicator is the always-visible one (pitfall 3): it paints
/// unconditionally - `-` until the first snapshot lands, never hidden -
/// and clicking it opens the agent sheet. The number is the sheet's
/// count's source: both read `state.running`, one snapshot, so they can
/// never disagree (pitfall 1).
fn top_bar(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();
    ui.horizontal(|ui| {
        ui.label(format!("Stream: {}", state.health.stream.word()));
        ui.label(format!(
            "Last ingest: {}",
            state.health.last_ingest_ts.as_deref().unwrap_or("none")
        ));
        // The live active-agent count (issue #1709): always visible,
        // never zero-suppressed - a quiet fleet is a count of zero, not
        // a missing indicator. `-` only while the first fold is in
        // flight, so the operator always sees the slot.
        let count_word = match &state.running {
            Some(snapshot) => format!("{} running", snapshot.count()),
            None => "… running".to_string(),
        };
        let response = ui.button(&count_word);
        if response.clicked() {
            msgs.push(Msg::OpenAgentSheet);
        }
        if let Some(toast) = &state.toast {
            let mark = if toast.ok { "✓" } else { "✗" };
            ui.label(format!("{mark} {}", toast.text));
        }
        // The notifications opt-in (issue #298): the checkbox mirrors
        // the fold's setting, a click forwards the fold message - the
        // Follow toggle's idiom - and the fold owns the persistence
        // and the write-through.
        let mut enabled = state.settings.notifications_enabled;
        if ui.checkbox(&mut enabled, "Notifications").changed()
            && enabled != state.settings.notifications_enabled
        {
            msgs.push(Msg::ToggleNotifications);
        }
    });
    msgs
}

/// The agent sheet (issue #1709): the overlay the top bar's count button
/// opens, listing the running agents - one row per agent: id, phase,
/// run, elapsed. Its lifecycle is the two-phase open (pitfall 2): the
/// first frame paints the loading placeholder immediately and the
/// population arrives async, so opening never blocks on the fold; the
/// sheet's list and the count button's number are the same snapshot
/// (pitfall 1) because both read [`AppState::running`]. Escape closes;
/// a late answer to a closed sheet is dropped by the fold (pitfall 4).
/// Painting only: every state transition is a message for
/// `spiral_core::app::update`.
fn agent_sheet_overlay(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    use spiral_core::app::AgentSheetState;
    let mut msgs = Vec::new();
    let sheet = &state.agent_sheet;
    if matches!(sheet, AgentSheetState::Closed) {
        return msgs;
    }

    // egui writes the window's open state into `open`: the title-bar ✕
    // flips it to false, and a closed window closes the sheet (pitfall 4's
    // close side - the late `Msg::RunningLoaded` after this is dropped
    // by the fold).
    let mut open = true;
    egui::Window::new("Agents")
        .open(&mut open)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .resizable(true)
        .collapsible(false)
        .fixed_size(egui::vec2(480.0, 360.0))
        .show(ui.ctx(), |ui| {
            // The header: the count, and the close affordance. The count
            // here and the top bar's come from the same snapshot
            // (pitfall 1).
            ui.horizontal(|ui| {
                ui.heading("Agents");
                match sheet {
                    AgentSheetState::Loaded(snapshot) => {
                        ui.label(format!("{} running", snapshot.count()));
                    }
                    _ => {
                        ui.label("loading…");
                    }
                }
                if ui.button("✕").clicked() {
                    msgs.push(Msg::CloseAgentSheet);
                }
            });
            ui.separator();
            match sheet {
                // The loading frame (pitfall 2): painted immediately,
                // no fold work this frame - the list arrives with the
                // answer.
                AgentSheetState::Loading => {
                    ui.label("Loading the running agents…");
                }
                AgentSheetState::Loaded(snapshot) => {
                    if snapshot.agents.is_empty() {
                        ui.label("No agents are running.");
                    } else {
                        ScrollArea::vertical()
                            .id_salt("agents_sheet_rows")
                            .show(ui, |ui| {
                                for agent in &snapshot.agents {
                                    ui.group(|ui| {
                                        ui.strong(&agent.agent_id);
                                        let mut line =
                                            format!("{} · run {}", agent.phase, agent.run_id);
                                        if let Some(started) = &agent.started_at {
                                            line.push_str(&format!(" · since {}", started));
                                        }
                                        if let Some(elapsed) = agent.elapsed_s {
                                            line.push_str(&format!(" · {:.0}s elapsed", elapsed));
                                        }
                                        ui.label(line);
                                    });
                                }
                            });
                    }
                    if snapshot.stream_health != "ok" {
                        // The warning token, not a hand-set color: the
                        // screens never paint outside the design system
                        // (theme_tests pins that).
                        ui.separator();
                        ui.colored_label(
                            crate::theme::tokens::WARNING,
                            format!(
                                "Stream health: {} - the view may be stale",
                                snapshot.stream_health
                            ),
                        );
                    }
                }
                AgentSheetState::Closed => {}
            }
        });
    if !open {
        msgs.push(Msg::CloseAgentSheet);
    }
    msgs
}

/// The command palette (ADR-0001 A5, issue #31): an overlay area with one
/// field - the query while the rows show, the staged comment's editor
/// once steer is staged - and the rows [`palette_matches`] offers, the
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
                    .hint_text(match state.palette.pending_kind {
                        PendingKind::SetAlias if state.palette.pending_text.is_some() => {
                            "Write the alias…"
                        }
                        PendingKind::Comment if state.palette.pending_text.is_some() => {
                            "Write the comment to post…"
                        }
                        _ => "Type a command…",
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
                match state.palette.pending_kind {
                    PendingKind::SetAlias => {
                        ui.label("⌘+Enter to alias · Esc to cancel");
                    }
                    PendingKind::Comment => {
                        ui.label("⌘+Enter to comment · Esc to cancel");
                    }
                    PendingKind::None => {}
                }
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

    // The sidebar's filter field (issue #302): it sits at the top of
    // the sidebar, above everything it narrows - the repo rows and, on
    // large fleets, the group tree. It is the field the central panel
    // used to paint, moved (not copied): the window keeps exactly one
    // text field, and it belongs to the thing it filters. Only the
    // work-items screen paints it, as before.
    if state.screen == Screen::WorkItems {
        // The search field: every keystroke is forwarded as a message and
        // comes back folded into `state.filter.query` for the next frame.
        // The field announces itself with "Search" (issue #1563).
        let mut query = state.filter.query.clone();
        let field = ui.add(
            egui::TextEdit::singleline(&mut query)
                .hint_text("Search (owner/repo#12)")
                .desired_width(240.0),
        );
        if field.changed() {
            msgs.push(Msg::SetQuery(query));
        }
    }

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
            let rows = fleet(&state.items, &state.known_repos);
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

    // The live runs (issue #1516): the section the answered daemon
    // reading drives. A pending, unanswered read renders NOTHING here -
    // "no exclusions yet" is no render trigger - and once the read has
    // answered, only the pairings it confirms paint: the fold-only
    // Building rows of the shared store are never asserted as this
    // session's activity.
    if state.desk.daemon.is_some() {
        ui.add_space(6.0);
        ui.strong("Live runs");
        for run in spiral_core::live_runs::rows(state) {
            let glyph = run.state.map(glyph).unwrap_or("·");
            let state_label = run
                .state
                .map(|state| state.as_name().replace('_', " "))
                .unwrap_or_else(|| "-".into());
            let open = state.selected.as_ref() == Some(&run.item) && state.tab == InspectorTab::Run;
            let text = format!(
                "{glyph} {} · {state_label} · {} · {} · {}",
                run.item,
                run.health.word(),
                run.elapsed.as_deref().unwrap_or("-"),
                run.agent.as_deref().unwrap_or("-"),
            );
            if ui.selectable_label(open, text).clicked() {
                msgs.push(Msg::OpenLiveRun {
                    item: run.item,
                    window: crate::shell::MAIN_WINDOW.to_string(),
                    live: [crate::shell::MAIN_WINDOW.to_string()]
                        .into_iter()
                        .collect(),
                });
            }
        }
    }

    // The scope (issue #1853): the sidebar's scope/filter resolution
    // layer lives in `spiral_core::sidebar_scope` - the choices below
    // fold into `Msg::SetScope*` / `Msg::ClearScopeKey`, and the
    // work-items view the scope resolves is
    // `sidebar_scope::resolve_sidebar_scope(&state.scope, ..)`, called
    // from the work-items panel. The scope is unset until a key is set
    // (the null the resolver skips all work for); a key is removed on
    // clear, never rewritten to an empty string.
    if state.screen == Screen::WorkItems {
        paint_scope_controls(state, ui, &mut msgs);
    }

    // The group tree (issue #302): past the threshold it is the
    // sidebar's default presentation on the work-items screen - work
    // items nested `container → workspace → item`, each group node
    // independently collapsible, the collapse set the persisted
    // semantic keys of `Settings::tree_collapsed`. Below the threshold
    // the sidebar keeps today's shape, so every small-fleet paint (and
    // test that reads it) is unchanged.
    if state.screen == Screen::WorkItems && fleet_tree_active(state.items.len()) {
        // The filter applies before the build (the fold of
        // [`Msg::SetQuery`] and [`Msg::SetRepo`] feeds this read), so
        // groups with no visible children never render.
        let tree = group_tree(&state.items, &state.filter, &state.settings.tree_collapsed);
        ui.add_space(6.0);
        if tree.is_empty() {
            ui.label("No items match.");
        } else {
            ScrollArea::vertical().show(ui, |ui| {
                for node in &tree {
                    paint_group_node(state, node, 0, ui, &mut msgs);
                }
            });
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
    ui.add_space(2.0);
    if ui
        .selectable_label(state.screen == Screen::MergeGate, "Merge gate")
        .clicked()
    {
        msgs.push(Msg::ShowScreen(Screen::MergeGate));
    }
    // The DORA metrics entry (issue #239): the delivery metrics panel,
    // beside the merge gate's.
    ui.add_space(2.0);
    if ui
        .selectable_label(state.screen == Screen::Dora, "DORA")
        .clicked()
    {
        msgs.push(Msg::ShowScreen(Screen::Dora));
    }
    // The integrations entry (issue #209): the observability catalog
    // and the fan-out's delivery health.
    ui.add_space(2.0);
    if ui
        .selectable_label(state.screen == Screen::Integrations, "Integrations")
        .clicked()
    {
        msgs.push(Msg::ShowScreen(Screen::Integrations));
    }
    // The pipelines entry (issue #206): the iterative definitions and
    // their live loop folds.
    ui.add_space(2.0);
    if ui
        .selectable_label(state.screen == Screen::Pipelines, "Pipelines")
        .clicked()
    {
        msgs.push(Msg::ShowScreen(Screen::Pipelines));
    }
    // The automations entry (issue #1650): the factory's declared
    // automations with their live state, the editor's YAML form.
    ui.add_space(2.0);
    if ui
        .selectable_label(state.screen == Screen::Automations, "Automations")
        .clicked()
    {
        msgs.push(Msg::ShowScreen(Screen::Automations));
    }

    msgs
}

/// The sidebar's scope controls (issue #1853): the lifecycle-state pick
/// and the pinned-first toggle, the two scope keys the repo row does not
/// already carry. The repo key is set through the sidebar's repo rows
/// (which also drive the filter's repo choice); the state and pinned
/// keys live only here. Every control folds into
/// [`Msg::SetScopeState`] / [`Msg::SetScopePinnedFirst`]; the "Clear
/// scope" row removes the keys through [`Msg::ClearScopeKey`], so a
/// cleared key is *removed* - never rewritten to an empty-string
/// sentinel - and clearing a never-set key leaves the view
/// unrestricted.
///
/// The scope's resolution is not here: the work-items panel calls
/// [`resolve_sidebar_scope`] on the same [`AppState::scope`], and an
/// unset scope resolves to the null - the plain, unfiltered,
/// un-ordered list - without any archived exclusion or pinned ordering
/// running (the skip-work-when-empty contract, in spiral-core).
fn paint_scope_controls(state: &AppState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    ui.add_space(4.0);
    ui.strong("Scope");

    // The lifecycle-state pick: one selectable row per state, the lit
    // one the scope holds. Clicking a lit row turns it off (the key is
    // removed); clicking another picks it.
    ui.horizontal_wrapped(|ui| {
        for &item_state in &SCOPE_STATES {
            let on = state.scope.state == Some(item_state);
            if ui
                .selectable_label(on, scope_state_label(item_state))
                .clicked()
            {
                let turned = if on { None } else { Some(item_state) };
                msgs.push(Msg::SetScopeState(turned));
            }
        }
    });

    // The pinned-first toggle (issue #1853): pinned items lead the
    // work-items view while the key is on.
    if ui
        .selectable_label(state.scope.pinned_first, "📌 pinned first")
        .clicked()
    {
        msgs.push(Msg::SetScopePinnedFirst(!state.scope.pinned_first));
    }

    // The clear row: removes the scope keys that are set. A key that
    // was never set is untouched (regression C: the view stays
    // unrestricted); the row itself only paints while the scope is
    // active, so a never-set scope never offers a clear.
    if state.scope.any_set() && ui.small_button("Clear scope").clicked() {
        for key in [ScopeKey::Repo, ScopeKey::State, ScopeKey::PinnedFirst] {
            msgs.push(Msg::ClearScopeKey(key));
        }
    }
}

/// The lifecycle states the sidebar's scope pick offers: the ones the
/// sidebar's rows speak of - the running/waiting/attention/done groups'
/// members plus the archived state the scope's archived exclusion
/// contrasts against. The state key filters on the exact
/// [`ItemState`], so each of these is a distinct choice.
const SCOPE_STATES: [ItemState; 6] = [
    ItemState::Building,
    ItemState::Verifying,
    ItemState::Queued,
    ItemState::Failed,
    ItemState::Parked,
    ItemState::Merged,
];

/// One state pick's label: the state's word, the same vocabulary the
/// glyph groups use.
fn scope_state_label(state: ItemState) -> &'static str {
    match state {
        ItemState::Building => "building",
        ItemState::Verifying => "verifying",
        ItemState::Queued => "queued",
        ItemState::Failed => "failed",
        ItemState::Parked => "parked",
        ItemState::Merged => "merged",
        _ => "other",
    }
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

/// One node of the sidebar's group tree (issue #302), painted depth
/// steps in: a group header shows the disclosure marker, the name and
/// the item count and toggles `Msg::ToggleTreeGroup(key)`; a leaf
/// shows the item's state glyph next to its reference and selects
/// through `Msg::Select`. A group's collapse is read, not painted:
/// collapsed nodes hide their children until the header toggles them
/// back, and children keep their own state because each node's flag
/// lives under its own key ([`GroupNode::key`], persisted verbatim).
fn paint_group_node(
    state: &AppState,
    node: &GroupNode,
    depth: usize,
    ui: &mut Ui,
    msgs: &mut Vec<Msg>,
) {
    ui.horizontal(|ui| {
        ui.add_space(depth as f32 * 14.0);
        match &node.item {
            None => {
                let marker = if node.collapsed { "▸" } else { "▾" };
                if ui
                    .selectable_label(false, format!("{} {} · {}", marker, node.label, node.count))
                    .clicked()
                {
                    msgs.push(Msg::ToggleTreeGroup(node.key.clone()));
                }
            }
            Some(item) => {
                let selected = state.selected.as_ref() == Some(item);
                let text = format!("{} {}", node.state.map(glyph).unwrap_or("·"), node.label);
                if ui.selectable_label(selected, text).clicked() {
                    msgs.push(Msg::Select(item.clone()));
                }
            }
        }
    });
    if !node.collapsed {
        for child in &node.children {
            paint_group_node(state, child, depth + 1, ui, msgs);
        }
    }
}

/// One sidebar row's text (ADR-0001 A2): the repo's most urgent glyph
/// (attention, then running, then waiting, then done), the repo, its
/// per-group counts and its total.
fn row_label(row: &FleetRow) -> String {
    // The chosen repo keeps its row through a runner disconnect
    // (issue #214): the offline shape says so, instead of reading as
    // a live repo with nothing running.
    if row.live {
        format!(
            "{} {} · {} running · {} waiting · {} attention · {} total",
            row.glyph(),
            row.repo,
            row.running,
            row.waiting,
            row.attention,
            row.total
        )
    } else {
        format!("{} {} · offline", row.glyph(), row.repo)
    }
}

/// The right inspector (ADR-0001 A3, issue #28 - and its two tabs from
/// [A4], issue #30): the tab row (`Msg::SetTab`), then whichever half is
/// active - the selected item's trace detail (header, verdicts,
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
    // The display label (issue #1673): the item's alias when the table
    // holds one, the item reference itself otherwise. The reference
    // still travels in `state.selected` - the label is display only.
    ui.label(display_label(&state.aliases, Some(item)));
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
        if ui
            .selectable_label(state.tab == InspectorTab::Diff, "Diff")
            .clicked()
        {
            msgs.push(Msg::SetTab(InspectorTab::Diff));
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

    if state.tab == InspectorTab::Diff {
        diff_tab(state, ui, &mut msgs);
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
    eligibility(detail, ui);
    ui.add_space(8.0);
    timeline(state, detail, ui, &mut msgs);

    ui.add_space(8.0);
    if ui.button("Open on GitHub").clicked() {
        // The trace's external issue URL (issue #121) wins when the
        // fold carried one; otherwise the item ref's derived URL stands
        // in - absence degrades gracefully either way.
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
/// answers - the rules the backend reads (`state.triggers`) decide
/// visibility, the trace spans decide allowed and disabled - so button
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
            "Queued - the intake picks this run up ahead of the line.",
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
    "The final summary is landing - the transcript stays withheld until the archived snapshot is consumed."
}

/// The stored summary of a finished run (issue #117): the trace's own
/// `run_finished` words for the shown run - already ingested, trace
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
/// "No transcript for this run.", after, one block per step - each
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
        // The turn-scoped activity indicator (issue #349): what the
        // *current turn* is doing, folded from that turn's spans - never
        // the run's own status. A step that failed or was rejected
        // settles this row right away, while the execution status still
        // reads `running` (the status only leaves that state on an
        // explicit continue), so the operator never watches a false
        // "working" signal on a run that has already stopped.
        activity_badge(run.activity, ui);
        // The working-state indicator (issue #1570): the run's
        // liveness - derived from span-ingest freshness against the
        // current time, never a stored flag. Working spins, stalled
        // and idle sit still; the glyph says it and the color
        // confirms it (glyph + label, never color alone).
        liveness_badge(run.liveness, ui);
        // The Stop control (issue #1570): only while the selected run
        // is in-flight - the same read the fold gates a press on
        // (`Msg::StopRun`). A settled run has nothing to stop, so the
        // button is absent, not disabled.
        if spiral_core::app::selected_run_live(state) && ui.button("Stop").clicked() {
            if let Some(item) = state.selected.clone() {
                msgs.push(Msg::RunControl(item, ControlAction::Stop));
            }
        }
        // The Follow toggle: the checkbox mirrors the fold's state, so
        // a click only forwards what changed.
        let mut follow = run.follow;
        if ui.checkbox(&mut follow, "Follow").changed() && follow != run.follow {
            msgs.push(Msg::ToggleFollow);
        }
    });

    // Agent identity labels (issue #1989): show the agent and session
    // from the item view when present, degrade silently when absent.
    if let Some(detail) = &state.detail {
        let agent = detail.view.agent.as_ref();
        let session = detail.view.session.as_ref();
        if agent.is_some() || session.is_some() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if let Some(agent_name) = agent {
                    ui.colored_label(tokens::TEXT_MUTED, "Agent:");
                    ui.label(agent_name);
                }
                if let Some(session_id) = session {
                    if agent.is_some() {
                        ui.label("·");
                    }
                    ui.colored_label(tokens::TEXT_MUTED, "Session:");
                    ui.label(session_id);
                }
            });
        }
    }
    // The failure panel (issue #193) paints before the transcript and
    // independent of its snapshot gate: the run's diagnostic is not
    // behind a withholding.
    failure_panel(state, ui, msgs);

    // The finished-run snapshot gate (issue #117): none of a pending
    // (or missing) snapshot's partial replay ever paints. The pending
    // tab still names what the store already knows - the run's stored
    // `run_finished` row, fold-computed, trace truth - as the fallback.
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
            ui.label("No archived summary for this run - its snapshot never landed in the store.");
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

/// The Diff tab (issue #1567): the item's worktree diff, re-read while
/// the run is live. The freshness stamp, the file list and the per-file
/// diff sections paint here; the scroll anchor survives the refresh
/// (pitfall 2) and annotations live in the separate store (pitfall 3).
fn diff_tab(state: &AppState, ui: &mut Ui, _msgs: &mut Vec<Msg>) {
    let diff = &state.diff;
    ui.add_space(6.0);

    // The heading: freshness stamp, worktree name and file count.
    ui.horizontal(|ui| {
        ui.heading("Worktree diff");
        if let Some(changed_at) = diff.diff.as_ref().and_then(|d| d.changed_at) {
            let stamp = format_relative(changed_at);
            ui.label(format!("· last change {stamp}"));
        }
        if let Some(worktree) = diff.diff.as_ref().and_then(|d| d.worktree.as_ref()) {
            ui.label(format!("· {worktree}"));
        }
        if let Some(d) = diff.diff.as_ref() {
            let count = d.files.len();
            if count > 0 {
                ui.label(format!(
                    "· {}",
                    spiral_core::plural::count_phrase(count, "file", "files")
                ));
            }
        }
    });

    match diff.diff.as_ref() {
        None => {
            ui.label("No worktree diff yet.");
        }
        Some(d) if d.files.is_empty() => {
            ui.label("No changes in the worktree.");
        }
        Some(d) => {
            ui.add_space(6.0);
            // The anchor survives the refresh (pitfall 2): the scroll
            // area keeps its own offset across frames, and each file
            // section registers its own id so a re-read that keeps the
            // same file list lands the viewport on the same region.
            ScrollArea::vertical()
                .id_salt("diff_scroll")
                .show(ui, |ui| {
                    for (index, file) in d.files.iter().enumerate() {
                        diff_file_section(file, index, ui);
                    }
                    if !d.complete {
                        ui.label("… file list truncated.");
                    }
                });
        }
    }
}

/// One file's diff section (issue #1567): the path header and the
/// monospaced diff body. The section's salt keeps its scroll id stable
/// across re-reads so the anchor can re-find it after a refresh
/// (pitfall 2).
fn diff_file_section(file: &DiffFile, _index: usize, ui: &mut Ui) {
    // The file header: kind glyph + path. The glyph carries the kind
    // alongside the label - color is never the only signal.
    let kind_glyph = match file.kind.as_str() {
        "added" => "+",
        "removed" => "-",
        _ => "~",
    };
    ui.horizontal(|ui| {
        ui.colored_label(crate::theme::kind_color(&file.kind), kind_glyph);
        ui.strong(&file.path);
        ui.label(format!("({})", file.kind));
    });
    ui.add_space(2.0);
    // The diff body: monospaced, bounded height.
    ui.monospace(&file.diff);
    ui.add_space(8.0);
}

/// Format a relative time from epoch seconds (issue #1567): seconds,
/// then minutes, then hours - the same words the fleet rows use.
fn format_relative(epoch: f64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let delta = (now - epoch).max(0.0);
    if delta < 60.0 {
        format!("{}s ago", delta as u64)
    } else if delta < 3600.0 {
        format!("{}m ago", (delta / 60.0) as u64)
    } else {
        format!("{}h ago", (delta / 3600.0) as u64)
    }
}

/// The Run tab's activity indicator (issue #349): a leading glyph and the
/// resolved activity's stable label.
///
/// The glyph - a spinner only while [`Activity::spinning`] - and the label
/// both come from the *turn*, never from the run's own status, so a step
/// that failed or was rejected inside a still-`running` execution paints
/// its settled outcome instead of a false "working" signal.
fn activity_badge(activity: Activity, ui: &mut Ui) {
    let (glyph, color) = match activity {
        // ○ nothing settled yet: the turn is still moving (issue #349)
        Activity::Active => ("◌", tokens::GOLD_400),
        // ✓ landed
        Activity::SettledSuccess => ("●", tokens::SUCCESS),
        // ✕ the turn ended on a failure or a rejection
        Activity::SettledFailure | Activity::SettledRejection => ("●", tokens::ERROR),
    };
    ui.colored_label(color, format!("{glyph} {}", activity.label()));
}

/// The Run tab's working-state indicator (issue #1570): the run's
/// liveness, derived from span-ingest freshness against the current time
/// never from a stored flag, so the desktop view and the JSON API's
/// `liveness` key can never disagree.
///
/// Glyph + label, never color alone: `Working` spins (`◌`, gold),
/// `Stalled` sits still (`◌`, error red - the run is in-flight but its
/// newest span is older than the freshness window: a hang or a silent
/// wait, exactly what the operator must see before a Stop decision),
/// and `Idle` sits still (`○`, muted - nothing timestamps the run).
fn liveness_badge(liveness: Option<spiral_core::run_liveness::Liveness>, ui: &mut Ui) {
    let Some(liveness) = liveness else {
        // Nothing selected / not yet ticked: no indicator, not a false
        // "idle" claim.
        return;
    };
    use spiral_core::run_liveness::Liveness;
    let (glyph, color) = match liveness {
        // ◌ moving - the only spinning state (`spinning()` is the
        // predicate the API and every other view read)
        Liveness::Working => ("◌", tokens::GOLD_400),
        // ◌ still but in-flight: the stale-span signal
        Liveness::Stalled => ("◌", tokens::ERROR),
        // ○ nothing stamps the run at all
        Liveness::Idle => ("○", tokens::TEXT_MUTED),
    };
    ui.colored_label(color, format!("{glyph} {}", liveness.word()));
}

/// The failure panel (issue #193): the Run tab's collapsible diagnostic
/// above the transcript - the anchored window of the failed run's log
/// the item's fold `failure_log` named, read by the worker and
/// auto-opened on the first slice of a failed item; the other attention
/// states (parked, rolled back, interrupted, partial) get the panel one
/// click, and the operator's collapse stays collapsed. The page-back
/// ("older lines") re-asks the effect ending at the shown window's
/// start - the full log one window at a time, never the whole file
/// inline. A not-found answer says the log is gone instead of showing
/// the nothing a silent panel would.
fn failure_panel(state: &AppState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    let Some(slice) = state.run.failure.as_ref() else {
        // The name is known but the read is still out: say so instead
        // of a panel the operator cannot tell from an absent one.
        if let Some(name) = state
            .detail
            .as_ref()
            .and_then(|detail| detail.view.failure_log.as_deref())
        {
            ui.label(format!("Reading the failure log ({name})…"));
        }
        return;
    };
    ui.add_space(4.0);
    // The header is the panel's one click: the label carries the
    // finding (the log name, and which state named it).
    let open = state.run.failure_open;
    let header_word = if open { "▼" } else { "▶" };
    let mut click_open = open;
    ui.horizontal(|ui| {
        if ui
            .add(Button::new(format!(
                "{header_word} failure log · {}",
                slice.name
            )))
            .clicked()
        {
            click_open = !click_open;
        }
    });
    if click_open != open {
        msgs.push(Msg::FailureLogToggle);
    }
    if !open || !slice.found {
        if !slice.found {
            ui.label(format!(
                "The failure log is gone from the store (rotated or deleted): {}",
                slice.name
            ));
        }
        return;
    }
    let shown = if slice.before {
        format!(
            "showing bytes {}–{} of {} (older lines before this window)",
            slice.start, slice.end, slice.size
        )
    } else if slice.size > slice.end {
        format!(
            "showing bytes {}–{} of {} (newer lines after this window)",
            slice.start, slice.end, slice.size
        )
    } else {
        format!("showing all {} bytes", slice.size)
    };
    ui.label(shown);
    if slice.lines.is_empty() {
        ui.label("(no complete lines in this window)");
    } else {
        let body = slice.lines.join("\n");
        ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
            ui.monospace(&body);
        });
    }
    if slice.before && ui.button("older lines…").clicked() {
        msgs.push(Msg::FailureLogBack);
    }
}

/// One transcript block (ADR-0001 A4): the header `block_header` chose
/// (none for a `text` block - its body speaks), then the body and its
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
/// Beneath it, the newest park's status note (issue #186): the folded
/// reason the item sits parked (`verifier unavailable`, the anti-churn
/// stop rule), so the operator's diagnosis starts from the words, not
/// from a hunt through the timeline's raw spans.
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
    // The status note (issue #186): only a parked view carries one.
    if let Some(note) = &view.park_note {
        ui.label(format!("park · {note}"));
    }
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

/// The environment-eligibility section (issue #1699): one line per
/// evaluation the daemon recorded for this item - the verdict inline,
/// the reason code as the stable token, and the observed values for the
/// hard conditions worth reading. Every line gates on the reason code,
/// never on the message prose: soft conditions (retryable by
/// construction) render in WARNING, hard disqualifications in ERROR, and
/// a superseded record renders weak with a "stale" mark. The fallback
/// decisions get their own distinct treatment - a `→` arrow line the
/// verdict lines never use - so a reassignment reads as a different kind
/// of fact than a verdict. A trace without evaluations says so.
fn eligibility(detail: &ItemDetail, ui: &mut Ui) {
    use spiral_core::eligibility::Verdict;
    let view = &detail.view;
    if view.eligibility_evaluations.is_empty() && view.fallbacks.is_empty() {
        return;
    }
    ui.heading("Environment eligibility");
    for evaluation in &view.eligibility_evaluations {
        let hard = evaluation
            .reason
            .as_ref()
            .is_some_and(|reason| reason.is_hard());
        let (glyph, color) = match evaluation.verdict {
            // ✓ eligible: a settled pass
            Verdict::Eligible => ("●", tokens::SUCCESS),
            // ✕ ineligible: a soft condition is retryable (warning), a
            // hard disqualification is not (error)
            Verdict::Ineligible if hard => ("●", tokens::ERROR),
            Verdict::Ineligible => ("●", tokens::WARNING),
        };
        let reason = evaluation
            .reason
            .as_ref()
            .map(|reason| format!(" · {}", reason.as_str()))
            .unwrap_or_default();
        let stale = if evaluation.stale { " · stale" } else { "" };
        let label = format!("{glyph} {env}{reason}{stale}", env = evaluation.environment,);
        ui.colored_label(color, label);
        // The observed values are display data under the verdict - the
        // lossy-logging guard's payload, readable without parsing JSON.
        for (key, value) in &evaluation.observed {
            ui.colored_label(tokens::TEXT_MUTED, format!("    {key}: {}", value));
        }
    }
    for fallback in &view.fallbacks {
        fallback_line(fallback, ui);
    }
}

/// One fallback decision's line (issue #1699): the distinct visual
/// treatment - an arrow from the rejected environment (with its reason
/// code) to the chosen replacement, in INFO. The arrow glyph is the
/// fallback's signature: verdict lines never use it.
fn fallback_line(fallback: &spiral_core::eligibility::FallbackDecision, ui: &mut Ui) {
    ui.colored_label(
        tokens::INFO,
        format!(
            "↳ fallback: {} ({}) → {}",
            fallback.rejected,
            fallback.reason.as_str(),
            fallback.chosen,
        ),
    );
}

/// The timeline section (ADR-0001 A3): one strong header per run group -
/// `group_header` decided its words, the run and its outcome - then the
/// group's rows in `row_line`'s words, the failures carrying their mark.
/// Clicking a row folds open its `attrs` JSON, laid out by the core; a
/// second click folds it away.
fn timeline(state: &AppState, detail: &ItemDetail, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    ui.heading("Timeline");
    run_controls(state, detail, ui, msgs);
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

/// The stop, resume and continue buttons (issue #4678), always drawn: a
/// refused one is disabled with the reason on hover, and all three while
/// a request is in flight.
fn run_controls(state: &AppState, detail: &ItemDetail, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    let Some(item) = detail.view.item.as_ref() else {
        return;
    };
    let status = &detail.control;
    let busy = state.control_in_flight.is_some();
    ui.horizontal(|ui| {
        for (label, action, refused) in [
            ("Stop run", ControlAction::Stop, status.stop_reason),
            ("Resume run", ControlAction::Resume, status.resume_reason),
            (
                "Continue run",
                ControlAction::Continue,
                status.continue_reason,
            ),
        ] {
            let why = if busy {
                Some("request_in_flight")
            } else {
                refused
            };
            let response = ui.add_enabled(why.is_none(), eframe::egui::Button::new(label));
            let response = match why {
                Some(why) => response.on_disabled_hover_text(why.replace('_', " ")),
                None => response,
            };
            if response.clicked() {
                msgs.push(Msg::RunControl(item.clone(), action));
            }
        }
        if status.holding {
            ui.label("Holding the queue.");
        }
    });
}

/// The central panel (ADR-0001 A2): the search field, the four group
/// toggles, and the rows [`visible`] selects - each with its house glyph,
/// item reference, state, run count, retry count and relative age.
/// Clicking a row forwards a `Msg::Select`, typing forwards a
/// `Msg::SetQuery`, a toggle forwards a `Msg::SetGroup`; nothing here
/// filters, sorts or counts.
fn work_items(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let mut msgs = Vec::new();

    ui.heading("Work items");

    // The search field moved to the sidebar's top (issue #302): it
    // filters the sidebar first, so it paints there, above the rows
    // and the group tree it narrows. The fold of `Msg::SetQuery` and
    // `Msg::SetRepo` has already scoped [`visible`] before this panel
    // paints; nothing here re-filters.
    //
    // The four group toggles; clicking a lit one turns it off again.
    for group in GROUPS {
        let on = state.filter.group == Some(group);
        if ui.selectable_label(on, group.word()).clicked() {
            let turned = if on { None } else { Some(group) };
            msgs.push(Msg::SetGroup(turned));
        }
    }

    if state.items.is_empty() {
        ui.label(spiral_core::plural::count_phrase(0, "item", "items"));
        ui.label("No traces yet. Run `spiral ingest`.");
        return msgs;
    }

    // The sidebar's scope (issue #1853): the work-items view the scope
    // resolves. An unset scope resolves to the null - the plain,
    // unfiltered, un-ordered list - without any archived exclusion or
    // pinned ordering running (`resolve_sidebar_scope` decides that in
    // spiral-core, the hot paint path pays nothing). An active scope
    // excludes archived items, applies the repo and state keys and
    // orders pinned items first.
    let scoped = resolve_sidebar_scope(&state.scope, &state.items);
    let rows: Vec<&ItemView> = match &scoped {
        ResolvedScope::None => visible(&state.items, &state.filter),
        ResolvedScope::Items(items) => {
            // The active scope's items, still narrowed by the filter
            // (repo/group/search): the scope decides which items exist
            // for the view, the filter decides which of them match.
            let scoped_refs: Vec<ItemRef> =
                items.iter().filter_map(|view| view.item.clone()).collect();
            visible(&state.items, &state.filter)
                .into_iter()
                .filter(|view| {
                    view.item
                        .as_ref()
                        .is_some_and(|item| scoped_refs.contains(item))
                })
                .collect()
        }
    };

    // What the current filter's scope is. This panel paints the rows; the
    // repo and group filtering, the search and the newest-first order all
    // happened in `spiral_core::app`.
    ui.label(spiral_core::plural::count_phrase(
        rows.len(),
        "item",
        "items",
    ));
    if rows.is_empty() {
        ui.label("No items match.");
        return msgs;
    }

    // The grouping (issue #360): with the owner grouping the rows arrive
    // under collapsible owner sections - the same order the sidebar's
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
/// last activity. Clicking forwards `Msg::Select`; double-clicking opens
/// the inline title editor (issue #1595); the ⋮ trigger toggles the row's
/// action menu (issue #1696). The store drops folds that lost their identity
/// already; this is just paint-side care.
fn paint_item_row(state: &AppState, ui: &mut Ui, view: &ItemView, msgs: &mut Vec<Msg>) {
    let Some(item) = &view.item else { return };
    // The rename editor (issue #1595): while this item's draft is open,
    // the row paints as a single-line text edit seeded from the draft -
    // Enter submits (through the keybindings gate), Escape cancels (same
    // gate), and a blur or a click elsewhere simply leaves the draft in
    // place until the operator acts. The edit's answer is the draft;
    // every keystroke forwards it so the state stays the one truth.
    if state.rename_target.as_ref() == Some(item) {
        let mut draft = state.rename_draft.clone();
        let response = ui.add(
            egui::TextEdit::singleline(&mut draft)
                .hint_text("New title…")
                .desired_width(f32::INFINITY),
        );
        if response.changed() {
            msgs.push(Msg::RenameDraft(draft));
        }
        // Focus the field the first frame it shows so the operator can
        // type immediately; egui keeps the caret until Escape or a
        // submit.
        if !response.has_focus() {
            response.request_focus();
        }
        return;
    }
    let selected = state.selected.as_ref() == Some(item);
    let in_flight = state.row_in_flight.contains(item);

    // Paint the row with the menu trigger button.
    ui.horizontal(|ui| {
        let mut text = egui::RichText::new(row_text(view, state));
        if spiral_core::app::is_error_row(view) {
            text = text.color(crate::theme::tokens::ERROR);
        }
        let response = ui.selectable_label(selected, text);
        if response.clicked() {
            msgs.push(Msg::Select(item.clone()));
        }
        if response.double_clicked() {
            msgs.push(Msg::StartRename(item.clone()));
        }

        // The row menu trigger (⋮ button).
        let is_open = state.open_row_menu.as_ref() == Some(item);
        if crate::components::row_menu_trigger(ui, is_open, in_flight) {
            if is_open {
                msgs.push(Msg::CloseRowMenu);
            } else {
                msgs.push(Msg::OpenRowMenu(item.clone()));
            }
        }
    });

    // Paint the menu popup if this row's menu is open.
    if state.open_row_menu.as_ref() == Some(item) {
        if let Some(action) =
            crate::components::row_menu_popup(ui.ctx(), &item.to_string(), in_flight)
        {
            match action {
                crate::components::RowAction::RunNow => {
                    msgs.push(Msg::RunNow(item.clone()));
                }
                crate::components::RowAction::Edit => {
                    msgs.push(Msg::EditItem(item.clone()));
                }
            }
        }
    }
}

/// One central row's whole text (ADR-0001 A2): glyph, display label,
/// state, run count, retry count and the relative age of the last
/// activity, counted against `state.now`. The display label is the
/// item's alias when the table holds one (issue #1673), the item
/// reference itself otherwise; a folded title (issue #1595) rides after
/// the label so the rename is visible in the fleet view.
fn row_text(view: &ItemView, state: &AppState) -> String {
    let item = display_label(&state.aliases, view.item.as_ref());
    let runs = view.runs.len();
    let title = view
        .title
        .as_deref()
        .map(|title| format!(" - {title}"))
        .unwrap_or_default();
    let unread = match spiral_core::app::unread_count(state.settings.seen.as_ref(), view) {
        0 => String::new(),
        count => format!(" · {count} unread"),
    };
    let preview = match view.preview.as_str() {
        "" => String::new(),
        line => format!("\n{line}"),
    };
    format!(
        "{}{title} {} · {} · {} · {} · {}{unread}{preview}",
        view.state.map(glyph).unwrap_or("·"),
        item,
        view.state
            .map_or_else(|| "unknown".into(), |s| format!("{s:?}")),
        spiral_core::plural::count_phrase(runs, "run", "runs"),
        spiral_core::plural::count_phrase(view.retries, "retry", "retries"),
        relative_time(view.last_ts.as_deref(), state.now),
    )
}

/// The central factory view (ADR-0001 A6, issue #39): the factory
/// version, the capability modes with their configured and effective
/// modes and shadow streaks, the budgets, the metrics of the last 30
/// items, the metrics per factory version, the improvement experiments
/// and the top failure signatures - every word straight from the core's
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
            "{} · {} · {}",
            spiral_core::plural::count_phrase(metrics.runs, "run", "runs"),
            spiral_core::plural::count_phrase(metrics.items, "item", "items"),
            spiral_core::plural::count_phrase(metrics.items_shipped, "item", "items shipped"),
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
                "{} - issue {} - {} - started {}",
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
                "{} - ×{} - {}",
                signature.signature,
                signature.count,
                spiral_core::plural::count_phrase(signature.items.len(), "item", "items"),
            ));
        }
    });

    Vec::new()
}

/// The central trigger-rules view (issue #131): the rules table with a
/// delete button per row, the current merge-handoff pointers, the
/// artifact's counts, and the create form (id, event, repo, item,
/// label, target stage, action) whose submit forwards as
/// `Msg::SubmitTriggerDraft` - the fold validates, this only paints.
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
            ui.label("No rules configured - the default pre-trigger behaviour.");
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
                    spiral_core::plural::count_phrase(*count, one, many)
                })
                .collect::<Vec<_>>()
                .join(" · "),
        );
    });

    msgs
}

/// The pipelines screen (issue #206): the stored iterative definitions
/// one row each with their delete, the live loop folds the trace holds
/// (newest span per pipeline-item-run-loop deciding), and the JSON
/// form the operator stores a definition with - the fold parses and
/// validates through the store's own path, the paint only forwards the
/// edit and submit.
fn pipelines_screen(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    ui.heading("Pipeline definitions");
    let mut msgs = Vec::new();

    let Some(view) = &state.pipelines else {
        ui.label("No pipelines loaded yet.");
        return msgs;
    };
    if !view.present {
        ui.label("The store holds no `pipelines/` artifact yet. Storing a definition creates it.");
    }

    ScrollArea::vertical().show(ui, |ui| {
        // The definitions table, one row per definition, with its
        // delete button.
        ui.add_space(4.0);
        ui.heading(format!("Definitions ({})", view.definitions.len()));
        if view.definitions.is_empty() {
            ui.label("No definitions stored yet.");
        }
        egui::Grid::new("pipeline_definitions")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("name");
                ui.strong("steps");
                ui.strong("loops");
                ui.strong("");
                ui.end_row();
                for definition in &view.definitions {
                    let loops = definition
                        .steps
                        .iter()
                        .filter(|step| step.kind == "loop")
                        .count();
                    ui.label(&definition.name);
                    ui.label(format!("{}", definition.steps.len()));
                    ui.label(format!("{loops}"));
                    if ui.button("Delete").clicked() {
                        msgs.push(Msg::DeletePipeline(definition.name.clone()));
                    }
                    ui.end_row();
                }
            });

        // The live loops fold (issue #206): one row per
        // (pipeline, item, run, loop) the trace holds - `ran` rows are
        // the in-flight loops, their elapsed time running.
        ui.add_space(8.0);
        ui.heading(format!("Live loops ({})", view.loops.len()));
        if view.loops.is_empty() {
            ui.label("No loop runs recorded yet.");
        }
        egui::Grid::new("pipeline_loops")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("pipeline");
                ui.strong("loop");
                ui.strong("item");
                ui.strong("run");
                ui.strong("iteration");
                ui.strong("status");
                ui.strong("elapsed");
                ui.end_row();
                for live in &view.loops {
                    ui.label(&live.pipeline);
                    ui.label(&live.loop_name);
                    ui.label(live.item.clone().unwrap_or_else(|| "-".into()));
                    ui.label(
                        live.run
                            .map(|run| run.to_string())
                            .unwrap_or_else(|| "-".into()),
                    );
                    ui.label(format!("{}", live.iteration));
                    ui.label(&live.status);
                    ui.label(format!("{:.0}s", live.elapsed_s));
                    ui.end_row();
                }
            });

        // The definition form (issue #206): the JSON document, an edit
        // away from the fold's parse and validate. A valid submit goes
        // out to the worker; an invalid one stays on the form with the
        // toast's words.
        ui.add_space(8.0);
        ui.heading("Definition");
        let mut body = state.pipeline_body.clone();
        let response = ui.add(
            egui::TextEdit::multiline(&mut body)
                .desired_rows(8)
                .desired_width(ui.available_width() - 8.0)
                .code_editor()
                .hint_text(r#"{"schema": 1, "name": "…", "steps": [ … ]}"#),
        );
        if response.changed() {
            msgs.push(Msg::SetPipelineBody(body));
        }
        if ui.button("Store definition").clicked() {
            msgs.push(Msg::SubmitPipelineBody);
        }
    });

    msgs
}

/// The automations panel (issue #1650): the factory's declared
/// automations - verifier runs, release-policy checks, retry and park
/// rules - one row each with its live state and an edit button, and the
/// YAML form the operator creates or edits one with. Painting only: the
/// view reads in [`Msg::AutomationsLoaded`], the store's read and write
/// the panel never performs itself. A failed read shows the error with
/// its retry affordance and keeps the last good rows (pitfall 3); the
/// editor's draft is one [`AutomationDraft`] on the state, and Escape
/// reaches [`Msg::CancelAutomationEdit`] only while it is open - the
/// gate lives in the keybinding layer (pitfall 1's siblings, 2 and 3).
fn automations_screen(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    ui.heading("Automations");
    let mut msgs = Vec::new();

    let Some(view) = &state.automations else {
        ui.label("No automations loaded yet.");
        return msgs;
    };

    // The read error (pitfall 3): the panel's own read's failure,
    // verbatim, with a Retry affordance that re-issues the load. It is
    // shown even over a good last view - the error is never masked by
    // another panel's success - and cleared by the next load's answer.
    if let Some(error) = &view.error {
        // The house error pattern: the error text verbatim, no
        // hand-set color - the theme owns every color.
        ui.label("The automations read failed:");
        ui.label(error);
        if ui.button("Retry").clicked() {
            msgs.push(Msg::RetryAutomations);
        }
        ui.add_space(4.0);
    }

    if !view.present {
        ui.label("The store home holds no `automation/` store yet. Run `spiral automation apply` to create it.");
    }

    ScrollArea::vertical().show(ui, |ui| {
        // The automations table: one row per automation, with its live
        // state and its edit button. The enabled flag is a glyph +
        // label, never color alone.
        ui.add_space(4.0);
        ui.heading(format!("Automations ({})", view.automations.len()));
        if view.automations.is_empty() && view.present {
            ui.label("No automations declared yet.");
        }
        egui::Grid::new("automation_rows")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("name");
                ui.strong("kind");
                ui.strong("enabled");
                ui.strong("owner");
                ui.strong("model");
                ui.strong("bindings");
                ui.strong("");
                ui.end_row();
                for automation in &view.automations {
                    ui.label(&automation.name);
                    ui.label(&automation.kind);
                    ui.label(if automation.enabled {
                        "● on"
                    } else {
                        "○ off"
                    });
                    ui.label(&automation.owner);
                    ui.label(automation.model_source.clone().unwrap_or_default());
                    ui.label(
                        automation
                            .bindings
                            .iter()
                            .map(|b| b.target.clone())
                            .collect::<Vec<_>>()
                            .join(" · "),
                    );
                    if ui
                        .small_button(format!("edit {}", automation.name))
                        .clicked()
                    {
                        msgs.push(Msg::EditAutomation(automation.name.clone()));
                    }
                    ui.end_row();
                }
            });

        // The editor (issue #1650): the YAML document under edit. The
        // draft lives on the state - `None` is the closed editor; the
        // list shows alone. A create opens an empty document; an edit
        // seeds the automation's current YAML. The submit validates
        // through the fold's one path; a valid one goes out to the
        // worker and the draft closes.
        if let Some(draft) = &state.automation_draft {
            ui.add_space(8.0);
            ui.heading(match &draft.editing {
                Some(name) => format!("Editing {name}"),
                None => "New automation".to_string(),
            });
            let mut body = draft.body.clone();
            let response = ui.add(
                egui::TextEdit::multiline(&mut body)
                    .desired_rows(12)
                    .desired_width(ui.available_width() - 8.0)
                    .code_editor()
                    .hint_text(
                        "automations:\n  - name: my-check\n    kind: verifier\n    enabled: true",
                    ),
            );
            if response.changed() {
                msgs.push(Msg::SetAutomationBody(body));
            }
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    msgs.push(Msg::SubmitAutomation);
                }
                if ui.button("Cancel").clicked() {
                    msgs.push(Msg::CancelAutomationEdit);
                }
            });
        } else {
            // The create affordance: one button opens the empty editor.
            ui.add_space(8.0);
            if ui.button("New automation").clicked() {
                msgs.push(Msg::NewAutomation);
            }
        }
    });

    msgs
}

/// The merge-gate screen (issue #235): the committed tripwire (its
/// mode, its rules one row each with their matchers), the glob-gap
/// warnings, and the gate's recorded outcomes - the holds, the
/// observations and the evaluated count. Painting only: the view reads
/// in `Msg::MergeGateLoaded`, the store's read the screen never writes.
fn merge_gate_screen(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    // The heading names the review, not the sidebar's bare "Merge gate":
    // the same convention the factory screen follows ("Factory view").
    ui.heading("Merge gate review");
    let msgs = Vec::new();

    let Some(view) = &state.merge_gate else {
        ui.label("No merge-gate view yet - the checkout's factory and the traces read on entry.");
        return msgs;
    };
    if view.mode == "off" && view.rules.is_empty() {
        ui.label("The checkout's factory defines no [merge_gate] rules - the tripwire is off.");
        // The recorded outcomes may still exist from another checkout.
        if view.holds.is_empty() && view.observations.is_empty() && view.evaluations == 0 {
            return msgs;
        }
    }

    ScrollArea::vertical().show(ui, |ui| {
        // The mode banner: the observe mode names its rehearsal - the
        // promotion decision is the operator's, made by looking here.
        ui.add_space(4.0);
        match view.mode.as_str() {
            "enforce" => ui.label("Mode: enforce - a fired rule holds the merge."),
            "observe" => {
                ui.label("Mode: observe - the gate records what it would catch, and holds nothing.")
            }
            _ => ui.label("Mode: off - the gate evaluates only when a caller asks."),
        };

        // The rules table: one row per committed rule.
        ui.add_space(8.0);
        ui.heading(format!("Rules ({})", view.rules.len()));
        egui::Grid::new("merge_gate_rules")
            .striped(true)
            .show(ui, |ui| {
                ui.strong("id");
                ui.strong("reason");
                ui.strong("matches");
                ui.end_row();
                for rule in &view.rules {
                    ui.label(&rule.id);
                    ui.label(&rule.reason);
                    ui.label(rule_matcher_text(rule));
                    ui.end_row();
                }
            });
        if view.rules.is_empty() {
            ui.label("No rules configured.");
        }

        // The glob-gap warnings (pitfall 7): what a diff could touch
        // unchecked.
        if !view.warnings.is_empty() {
            ui.add_space(8.0);
            ui.heading("Coverage gaps");
            for warning in &view.warnings {
                ui.label(format!("⚠️ {warning}"));
            }
        }

        // The recorded outcomes: the holds first (they are the
        // enforcement's history), then the observations (the observe
        // mode's rehearsal log), then the evaluated count.
        ui.add_space(8.0);
        ui.heading(format!("Holds ({})", view.holds.len()));
        outcome_rows("merge_gate_holds", &view.holds, ui);
        ui.add_space(8.0);
        ui.heading(format!("Observations ({})", view.observations.len()));
        outcome_rows("merge_gate_observations", &view.observations, ui);
        ui.add_space(8.0);
        ui.label(format!("Evaluations recorded: {}", view.evaluations));
    });

    msgs
}

/// One rule's matchers as the row's compact text: the globs and
/// patterns joined, the sizes spelled `+N/-N`.
fn rule_matcher_text(rule: &MergeGateRuleView) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !rule.path_globs.is_empty() {
        parts.push(format!("paths: {}", rule.path_globs.join(", ")));
    }
    if !rule.content_patterns.is_empty() {
        parts.push(format!("patterns: {}", rule.content_patterns.join(", ")));
    }
    if let Some(max) = rule.max_added {
        parts.push(format!("+{max} cap"));
    }
    if let Some(max) = rule.max_removed {
        parts.push(format!("-{max} cap"));
    }
    if !rule.exclude_paths.is_empty() {
        parts.push(format!("excl: {}", rule.exclude_paths.join(", ")));
    }
    parts.join(" · ")
}

/// One outcome table: item, sha, fired rules, run and stamp per row.
fn outcome_rows(id: &str, outcomes: &[MergeGateOutcome], ui: &mut Ui) {
    if outcomes.is_empty() {
        ui.label("None recorded yet.");
        return;
    }
    egui::Grid::new(id).striped(true).show(ui, |ui| {
        ui.strong("item");
        ui.strong("sha");
        ui.strong("rules");
        ui.strong("run");
        ui.strong("ts");
        ui.end_row();
        for outcome in outcomes {
            ui.label(outcome.item.clone().unwrap_or_else(|| "(fleet)".into()));
            ui.label(if outcome.sha.len() > 12 {
                outcome.sha[..12].to_string()
            } else {
                outcome.sha.clone()
            });
            ui.label(outcome.rules.join(", "));
            ui.label(outcome.run.map(|run| run.to_string()).unwrap_or_default());
            ui.label(&outcome.ts);
            ui.end_row();
        }
    });
}

/// The DORA metrics screen (issue #239): the four delivery metrics for
/// every repository-week the store folds - the panels paint what
/// [`Msg::DoraLoaded`] delivered, nothing here folds.
fn dora_screen(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    ui.heading("DORA metrics");
    let msgs = Vec::new();

    let Some(report) = &state.dora else {
        ui.label("No DORA report yet - the whole trace store folds on entry.");
        return msgs;
    };
    if report.rows.is_empty() {
        ui.label("No deployments or reverts in the traces yet - run `spiral ingest`.");
        return msgs;
    }

    ScrollArea::vertical().show(ui, |ui| {
        // One row per repository-week, core's sort order (repo, then
        // ISO year, then week): the four metrics with the counts they
        // mediate - rate and medians answer `n/a` through [`duration`]
        // and `format_rate` on their empty populations.
        ui.add_space(4.0);
        ui.heading(format!("Weekly rows ({})", report.rows.len()));
        egui::Grid::new("dora_rows").striped(true).show(ui, |ui| {
            ui.strong("repo");
            ui.strong("week");
            ui.strong("deploys");
            ui.strong("lead time");
            ui.strong("failure rate");
            ui.strong("restore time");
            ui.strong("incomplete");
            ui.end_row();
            for row in &report.rows {
                ui.label(&row.repo);
                ui.label(&row.week);
                ui.label(row.deployment_frequency.to_string());
                ui.label(duration(row.lead_time_median_s));
                ui.label(format_rate(row.change_failure_rate));
                ui.label(duration(row.time_to_restore_median_s));
                // The incompleteness bucket, one number: lead-time
                // and restore incompletes plus the unlinked
                // reverts - the screen links nothing through.
                ui.label(
                    (row.lead_time_incomplete
                        + row.time_to_restore_incomplete
                        + row.unlinked_reverts)
                        .to_string(),
                );
                ui.end_row();
            }
        });

        // The unlinked reverts: the fold's warnings, verbatim - the
        // excluded-but-counted reverts the operator fixes at the
        // emitter.
        if !report.warnings.is_empty() {
            ui.add_space(8.0);
            ui.heading(format!("Warnings ({})", report.warnings.len()));
            for warning in &report.warnings {
                ui.label(format!("⚠️ {warning}"));
            }
        }
    });

    msgs
}

/// The integrations console (issue #209): the observability catalog's
/// destinations (webhooks and metrics adapters) and the fan-out's
/// per-destination delivery health, plus the transitions-by-state
/// counters the `/metrics` exposition renders. A screen clone of the
/// DORA read: one background load per entry, fail-soft everywhere.
fn integrations_screen(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    ui.heading("Integrations");
    let msgs = Vec::new();

    let Some(view) = &state.integrations else {
        ui.label("No integrations view yet - the catalog and the delivery health load on entry.");
        return msgs;
    };

    ScrollArea::vertical().show(ui, |ui| {
        // The posture the operator sees first: what is configured, what
        // is broken, and when the last pass ran.
        if !view.configured {
            ui.label("No catalog configured - the fan-out is off.");
        } else if let Some(error) = &view.error {
            ui.label(format!(
                "⚠️ The catalog does not parse - the fan-out stays off: {error}"
            ));
        } else {
            if let Some(generation) = &view.generation {
                ui.label(format!("Catalog generation {generation}"));
            }
            if let Some(updated) = &view.updated_ts {
                ui.label(format!("Last pass {updated}"));
            }
        }

        if view.destinations.is_empty() {
            ui.add_space(4.0);
            ui.label("No destinations in the traces' view yet.");
        } else {
            ui.add_space(4.0);
            ui.heading(format!("Destinations ({})", view.destinations.len()));
            egui::Grid::new("integrations_rows")
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("destination");
                    ui.strong("kind");
                    ui.strong("rate");
                    ui.strong("sent");
                    ui.strong("failed");
                    ui.strong("dropped");
                    ui.strong("rate-limited");
                    ui.strong("streak");
                    ui.strong("last success");
                    ui.strong("last error");
                    ui.end_row();
                    for row in &view.destinations {
                        ui.label(&row.name);
                        let kind = if row.stale {
                            format!(
                                "{} (stale)",
                                if row.kind.is_empty() { "-" } else { &row.kind }
                            )
                        } else if let Some(endpoint) = &row.endpoint {
                            format!("{} → {endpoint}", row.kind)
                        } else {
                            row.kind.clone()
                        };
                        ui.label(kind);
                        ui.label(match row.rate_per_min {
                            Some(rate) => format!("{rate}/min"),
                            None => "-".to_string(),
                        });
                        ui.label(row.sent.to_string());
                        ui.label(row.failed.to_string());
                        ui.label(row.dropped.to_string());
                        ui.label(row.rate_limited.to_string());
                        ui.label(row.consecutive_failures.to_string());
                        ui.label(row.last_success_ts.clone().unwrap_or_else(|| "-".into()));
                        ui.label(row.last_error.clone().unwrap_or_else(|| "-".into()));
                        ui.end_row();
                    }
                });
        }

        // The transitions-by-state counters: the same family the
        // `/metrics` exposition renders on the loopback.
        if !view.transitions.is_empty() {
            ui.add_space(8.0);
            ui.heading(format!("Transition counts ({})", view.transitions.len()));
            egui::Grid::new("integrations_transitions")
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("transition");
                    ui.strong("count");
                    ui.end_row();
                    for (transition, count) in &view.transitions {
                        ui.label(transition);
                        ui.label(count.to_string());
                        ui.end_row();
                    }
                });
        }
    });

    msgs
}

/// One draft field as its editable text - the key names the field.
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

/// The agent memory view (issue #342): browse the long-term memory store
/// by repository, path scope, and category. Entries are read-only; they
/// were extracted from prior runs and injected into future ones.
fn memory_screen(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let _ = state; // Silence unused warning for now.

    ui.heading("Agent Memory");
    ui.label("Long-term knowledge from prior runs - conventions, fixes, decisions, and failure patterns.");

    // TODO: Add memory query UI with repo filter, path filter, category filter.
    // For now, this is a placeholder screen.
    ui.separator();
    ui.label("Memory entries are stored locally under $SPIRAL_HOME/memory/.");
    ui.label("Use GET /api/memory?repo=owner/repo to query programmatically.");

    Vec::new()
}
