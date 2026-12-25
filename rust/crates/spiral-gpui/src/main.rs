//! The Spiral GPUI shell: title bar, Fleet / Work items / Inspector and the
//! command palette over the core's app state.
//!
//! The window paints [`spiral_core::desk`]'s view models and turns input
//! into messages. The worker thread runs the effects those return; the feed
//! threads keep the trace store fresh (both in `spiral-desktop`).

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, Context, FocusHandle, KeyDownEvent, MouseButton,
    ScrollStrategy, Task, UniformListScrollHandle, Window, WindowBounds, WindowOptions,
};
use gpui_platform::application;

use spiral_core::app::{update, AppState, Effect, Msg};
use spiral_core::desk::{self, DeskMsg, DeskRow, PaneView};
use spiral_gpui::shell::{
    command_palette, fleet_agents, fleet_sidebar, inspector, palette_entries, pane_panel,
    title_bar, work_items_panel, Field, OnAction, PaletteAction, PaletteCommand, PaneScroll,
    SearchText, ShellAction, TitleBarStatus, WorkItems,
};
use spiral_gpui::theme::{
    ALPHA_GOLD_FOCUS_RING, BODY_SIZE, BORDER, FONT_MONO, FONT_UI, GOLD400, GROUND, ON_GOLD, TEXT,
};

/// How often the window collects what the threads sent.
const DRAIN_EVERY: Duration = Duration::from_millis(100);

/// What one arrow key moves an open screen by.
const SCROLL_STEP: f32 = 80.0;

struct Shell {
    state: AppState,
    effects: Sender<Effect>,
    msgs: Receiver<Msg>,
    /// [`desk::rows`] of the current state, shared with the list.
    rows: Rc<Vec<DeskRow>>,
    /// [`desk::pane`] of the current state.
    pane: Option<Rc<PaneView>>,
    pane_scroll: PaneScroll,
    /// The first list to arrive picks its first row, once.
    picked_first: bool,
    /// The text field the keyboard types into.
    field: Option<Field>,
    list_scroll: UniformListScrollHandle,
    _pump: Task<()>,
    fleet_focus: FocusHandle,
    work_focus: FocusHandle,
    inspector_focus: FocusHandle,
    root_focus: FocusHandle,
    focused_once: bool,
    palette_open: bool,
    palette_query: String,
    palette_selected: usize,
}

impl Shell {
    fn new(cx: &mut Context<Self>) -> Self {
        let (effects, effects_rx) = mpsc::channel();
        let (msgs_tx, msgs) = mpsc::channel();
        let home = spiral_store::trace::spiral_home();
        spiral_desktop::feed::spawn(home.clone(), msgs_tx.clone());
        std::thread::spawn(move || spiral_desktop::worker::run(home, effects_rx, msgs_tx));

        let pump = cx.spawn(async move |this, cx| loop {
            if this.update(cx, |this, cx| this.pump(cx)).is_err() {
                return;
            }
            cx.background_executor().timer(DRAIN_EVERY).await;
        });
        Self {
            // Watching runs is the point of the window, so it keeps
            // refreshing while another app has the keyboard.
            state: AppState {
                focused: true,
                ..AppState::default()
            },
            effects,
            msgs,
            rows: Rc::default(),
            pane: None,
            pane_scroll: PaneScroll::default(),
            picked_first: false,
            field: None,
            list_scroll: UniformListScrollHandle::new(),
            _pump: pump,
            fleet_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            work_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            inspector_focus: cx.focus_handle().tab_stop(true).tab_index(2),
            root_focus: cx.focus_handle(),
            focused_once: false,
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
        }
    }

    /// Fold everything the threads sent, plus one tick per second.
    fn pump(&mut self, cx: &mut Context<Self>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut msgs: Vec<Msg> = self.msgs.try_iter().collect();
        if now != self.state.now {
            msgs.push(Msg::Tick(now));
            msgs.push(Msg::Desk(DeskMsg::Follow));
        }
        if !msgs.is_empty() {
            self.send(msgs, cx);
        }
    }

    /// Fold messages, run what they ask for and refresh the painted rows.
    fn send(&mut self, msgs: impl IntoIterator<Item = Msg>, cx: &mut Context<Self>) {
        for msg in msgs {
            for effect in update(&mut self.state, msg) {
                self.carry(effect, cx);
            }
        }
        self.rows = Rc::new(desk::rows(&self.state));
        if !self.picked_first {
            if let Some(row) = self.rows.first() {
                self.picked_first = true;
                for effect in update(&mut self.state, Msg::Select(row.item.clone())) {
                    self.carry(effect, cx);
                }
            }
        }
        self.pane = desk::pane(&self.state).map(Rc::new);
        if let Some(pane) = &self.pane {
            self.pane_scroll.sync(pane);
        }
        cx.notify();
    }

    fn carry(&self, effect: Effect, cx: &mut Context<Self>) {
        match effect {
            Effect::OpenUrl(url) => cx.open_url(&url),
            // A worker that is gone has nothing to run; the window stays.
            effect => drop(self.effects.send(effect)),
        }
    }

    fn act(&mut self, action: ShellAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            ShellAction::Edit(field) => {
                self.field = Some(field);
                window.focus(&self.root_focus, cx);
                cx.notify();
            }
            ShellAction::ToggleAgent(name) => {
                self.send([Msg::Desk(DeskMsg::ToggleAgent(name))], cx);
                self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
            }
            ShellAction::Select(item) => {
                self.send([Msg::Select(item), Msg::Desk(DeskMsg::Follow)], cx)
            }
            ShellAction::CycleStage => {
                self.send([Msg::Desk(DeskMsg::CycleStage)], cx);
                self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
            }
            ShellAction::CycleSort => {
                self.send([Msg::Desk(DeskMsg::CycleSort)], cx);
                self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
            }
            ShellAction::Assign => self.send([Msg::Desk(DeskMsg::Assign)], cx),
            ShellAction::Stop => self.send([Msg::Desk(DeskMsg::Stop)], cx),
            ShellAction::TogglePane(pane) => self.send(
                [
                    Msg::Desk(DeskMsg::TogglePane(pane)),
                    Msg::Desk(DeskMsg::Follow),
                ],
                cx,
            ),
            ShellAction::OpenOnGitHub => self.send([Msg::Desk(DeskMsg::OpenOnGitHub)], cx),
            ShellAction::ClosePane => self.send([Msg::Desk(DeskMsg::ClosePane)], cx),
            ShellAction::CloseInspector => {
                self.send([Msg::ClearSelection, Msg::Desk(DeskMsg::Follow)], cx)
            }
            // The run drill-down (issue #1545): the row's own chevron
            // flips its children. The expanded set lives in the desk so
            // it survives the row re-ordering between ingests.
            ShellAction::ToggleExpanded(item) => {
                self.send([Msg::Desk(DeskMsg::ToggleExpanded(item))], cx)
            }
        }
    }

    fn field_text(&self, field: Field) -> &str {
        match field {
            Field::Items => &self.state.filter.query,
            Field::Agents => &self.state.desk.agent_query,
        }
    }

    fn set_field(&mut self, field: Field, text: String, cx: &mut Context<Self>) {
        let msg = match field {
            Field::Items => Msg::SetQuery(text),
            Field::Agents => Msg::Desk(DeskMsg::SetAgentQuery(text)),
        };
        self.send([msg], cx);
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    /// One key while a text field is open. `false` leaves the key to the
    /// window's shortcuts.
    fn type_key(&mut self, field: Field, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        let mut text = self.field_text(field).to_string();
        match keys.key.as_str() {
            "escape" => {
                self.field = None;
                text.clear();
            }
            "enter" => {
                self.field = None;
                cx.notify();
                return true;
            }
            "backspace" if keys.modifiers.platform => text.clear(),
            "backspace" => drop(text.pop()),
            "v" if keys.modifiers.platform => {
                let Some(pasted) = cx.read_from_clipboard().and_then(|item| item.text()) else {
                    return true;
                };
                text.push_str(&pasted.replace(['\n', '\r'], " "));
            }
            _ if keys.modifiers.platform || keys.modifiers.control => return false,
            _ => match &keys.key_char {
                Some(typed) => text.push_str(typed),
                None => return false,
            },
        }
        self.set_field(field, text, cx);
        true
    }

    /// Move the selection by `step` rows and keep it in view.
    fn step(&mut self, step: isize, cx: &mut Context<Self>) {
        let at = self
            .rows
            .iter()
            .position(|row| Some(&row.item) == self.state.selected.as_ref());
        let to = match at {
            Some(at) => at.saturating_add_signed(step),
            None => 0,
        };
        let to = to.min(self.rows.len().saturating_sub(1));
        if let Some(row) = self.rows.get(to) {
            let item = row.item.clone();
            self.list_scroll.scroll_to_item(to, ScrollStrategy::Center);
            self.send([Msg::Select(item), Msg::Desk(DeskMsg::Follow)], cx);
        }
    }

    fn run_palette(&mut self, action: PaletteAction, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        match action {
            PaletteAction::Fleet => window.focus(&self.fleet_focus, cx),
            PaletteAction::Work => window.focus(&self.work_focus, cx),
            PaletteAction::Inspector => window.focus(&self.inspector_focus, cx),
            PaletteAction::Search => self.act(ShellAction::Edit(Field::Items), window, cx),
            PaletteAction::Close => {}
        }
    }

    fn palette_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        let actions = palette_actions(&self.palette_query, self.state.selected.is_some());
        match keys.key.as_str() {
            "escape" => self.palette_open = false,
            "up" => self.palette_selected = self.palette_selected.saturating_sub(1),
            "down" => {
                self.palette_selected =
                    (self.palette_selected + 1).min(actions.len().saturating_sub(1))
            }
            "enter" => {
                if let Some(action) = actions.get(self.palette_selected) {
                    self.run_palette(*action, window, cx);
                }
            }
            "backspace" => {
                self.palette_query.pop();
                self.palette_selected = 0;
            }
            "p" if keys.modifiers.platform => self.palette_open = false,
            _ if keys.modifiers.platform => return,
            _ => {
                if let Some(text) = &keys.key_char {
                    self.palette_query.push_str(text);
                    self.palette_selected = 0;
                }
            }
        }
        cx.notify();
        cx.stop_propagation();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette_open {
            return self.palette_key(event, window, cx);
        }
        if let Some(field) = self.field {
            if self.type_key(field, event, cx) {
                cx.stop_propagation();
                return;
            }
        }
        let keys = &event.keystroke;
        match (keys.modifiers.platform, keys.key.as_str()) {
            // An open screen scrolls; the list under it keeps its place.
            (false, "up") if self.pane.is_some() => self.pane_scroll.scroll_by(-SCROLL_STEP),
            (false, "down") if self.pane.is_some() => self.pane_scroll.scroll_by(SCROLL_STEP),
            (false, "escape") if self.pane.is_some() => {
                self.send([Msg::Desk(DeskMsg::ClosePane)], cx)
            }
            (false, "up") => self.step(-1, cx),
            (false, "down") => self.step(1, cx),
            (true, "p") => {
                self.palette_open = true;
                self.palette_query.clear();
                self.palette_selected = 0;
                window.focus(&self.root_focus, cx);
            }
            (true, "f") => self.act(ShellAction::Edit(Field::Items), window, cx),
            (true, "1") => window.focus(&self.fleet_focus, cx),
            (true, "2") => window.focus(&self.work_focus, cx),
            // No Inspector node exists while no item is selected.
            (true, "3") if self.state.selected.is_some() => window.focus(&self.inspector_focus, cx),
            _ => return,
        }
        cx.notify();
        cx.stop_propagation();
    }
}

fn palette_actions(query: &str, has_inspector: bool) -> Vec<PaletteAction> {
    let needle = query.to_lowercase();
    palette_entries(has_inspector)
        .into_iter()
        .filter(|(label, _, _)| label.to_lowercase().contains(&needle))
        .map(|(_, _, action)| action)
        .collect()
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            window.focus(&self.root_focus, cx);
            self.focused_once = true;
        }
        let weak = cx.weak_entity();
        let on: OnAction = Rc::new(move |action, window, cx| {
            // The window may close between the click and its handling.
            let _ = weak.update(cx, |this, cx| this.act(action, window, cx));
        });
        let state = &self.state;
        let search = |field| SearchText {
            text: self.field_text(field).to_string(),
            active: self.field == Some(field),
        };
        let feed = desk::feed_status(state);
        let status = feed.healthy.map(|healthy| TitleBarStatus::Stream {
            healthy,
            last_ingest: feed.age,
        });
        let sidebar = fleet_sidebar(
            &fleet_agents(&desk::agents(state), state.desk.agent.as_deref()),
            desk::counts(state),
            feed.healthy,
            feed.age,
            &search(Field::Agents),
            &on,
        );
        let items = match &self.pane {
            Some(pane) => pane_panel(pane.clone(), &self.pane_scroll, &on).into_any_element(),
            None => work_items_panel(
                WorkItems {
                    rows: self.rows.clone(),
                    selected: state.selected.as_ref(),
                    stage: state.desk.stage.label(),
                    sort: state.desk.sort.label(),
                    assign: desk::assign_label(state),
                    empty: if state.items.is_empty() {
                        "Reading the trace store…"
                    } else {
                        "No work items match"
                    },
                    notice: state.toast.as_ref().map(|t| (t.ok, t.text.clone())),
                    scroll: self.list_scroll.clone(),
                },
                &on,
            )
            .into_any_element(),
        };
        let detail = desk::inspector(state).map(|view| inspector(&view, state.desk.pane, &on));
        let title = title_bar(status, &search(Field::Items), &on);
        let zone = |focus: &FocusHandle, cx: &mut Context<Self>| {
            let handle = focus.clone();
            div().relative().h_full().track_focus(focus).on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.field = None;
                    window.focus(&handle, cx)
                }),
            )
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .text_color(rgb(TEXT))
            .track_focus(&self.root_focus)
            .child(title)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(
                        zone(&self.fleet_focus, cx)
                            .child(sidebar)
                            .when(self.fleet_focus.is_focused(window), |zone| {
                                zone.child(focus_ring())
                            }),
                    )
                    .child(
                        zone(&self.work_focus, cx)
                            .flex_1()
                            .min_w(px(0.0))
                            .child(items)
                            .when(self.work_focus.is_focused(window), |zone| {
                                zone.child(focus_ring())
                            }),
                    )
                    .when_some(detail, |body, detail| {
                        body.child(
                            zone(&self.inspector_focus, cx)
                                .child(detail)
                                .when(self.inspector_focus.is_focused(window), |zone| {
                                    zone.child(focus_ring())
                                }),
                        )
                    }),
            )
            .on_key_down(
                cx.listener(|this, event: &KeyDownEvent, window, cx| this.key(event, window, cx)),
            )
            .when(self.palette_open, |root| {
                let commands: Vec<PaletteCommand> = palette_entries(self.state.selected.is_some())
                    .into_iter()
                    .map(|(label, shortcut, _)| PaletteCommand {
                        label: label.into(),
                        shortcut: shortcut.into(),
                    })
                    .collect();
                root.child(command_palette(
                    &self.palette_query,
                    self.palette_selected,
                    &commands,
                ))
            })
    }
}

fn focus_ring() -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .border_3()
        .border_color(rgb(GOLD400).opacity(ALPHA_GOLD_FOCUS_RING))
}

/// `path` plus the folders `gh` and `spiral` are installed in. An app opened
/// from the Dock gets the system's bare `PATH`, which has neither.
fn tool_path(path: &str, home: &Path) -> String {
    let mut dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    for dir in [
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        home.join(".local/bin"),
        home.join(".spiral/current/bin"),
    ] {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs)
        .map(|joined| joined.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

fn main() {
    // Before any thread starts: the environment is process-wide.
    let home = std::env::var("HOME").unwrap_or_default();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", tool_path(&path, Path::new(&home)));

    application().run(move |cx: &mut App| {
        spiral_gpui::fonts::load(cx);
        gpui_component::init(cx);
        {
            let t = gpui_component::Theme::global_mut(cx);
            t.font_family = FONT_UI.into();
            t.mono_font_family = FONT_MONO.into();
            t.font_size = px(BODY_SIZE);
            t.colors.background = rgb(GROUND).into();
            t.colors.foreground = rgb(TEXT).into();
            t.colors.border = rgb(BORDER).into();
            t.colors.accent = rgb(GOLD400).into();
            t.colors.accent_foreground = rgb(ON_GOLD).into();
        }
        let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(Shell::new),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::tool_path;
    use std::path::Path;

    #[test]
    fn a_dock_launch_still_finds_the_tools() {
        let path = tool_path("/usr/bin:/bin", Path::new("/Users/me"));
        assert!(path.starts_with("/usr/bin:/bin:/opt/homebrew/bin"));
        assert!(path.ends_with("/Users/me/.spiral/current/bin"));
        assert_eq!(tool_path(&path, Path::new("/Users/me")), path);
    }
}
