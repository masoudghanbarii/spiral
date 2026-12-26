//! The Settings window: a window of its own beside the main one, as the Kite
//! frame "Settings - Pop-up window" draws it. It never blocks the main window.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    div, px, rgb, size, App, Bounds, ClipboardItem, Context, FocusHandle, KeyDownEvent, Pixels,
    SharedString, Size, Task, Window, WindowHandle, WindowOptions,
};
use spiral_core::settings_tabs::{self, SettingsTab};

use crate::caret::{Blink, Typing};
use crate::fields::{Edit, Step};
use crate::menus::{Command, MenuCommand};
use crate::screens::settings::{settings, View};
use crate::shell::{toast, window_options, Chrome, OnAction, SearchText, ShellAction};
use crate::theme::{GROUND, TEXT};

/// As large as the frame draws it.
pub const SIZE: Size<Pixels> = Size {
    width: px(1000.0),
    height: px(788.0),
};

/// Runs a command that is not this window's own, such as "Open Terminal".
pub type Forward = Rc<dyn Fn(Command, &mut App)>;

pub struct SettingsWindow {
    tab: SettingsTab,
    query: String,
    edit: Edit,
    /// The keyboard types into the search.
    searching: bool,
    blink: Blink<()>,
    toast: Option<(SharedString, SharedString)>,
    focus: FocusHandle,
    forward: Forward,
}

/// Open the window, at the tab `tab` names once it is up.
pub fn open(
    tab: impl FnOnce(&mut App) -> SettingsTab + 'static,
    forward: Forward,
    cx: &mut App,
) -> Task<gpui::Result<WindowHandle<SettingsWindow>>> {
    let options = WindowOptions {
        window_min_size: Some(size(px(760.0), px(480.0))),
        ..window_options("Settings", Bounds::centered(None, SIZE, cx))
    };
    cx.open_window(options, move |window, cx| {
        let tab = tab(cx);
        let view = cx.new(|cx| SettingsWindow::new(tab, forward, cx));
        window.focus(&view.read(cx).focus.clone(), cx);
        view
    })
}

impl SettingsWindow {
    fn new(tab: SettingsTab, forward: Forward, cx: &mut Context<Self>) -> Self {
        Self {
            tab,
            query: String::new(),
            edit: Edit::default(),
            searching: false,
            blink: Blink::default(),
            toast: None,
            focus: cx.focus_handle(),
            forward,
        }
    }

    pub fn tab(&self) -> SettingsTab {
        self.tab
    }

    /// Show `tab`, whatever the search left.
    pub fn show(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.stop_search();
        self.toast = None;
        cx.notify();
    }

    /// Say something over the page.
    pub fn say(
        &mut self,
        title: impl Into<SharedString>,
        body: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.toast = Some((title.into(), body.into()));
        cx.notify();
    }

    fn stop_search(&mut self) {
        self.searching = false;
        self.query.clear();
        self.edit = Edit::default();
    }

    fn act(&mut self, action: ShellAction, window: &mut Window, cx: &mut Context<Self>) {
        self.toast = None;
        cx.notify();
        match action {
            ShellAction::Menu(command) => self.run(command, window, cx),
            ShellAction::SearchSettings => {
                self.searching = true;
                window.focus(&self.focus, cx);
            }
            ShellAction::Copy(words) => {
                cx.write_to_clipboard(ClipboardItem::new_string(words.to_string()));
                self.say("Copied", words, cx);
            }
            ShellAction::NotBuilt(what) => {
                let (title, body) = crate::shell::not_built(&what);
                self.say(title, body, cx);
            }
            // The page sends nothing else.
            _ => {}
        }
    }

    fn run(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        match command {
            Command::Settings(tab) => self.show(tab, cx),
            Command::CloseWindow => window.remove_window(),
            Command::Minimize => window.minimize_window(),
            Command::Zoom => window.zoom_window(),
            Command::FullScreen => window.toggle_fullscreen(),
            Command::Undo
            | Command::Redo
            | Command::Cut
            | Command::Copy
            | Command::Paste
            | Command::SelectAll => {
                if self.searching && self.edit.run(command, &mut self.query, cx) {
                    cx.notify();
                }
            }
            Command::ClearField => {
                self.query.clear();
                self.edit = Edit::default();
                cx.notify();
            }
            _ => {
                let forward = self.forward.clone();
                // This window is at work until the command has left it.
                cx.defer(move |cx| forward(command, cx));
            }
        }
    }

    /// `false` leaves the key to the bound commands.
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        let command = keys.modifiers.platform;
        let had_toast = self.toast.take().is_some();
        cx.notify();
        match keys.key.as_str() {
            "escape" if had_toast => {}
            "escape" if self.searching => self.stop_search(),
            "escape" => window.remove_window(),
            // The window is up: ⌘, has nothing left to open.
            "," if command => {}
            "f" if command => self.searching = true,
            "up" | "down" => {
                let step = if keys.key == "up" { -1 } else { 1 };
                if let Some(tab) = settings_tabs::step(&self.query, self.tab, step) {
                    self.tab = tab;
                }
            }
            "enter" => self.searching = false,
            _ if self.searching => {
                if let Some(step) = Step::of(&keys.key, keys.modifiers.alt, command) {
                    self.edit.move_by(step, keys.modifiers.shift, &self.query);
                } else {
                    return self.edit.take(&mut self.query, keys);
                }
            }
            _ => return false,
        }
        true
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let typing = self
            .searching
            .then(|| Typing::new((), &self.query, Some((self.edit.caret, self.edit.anchor))));
        self.blink
            .follow(typing, |this: &mut Self| &mut this.blink, window, cx);
        let weak = cx.weak_entity();
        let on: OnAction = Rc::new(move |action, window, cx| {
            // The window may close between the click and its run.
            let _ = weak.update(cx, |this, cx| this.act(action, window, cx));
        });
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .text_color(rgb(TEXT))
            .track_focus(&self.focus)
            .when(self.searching, |root| root.key_context("TextField"))
            .on_action(
                cx.listener(|this, action: &MenuCommand, window, cx| {
                    this.run(action.0, window, cx)
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.key(event, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(settings(
                Chrome::Native,
                &View {
                    version: Some(concat!("v", env!("CARGO_PKG_VERSION")).into()),
                    tab: self.tab,
                    search: SearchText {
                        text: self.query.clone(),
                        active: self.searching,
                        caret: self.edit.caret,
                        anchor: self.edit.anchor,
                        caret_dark: self.blink.dark(),
                    },
                },
                &on,
            ))
            .children(
                self.toast
                    .clone()
                    .map(|(title, body)| toast(title, body, &on)),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::*;

    type Sent = Rc<RefCell<Vec<Command>>>;

    fn window(
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<SettingsWindow>, Sent, &mut VisualTestContext) {
        cx.update(gpui_component::init);
        cx.update(crate::menus::native::bind);
        let sent = Sent::default();
        let forward: Forward = {
            let sent = sent.clone();
            Rc::new(move |command, _| sent.borrow_mut().push(command))
        };
        let (view, cx) = cx.add_window_view(|window, cx| {
            let view = SettingsWindow::new(SettingsTab::Account, forward, cx);
            window.focus(&view.focus, cx);
            view
        });
        cx.run_until_parked();
        (view, sent, cx)
    }

    fn tab(view: &gpui::Entity<SettingsWindow>, cx: &VisualTestContext) -> SettingsTab {
        view.read_with(cx, |view, _| view.tab())
    }

    #[gpui::test]
    fn the_keys_step_through_the_tabs_and_search_them(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        cx.simulate_keystrokes("down");
        assert_eq!(tab(&view, cx), SettingsTab::SpiralAgent);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("priv");
        cx.simulate_keystrokes("down");
        assert_eq!(tab(&view, cx), SettingsTab::Privacy);
        cx.simulate_keystrokes("cmd-a cmd-c");
        let held = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(held.as_deref(), Some("priv"));
        cx.simulate_keystrokes("backspace cmd-z escape");
        view.read_with(cx, |view, _| {
            assert!(view.query.is_empty() && !view.searching);
        });
        assert_eq!(tab(&view, cx), SettingsTab::Privacy, "the tab stays");
    }

    #[gpui::test]
    fn escape_closes_what_was_said_and_then_the_window(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        view.update_in(cx, |view, window, cx| {
            view.act(ShellAction::NotBuilt("Log out".into()), window, cx)
        });
        view.read_with(cx, |view, _| assert!(view.toast.is_some()));
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| assert!(view.toast.is_none()));
        assert_eq!(cx.windows().len(), 1);
        cx.simulate_keystrokes("escape");
        assert!(cx.windows().is_empty());
    }

    #[gpui::test]
    fn a_command_of_the_main_window_goes_there(cx: &mut TestAppContext) {
        let (view, sent, cx) = window(cx);
        cx.dispatch_action(MenuCommand(Command::FocusTerminal));
        cx.dispatch_action(MenuCommand(Command::Settings(SettingsTab::About)));
        cx.run_until_parked();
        assert_eq!(*sent.borrow(), [Command::FocusTerminal]);
        assert_eq!(tab(&view, cx), SettingsTab::About);
    }

    #[gpui::test]
    fn the_version_on_the_about_page_can_be_copied(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        view.update(cx, |view, cx| view.show(SettingsTab::About, cx));
        cx.run_until_parked();
        // Under the logo: 44 of title bar, 36 and 34 of space, 76 of logo, 18
        // of space and half a line.
        let width = cx.update(|window, _| f32::from(window.viewport_size().width));
        let at = gpui::point(px(230.0 + (width - 230.0) / 2.0), px(216.0));
        cx.simulate_click(at, Modifiers::default());
        let held = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            held.as_deref(),
            Some(concat!("v", env!("CARGO_PKG_VERSION")))
        );
    }
}
