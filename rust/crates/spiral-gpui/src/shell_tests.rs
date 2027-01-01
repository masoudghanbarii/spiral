//! Click-through of matrix rows W1, W13 to W16, W18 to W20 and W33.

use std::path::{Path, PathBuf};

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use spiral_gpui::folders;
use spiral_gpui::library::{Act, Kind};
use spiral_gpui::shell::ShellAction;

use super::{Command, PaletteMode, Screen, Shell};

/// Two project folders, the first a repository with a skill and a file.
pub(super) fn projects(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("spiral-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (a, b) = (root.join("alpha"), root.join("beta"));
    assert!(std::fs::create_dir_all(a.join(".claude/skills/ship")).is_ok());
    assert!(std::fs::create_dir_all(&b).is_ok());
    let skill = "---\ndescription: Ship it\n---\n";
    assert!(std::fs::write(a.join(".claude/skills/ship/SKILL.md"), skill).is_ok());
    assert!(std::fs::write(a.join("needle.txt"), "one\n").is_ok());
    let git = std::process::Command::new("git")
        .arg("-C")
        .arg(&a)
        .args(["init", "-q"])
        .status();
    assert!(git.is_ok_and(|status| status.success()));
    (a, b)
}

pub(super) fn window<'a>(
    cx: &'a mut TestAppContext,
    home: Option<&Path>,
    dirs: &[&Path],
) -> (Entity<Shell>, &'a mut VisualTestContext) {
    cx.update(gpui_component::init);
    cx.executor().allow_parking();
    let (shell, cx) = cx.add_window_view(|_, cx| Shell::idle(cx));
    cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
    shell.update(cx, |shell, cx| {
        match home {
            Some(home) => shell.home = home.to_path_buf(),
            None => {
                assert!(std::fs::create_dir_all(&shell.home).is_ok());
                let agents = "[agents.helper]\nprogram = \"custom\"\ncommand = [\"/bin/cat\"]\n";
                assert!(std::fs::write(shell.home.join("agents.toml"), agents).is_ok());
                for dir in dirs {
                    assert_eq!(folders::add(&shell.home, dir, &[]), Ok(()));
                }
            }
        }
        let added = folders::added(&shell.home).unwrap_or_default();
        shell.take(folders::read(&added, &[]));
        shell.refresh_talk(cx);
        shell.refresh_blocks(cx);
        cx.notify();
    });
    cx.run_until_parked();
    (shell, cx)
}

pub(super) fn act(shell: &Entity<Shell>, cx: &mut VisualTestContext, action: ShellAction) {
    shell.update_in(cx, |shell, window, cx| shell.act(action, window, cx));
    cx.run_until_parked();
}

pub(super) fn click(cx: &mut VisualTestContext, part: &'static str) {
    let at = cx.debug_bounds(part);
    assert!(at.is_some(), "{part} is not drawn");
    if let Some(at) = at {
        cx.simulate_click(at.center(), Modifiers::none());
        cx.run_until_parked();
    }
}

/// Each part, once hovered, says what it does.
pub(super) fn says(cx: &mut VisualTestContext, tips: &[&'static str]) {
    for tip in tips {
        let part: &'static str = format!("said: {tip}").leak();
        let shown: &'static str = format!("tip: {tip}").leak();
        let at = cx.debug_bounds(part);
        assert!(at.is_some(), "{part} is not drawn");
        let at = at.map(|bounds| bounds.center()).unwrap_or_default();
        cx.simulate_mouse_move(at, None, Modifiers::default());
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        assert!(cx.debug_bounds(shown).is_some(), "{shown}");
    }
}

/// Choose a palette line by its words.
pub(super) fn command(shell: &Entity<Shell>, cx: &mut VisualTestContext, words: &str) {
    shell.update_in(cx, |shell, window, cx| {
        shell.run_menu(Command::Palette, window, cx);
    });
    cx.simulate_input(words);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
}

fn said(talk: &mut spiral_core::agent_conversation::AgentConversation, words: &str) {
    let ask = talk.ask(words, false, 1);
    assert!(ask.is_some());
    if let Some(ask) = ask {
        talk.end(ask.turn, Ok(()));
    }
}

#[gpui::test]
fn sessions_and_terminals_come_back_after_a_restart(cx: &mut TestAppContext) {
    let (a, b) = projects("restart");
    let (home, keys) = {
        let (shell, cx) = window(cx, None, &[&a, &b]);
        let keys: Vec<String> = shell.read_with(cx, |shell, _| {
            shell.state.desk.folders.keys().cloned().collect()
        });
        act(&shell, cx, ShellAction::NewSession(keys[0].clone()));
        shell.update(cx, |shell, _| {
            said(&mut shell.talk, "first");
            shell.start_session();
            // Still on its way when the app ends.
            assert!(shell.talk.ask("second", false, 1).is_some());
            let turn = shell.blocks.start("echo hi", None, 1);
            let ended = ["hi".to_string(), "\u{1e}0\u{1e}/tmp".to_string()];
            shell.blocks.hear(turn.unwrap_or(0), &ended, 2);
            shell.history = vec!["echo hi".into()];
            shell.prompt = "half typed".into();
            shell.talk.stop();
            said(&mut shell.talk, "again");
            assert!(shell.talk.ask("third", false, 1).is_some());
        });
        act(&shell, cx, ShellAction::NewSession(keys[0].clone()));
        shell.update(cx, |shell, _| {
            shell.flush_history();
            (shell.home.clone(), keys)
        })
    };
    let (shell, cx) = window(cx, Some(&home), &[]);
    shell.update(cx, |shell, _| {
        assert_eq!(shell.state.desk.place.as_deref(), Some(keys[0].as_str()));
        assert!(shell.talk.is_empty(), "a blank session was on screen");
        assert_eq!(shell.prompt, "half typed");
        assert_eq!(shell.history, ["echo hi"]);
        assert_eq!(shell.blocks.latest(), Some(("echo hi", "hi".to_string())));
        let own = shell.own_sessions();
        let names: Vec<_> = own.iter().map(|one| one.name.as_str()).collect();
        assert_eq!(names, ["first", "second", "Terminal"]);
        assert!(own.iter().all(|one| !one.busy), "nothing runs any more");
    });
    let second = shell.read_with(cx, |shell, _| shell.own_sessions()[1].id);
    act(
        &shell,
        cx,
        ShellAction::OpenSession(keys[0].clone(), second),
    );
    shell.update(cx, |shell, _| {
        assert_eq!(shell.talk.title(), Some("second"));
        assert!(!shell.talk.replying());
    });
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

#[gpui::test]
fn a_session_file_that_does_not_read_is_left_as_it_is(cx: &mut TestAppContext) {
    let (a, b) = projects("broken");
    let home = a.parent().unwrap_or(&a).join("home");
    assert!(std::fs::create_dir_all(&home).is_ok());
    assert!(folders::add(&home, &b, &[]).is_ok());
    assert!(std::fs::write(home.join("sessions.json"), "{").is_ok());
    let (shell, cx) = window(cx, Some(&home), &[]);
    shell.update(cx, |shell, _| {
        assert!(shell.toast.is_some(), "it says why");
        said(&mut shell.talk, "new");
        shell.flush_history();
    });
    let left = std::fs::read_to_string(home.join("sessions.json"));
    assert_eq!(left.ok().as_deref(), Some("{"));
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

#[gpui::test]
fn the_title_bar_searches_sessions_agents_and_files(cx: &mut TestAppContext) {
    let (a, b) = projects("search");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    assert!(cx.debug_bounds("no-sessions").is_some(), "the empty state");
    shell.update(cx, |shell, cx| {
        said(&mut shell.talk, "needle talk");
        cx.notify();
    });
    cx.run_until_parked();
    says(
        cx,
        &[
            "Open the session: needle talk",
            "Start a blank session; the others stay",
            "The agents of this project",
            "The skills in this project's folder",
            "The agents of every project",
            "Your own skills, and each project's",
            "Lines a project can start from",
        ],
    );
    // By the keyboard, from the palette.
    command(&shell, cx, "search sessions");
    assert!(shell.read_with(cx, |shell, _| shell.palette_mode == PaletteMode::Search));
    cx.simulate_keystrokes("escape");
    // The box says what it searches.
    let tip = "tip: Search sessions, agents, files and work items";
    let at = cx.debug_bounds("tipped-search-tip").map(|at| at.center());
    cx.simulate_mouse_move(at.unwrap_or_default(), None, Modifiers::default());
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert!(cx.debug_bounds(tip).is_some(), "{tip}");
    click(cx, "tipped-search-tip");
    let rows = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        shell.update(cx, |shell, cx| {
            let rows = shell.palette_rows(cx).into_iter();
            rows.map(|(label, kind, _)| format!("{kind}: {label}"))
                .collect::<Vec<_>>()
        })
    };
    assert!(shell.read_with(cx, |shell, _| shell.palette_mode == PaletteMode::Search));
    for _ in 0..200 {
        cx.run_until_parked();
        if rows(&shell, cx).iter().any(|row| row.starts_with("file")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let all = rows(&shell, cx);
    assert!(all
        .iter()
        .any(|row| row.starts_with("session: needle talk")));
    assert!(all.iter().any(|row| row == "agent: helper"), "{all:?}");
    cx.simulate_input("zzzz");
    assert!(rows(&shell, cx).is_empty(), "nothing matches");
    for _ in 0..4 {
        cx.simulate_keystrokes("backspace");
    }
    cx.simulate_input("needle");
    let found = rows(&shell, cx);
    assert!(found.contains(&"file: needle.txt".to_string()), "{found:?}");
    assert!(found.iter().any(|row| row.contains("Filter work items")));
    // The last row narrows the work items, by the keyboard.
    for _ in 0..found.len() {
        cx.simulate_keystrokes("down");
    }
    cx.simulate_keystrokes("enter");
    shell.update(cx, |shell, _| {
        assert_eq!(shell.screen, Screen::Fleet);
        assert_eq!(shell.state.filter.query, "needle");
        assert!(!shell.palette_open);
        shell.toast = None;
    });
    // A folder git cannot list says so.
    let beta = shell.read_with(cx, |shell, _| {
        let mut keys = shell.state.desk.folders.keys();
        keys.find(|key| key.contains("beta")).cloned()
    });
    act(
        &shell,
        cx,
        ShellAction::NewSession(beta.unwrap_or_default()),
    );
    act(&shell, cx, ShellAction::Search);
    for _ in 0..200 {
        cx.run_until_parked();
        if shell.read_with(cx, |shell, _| shell.toast.is_some()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(shell.read_with(cx, |shell, _| shell.toast.is_some()));
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

#[gpui::test]
fn the_sidebar_lists_open_from_disk_and_answer_the_keys(cx: &mut TestAppContext) {
    let (a, b) = projects("lists");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    let keys: Vec<String> = shell.read_with(cx, |shell, _| {
        shell.state.desk.folders.keys().cloned().collect()
    });
    let names = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| {
            let rows = shell.library.view.list.rows.iter();
            rows.map(|row| row.name.clone()).collect::<Vec<_>>()
        })
    };
    let open = |kind| ShellAction::OpenLibrary(kind);
    act(&shell, cx, open(Kind::Skills(keys[0].clone())));
    assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::Library));
    assert!(cx.debug_bounds("library").is_some());
    assert_eq!(names(&shell, cx), ["ship"]);
    act(&shell, cx, open(Kind::Skills(keys[1].clone())));
    assert!(names(&shell, cx).is_empty(), "the empty state");
    act(&shell, cx, open(Kind::SharedSkills));
    assert_eq!(names(&shell, cx), ["ship"]);
    let skill = a.join(".claude/skills/ship/SKILL.md");
    assert!(std::fs::remove_file(skill).is_ok());
    act(&shell, cx, open(Kind::SharedSkills));
    assert!(names(&shell, cx).is_empty(), "the empty state");
    act(&shell, cx, open(Kind::SharedAgents));
    assert!(names(&shell, cx).contains(&"helper".to_string()));
    act(&shell, cx, open(Kind::Agents(keys[0].clone())));
    says(cx, &["Talk with helper"]);
    let at = names(&shell, cx).iter().position(|name| name == "helper");
    assert!(at.is_some());
    for _ in 0..at.unwrap_or(0) {
        cx.simulate_keystrokes("down");
    }
    cx.simulate_keystrokes("enter");
    shell.update(cx, |shell, _| {
        assert_eq!(shell.screen, Screen::NewConversation);
        assert_eq!(shell.talk.agent(), Some("helper"));
    });
    // A file that does not read is said, on the page.
    shell.update(cx, |shell, _| {
        assert!(std::fs::write(shell.home.join("agents.toml"), "[").is_ok());
    });
    act(&shell, cx, open(Kind::SharedAgents));
    shell.read_with(cx, |shell, _| {
        assert!(!shell.library.view.list.problems.is_empty());
    });
    cx.simulate_keystrokes("escape");
    assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::NewConversation));
    // The palette reaches the pages too.
    command(&shell, cx, "shared skills");
    assert!(shell.read_with(cx, |shell, _| shell.screen == Screen::Library));
    cx.simulate_keystrokes("escape");
    command(&shell, cx, "open project agents");
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.screen, Screen::Library);
        assert!(shell.library.view.title.starts_with("Agents of"));
    });
    // A row's file that went away is said, not opened.
    act(
        &shell,
        cx,
        ShellAction::Library(Act::Reveal(a.join("gone"))),
    );
    assert!(shell.read_with(cx, |shell, _| shell.toast.is_some()));
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

#[gpui::test]
fn a_template_used_in_a_project_lands_on_the_canvas(cx: &mut TestAppContext) {
    let (a, b) = projects("template");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    command(&shell, cx, "factory templates");
    says(
        cx,
        &["Put this line on the project's canvas; nothing is saved"],
    );
    click(cx, "use-template-0");
    shell.update(cx, |shell, _| {
        assert_eq!(shell.screen, Screen::Factory);
        let line = shell.factory();
        assert!(line.is_some_and(|line| !line.drawn.borrow().is_empty()));
    });
    // By the keyboard too, and Save keeps it for the next start.
    command(&shell, cx, "factory templates");
    command(&shell, cx, "use template: blank");
    cx.simulate_keystrokes("cmd-s");
    cx.run_until_parked();
    let dir = shell.read_with(cx, |shell, _| shell.work_dir());
    let file = dir.map(|dir| dir.join(spiral_core::factory_line::FILE_NAME));
    assert!(file.is_some_and(|file| file.is_file()));
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
}

/// Matrix MI83: the project's files, found by name, opened and closed by ⌘O.
#[gpui::test]
fn the_files_palette_lists_the_projects_files(cx: &mut TestAppContext) {
    cx.update(spiral_gpui::menus::native::bind);
    let (a, b) = projects("files-palette");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    let key = shell.read_with(cx, |shell, _| {
        shell.state.desk.folders.keys().next().cloned()
    });
    assert!(key.is_some());
    if let Some(key) = key {
        act(&shell, cx, ShellAction::NewSession(key));
    }
    cx.simulate_keystrokes("cmd-o");
    cx.run_until_parked();
    cx.simulate_input("needle");
    shell.update(cx, |shell, cx| {
        assert!(shell.palette_open && shell.palette_mode == PaletteMode::Files);
        let rows = shell.palette_rows(cx);
        let names: Vec<_> = rows.iter().map(|row| row.0.to_string()).collect();
        assert_eq!(names, ["needle.txt"]);
    });
    cx.simulate_input("zzz");
    shell.update(cx, |shell, cx| assert!(shell.palette_rows(cx).is_empty()));
    cx.simulate_keystrokes("cmd-o");
    shell.read_with(cx, |shell, _| assert!(!shell.palette_open));
}

/// Matrix MI83 and MI47: with nothing to work on, each says so.
#[gpui::test]
fn files_and_go_to_line_say_what_they_lack(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    for wanted in [Command::FilesPalette, Command::GoToLine] {
        shell.update_in(cx, |shell, window, cx| {
            shell.toast = None;
            shell.run_menu(wanted, window, cx);
        });
        shell.read_with(cx, |shell, _| {
            assert!(!shell.palette_open && shell.toast.is_some(), "{wanted:?}");
        });
    }
}

/// Matrix MI84: the sidebar opens, and what is typed searches the projects.
#[gpui::test]
fn the_project_explorer_opens_the_sidebar_on_its_search(cx: &mut TestAppContext) {
    let (a, b) = projects("explorer");
    let (shell, cx) = window(cx, None, &[&a, &b]);
    shell.update(cx, |shell, _| shell.left_panel = false);
    command(&shell, cx, "project explorer");
    cx.simulate_input("beta");
    shell.read_with(cx, |shell, _| {
        assert!(shell.left_panel);
        assert_eq!(shell.state.desk.project_query, "beta");
    });
}

/// Matrix MI6, MI14, MI64, MI69, MI70 and MI76 to MI78: what the Tab and
/// Blocks lines change is still so after a restart.
#[gpui::test]
fn what_the_tab_and_block_lines_change_is_kept_over_a_restart(cx: &mut TestAppContext) {
    let (a, b) = projects("lines-kept");
    let run = |shell: &Entity<Shell>, cx: &mut VisualTestContext, line: Command| {
        shell.update_in(cx, |shell, window, cx| shell.run_menu(line, window, cx));
        cx.run_until_parked();
    };
    let names = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| {
            let own = shell.own_sessions().into_iter();
            own.map(|one| one.name).collect::<Vec<_>>()
        })
    };
    let flush = |shell: &Entity<Shell>, cx: &mut VisualTestContext| {
        shell.update(cx, |shell, _| {
            shell.flush_history();
            shell.home.clone()
        })
    };
    let home = {
        let (shell, cx) = window(cx, None, &[&a, &b]);
        let first = shell.read_with(cx, |shell, _| {
            shell.state.desk.folders.keys().next().cloned()
        });
        act(
            &shell,
            cx,
            ShellAction::NewSession(first.unwrap_or_default()),
        );
        shell.update_in(cx, |shell, window, cx| {
            said(&mut shell.talk, "talk");
            let turn = shell.blocks.start("echo hi", None, 1).unwrap_or(0);
            let ended = ["hi".to_string(), "\u{1e}0\u{1e}/tmp".to_string()];
            shell.blocks.hear(turn, &ended, 2);
            shell.show(Screen::Terminal, window, cx);
            shell.refresh_blocks(cx);
        });
        cx.run_until_parked();
        run(&shell, cx, Command::PreviousBlock);
        run(&shell, cx, Command::BookmarkBlock);
        run(&shell, cx, Command::RenameTab);
        cx.simulate_input("review");
        cx.simulate_keystrokes("enter");
        run(&shell, cx, Command::MoveTabUp);
        assert_eq!(names(&shell, cx), ["review", "talk"]);
        flush(&shell, cx)
    };
    {
        let (shell, cx) = window(cx, Some(&home), &[]);
        assert_eq!(names(&shell, cx), ["review", "talk"]);
        shell.read_with(cx, |shell, _| {
            assert!(shell.blocks.cards(0)[0].meta.contains("bookmarked"));
        });
        // The Terminal's is the tab the lines act on once it shows.
        shell.update_in(cx, |shell, window, cx| {
            shell.show(Screen::Terminal, window, cx);
        });
        run(&shell, cx, Command::MoveTabDown);
        flush(&shell, cx);
    }
    {
        let (shell, cx) = window(cx, Some(&home), &[]);
        assert_eq!(names(&shell, cx), ["talk", "review"]);
        shell.update_in(cx, |shell, window, cx| {
            shell.show(Screen::Terminal, window, cx);
        });
        run(&shell, cx, Command::ClearBlocks);
        flush(&shell, cx);
    }
    {
        let (shell, cx) = window(cx, Some(&home), &[]);
        shell.read_with(cx, |shell, _| assert!(shell.blocks.is_empty()));
        assert_eq!(names(&shell, cx), ["talk"]);
        shell.update_in(cx, |shell, window, cx| {
            shell.show(Screen::NewConversation, window, cx);
        });
        let open = shell.read_with(cx, |shell, _| {
            let one = shell.own_sessions().into_iter().next();
            one.map(|one| (one.project, one.id))
        });
        if let Some((project, id)) = open {
            act(&shell, cx, ShellAction::OpenSession(project, id));
        }
        // It takes two choices.
        run(&shell, cx, Command::CloseTab);
        run(&shell, cx, Command::CloseTab);
        assert!(names(&shell, cx).is_empty());
        flush(&shell, cx);
    }
    let (shell, cx) = window(cx, Some(&home), &[]);
    assert!(names(&shell, cx).is_empty(), "a closed tab stays closed");
    let _ = std::fs::remove_dir_all(a.parent().unwrap_or(&a));
    let _ = std::fs::remove_dir_all(b);
}
