//! Matrix rows of the Sessions slice (#4959): K1, K2, W11, W12, W15, W21 to
//! W25, W27, W28, W32 and W34. Each test drives the window by mouse or key.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use spiral_core::shortcuts::{Id, Keymap};

use super::{Field, Menu, Program, Screen, Shell};

/// A window on the empty conversation, with a home of its own.
fn window(cx: &mut TestAppContext) -> (Entity<Shell>, &mut VisualTestContext) {
    cx.update(gpui_component::init);
    cx.executor().allow_parking();
    let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
    cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
    shell.update(cx, |shell, cx| {
        let _ = std::fs::remove_dir_all(&shell.home);
        cx.notify();
    });
    cx.run_until_parked();
    (shell, cx)
}

/// The window with one project folder, `name`, which it works in.
fn project<'a>(
    cx: &'a mut TestAppContext,
    name: &str,
) -> (Entity<Shell>, &'a mut VisualTestContext, PathBuf) {
    let dir = std::env::temp_dir()
        .join(format!("spiral-rows-{}", std::process::id()))
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(std::fs::create_dir_all(&dir).is_ok());
    let (shell, cx) = window(cx);
    shell.update(cx, |shell, cx| {
        assert!(std::fs::create_dir_all(&shell.home).is_ok());
        assert_eq!(spiral_gpui::folders::add(&shell.home, &dir, &[]), Ok(()));
        let added = spiral_gpui::folders::added(&shell.home).unwrap_or_default();
        shell.take(spiral_gpui::folders::read(&added, &[]));
        cx.notify();
    });
    cx.run_until_parked();
    (shell, cx, dir)
}

fn click(cx: &mut VisualTestContext, part: &'static str) {
    let at = cx.debug_bounds(part);
    assert!(at.is_some(), "{part} is not drawn");
    if let Some(at) = at {
        cx.simulate_click(at.center(), Modifiers::none());
        cx.run_until_parked();
    }
}

/// `part`, once hovered, says `words`.
fn says(cx: &mut VisualTestContext, part: &'static str, words: &str) {
    let at = cx.debug_bounds(part);
    assert!(at.is_some(), "{part} is not drawn");
    let at = at.map(|bounds| bounds.center()).unwrap_or_default();
    cx.simulate_mouse_move(at, None, Modifiers::default());
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    let shown: &'static str = format!("tip: {words}").leak();
    assert!(cx.debug_bounds(shown).is_some(), "{shown}");
}

fn screen(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Screen {
    shell.read_with(cx, |shell, _| shell.screen)
}

fn press(cx: &mut VisualTestContext, id: Id) {
    let chord = Keymap::default().chord(id);
    let mut keys = String::new();
    for (held, name) in [
        (chord.ctrl, "ctrl-"),
        (chord.alt, "alt-"),
        (chord.shift, "shift-"),
        (chord.cmd, "cmd-"),
    ] {
        if held {
            keys.push_str(name);
        }
    }
    keys.push_str(&chord.key);
    cx.simulate_keystrokes(&keys);
    cx.run_until_parked();
}

/// Choose a palette line by its words.
fn palette(shell: &Entity<Shell>, cx: &mut VisualTestContext, words: &str) {
    shell.update_in(cx, |shell, window, cx| shell.open_palette(window, cx));
    cx.simulate_input(words);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
}

#[gpui::test]
fn the_conversation_frame_draws_its_parts(cx: &mut TestAppContext) {
    let (_, cx, _) = project(cx, "frame");
    for part in [
        "tipped-leave-conversation-tip",
        "tipped-conversation-menu-tip",
        "latest-updates-card",
        "agent-tips",
        "prompt-hints",
        "prompt-line",
        "tipped-folder-chip",
        "tipped-agent-chip",
    ] {
        assert!(cx.debug_bounds(part).is_some(), "{part}");
    }
}

#[gpui::test]
fn the_terminal_frame_draws_its_parts(cx: &mut TestAppContext) {
    let (shell, cx, _) = project(cx, "terminal-frame");
    shell.update_in(cx, |shell, window, cx| {
        shell.show(Screen::Terminal, window, cx)
    });
    cx.run_until_parked();
    for part in [
        "terminal-help",
        "prompt-hints",
        "prompt-line",
        "tipped-folder-chip",
    ] {
        assert!(cx.debug_bounds(part).is_some(), "{part}");
    }
}

#[gpui::test]
fn the_project_search_filters_says_when_empty_and_clears(cx: &mut TestAppContext) {
    let (shell, cx, _) = project(cx, "searched");
    says(
        cx,
        "said: Filter the projects by name (Esc clears it)",
        "Filter the projects by name (Esc clears it)",
    );
    palette(&shell, cx, "project explorer");
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.field),
        Some(Field::Projects)
    );
    cx.simulate_input("zzz");
    cx.run_until_parked();
    assert!(cx.debug_bounds("said: Fold searched").is_none(), "no match");
    assert!(cx.debug_bounds("no-projects").is_some(), "the empty state");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("said: Fold searched").is_some());
}

#[gpui::test]
fn a_project_folds_by_click_and_by_palette(cx: &mut TestAppContext) {
    let (shell, cx, _) = project(cx, "folded");
    says(cx, "said: Fold folded", "Fold folded");
    assert!(cx.debug_bounds("no-sessions").is_some(), "the empty state");
    click(cx, "said: Fold folded");
    assert!(cx.debug_bounds("no-sessions").is_none());
    says(cx, "said: Unfold folded", "Unfold folded");
    palette(&shell, cx, "fold or unfold");
    assert!(cx.debug_bounds("said: Fold folded").is_some());
}

#[gpui::test]
fn an_agents_page_says_when_it_has_none_or_cannot_read(cx: &mut TestAppContext) {
    use spiral_gpui::library::Kind;
    let (shell, cx, _) = project(cx, "agents");
    let key = shell.read_with(cx, |shell, _| shell.state.desk.place.clone());
    let kind = Kind::Agents(key.unwrap_or_default());
    shell.update_in(cx, |shell, window, cx| {
        shell.open_library(kind.clone(), window, cx);
        // What is installed is this machine's own, so the list is emptied.
        shell.library.view.list.rows.clear();
        shell.library.view.list.problems.clear();
        assert!(shell.library.view.empty.starts_with("No agent yet."));
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("library-empty").is_some());
    shell.update_in(cx, |shell, window, cx| {
        assert!(std::fs::write(shell.home.join("agents.toml"), "[agents").is_ok());
        shell.open_library(kind, window, cx);
        assert!(!shell.library.view.list.problems.is_empty());
    });
}

#[test]
fn the_agent_picker_says_why_it_offers_no_other_agent() {
    let said = |read| super::agents_to_offer(read).1.unwrap_or_default();
    assert_eq!(said(None), "Add a folder to choose a coding agent.");
    assert_eq!(
        said(Some(Ok(Vec::new()))),
        "No other coding agent is on this Mac."
    );
    assert_eq!(said(Some(Err("broken".into()))), "broken");
    let one = vec![("helper".to_string(), Program::Custom)];
    assert_eq!(super::agents_to_offer(Some(Ok(one))).0, ["helper"]);
}

#[gpui::test]
fn the_prompt_line_says_what_return_does_and_an_empty_one_sends_nothing(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx);
    says(cx, "tipped-prompt-tip", "Return sends it to the agent");
    cx.simulate_keystrokes("enter");
    assert!(shell.read_with(cx, |shell, _| shell.talk.is_empty()));
    assert!(shell.read_with(cx, |shell, _| shell.conversation_notice.is_none()));
    // With no folder, it says why and keeps the words.
    cx.simulate_input("hello");
    cx.simulate_keystrokes("enter");
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.prompt, "hello");
        assert_eq!(
            shell.conversation_notice.map(|said| said.0),
            Some("No folder to work in")
        );
    });
}

#[gpui::test]
fn a_reply_stops_by_click_and_by_key(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx);
    assert!(
        cx.debug_bounds("tipped-stop-reply").is_none(),
        "nothing runs"
    );
    for by_click in [true, false] {
        shell.update(cx, |shell, cx| {
            assert!(shell.talk.ask("wait", false, 1).is_some());
            shell.refresh_talk(cx);
            cx.notify();
        });
        cx.run_until_parked();
        if by_click {
            says(cx, "tipped-stop-reply", "Stop what is running");
            click(cx, "tipped-stop-reply");
        } else {
            press(cx, Id::StopSession);
        }
        assert!(
            !shell.read_with(cx, |shell, _| shell.talk.replying()),
            "{by_click}"
        );
        assert!(cx.debug_bounds("tipped-stop-reply").is_none());
    }
}

#[gpui::test]
fn a_notice_is_put_away_by_click_and_from_the_palette(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx);
    let say = |cx: &mut VisualTestContext| {
        shell.update(cx, |shell, cx| shell.say("Heard", "Nothing changed.", cx));
        cx.run_until_parked();
    };
    let said = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| shell.conversation_notice.is_some())
    };
    say(cx);
    says(cx, "tipped-close-notice-tip", "Dismiss this notice");
    click(cx, "tipped-close-notice-tip");
    assert!(!said(cx));
    say(cx);
    palette(&shell, cx, "dismiss the notice");
    assert!(!said(cx));
    assert_eq!(screen(&shell, cx), Screen::NewConversation);
}

#[gpui::test]
fn the_terminal_opens_by_escape_and_by_the_headers_link(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx);
    cx.simulate_keystrokes("escape");
    assert_eq!(screen(&shell, cx), Screen::Terminal);
    shell.update_in(cx, |shell, window, cx| {
        shell.show(Screen::NewConversation, window, cx)
    });
    cx.run_until_parked();
    says(
        cx,
        "tipped-leave-conversation-tip",
        "Go to the Terminal (Esc)",
    );
    click(cx, "tipped-leave-conversation-tip");
    assert_eq!(screen(&shell, cx), Screen::Terminal);
}

#[gpui::test]
fn the_changelog_links_open_the_release_notes(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx);
    for (part, words) in [
        (
            "tipped-latest-updates-tip",
            "Open the release notes in your browser",
        ),
        (
            "tipped-changelog-tip",
            "The same release notes (Help > View Latest Changelog)",
        ),
    ] {
        says(cx, part, words);
        click(cx, part);
        assert_eq!(cx.opened_url().as_deref(), Some(super::CHANGELOG_URL));
    }
    // By the keyboard, from the palette.
    palette(&shell, cx, "latest changelog");
    assert_eq!(cx.opened_url().as_deref(), Some(super::CHANGELOG_URL));
}

#[gpui::test]
fn the_thinking_chip_opens_the_levels_and_picks_one(cx: &mut TestAppContext) {
    let (shell, cx, _) = project(cx, "thinking");
    let level = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| shell.talk.effort().map(|one| one.as_str()))
    };
    shell.update(cx, |shell, cx| {
        assert!(shell.talk.choose(Some(("claude".into(), Program::Claude))));
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("tipped-thinking-chip").is_none(),
        "none said"
    );
    // By the keyboard: the palette, then ↑ ↓ ⏎.
    palette(&shell, cx, "thinking level");
    cx.simulate_keystrokes("down down enter");
    assert_eq!(level(cx), Some("high"));
    says(
        cx,
        "tipped-thinking-chip",
        "How hard the agent thinks: choose (⇧↑ ⇧↓)",
    );
    click(cx, "tipped-thinking-chip");
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.picker.as_ref().map(|one| one.menu)),
        Some(Menu::Thinking)
    );
    click(cx, "pick-0");
    assert_eq!(level(cx), Some("low"));
    // An agent with no levels says so, to ⇧↑ as in the picker.
    shell.update(cx, |shell, cx| {
        assert!(shell.talk.choose(Some(("cat".into(), Program::Custom))));
        shell.conversation_notice = None;
        cx.notify();
    });
    press(cx, Id::ThinkingUp);
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.conversation_notice.map(|one| one.0)),
        Some("No thinking level here")
    );
    shell.update_in(cx, |shell, window, cx| {
        assert!(shell.talk.choose(Some(("cat".into(), Program::Custom))));
        shell.open_picker(Menu::Thinking, window, cx);
        let said = shell.picker.as_ref().and_then(|one| one.said.clone());
        assert_eq!(
            said.as_deref(),
            Some("This agent has no levels to choose from.")
        );
    });
}

#[gpui::test]
fn a_command_runs_on_return_and_stops_by_click_and_by_key(cx: &mut TestAppContext) {
    let (shell, cx, _) = project(cx, "run");
    shell.update_in(cx, |shell, window, cx| {
        shell.show(Screen::Terminal, window, cx)
    });
    cx.run_until_parked();
    says(
        cx,
        "tipped-prompt-tip",
        "Return runs it in your shell; ↑ and ⌃R bring back earlier commands",
    );
    cx.simulate_keystrokes("enter");
    assert!(
        shell.read_with(cx, |shell, _| shell.blocks.is_empty()),
        "nothing"
    );
    for by_click in [true, false] {
        cx.simulate_input("sleep 30");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(shell.read_with(cx, |shell, _| shell.blocks.running()));
        if by_click {
            says(cx, "tipped-stop-command", "Stop what is running");
            click(cx, "tipped-stop-command");
        } else {
            press(cx, Id::StopSession);
        }
        assert!(
            !shell.read_with(cx, |shell, _| shell.blocks.running()),
            "{by_click}"
        );
    }
}

#[gpui::test]
fn copying_with_no_block_says_so(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.run_menu(super::Command::CopyBlock, window, cx);
        assert_eq!(
            shell.toast.as_ref().map(|said| said.0.as_str()),
            Some("No block to copy")
        );
    });
}

#[gpui::test]
fn a_command_that_fails_says_how(cx: &mut TestAppContext) {
    use spiral_core::run_log::Tone;
    let (shell, cx, _) = project(cx, "failing");
    shell.update_in(cx, |shell, window, cx| {
        shell.show(Screen::Terminal, window, cx)
    });
    cx.run_until_parked();
    cx.simulate_input("exit 3");
    cx.simulate_keystrokes("enter");
    for _ in 0..200 {
        cx.executor().advance_clock(super::LISTEN_EVERY);
        cx.run_until_parked();
        if !shell.read_with(cx, |shell, _| shell.blocks.running()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    shell.read_with(cx, |shell, _| {
        let card = shell
            .blocks_view
            .as_ref()
            .and_then(|view| view.cards.last());
        assert_eq!(card.map(|card| card.tone), Some(Tone::Bad));
        assert!(card.is_some_and(|card| card.meta.contains("exit 3")));
    });
}

#[gpui::test]
fn a_block_is_selected_by_a_click_and_let_go_by_another(cx: &mut TestAppContext) {
    let (shell, cx, _) = project(cx, "pick");
    shell.update_in(cx, |shell, window, cx| {
        shell.show(Screen::Terminal, window, cx)
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("block-pick-0").is_none(), "no block yet");
    cx.simulate_input("echo picked");
    cx.simulate_keystrokes("enter");
    for _ in 0..200 {
        cx.executor().advance_clock(super::LISTEN_EVERY);
        cx.run_until_parked();
        if !shell.read_with(cx, |shell, _| shell.blocks.running()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    says(
        cx,
        "block-pick-0",
        "Click to select this block, again to let it go",
    );
    click(cx, "block-pick-0");
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.blocks.picked()),
        Some(0..=0)
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.run_menu(super::Command::CopyBlock, window, cx)
    });
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert!(copied.is_some_and(|text| text.contains("picked")), "copied");
    click(cx, "block-pick-0");
    assert_eq!(shell.read_with(cx, |shell, _| shell.blocks.picked()), None);
}
