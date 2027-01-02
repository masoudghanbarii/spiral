//! Matrix rows of the shell and canvas slices (#4959) that no test held:
//! the drawn keys, what a line says with nothing to act on, and the words
//! under the pointer. None of it stands in for a click-through.

use gpui::{
    Entity, Modifiers, MouseButton, NavigationDirection, TestAppContext, VisualTestContext,
};
use spiral_core::factory_line::canvas::Place;
use spiral_core::settings_tabs::SettingsTab;
use spiral_gpui::menus::{native, Command, MenuCommand};
use spiral_gpui::shell::{PaletteAction, ShellAction};

use super::shell_tests::{act, click, command, projects, says, window};
use super::{PaletteMode, Screen, Shell, CHANGELOG_URL};

fn clipboard(cx: &mut VisualTestContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|item| item.text())
}

/// Rest the pointer on a drawn part and read what comes up.
pub(super) fn tip(cx: &mut VisualTestContext, part: &'static str, words: &'static str) {
    let at = cx.debug_bounds(part);
    assert!(at.is_some(), "{part} is not drawn");
    let at = at.map(|bounds| bounds.center()).unwrap_or_default();
    // Off and back: a tooltip that is up does not give way.
    for to in [gpui::point(gpui::px(1.0), gpui::px(1.0)), at] {
        cx.simulate_mouse_move(to, None, Modifiers::default());
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
    }
    let shown: &'static str = format!("tip: {words}").leak();
    assert!(cx.debug_bounds(shown).is_some(), "{shown}");
}

/// A Terminal with one command that ran.
fn ran(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    shell.update_in(cx, |shell, window, cx| {
        let turn = shell.blocks.start("echo hi", None, 1).unwrap_or(0);
        let ended = ["hi".to_string(), "\u{1e}0\u{1e}/tmp".to_string()];
        shell.blocks.hear(turn, &ended, 2);
        shell.show(Screen::Terminal, window, cx);
        shell.refresh_blocks(cx);
    });
    cx.run_until_parked();
}

/// MI6 to MI18, MI46, MI47, MI64, MI69 to MI78, MI81, MI83, MI87: on a
/// fresh home each line says why it does nothing.
#[gpui::test]
fn a_line_with_nothing_to_act_on_says_why(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    for wanted in [
        Command::ClearBlocks,
        Command::CopyBlock,
        Command::CopyCommand,
        Command::CopyOutput,
        Command::PreviousBlock,
        Command::NextBlock,
        Command::AllBlocks,
        Command::BlockTop,
        Command::BlockBottom,
        Command::AttachBlocks,
        Command::FindInTerminal,
        Command::FindInBlock,
        Command::BookmarkBlock,
        Command::RenameTab,
        Command::CloseTab,
        Command::CloseOtherTabs,
        Command::CloseTabsBelow,
        Command::MoveTabUp,
        Command::MoveTabDown,
        Command::Navigation,
        Command::History,
        Command::FilesPalette,
        Command::GoToLine,
    ] {
        shell.update_in(cx, |shell, window, cx| {
            shell.toast = None;
            shell.run_menu(wanted, window, cx);
        });
        shell.read_with(cx, |shell, _| {
            assert!(!shell.palette_open && shell.toast.is_some(), "{wanted:?}");
        });
    }
}

/// MI1, MI48, MI55 and MI16 to MI18: the keys the frames print.
#[gpui::test]
fn the_keys_the_frames_print_answer(cx: &mut TestAppContext) {
    cx.update(native::bind);
    let (a, b) = projects("drawn-keys");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    let screen = |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.screen);
    cx.simulate_keystrokes("cmd-l");
    assert!(screen(cx) == Screen::Terminal);
    cx.simulate_keystrokes("ctrl-space");
    assert!(screen(cx) == Screen::Terminal, "NUL is the Terminal's");
    shell.update(cx, |shell, cx| {
        shell.screen = Screen::Fleet;
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-space");
    assert!(screen(cx) == Screen::NewConversation);
    cx.simulate_keystrokes("alt-cmd-o");
    assert_eq!(cx.opened_url().as_deref(), Some(CHANGELOG_URL));

    ran(&shell, cx);
    cx.simulate_keystrokes("cmd-up cmd-c");
    assert_eq!(clipboard(cx).as_deref(), Some("echo hi\nhi"));
    cx.simulate_keystrokes("shift-cmd-c");
    assert_eq!(clipboard(cx).as_deref(), Some("echo hi"));
    cx.simulate_keystrokes("alt-shift-cmd-c");
    assert_eq!(clipboard(cx).as_deref(), Some("hi"));
    // Words selected on the command line are what ⌘C means.
    cx.simulate_input("typed");
    cx.simulate_keystrokes("cmd-a cmd-c");
    assert_eq!(clipboard(cx).as_deref(), Some("typed"));
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

/// MI36 to MI42: the Edit menu's keys on the command line.
#[gpui::test]
fn the_edit_keys_work_on_the_command_line(cx: &mut TestAppContext) {
    cx.update(native::bind);
    let (shell, cx) = window(cx, None, &[]);
    cx.simulate_keystrokes("cmd-l");
    let line =
        |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.command_line.clone());
    cx.simulate_input("make");
    cx.simulate_keystrokes("cmd-a cmd-x");
    assert_eq!(
        (line(cx).as_str(), clipboard(cx).as_deref()),
        ("", Some("make"))
    );
    cx.simulate_keystrokes("cmd-v cmd-v");
    assert_eq!(line(cx), "makemake");
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(line(cx), "make");
    cx.simulate_keystrokes("shift-cmd-z");
    assert_eq!(line(cx), "makemake");
    cx.dispatch_action(MenuCommand(Command::ClearField));
    assert_eq!(line(cx), "");
}

/// MI29, MI52 to MI57, MI79, MI80, MI85, MI86, W62 and W63: the lines that
/// open something open it.
#[gpui::test]
fn the_menu_lines_that_open_something_open_it(cx: &mut TestAppContext) {
    cx.update(native::bind);
    let (shell, cx) = window(cx, None, &[]);
    let docked = shell.read_with(cx, |shell, _| shell.left_panel);
    cx.dispatch_action(MenuCommand(Command::TogglePanel));
    assert_eq!(shell.read_with(cx, |shell, _| shell.left_panel), !docked);
    cx.dispatch_action(MenuCommand(Command::FocusTerminal));
    assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::Terminal));
    cx.dispatch_action(MenuCommand(Command::Conversation));
    assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::NewConversation));
    cx.dispatch_action(MenuCommand(Command::Palette));
    shell.read_with(cx, |shell, _| {
        assert!(shell.palette_open && shell.palette_mode == PaletteMode::Commands);
    });
    cx.simulate_keystrokes("escape");
    cx.dispatch_action(MenuCommand(Command::Changelog));
    assert_eq!(cx.opened_url().as_deref(), Some(CHANGELOG_URL));
    for tab in [
        SettingsTab::About,
        SettingsTab::Referrals,
        SettingsTab::Account,
        SettingsTab::Privacy,
        SettingsTab::Knowledge,
        SettingsTab::McpServers,
        SettingsTab::Shortcuts,
    ] {
        cx.dispatch_action(MenuCommand(Command::Settings(tab)));
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 2, "{tab:?}");
    }
}

/// W6: the mouse's side buttons go back and forward.
#[gpui::test]
fn the_mouse_buttons_go_back_and_forward(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    let screen = |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.screen);
    act(&shell, cx, ShellAction::OpenTemplates);
    assert!(screen(cx) == Screen::Templates);
    let at = gpui::point(gpui::px(700.0), gpui::px(500.0));
    for (direction, wanted) in [
        (NavigationDirection::Back, Screen::NewConversation),
        (NavigationDirection::Forward, Screen::Templates),
    ] {
        cx.simulate_mouse_down(at, MouseButton::Navigate(direction), Modifiers::default());
        cx.run_until_parked();
        assert!(screen(cx) == wanted);
    }
}

/// W61: a click anywhere on New session keeps the project; Remove has its own
/// room beside it.
#[gpui::test]
fn new_session_never_takes_the_project_off(cx: &mut TestAppContext) {
    let (a, b) = projects("overlap");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    let folders =
        |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.state.desk.folders.len());
    let row = cx.debug_bounds("said: Start a blank session; the others stay");
    let remove = cx.debug_bounds("project-remove-0");
    let (Some(row), Some(remove)) = (row, remove) else {
        panic!("the open project draws both presses");
    };
    assert!(row.right() <= remove.left(), "{row:?} {remove:?}");
    let end = gpui::point(row.right() - gpui::px(2.0), row.center().y);
    for at in [row.center(), end] {
        cx.simulate_click(at, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(folders(cx), 2);
    }
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

/// W10, W61 and M9: the sidebar's and the logo's buttons say what they do,
/// and the palette adds and removes a project.
#[gpui::test]
fn the_projects_buttons_say_what_they_do(cx: &mut TestAppContext) {
    let (a, b) = projects("tips");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    tip(cx, "said: Add a project folder", "Add a project folder");
    tip(
        cx,
        "project-remove-0",
        "Takes it off this list. No files are deleted.",
    );
    tip(cx, "tipped-logo-menu-tip", "Spiral menu: Settings");
    // W64: a narrow window gives the panel a button of its own.
    cx.simulate_resize(gpui::size(gpui::px(800.0), gpui::px(900.0)));
    cx.run_until_parked();
    tip(
        cx,
        "tipped-open-projects",
        "Show or hide the Projects panel",
    );
    cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
    cx.run_until_parked();
    let folders =
        |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.state.desk.folders.len());
    assert_eq!(folders(cx), 2);
    let first = shell.read_with(cx, |shell, _| {
        shell.state.desk.folders.keys().next().cloned()
    });
    act(
        &shell,
        cx,
        ShellAction::NewSession(first.unwrap_or_default()),
    );
    command(&shell, cx, "remove current project");
    if folders(cx) == 2 {
        // It asks first when there is something to lose.
        command(&shell, cx, "remove current project");
    }
    assert_eq!(folders(cx), 1);
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

/// W17, W49 to W52, W54, W56, W66, W67 and W71: the factory's controls say
/// what they do, and the file is a key away from the canvas.
#[gpui::test]
fn the_factory_controls_say_what_they_do(cx: &mut TestAppContext) {
    cx.update(native::bind);
    let (a, b) = projects("factory-tips");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    command(&shell, cx, "factory templates");
    click(cx, "use-template-0");
    says(
        cx,
        &[
            "Follow the shared line: this project keeps no file of its own",
            "Give this project a line of its own",
            "Write the line to spiral.factory.yaml (⌘S)",
            "Fold or open the file panel",
            "Edit the line as spiral.factory.yaml (⌘⇧Y)",
        ],
    );
    tip(
        cx,
        "block-Prompt",
        "Drag it onto the canvas, or click to add it at the end",
    );
    shell.update(cx, |shell, cx| {
        let text = shell.factory().map(|line| line.draft.text().to_string());
        let text = text.unwrap_or_default();
        let step = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("- id: "));
        assert!(step.is_some(), "the template has a step: {text}");
        let step = Place::Step(step.unwrap_or_default().into());
        shell.act_on_factory(super::factory::Act::Pick(step), cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("w");
    says(
        cx,
        &[
            "Take the wire off this port (⌫)",
            "Let go of the port; nothing changes",
        ],
    );
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("cmd-shift-y");
    assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::FactoryFile));
    says(
        cx,
        &[
            "Back to the canvas (⌘⇧Y)",
            "Write the file (⌘S)",
            "What each step may touch, and back",
        ],
    );
    cx.simulate_keystrokes("cmd-shift-y");
    assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::Factory));
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

/// W35: each palette entry does what it names. Add project folder opens the
/// system's picker, which the test platform has none of.
#[gpui::test]
fn every_palette_entry_acts(cx: &mut TestAppContext) {
    let (a, b) = projects("entries");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    let first = shell.read_with(cx, |shell, _| {
        shell.state.desk.folders.keys().next().cloned()
    });
    act(
        &shell,
        cx,
        ShellAction::NewSession(first.unwrap_or_default()),
    );
    let screen = |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.screen);
    for (words, lands) in [
        ("terminal", Screen::Terminal),
        ("fleet overview", Screen::Overview),
        ("focus work items", Screen::Fleet),
        ("new agent conversation", Screen::NewConversation),
        ("go back", Screen::Fleet),
        ("go forward", Screen::NewConversation),
        ("focus projects", Screen::Fleet),
    ] {
        command(&shell, cx, words);
        assert!(screen(cx) == lands, "{words}");
    }
    command(&shell, cx, "search work items");
    shell.read_with(cx, |shell, _| {
        assert!(shell.field == Some(super::Field::Items));
    });
    cx.simulate_keystrokes("escape");
    command(&shell, cx, "close palette");
    assert!(shell.read_with(cx, |shell, _| !shell.palette_open));
    command(&shell, cx, "settings");
    assert_eq!(cx.windows().len(), 2);
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

/// MI71, MI72, MI86 and MI107.
#[gpui::test]
fn the_tab_and_window_lines_move_about(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    let screen = |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.screen);
    for (line, lands) in [
        (Command::NextTab, Screen::Terminal),
        (Command::PreviousTab, Screen::NewConversation),
        (Command::Find, Screen::Fleet),
        (Command::Conversation, Screen::NewConversation),
    ] {
        cx.dispatch_action(MenuCommand(line));
        cx.run_until_parked();
        assert!(screen(cx) == lands, "{line:?}");
        if line == Command::Find {
            shell.read_with(cx, |shell, _| {
                assert!(shell.field == Some(super::Field::Items));
            });
        }
    }
}

/// W9, W17, W45, W49, W68 to W70: a new project's canvas is empty until a
/// template is chosen by number, and a moved card is where it was left after
/// a restart.
#[gpui::test]
fn a_new_canvas_keeps_what_was_put_on_it(cx: &mut TestAppContext) {
    cx.update(native::bind);
    let (a, b) = projects("canvas-kept");
    let home = {
        let (shell, cx) = window(cx, None, &[]);
        shell.read_with(cx, |shell, _| {
            assert!(shell.state.desk.folders.is_empty(), "a first run is empty");
        });
        shell.read_with(cx, |shell, _| shell.home.clone())
    };
    assert!(spiral_gpui::folders::add(&home, &a, &[]).is_ok());
    let open = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        says(cx, &["This project's factory line"]);
        click(cx, "said: This project's factory line");
        assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::Factory));
    };
    let card = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.debug_bounds("card-trigger.card").map(|card| card.origin)
    };
    let kept = {
        let (shell, cx) = window(cx, Some(&home), &[]);
        open(&shell, cx);
        assert!(cx.debug_bounds("factory-start").is_some(), "empty");
        cx.simulate_keystrokes("1");
        let start = card(cx);
        assert!(start.is_some(), "the number chose a template");
        let from = cx.debug_bounds("card-trigger.card");
        let from = from.map(|card| card.center()).unwrap_or_default();
        let to = from + gpui::point(gpui::px(60.0), gpui::px(300.0));
        let (left, none) = (MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_down(from, left, none);
        cx.simulate_mouse_move(from + gpui::point(gpui::px(3.0), gpui::px(3.0)), left, none);
        cx.simulate_mouse_move(to, left, none);
        cx.simulate_mouse_up(to, left, none);
        let moved = card(cx);
        assert_ne!(moved, start);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(card(cx), start, "undone");
        cx.simulate_keystrokes("shift-cmd-z");
        assert_eq!(card(cx), moved, "redone");
        cx.simulate_keystrokes("cmd-s");
        moved
    };
    let (shell, cx) = window(cx, Some(&home), &[]);
    open(&shell, cx);
    assert_eq!(card(cx), kept);
    command(&shell, cx, "factory templates");
    says(cx, &["Keep this project's line as your own template"]);
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
    let _ = std::fs::remove_dir_all(b);
}

/// MI9, MI42, MI64, MI70 to MI72, MI77, MI78, MI85 to MI87, MI93 and
/// MI107, and the Settings lines MI4, MI5, MI32, MI33, MI52, MI53 and MI57:
/// each is done from the keyboard alone.
#[gpui::test]
fn the_menu_lines_are_done_from_the_keyboard(cx: &mut TestAppContext) {
    cx.update(native::bind);
    let (a, b) = projects("by-keys");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    let screen = |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.screen);
    let by_name = |cx: &mut VisualTestContext, words: &str| {
        cx.simulate_keystrokes("cmd-p");
        cx.simulate_input(words);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let said = |cx: &mut VisualTestContext| {
        shell.update(cx, |shell, _| shell.toast.take().map(|(title, _)| title))
    };
    // The Edit lines' keys on the Terminal.
    cx.simulate_keystrokes("cmd-2");
    assert!(screen(cx) == Screen::Terminal);
    cx.simulate_input("half typed");
    cx.simulate_keystrokes("escape");
    shell.read_with(cx, |shell, _| assert!(shell.command_line.is_empty()));
    cx.simulate_keystrokes("cmd-]");
    assert!(screen(cx) == Screen::NewConversation);
    cx.simulate_keystrokes("cmd-]");
    assert!(screen(cx) == Screen::Terminal);
    cx.simulate_keystrokes("cmd-1");
    assert!(screen(cx) == Screen::NewConversation);
    cx.simulate_keystrokes("cmd-f");
    assert!(screen(cx) == Screen::Fleet);
    shell.read_with(cx, |shell, _| {
        assert!(shell.field == Some(super::Field::Items));
    });
    cx.simulate_keystrokes("escape");

    // The lines with no key of their own, by name.
    for (words, answer) in [
        ("select all blocks", "No block to select"),
        ("rename the current tab", "No tab to rename"),
        ("close other tabs", "No tab to close"),
        ("close tabs below", "No tab to close"),
        ("show command history", "No command yet"),
    ] {
        by_name(cx, words);
        assert_eq!(said(cx).as_deref(), Some(answer), "{words}");
    }
    cx.simulate_keystrokes("ctrl-shift-right");
    assert_eq!(said(cx).as_deref(), Some("The tab stays where it is"));
    let compact = || spiral_gpui::look::current().compact;
    let was = compact();
    by_name(cx, "compact mode");
    assert_ne!(compact(), was);
    by_name(cx, "compact mode");
    for (words, tab) in [
        ("about spiral", SettingsTab::About),
        ("invite people", SettingsTab::Referrals),
        ("privacy policy", SettingsTab::Privacy),
        ("ai rules", SettingsTab::Knowledge),
        ("mcp servers", SettingsTab::McpServers),
    ] {
        by_name(cx, words);
        let shown = cx.update(|_, cx| {
            let window = cx.default_global::<super::Windows>().settings?;
            window.read_with(cx, |settings, _| settings.tab()).ok()
        });
        assert_eq!(shown, Some(tab), "{words}");
    }
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

/// MI36 to MI42: with nothing to type into, an Edit line says so.
#[gpui::test]
fn an_edit_line_with_no_field_says_so(cx: &mut TestAppContext) {
    let (a, b) = projects("no-field");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    let lines = [
        Command::Undo,
        Command::Redo,
        Command::Cut,
        Command::Copy,
        Command::Paste,
        Command::SelectAll,
        Command::ClearField,
    ];
    act(&shell, cx, ShellAction::OpenTemplates);
    for line in lines {
        shell.update_in(cx, |shell, window, cx| {
            assert!(shell.field.is_none());
            shell.toast = None;
            shell.run_menu(line, window, cx);
            assert!(shell.toast.is_some(), "{line:?}");
        });
    }
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

/// MI80, MI84, MI86 and MI88: what each opens says when it holds nothing.
#[gpui::test]
fn what_the_view_lines_open_says_when_it_is_empty(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    shell.update(cx, |shell, _| shell.healthy = Some(false));
    cx.dispatch_action(MenuCommand(Command::Palette));
    cx.simulate_input("no such line");
    cx.run_until_parked();
    assert!(cx.debug_bounds("palette-none: No commands").is_some());
    cx.simulate_keystrokes("escape");
    cx.dispatch_action(MenuCommand(Command::Find));
    cx.run_until_parked();
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.blank(), super::Blank::Said("No work items yet"));
    });
    cx.dispatch_action(MenuCommand(Command::ProjectExplorer));
    cx.run_until_parked();
    assert!(cx.debug_bounds("no-projects").is_some());
}

/// MI93 to MI96: a choice that cannot be saved says so and changes nothing.
#[gpui::test]
fn a_look_that_cannot_be_saved_says_so(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    let home = shell.read_with(cx, |shell, _| shell.home.clone());
    // Away from 100%, so that Reset Zoom has something to save.
    assert!(std::fs::create_dir_all(&home).is_ok());
    shell.update_in(cx, |shell, window, cx| {
        shell.run_menu(Command::ZoomIn, window, cx);
    });
    let file = home.join("settings.json");
    assert!(std::fs::remove_file(&file).is_ok());
    assert!(std::fs::create_dir_all(&file).is_ok());
    let was = spiral_gpui::look::current();
    for line in [
        Command::CompactMode,
        Command::ZoomIn,
        Command::ZoomOut,
        Command::ZoomReset,
    ] {
        shell.update_in(cx, |shell, window, cx| {
            shell.toast = None;
            shell.run_menu(line, window, cx);
            let body = shell.toast.as_ref().map(|toast| toast.1);
            assert_eq!(
                body,
                Some("The choice is not saved, so nothing changed."),
                "{line:?}"
            );
        });
    }
    assert!(spiral_gpui::look::current() == was);
}

/// MI16 to MI18 and MI38 to MI40: the menu's own clipboard lines, sent as
/// the bar sends them. Background clicking cannot press these.
#[gpui::test]
fn the_clipboard_lines_work_from_the_menu(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    cx.dispatch_action(MenuCommand(Command::FocusTerminal));
    ran(&shell, cx);
    let menu = |cx: &mut VisualTestContext, line: Command| {
        cx.dispatch_action(MenuCommand(line));
        cx.run_until_parked();
    };
    menu(cx, Command::PreviousBlock);
    for (line, copied) in [
        (Command::CopyBlock, "echo hi\nhi"),
        (Command::CopyCommand, "echo hi"),
        (Command::CopyOutput, "hi"),
    ] {
        menu(cx, line);
        assert_eq!(clipboard(cx).as_deref(), Some(copied), "{line:?}");
    }
    cx.simulate_input("make");
    menu(cx, Command::SelectAll);
    menu(cx, Command::Copy);
    assert_eq!(clipboard(cx).as_deref(), Some("make"));
    menu(cx, Command::Cut);
    let line =
        |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.command_line.clone());
    assert_eq!(line(cx), "");
    menu(cx, Command::Paste);
    assert_eq!(line(cx), "make");
}

/// MI60, MI98, MI104 and MI105: the window's lines with no key of their own
/// are in the palette.
#[gpui::test]
fn the_window_lines_are_in_the_palette(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    for (words, wanted) in [
        ("show all apps", Command::ShowAll),
        ("zoom the window", Command::Zoom),
        ("enter full screen", Command::FullScreen),
        ("bring all windows", Command::Front),
    ] {
        shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
        cx.simulate_input(words);
        shell.read_with(cx, |shell, cx| {
            let first = shell.palette_rows(cx).into_iter().next();
            assert!(
                matches!(first, Some((_, _, PaletteAction::Menu(line))) if line == wanted),
                "{words}"
            );
        });
        cx.simulate_keystrokes("escape");
    }
    // The test platform runs this one of the four.
    let full = |cx: &mut VisualTestContext| cx.update(|window, _| window.is_fullscreen());
    assert!(!full(cx));
    command(&shell, cx, "enter full screen");
    assert!(full(cx));
}

/// W63: the two Help pages with no key of their own open from the palette.
#[gpui::test]
fn the_help_pages_open_from_the_palette(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    for (words, page) in [
        ("spiral documentation", super::DOCUMENTATION_URL),
        ("report an issue", super::REPORT_ISSUE_URL),
    ] {
        command(&shell, cx, words);
        assert_eq!(cx.opened_url().as_deref(), Some(page), "{words}");
    }
}

/// MI84 and MI86: a list that cannot be read is said by what the line opens.
#[gpui::test]
fn the_view_lines_say_what_they_cannot_read(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    cx.dispatch_action(MenuCommand(Command::ProjectExplorer));
    shell.update(cx, |shell, cx| {
        assert!(std::fs::create_dir_all(&shell.home).is_ok());
        assert!(std::fs::write(shell.home.join("projects.json"), "nonsense").is_ok());
        shell.toast = None;
        shell.follow_folders(cx);
    });
    cx.run_until_parked();
    shell.read_with(cx, |shell, _| {
        let said = shell.toast.as_ref().map(|(title, _)| title.as_str());
        assert!(
            said.is_some_and(|said| said.contains("projects.json")),
            "{said:?}"
        );
    });
    cx.dispatch_action(MenuCommand(Command::Find));
    cx.run_until_parked();
    shell.update(cx, |shell, _| {
        shell.healthy = Some(false);
        shell.unreadable = true;
        assert_eq!(
            shell.blank(),
            super::Blank::Said("The trace store cannot be read")
        );
    });
}
