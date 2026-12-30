//! The window's side of the View, Tab and Blocks lines: zoom and compact
//! mode, finding and bookmarking in the Terminal's blocks, the jump to a
//! block's end and the order of the sidebar's sessions.

use gpui::{Context, KeyDownEvent, Window};
use spiral_core::terminal_blocks::Hit;
use spiral_gpui::look::{self, Look};
use spiral_gpui::menus::Command;
use spiral_gpui::screens::factory::Act;
use spiral_gpui::screens::find_bar::{self, View};
use spiral_gpui::shell::{Field, PaneView};

use super::{Screen, Shell};

/// The search under way in the Terminal.
#[derive(Debug, Clone, Default)]
pub(crate) struct Finding {
    pub words: String,
    /// Looking in the selected blocks only.
    in_block: bool,
    /// The match shown, as a place among the hits.
    at: usize,
}

impl Shell {
    pub(crate) fn view_command(
        &mut self,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toast = None;
        cx.notify();
        match command {
            Command::CompactMode => self.choose_look(|look| look.compact = !look.compact, cx),
            // On the canvas these keys are the canvas's own zoom.
            Command::ZoomIn | Command::ZoomOut | Command::ZoomReset
                if self.screen == Screen::Factory =>
            {
                let act = match command {
                    Command::ZoomIn => Act::ZoomIn,
                    Command::ZoomOut => Act::ZoomOut,
                    _ => Act::ZoomReset,
                };
                self.act_on_factory(act, cx);
            }
            Command::ZoomIn => self.choose_look(|look| look.zoom = look.closer(), cx),
            Command::ZoomOut => self.choose_look(|look| look.zoom = look.farther(), cx),
            Command::ZoomReset => self.choose_look(|look| look.zoom = Look::DEFAULT.zoom, cx),
            Command::FindInTerminal => self.open_find(false, window, cx),
            Command::FindInBlock => self.open_find(true, window, cx),
            Command::BookmarkBlock | Command::PreviousBookmark | Command::NextBookmark => {
                self.bookmark(command, window, cx)
            }
            Command::JumpToBottom => match self.blocks_cut() {
                Some(card) => self.jump_to_bottom(card, cx),
                None => self.toast = Some(("No block is cut off".into(), "All ends are in view.")),
            },
            Command::MoveTabUp => self.move_tab(true, cx),
            Command::MoveTabDown => self.move_tab(false, cx),
            _ => {}
        }
    }

    /// Change how the app looks and keep it. A file that does not take it
    /// leaves everything as it is, and says so.
    fn choose_look(&mut self, change: impl FnOnce(&mut Look), cx: &mut Context<Self>) {
        if let Err(why) = look::change(&self.home, change) {
            self.toast = Some((why, "The choice is not saved, so nothing changed."));
        }
        // The Settings window shows it too.
        cx.refresh_windows();
    }

    /// Before a frame is painted: the zoom for what is sized in ems, the
    /// lists measured again after a change, and one more frame when the
    /// block that is cut off is not the one the button was drawn for.
    pub(crate) fn follow_look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.set_rem_size(look::px(16.0));
        let look = look::current();
        if self.drawn_look != look {
            self.drawn_look = look;
            self.blocks_scroll.remeasure();
            self.talk_scroll.remeasure();
            self.pane_scroll.remeasure();
            self.changes_scroll.remeasure();
            self.list_scroll.remeasure();
        }
        let drawn = self.blocks_cut();
        cx.on_next_frame(window, move |this, _, cx| {
            if this.blocks_cut() != drawn {
                cx.notify();
            }
        });
    }

    /// The block of the shown session whose end is out of sight.
    fn blocks_cut(&self) -> Option<usize> {
        if !look::current().jump {
            return None;
        }
        match self.screen {
            Screen::Terminal => self.blocks_view.as_ref().and(self.blocks_scroll.cut_card()),
            Screen::NewConversation => self.talk_view.as_ref().and(self.talk_scroll.cut_card()),
            _ => None,
        }
    }

    pub(crate) fn jump_to_bottom(&mut self, card: usize, cx: &mut Context<Self>) {
        match self.screen {
            Screen::Terminal => self.blocks_scroll.scroll_to_edge(card, true),
            _ => self.talk_scroll.scroll_to_edge(card, true),
        }
        cx.notify();
    }

    /// Say why a block command has nothing to act on. `true` when it has.
    fn has_block(&mut self, selected: bool) -> bool {
        if self.blocks.is_empty() {
            self.toast = Some((
                "No block yet".into(),
                "Run a command in the Terminal first.",
            ));
        } else if selected && self.blocks.picked().is_none() {
            self.toast = Some((
                "No block is selected".into(),
                "Select one with ⌘↑ or from the Blocks menu.",
            ));
        }
        self.toast.is_none()
    }

    fn bookmark(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        let marks = command == Command::BookmarkBlock;
        if !self.has_block(marks) {
            return;
        }
        if self.screen != Screen::Terminal {
            self.show(Screen::Terminal, window, cx);
        }
        if marks {
            self.blocks.toggle_bookmark();
        } else if !self
            .blocks
            .pick_bookmark(command == Command::PreviousBookmark)
        {
            self.toast = Some(("No bookmarked block".into(), "Mark a selected one with ⌘B."));
            return;
        }
        self.refresh_blocks(cx);
        if let Some(picked) = self.blocks.picked() {
            self.blocks_scroll.reveal(*picked.start());
        }
    }

    /// Open the find line, or bring the keys back to it.
    fn open_find(&mut self, in_block: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_block(in_block) {
            return;
        }
        if self.screen != Screen::Terminal {
            self.show(Screen::Terminal, window, cx);
        }
        let words = self.find.take().map(|find| find.words).unwrap_or_default();
        self.edits
            .insert(Field::Find, spiral_gpui::fields::Edit::at_end(&words));
        self.find = Some(Finding {
            words,
            in_block,
            at: 0,
        });
        self.field = Some(Field::Find);
        window.focus(&self.root_focus, cx);
        self.look_for_newest(cx);
    }

    pub(crate) fn close_find(&mut self, cx: &mut Context<Self>) {
        if self.find.take().is_some() {
            if self.field == Some(Field::Find) {
                self.field = Some(Field::Command);
            }
            self.refresh_blocks(cx);
        }
    }

    pub(crate) fn find_words(&self) -> &str {
        self.find.as_ref().map_or("", |find| &find.words)
    }

    pub(crate) fn set_find_words(&mut self, words: String, cx: &mut Context<Self>) {
        if let Some(find) = &mut self.find {
            find.words = words;
            self.look_for_newest(cx);
        }
    }

    /// Show the newest match: a search starts at the end of the output.
    fn look_for_newest(&mut self, cx: &mut Context<Self>) {
        let last = self.hits().len().saturating_sub(1);
        if let Some(find) = &mut self.find {
            find.at = last;
        }
        self.show_hit(cx);
    }

    fn hits(&self) -> Vec<Hit> {
        let Some(find) = &self.find else {
            return Vec::new();
        };
        let within = match find.in_block {
            true => match self.blocks.picked() {
                Some(picked) => Some(picked),
                None => return Vec::new(),
            },
            false => None,
        };
        self.blocks.find(&find.words, within)
    }

    fn show_hit(&mut self, cx: &mut Context<Self>) {
        self.refresh_blocks(cx);
        let at = self.find.as_ref().map_or(0, |find| find.at);
        if let Some(hit) = self.hits().get(at) {
            self.blocks_scroll.scroll_to_line(hit.block, hit.line);
        }
    }

    /// Put what the search found on the Terminal's cards.
    pub(crate) fn marked(&self, mut view: PaneView) -> PaneView {
        view.found = self.hits();
        let at = self.find.as_ref().map_or(0, |find| find.at);
        view.shown = view
            .found
            .get(at.min(view.found.len().saturating_sub(1)))
            .copied();
        view
    }

    pub(crate) fn find_view(&self) -> Option<View> {
        let find = self.find.as_ref()?;
        let count = self.hits().len();
        let said = if find.in_block && self.blocks.picked().is_none() {
            "No block is selected".to_string()
        } else if find.words.is_empty() {
            "Type to search".to_string()
        } else if count == 0 {
            "No matches".to_string()
        } else {
            format!("{} of {count}", find.at.min(count - 1) + 1)
        };
        Some(View {
            words: self.search_text(Field::Find),
            in_block: find.in_block,
            said,
        })
    }

    pub(crate) fn act_on_find(&mut self, act: find_bar::Act, cx: &mut Context<Self>) {
        let count = self.hits().len();
        let Some(find) = &mut self.find else {
            return;
        };
        let at = find.at.min(count.saturating_sub(1));
        find.at = match act {
            find_bar::Act::Close => return self.close_find(cx),
            _ if count == 0 => 0,
            find_bar::Act::Previous => (at + count - 1) % count,
            find_bar::Act::Next => (at + 1) % count,
        };
        self.show_hit(cx);
    }

    /// The find line's own keys; `false` leaves the key to the field.
    pub(crate) fn find_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        let act = match keys.key.as_str() {
            "enter" if keys.modifiers.shift => find_bar::Act::Previous,
            "enter" => find_bar::Act::Next,
            "escape" => find_bar::Act::Close,
            _ => return false,
        };
        self.act_on_find(act, cx);
        true
    }

    /// Move the current session up or down among its project's.
    fn move_tab(&mut self, up: bool, cx: &mut Context<Self>) {
        self.keep_history(cx);
        let own = self.own_sessions();
        let done = match (self.state.desk.place.as_deref(), self.current_tab()) {
            (Some(project), Some(id)) => self.tab_order.step(&own, project, id, up),
            _ => Err("Ask the agent or run a command in a project first."),
        };
        match done {
            Ok(()) => self.state.desk.own = self.own_sessions(),
            Err(why) => self.toast = Some(("The tab stays where it is".into(), why)),
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use spiral_core::projects::ProjectFolder;
    use spiral_gpui::look::{self, Look};
    use spiral_gpui::menus::{native, Command, MenuCommand};

    use super::super::{Screen, Shell};

    /// A window on the Terminal, with a home of its own.
    fn window<'a>(
        cx: &'a mut TestAppContext,
        name: &str,
    ) -> (
        gpui::Entity<Shell>,
        &'a mut VisualTestContext,
        std::path::PathBuf,
    ) {
        let home =
            std::env::temp_dir().join(format!("spiral-viewing-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(look::load(&home), None);
        cx.update(gpui_component::init);
        cx.update(native::bind);
        let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
        let kept = home.clone();
        shell.update_in(cx, |shell, window, cx| {
            shell.home = kept;
            shell.show(Screen::Terminal, window, cx);
        });
        cx.run_until_parked();
        (shell, cx, home)
    }

    fn run(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext, command: &str, out: &[&str]) {
        shell.update(cx, |shell, cx| {
            let turn = shell.blocks.start(command, None, 0).unwrap_or_default();
            let lines: Vec<String> = out.iter().map(|line| line.to_string()).collect();
            shell.blocks.hear(turn, &lines, 0);
            shell.blocks.end(turn, Ok(()), 0);
            shell.refresh_blocks(cx);
        });
        cx.run_until_parked();
    }

    /// Scroll to the first block's top. A test window paints no next frame
    /// of its own, so ask for the second one a real window would.
    fn to_the_top(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) {
        shell.update(cx, |shell, cx| {
            shell.blocks_scroll.scroll_to_edge(0, false);
            cx.notify();
        });
        cx.run_until_parked();
        shell.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }

    fn menu(cx: &mut VisualTestContext, command: Command) {
        cx.dispatch_action(MenuCommand(command));
        cx.run_until_parked();
    }

    fn said(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> String {
        shell.read_with(cx, |shell, _| {
            let toast = shell.toast.as_ref();
            toast.map(|toast| toast.0.clone()).unwrap_or_default()
        })
    }

    fn find_said(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> Option<String> {
        shell.read_with(cx, |shell, _| shell.find_view().map(|view| view.said))
    }

    fn click(cx: &mut VisualTestContext, part: &'static str) {
        let at = cx.debug_bounds(part).map(|bounds| bounds.center());
        assert!(at.is_some(), "{part} is not drawn");
        cx.simulate_click(at.unwrap_or_default(), Modifiers::default());
        cx.run_until_parked();
    }

    fn height(cx: &mut VisualTestContext, part: &'static str) -> f32 {
        cx.debug_bounds(part)
            .map_or(0.0, |bounds| f32::from(bounds.size.height))
    }

    #[gpui::test]
    fn the_view_lines_zoom_and_compact_and_are_kept(cx: &mut TestAppContext) {
        let (_, cx, home) = window(cx, "zoom");
        let drawn = height(cx, "projects-panel");
        cx.simulate_keystrokes("cmd-=");
        assert_eq!(look::current().zoom, 110);
        cx.simulate_keystrokes("cmd-= cmd--");
        assert_eq!(look::current().zoom, 110);
        menu(cx, Command::ZoomOut);
        menu(cx, Command::ZoomOut);
        assert_eq!(look::current().zoom, 90);
        cx.simulate_keystrokes("cmd-0");
        assert_eq!(look::current().zoom, 100);
        assert_eq!(height(cx, "projects-panel"), drawn);
        menu(cx, Command::ZoomIn);
        menu(cx, Command::CompactMode);
        // A restart reads the same.
        assert_eq!(look::load(std::path::Path::new("/no/such/home")), None);
        assert_eq!(look::current(), Look::DEFAULT);
        assert_eq!(look::load(&home), None);
        assert_eq!((look::current().zoom, look::current().compact), (110, true));
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn a_file_that_does_not_read_keeps_the_look_and_says_so(cx: &mut TestAppContext) {
        let (shell, cx, home) = window(cx, "broken");
        assert!(std::fs::create_dir_all(&home).is_ok());
        assert!(std::fs::write(home.join("settings.json"), "{").is_ok());
        menu(cx, Command::CompactMode);
        assert!(!look::current().compact);
        assert!(said(&shell, cx).starts_with("settings.json"));
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn dividers_compact_and_the_jump_button_follow_their_settings(cx: &mut TestAppContext) {
        let (shell, cx, home) = window(cx, "blocks");
        let tall: Vec<String> = (0..200).map(|n| format!("line {n}")).collect();
        let tall: Vec<&str> = tall.iter().map(String::as_str).collect();
        run(&shell, cx, "one", &["a"]);
        run(&shell, cx, "tall", &tall);
        to_the_top(&shell, cx);
        assert!(cx.debug_bounds("block-divider-0").is_some());
        assert!(cx.debug_bounds("tipped-jump-to-bottom").is_some());
        click(cx, "jump-to-bottom");
        assert!(cx.debug_bounds("jump-to-bottom").is_none(), "its end shows");

        for turned in [
            |look: &mut Look| look.dividers = false,
            |look: &mut Look| look.jump = false,
        ] {
            assert_eq!(look::change(&home, turned), Ok(()));
        }
        to_the_top(&shell, cx);
        assert!(cx.debug_bounds("block-divider-0").is_none());
        assert!(cx.debug_bounds("jump-to-bottom").is_none());
        menu(cx, Command::JumpToBottom);
        assert_eq!(said(&shell, cx), "No block is cut off");
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn the_terminal_is_searched_whole_or_in_the_selected_block(cx: &mut TestAppContext) {
        let (shell, cx, home) = window(cx, "find");
        cx.simulate_keystrokes("cmd-f");
        assert_eq!(said(&shell, cx), "No block yet");
        run(&shell, cx, "first", &["needle", "hay"]);
        run(&shell, cx, "second", &["a needle", "needle"]);
        menu(cx, Command::FindInBlock);
        assert_eq!(said(&shell, cx), "No block is selected");

        cx.simulate_keystrokes("cmd-f");
        assert_eq!(find_said(&shell, cx).as_deref(), Some("Type to search"));
        cx.simulate_input("needle");
        assert_eq!(find_said(&shell, cx).as_deref(), Some("3 of 3"));
        assert!(cx.debug_bounds("found-shown").is_some());
        cx.simulate_keystrokes("enter");
        assert_eq!(find_said(&shell, cx).as_deref(), Some("1 of 3"));
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(find_said(&shell, cx).as_deref(), Some("3 of 3"));
        click(cx, "find-previous");
        assert_eq!(find_said(&shell, cx).as_deref(), Some("2 of 3"));
        click(cx, "find-next");
        assert_eq!(find_said(&shell, cx).as_deref(), Some("3 of 3"));
        cx.simulate_input("zz");
        assert_eq!(find_said(&shell, cx).as_deref(), Some("No matches"));
        cx.simulate_keystrokes("escape");
        assert_eq!(find_said(&shell, cx), None);

        // With the older block selected, ⌘F looks in it alone.
        cx.simulate_keystrokes("cmd-up cmd-up cmd-f");
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("needle");
        assert_eq!(find_said(&shell, cx).as_deref(), Some("1 of 1"));
        click(cx, "find-close");
        assert_eq!(find_said(&shell, cx), None);
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn a_selected_block_is_bookmarked_and_gone_back_to(cx: &mut TestAppContext) {
        let (shell, cx, home) = window(cx, "bookmark");
        run(&shell, cx, "first", &[]);
        run(&shell, cx, "second", &[]);
        cx.simulate_keystrokes("cmd-b");
        assert_eq!(said(&shell, cx), "No block is selected");
        cx.simulate_keystrokes("cmd-alt-up");
        assert_eq!(said(&shell, cx), "No bookmarked block");
        cx.simulate_keystrokes("cmd-up cmd-up cmd-b cmd-down");
        assert_eq!(picked(&shell, cx), Some(1));
        cx.simulate_keystrokes("cmd-alt-up");
        assert_eq!(picked(&shell, cx), Some(0));
        shell.read_with(cx, |shell, _| {
            assert!(shell.blocks.cards(0)[0].meta.contains("bookmarked"));
        });
        menu(cx, Command::BookmarkBlock);
        shell.read_with(cx, |shell, _| {
            assert!(!shell.blocks.cards(0)[0].meta.contains("bookmarked"));
        });
        let _ = std::fs::remove_dir_all(home);
    }

    fn picked(shell: &gpui::Entity<Shell>, cx: &mut VisualTestContext) -> Option<usize> {
        shell.read_with(cx, |shell, _| {
            shell.blocks.picked().map(|picked| *picked.start())
        })
    }

    #[gpui::test]
    fn the_current_tab_moves_up_and_down_the_sidebar(cx: &mut TestAppContext) {
        let (shell, cx, home) = window(cx, "tabs");
        menu(cx, Command::MoveTabUp);
        assert_eq!(said(&shell, cx), "The tab stays where it is");
        shell.update(cx, |shell, cx| {
            let folder = ProjectFolder {
                path: "/no/such/a".into(),
                ..Default::default()
            };
            shell.state.desk.folders.insert("o/a".into(), folder);
            shell.state.desk.folders_read = true;
            shell.state.desk.place = Some("o/a".into());
            assert!(shell.talk.ask("one", false, 0).is_some());
            shell.talk.stop();
            cx.notify();
        });
        run(&shell, cx, "ls", &[]);
        let names = |cx: &mut VisualTestContext| {
            shell.read_with(cx, |shell, _| {
                let own = shell.own_sessions();
                own.into_iter().map(|one| one.name).collect::<Vec<_>>()
            })
        };
        assert_eq!(names(cx), ["one", "Terminal"]);
        cx.simulate_keystrokes("ctrl-shift-left");
        assert_eq!(names(cx), ["Terminal", "one"]);
        cx.simulate_keystrokes("ctrl-shift-left");
        assert_eq!(said(&shell, cx), "The tab stays where it is");
        menu(cx, Command::MoveTabDown);
        assert_eq!(names(cx), ["one", "Terminal"]);
        let _ = std::fs::remove_dir_all(home);
    }
}
