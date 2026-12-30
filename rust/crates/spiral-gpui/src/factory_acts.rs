//! What the window does for the canvas's empty state, trigger chips, step
//! outputs and YAML panel width (#4959 W68, W51, W75, W55). The rules are
//! `spiral_core::factory_line`'s; this turns input into calls of them.

use std::time::Duration;

use gpui::{prelude::*, AnyElement, Task};
use spiral_core::factory_line::canvas::{self, Mode, Place};
use spiral_core::factory_line::outputs::{self, OutputAct};
use spiral_core::factory_line::trigger_modes;
use spiral_exec::connect::now;
use spiral_exec::line::overview::{overview, version_text, Overview};
use spiral_gpui::factory_panel;
use spiral_gpui::screens::factory::Act;
use spiral_gpui::screens::factory_overview::{factory_overview, View};
use spiral_gpui::screens::factory_start;
use spiral_gpui::screens::templates::Template;
use spiral_gpui::shell::OnAction;
use spiral_gpui::shell::ShellAction;
use spiral_store::line_templates;

use super::{Context, Field, KeyDownEvent, Screen, Shell, Window};

/// The overview while it stands over the canvas.
#[derive(Default)]
pub(crate) struct Over {
    read: Option<Result<Overview, String>>,
    scroll: gpui::ScrollHandle,
    /// Reads again while the overview shows.
    _task: Option<Task<()>>,
}

/// How often a shown overview reads again.
const EVERY: Duration = Duration::from_secs(5);

/// The canvas's chips by their keys.
const MODE_KEYS: [(&str, Mode); 3] = [
    ("e", Mode::Event),
    ("p", Mode::Polling),
    ("s", Mode::Schedule),
];

impl Shell {
    /// Read the person's own templates and the kept panel width.
    pub(crate) fn load_factory_extras(&mut self) {
        (self.templates, self.templates_error) = match line_templates::all(&self.home) {
            Ok(all) => (all, None),
            Err(error) => (
                Vec::new(),
                Some(format!("Your own templates cannot be read: {error}")),
            ),
        };
        match factory_panel::read(&self.home) {
            Ok(width) => self.panel_width = width,
            Err(error) => {
                self.toast = Some((
                    format!("The panel's width cannot be read: {error}"),
                    "It has its usual width.",
                ))
            }
        }
    }

    pub(crate) fn act_on_factory_more(&mut self, act: Act, cx: &mut Context<Self>) {
        match act {
            Act::Trigger(mode) => self.trigger_chip(mode, cx),
            Act::Output(at) => self.run_output(at, cx),
            Act::PanelWidth(width) => self.set_panel_width(width as f32),
            Act::ResetPanel => self.set_panel_width(factory_panel::DRAWN),
            Act::Overview => self.open_overview(cx),
            Act::CloseOverview => self.close_overview(),
            Act::RefreshOverview => self.open_overview(cx),
            Act::Restore(hash) => self.restore_version(hash, cx),
            _ => {}
        }
        cx.notify();
    }

    /// Show the overview, and read the line's runs and commits off the UI
    /// thread while it shows.
    fn open_overview(&mut self, cx: &mut Context<Self>) {
        self.close_settings();
        let home = self.home.clone();
        let Some(line) = self.factory() else {
            return;
        };
        let dir = line.dir.clone();
        let name = line.draft.line().name().to_string();
        let over = line.over.get_or_insert_with(Over::default);
        over._task = Some(cx.spawn(async move |this, cx| loop {
            let (from, at, name) = (home.clone(), dir.clone(), name.clone());
            let read = cx
                .background_executor()
                .spawn(async move { overview(&from, &at, &name) })
                .await;
            let shown = this.update(cx, |this, cx| {
                let screen = this.screen;
                let line = this.factory().filter(|line| line.dir == dir);
                let Some(over) = line.and_then(|line| line.over.as_mut()) else {
                    return false;
                };
                over.read = Some(read);
                cx.notify();
                screen == Screen::Factory
            });
            if !matches!(shown, Ok(true)) {
                return;
            }
            cx.background_executor().timer(EVERY).await;
        }));
    }

    fn close_overview(&mut self) {
        if let Some(line) = self.factory() {
            line.over = None;
        }
    }

    /// Put an earlier version on the canvas. The file stays as it is until
    /// the person saves, and undo brings back what was there.
    fn restore_version(&mut self, hash: String, cx: &mut Context<Self>) {
        let Some(line) = self.factory() else {
            return;
        };
        let dir = line.dir.clone();
        cx.spawn(async move |this, cx| {
            let from = dir.clone();
            let read = cx
                .background_executor()
                .spawn(async move { version_text(&from, &hash) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let line = this.factory().filter(|line| line.dir == dir);
                let Some(line) = line else {
                    return;
                };
                this.toast = Some(match read {
                    Ok(text) => {
                        line.draft.change(text);
                        line.draft.picked = None;
                        line.over = None;
                        (
                            "The earlier version is on the canvas".into(),
                            "Nothing is saved yet. Save blueprint writes it; undo takes it back.",
                        )
                    }
                    Err(why) => (
                        format!("That version cannot be read: {why}"),
                        "The line is as it was.",
                    ),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// The overview in the canvas's place, while it is open.
    pub(crate) fn overview_screen(&self, on: &OnAction) -> Option<AnyElement> {
        let line = self.shown_factory()?;
        let over = line.over.as_ref()?;
        let place = self.state.desk.place.as_deref().unwrap_or_default();
        let project = place.rsplit('/').next().unwrap_or(place);
        let view = View {
            project: project.to_string().into(),
            line: (!line.draft.is_empty()).then(|| {
                let name = line.draft.line().name();
                Template::of(true, name, line.draft.text())
            }),
            read: over.read.clone(),
            now: now(),
        };
        Some(factory_overview(&view, &over.scroll, on).into_any_element())
    }

    /// The overview's keys: ⏎ or esc for the canvas, F reads again, T opens
    /// the templates, a number restores that row, the arrows scroll.
    pub(crate) fn overview_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if event.keystroke.modifiers.modified() {
            return false;
        }
        let key = event.keystroke.key.as_str();
        let Some(over) = self.shown_factory().and_then(|line| line.over.as_ref()) else {
            return false;
        };
        match key {
            "escape" | "enter" | "o" => self.close_overview(),
            "f" => self.open_overview(cx),
            "t" => self.act(ShellAction::OpenTemplates, window, cx),
            "up" | "down" => {
                let by = if key == "up" { 80.0 } else { -80.0 };
                let mut at = over.scroll.offset();
                let most = over.scroll.max_offset().y;
                at.y = (at.y + gpui::px(by)).clamp(-most, gpui::px(0.0));
                over.scroll.set_offset(at);
            }
            _ => {
                let number = key.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
                let read = over.read.as_ref().and_then(|read| read.as_ref().ok());
                let row = number
                    .zip(read)
                    .and_then(|(at, read)| read.versions.get(at));
                let Some(hash) = row.map(|one| one.hash.clone()) else {
                    return false;
                };
                self.restore_version(hash, cx);
            }
        }
        cx.notify();
        true
    }

    fn set_panel_width(&mut self, width: f32) {
        if width == self.panel_width {
            return;
        }
        self.panel_width = width;
        if let Err(error) = factory_panel::write(&self.home, width) {
            self.toast = Some((
                format!("The panel's width was not kept: {error}"),
                "It holds until Spiral closes.",
            ));
        }
    }

    fn trigger_chip(&mut self, mode: Mode, cx: &mut Context<Self>) {
        let Some(line) = self.factory().filter(|line| !line.draft.is_empty()) else {
            return;
        };
        let shown = canvas::canvas(line.draft.line());
        let lit = shown
            .cards
            .iter()
            .any(|card| card.modes.iter().any(|(one, _)| *one == mode));
        if lit {
            line.draft.pick(Place::Trigger);
            self.act_on_factory(Act::ShowFile, cx);
            return;
        }
        let done = trigger_modes::add(line.draft.text(), mode).map(|text| {
            line.draft.change(text);
        });
        self.say_problem(done, "The line is as it was.");
    }

    /// The ways the open settings can change their step's outputs.
    pub(crate) fn output_actions(&self) -> Vec<OutputAct> {
        let open = self.settings.as_ref();
        let found = open.and_then(|open| {
            let line = self.factories.get(&open.project)?;
            Some(outputs::actions(line.draft.line(), open.place.step()?))
        });
        found.unwrap_or_default()
    }

    pub(crate) fn run_output(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(act) = self.output_actions().into_iter().nth(at) else {
            return;
        };
        // What is typed goes in first.
        if !self.apply_settings(cx) {
            return;
        }
        let Some(open) = &self.settings else {
            return;
        };
        let (Some(id), Some(line)) = (
            open.place.step().map(str::to_string),
            self.factories.get_mut(&open.project),
        ) else {
            return;
        };
        match outputs::run(&mut line.draft, &id, &act) {
            Ok(()) => {
                // A new condition opens its own settings, with its outputs.
                let new = line.draft.picked.clone();
                if let (OutputAct::AddCondition, Some(place)) = (&act, new) {
                    self.inspect(place, cx);
                } else {
                    self.field = None;
                    self.focus_setting(0, cx);
                }
            }
            Err(problem) => {
                if let Some(open) = &mut self.settings {
                    open.error = Some(problem.message);
                }
            }
        }
        cx.notify();
    }

    /// The canvas's keys that are not about its cards. True when one was.
    pub(crate) fn factory_more_key(
        &mut self,
        key: &str,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if key == "o" && self.screen == Screen::Factory {
            self.act_on_factory(Act::Overview, cx);
            return true;
        }
        let Some(line) = self.factory() else {
            return false;
        };
        if line.draft.is_empty() {
            let number = key.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            let entries = factory_start::entries(&self.templates);
            let chosen = number.and_then(|at| entries.get(at));
            let Some((own, id, _)) = chosen else {
                return false;
            };
            let act = ShellAction::UseTemplate(*own, id.to_string());
            self.act(act, window, cx);
            return true;
        }
        if let Some((_, mode)) = MODE_KEYS.iter().find(|(one, _)| *one == key) {
            self.act_on_factory(Act::Trigger(*mode), cx);
            return true;
        }
        let step = match key {
            "[" => -factory_panel::STEP,
            "]" => factory_panel::STEP,
            _ => return false,
        };
        // No wider than the canvas as it was last drawn.
        let canvas = f32::from(line.flow.bounds().size.width) / spiral_gpui::look::scale();
        let width = factory_panel::fit(self.panel_width + step, canvas);
        self.act_on_factory(Act::PanelWidth(width as u32), cx);
        true
    }

    /// Tab, ⏎ and space while the keys are on a way out's button. `None`
    /// when they are on a field.
    pub(crate) fn output_key(
        &mut self,
        key: &str,
        fields: usize,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let at = self.settings.as_ref().map_or(0, |open| open.at);
        let button = at.checked_sub(fields)?;
        match key {
            "enter" | "space" => self.run_output(button, cx),
            "tab" | "escape" => return None,
            _ => return Some(false),
        }
        Some(true)
    }

    /// The settings' focus stands on a button, which takes no letters.
    pub(crate) fn focus_output(&mut self, at: usize, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.settings {
            open.at = at;
            self.field = Some(Field::Setting);
        }
        cx.notify();
    }

    /// The buttons of the open settings, for the view.
    pub(crate) fn action_views(&self) -> Vec<spiral_gpui::screens::factory_controls::Action> {
        let fields = self.setting_fields().len();
        let at = self.settings.as_ref().map_or(0, |open| open.at);
        let keys = self.field == Some(Field::Setting);
        let all = self.output_actions().into_iter().enumerate();
        all.map(
            |(one, act)| spiral_gpui::screens::factory_controls::Action {
                label: act.label().into(),
                tip: act.about().into(),
                focused: keys && at == fields + one,
            },
        )
        .collect()
    }

    /// The templates a project without a line can start from.
    pub(crate) fn start_view(&self) -> factory_start::Start {
        let entries = factory_start::entries(&self.templates);
        factory_start::Start {
            all: entries
                .into_iter()
                .map(|(own, id, text)| spiral_gpui::screens::templates::Template::of(own, id, text))
                .collect(),
            error: self.templates_error.clone().map(Into::into),
        }
    }
}

/// What the screen's outputs list says.
pub(crate) fn listed(
    line: &spiral_core::factory_line::Line,
    id: &str,
) -> Vec<(gpui::SharedString, gpui::SharedString)> {
    let all = outputs::listing(line, id).into_iter();
    all.map(|(out, to)| (out.into(), to.into())).collect()
}

#[cfg(test)]
mod tests {
    use super::super::{Screen, Shell};
    use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext};
    use spiral_core::projects::ProjectFolder;
    use spiral_gpui::factory_file;
    use std::path::{Path, PathBuf};

    const LINE: &str = "version: 1
name: outs
trigger:
  type: prompt
steps:
  - id: build
    block: agent.coding
  - id: size
    block: flow.switch
    value: build.size
    cases: {small: ship}
    otherwise: done
  - id: ship
    block: gate.ci
";

    fn folder(name: &str, line: Option<&str>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("spiral-acts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(dir.join("work")).is_ok());
        if let Some(line) = line {
            assert!(factory_file::write(&dir.join("work"), line).is_ok());
        }
        dir
    }

    /// The app on this project, as it stands after a start.
    fn start<'a>(
        dir: &Path,
        cx: &'a mut TestAppContext,
    ) -> (gpui::Entity<Shell>, &'a mut VisualTestContext) {
        cx.update(gpui_component::init);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
        shell.update_in(cx, |shell, window, cx| {
            let folder = ProjectFolder {
                path: dir.join("work").to_string_lossy().into_owned(),
                ..Default::default()
            };
            shell.home = dir.join("home");
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.state.desk.place = Some("o/a".into());
            shell.open_factory(window, cx);
            window.focus(&shell.root_focus, cx);
        });
        cx.run_until_parked();
        (shell, cx)
    }

    fn click(cx: &mut VisualTestContext, part: &'static str, times: usize) {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(part);
        assert!(bounds.is_some(), "{part} is not drawn");
        let position = bounds.map(|bounds| bounds.center()).unwrap_or_default();
        for click_count in 1..=times {
            cx.simulate_event(gpui::MouseDownEvent {
                button: MouseButton::Left,
                position,
                click_count,
                ..Default::default()
            });
            cx.simulate_event(gpui::MouseUpEvent {
                button: MouseButton::Left,
                position,
                click_count,
                ..Default::default()
            });
            cx.run_until_parked();
        }
    }

    fn text(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> String {
        shell.update(cx, |shell, _| {
            let line = shell.factory();
            line.map(|line| line.draft.text().to_string())
                .unwrap_or_default()
        })
    }

    fn file(dir: &Path) -> Option<String> {
        factory_file::read(&dir.join("work")).ok().flatten()
    }

    #[gpui::test]
    fn a_new_project_is_empty_until_a_template_is_chosen(cx: &mut TestAppContext) {
        let dir = folder("empty", None);
        let (shell, window) = start(&dir, cx);
        assert!(window.debug_bounds("factory-start").is_some());
        assert!(window.debug_bounds("card-build").is_none());
        assert!(window.debug_bounds("factory-yaml-panel").is_none());
        assert_eq!(text(&shell, window), "");
        // Saving nothing is refused with the reason.
        window.simulate_keystrokes("cmd-s");
        let said = shell.read_with(window, |shell, _| shell.toast.clone());
        assert!(said.is_some_and(|(why, _)| why.contains("Choose a template")));
        assert_eq!(file(&dir), None);
        // The file's screen says there is no line, not that it is valid.
        shell.update(window, |shell, cx| {
            shell.act_on_factory(super::Act::ShowFile, cx);
        });
        window.run_until_parked();
        shell.update(window, |shell, cx| {
            shell.act_on_factory(super::Act::ShowCanvas, cx);
        });
        window.run_until_parked();
        // The fourth template by its number; nothing is written yet.
        window.simulate_keystrokes("4");
        window.run_until_parked();
        assert!(window.debug_bounds("card-build").is_some());
        assert!(window.debug_bounds("factory-start").is_none());
        assert_eq!(file(&dir), None);
        window.simulate_keystrokes("cmd-z");
        window.run_until_parked();
        assert!(window.debug_bounds("factory-start").is_some());
        // By mouse, then kept over a restart.
        click(window, "factory-start-3", 1);
        window.simulate_keystrokes("cmd-s");
        assert_eq!(file(&dir), Some(text(&shell, window)));
        let saved = text(&shell, window);
        let (again, window) = start(&dir, cx);
        assert_eq!(text(&again, window), saved);
        assert!(window.debug_bounds("factory-start").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn the_yaml_panel_keeps_the_width_it_was_given(cx: &mut TestAppContext) {
        let dir = folder("panel", Some(LINE));
        let width = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            let panel = cx.debug_bounds("factory-yaml-panel");
            panel.map_or(0.0, |panel| f32::from(panel.size.width))
        };
        let (_, window) = start(&dir, cx);
        assert_eq!(width(window), 560.0);
        let grip = window.debug_bounds("factory-panel-handle");
        let from = grip.map(|grip| grip.center()).unwrap_or_default();
        let (left, none) = (MouseButton::Left, Modifiers::default());
        window.simulate_mouse_down(from, left, none);
        for by in [20.0, 120.0, 140.0] {
            window.simulate_mouse_move(from - gpui::point(gpui::px(by), gpui::px(0.0)), left, none);
        }
        window.simulate_mouse_up(
            from - gpui::point(gpui::px(140.0), gpui::px(0.0)),
            left,
            none,
        );
        let dragged = width(window);
        assert!((dragged - 700.0).abs() < 6.0, "{dragged}");
        window.simulate_keystrokes("[");
        assert_eq!(width(window), dragged - 40.0);
        let (_, window) = start(&dir, cx);
        assert_eq!(width(window), dragged - 40.0);
        click(window, "factory-panel-handle", 2);
        assert_eq!(width(window), 560.0);
        window.simulate_keystrokes("]");
        assert_eq!(width(window), 600.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn a_case_and_a_condition_give_new_outputs(cx: &mut TestAppContext) {
        let dir = folder("outputs", Some(LINE));
        let (shell, window) = start(&dir, cx);
        click(window, "card-size", 2);
        assert!(window.debug_bounds("port-size-large").is_none());
        // ⇧Tab from the first field goes to the last button, then the case.
        window.simulate_keystrokes("shift-tab shift-tab");
        window.simulate_input("large");
        window.simulate_keystrokes("enter");
        window.run_until_parked();
        assert!(window.debug_bounds("port-size-large").is_some());
        // The same name again says why.
        window.simulate_input("large");
        window.simulate_keystrokes("enter");
        let error = shell.read_with(window, |shell, _| {
            shell.settings.as_ref().and_then(|open| open.error.clone())
        });
        assert!(error.is_some_and(|why| why.contains("already")));
        window.simulate_keystrokes("escape");
        // The second button takes the new case off, by keyboard.
        click(window, "card-size", 2);
        window.simulate_keystrokes("shift-tab enter");
        window.run_until_parked();
        assert!(window.debug_bounds("port-size-large").is_none());
        window.simulate_keystrokes("escape");
        click(window, "card-build", 2);
        click(window, "factory-output-0", 1);
        assert!(text(&shell, window).contains("flow.switch\n    value: build.verdict"));
        assert!(window.debug_bounds("port-switch-approved").is_some());
        window.simulate_keystrokes("cmd-s");
        let (again, window) = start(&dir, cx);
        assert!(window.debug_bounds("port-switch-approved").is_some());
        assert!(text(&again, window).contains("id: switch"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn the_trigger_chips_say_and_set_how_the_line_starts(cx: &mut TestAppContext) {
        let dir = folder("chips", Some(LINE));
        let (shell, window) = start(&dir, cx);
        click(window, "factory-mode-schedule", 1);
        assert!(text(&shell, window).contains("schedule"));
        window.simulate_keystrokes("p");
        assert!(text(&shell, window).contains("every: 1m"));
        // A lit chip changes nothing: it opens the file.
        let before = text(&shell, window);
        click(window, "factory-mode-schedule", 1);
        assert_eq!(text(&shell, window), before);
        let screen = shell.read_with(window, |shell, _| shell.screen);
        assert!(screen == Screen::FactoryFile);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
