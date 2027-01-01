//! Matrix section D: the tooltips, keyboard paths, error states and empty
//! states the main window's controls still lacked (#4959).

use std::path::Path;

use gpui::{Entity, TestAppContext, VisualTestContext};
use spiral_core::factory_line::canvas::Place;
use spiral_gpui::screens::factory::Act;
use spiral_gpui::shell::ShellAction;

use super::shell_gap_tests::tip;
use super::shell_tests::{act, click, command, projects, says, window};
use super::{Screen, Shell};

fn toast(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> String {
    shell.read_with(cx, |shell, _| {
        let said = shell.toast.as_ref();
        said.map_or_else(String::new, |(title, body)| format!("{title} {body}"))
    })
}

fn heard(shell: &Entity<Shell>, cx: &mut VisualTestContext, words: &str) {
    let said = toast(shell, cx);
    assert!(said.contains(words), "{words:?} not in {said:?}");
    shell.update(cx, |shell, _| shell.toast = None);
}

fn screen(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Screen {
    shell.read_with(cx, |shell, _| shell.screen)
}

fn line(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> String {
    shell.update(cx, |shell, _| {
        let line = shell.factory();
        line.map(|line| line.draft.text().to_string())
            .unwrap_or_default()
    })
}

fn factory_act(shell: &Entity<Shell>, cx: &mut VisualTestContext, what: Act) {
    act(shell, cx, ShellAction::Factory(what));
}

/// The first project's canvas, by the keyboard.
fn factory(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    cx.simulate_keystrokes("ctrl-4");
    cx.run_until_parked();
    assert!(screen(shell, cx) == Screen::Factory);
}

fn break_list(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    shell.read_with(cx, |shell, _| {
        assert!(std::fs::write(shell.home.join("projects.json"), "nonsense").is_ok());
    });
}

fn clean(project: &Path) {
    let _ = std::fs::remove_dir_all(project.parent().unwrap_or(project));
}

/// W2: a fresh install shows no stream; one that cannot be read says so,
/// and says what it is under the pointer.
#[gpui::test]
fn the_stream_state_is_absent_until_there_is_one(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    command(&shell, cx, "focus work items");
    shell.update(cx, |shell, cx| {
        shell.healthy = Some(false);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("tipped-stream-state").is_none(), "empty");
    shell.update(cx, |shell, cx| {
        shell.unreadable = true;
        assert_eq!(shell.stream(), Some(false));
        cx.notify();
    });
    cx.run_until_parked();
    tip(
        cx,
        "tipped-stream-state",
        "Whether the agent's stream is arriving",
    );
}

/// W9, W10 and W61: a first run offers the folder picker by pointer and key;
/// a list that does not read is said, and nothing is added or removed.
#[gpui::test]
fn adding_and_removing_a_project_say_what_went_wrong(cx: &mut TestAppContext) {
    let (a, _) = projects("add-remove");
    {
        let (shell, cx) = window(cx, None, &[]);
        assert!(shell.read_with(cx, |shell, _| shell.state.desk.folders.is_empty()));
        tip(cx, "said: Add a project folder", "Add a project folder");
        assert!(!cx.did_prompt_for_paths());
        command(&shell, cx, "add project folder");
        assert!(cx.did_prompt_for_paths(), "the key opens the picker");
        break_list(&shell, cx);
        shell.update(cx, |shell, cx| shell.add_folder(&a, cx));
        heard(&shell, cx, "The project was not added.");
        shell.update(cx, |shell, cx| shell.follow_folders(cx));
        cx.run_until_parked();
        heard(&shell, cx, "It is left as it is.");
    }
    let (shell, cx) = window(cx, None, &[&a]);
    let key = shell.read_with(cx, |shell, _| {
        shell.state.desk.folders.keys().next().cloned()
    });
    break_list(&shell, cx);
    act(
        &shell,
        cx,
        ShellAction::RemoveProject(key.unwrap_or_default()),
    );
    heard(&shell, cx, "The project was not removed.");
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.state.desk.folders.len()),
        1
    );
    clean(&a);
}

/// W17, W52, W54, W56 and W59: ⌃4 opens the factory; a file that cannot be
/// read or written is said, and an empty project has no line to save.
#[gpui::test]
fn a_factory_file_that_will_not_read_or_write_is_said(cx: &mut TestAppContext) {
    let (a, _) = projects("bad-file");
    let file = a.join("spiral.factory.yaml");
    assert!(std::fs::create_dir(&file).is_ok());
    let (shell, cx) = window(cx, None, &[&a]);
    cx.simulate_keystrokes("ctrl-4");
    cx.run_until_parked();
    assert!(screen(&shell, cx) != Screen::Factory);
    heard(&shell, cx, "The factory file cannot be read");
    assert!(std::fs::remove_dir(&file).is_ok());
    factory(&shell, cx);
    // Empty: no line on either face, and saving says why.
    assert!(cx.debug_bounds("factory-start").is_some());
    assert!(cx.debug_bounds("factory-yaml-panel").is_none());
    cx.simulate_keystrokes("cmd-shift-y");
    assert!(screen(&shell, cx) == Screen::FactoryFile);
    cx.simulate_keystrokes("cmd-s");
    heard(&shell, cx, "Choose a template");
    cx.simulate_keystrokes("cmd-shift-y");
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    assert!(!line(&shell, cx).is_empty());
    assert!(std::fs::create_dir(&file).is_ok());
    for on_file in [false, true] {
        if on_file {
            cx.simulate_keystrokes("cmd-shift-y");
        }
        cx.simulate_keystrokes("cmd-s");
        cx.run_until_parked();
        heard(&shell, cx, "Nothing was saved.");
    }
    clean(&a);
}

/// W58: a template is kept by the keyboard; with no line there is none to
/// keep. W68: own templates that cannot be read are said on the chooser.
#[gpui::test]
fn templates_say_when_there_is_nothing_to_keep_or_read(cx: &mut TestAppContext) {
    let (a, _) = projects("keep");
    let (shell, cx) = window(cx, None, &[&a]);
    command(&shell, cx, "factory templates");
    command(&shell, cx, "save this line as a template");
    heard(&shell, cx, "no template");
    shell.read_with(cx, |shell, _| {
        assert!(std::fs::write(shell.home.join("templates"), "not a folder").is_ok());
    });
    shell.update_in(cx, |shell, window, cx| shell.open_factory(window, cx));
    cx.run_until_parked();
    shell.read_with(cx, |shell, _| {
        let said = shell.templates_error.clone().unwrap_or_default();
        assert!(said.contains("templates cannot be read"), "{said:?}");
    });
    assert!(cx.debug_bounds("factory-start").is_some());
    tip(cx, "factory-start-0", "Put “Standard ship” on the canvas");
    clean(&a);
}

/// W44, W50, W66 and W67: what only the pointer could do on the canvas is a
/// palette line, and none is offered while there is no line.
#[gpui::test]
fn the_palette_works_the_factorys_controls(cx: &mut TestAppContext) {
    let (a, _) = projects("by-keys");
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    let offered =
        |cx: &mut VisualTestContext| shell.read_with(cx, |shell, _| shell.factory_entries().len());
    assert_eq!(offered(cx), 0, "no line yet");
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    let before = line(&shell, cx);
    command(&shell, cx, "add block: review agent");
    assert!(line(&shell, cx).len() > before.len(), "a block was added");
    command(&shell, cx, "follow the shared template");
    let shared = line(&shell, cx);
    command(&shell, cx, "give this project its own line");
    assert_ne!(line(&shell, cx), shared, "the own line is back");
    let folded = |cx: &mut VisualTestContext| {
        shell.update(cx, |shell, _| {
            shell.factory().is_some_and(|line| line.folded)
        })
    };
    command(&shell, cx, "fold or open the file panel");
    assert!(folded(cx));
    command(&shell, cx, "fold or open the file panel");
    assert!(!folded(cx));
    cx.simulate_keystrokes("cmd-shift-y");
    command(&shell, cx, "what each step may touch");
    assert!(shell.update(cx, |shell, _| shell
        .factory()
        .is_some_and(|line| line.scopes)));
    // No run, no proof to save.
    assert!(cx
        .debug_bounds("said: Save the newest run's proof to a file")
        .is_none());
    assert_eq!(offered(cx), 1);
    clean(&a);
}

/// W50: "Own line" on a project that has only the shared one says why.
#[gpui::test]
fn own_line_with_none_kept_says_why(cx: &mut TestAppContext) {
    let (a, _) = projects("own-none");
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    factory_act(&shell, cx, Act::FollowTemplate);
    cx.simulate_keystrokes("cmd-s");
    cx.run_until_parked();
    shell.update(cx, |shell, _| shell.factories.clear());
    shell.update_in(cx, |shell, window, cx| shell.open_factory(window, cx));
    cx.run_until_parked();
    shell.update(cx, |shell, _| shell.toast = None);
    click(cx, "said: Give this project a line of its own");
    heard(&shell, cx, "This project follows its shared template");
    clean(&a);
}

/// W67: a proof that cannot be made is said, by the key and the button.
#[gpui::test]
fn a_proof_that_cannot_be_made_is_said(cx: &mut TestAppContext) {
    let (a, _) = projects("no-proof");
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    cx.simulate_keystrokes("1");
    cx.simulate_keystrokes("cmd-shift-y");
    cx.run_until_parked();
    shell.update(cx, |shell, cx| {
        if let Some(line) = shell.factory() {
            line.shown.run = Some("no-such-run".into());
        }
        cx.notify();
    });
    cx.run_until_parked();
    says(cx, &["Save the newest run's proof to a file"]);
    command(&shell, cx, "save the newest run's proof");
    assert!(cx.did_prompt_for_new_path());
    let to = a.join("proof.json");
    cx.simulate_new_path_selection(|_| Some(to.clone()));
    cx.run_until_parked();
    heard(&shell, cx, "No proof was saved.");
    assert!(!to.exists());
    clean(&a);
}

/// W48, W51, W75, W76 and W99: cards, chips, settings and rename say what
/// they are; a refused value or an unreadable line is said.
#[gpui::test]
fn cards_chips_and_settings_say_what_they_are_and_what_failed(cx: &mut TestAppContext) {
    let (a, _) = projects("cards");
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    // W51: a chip says what it adds.
    tip(
        cx,
        "factory-mode-schedule",
        "Add a trigger that works by schedule (S)",
    );
    tip(
        cx,
        "card-trigger.card",
        "Drag or ⌥ arrows move it; double-click or I for settings",
    );
    // With no card picked, I says so.
    factory_act(&shell, cx, Act::Pick(Place::Done));
    shell.update(cx, |shell, _| {
        if let Some(line) = shell.factory() {
            line.draft.picked = None;
        }
    });
    cx.simulate_keystrokes("i");
    heard(&shell, cx, "No card is picked");
    command(&shell, cx, "add block: slack");
    cx.run_until_parked();
    let step = shell.update(cx, |shell, _| {
        shell.factory().and_then(|line| line.draft.picked.clone())
    });
    assert!(matches!(step, Some(Place::Step(_))), "{step:?}");
    // Clear of the file panel, which lies over the canvas's right side.
    factory_act(&shell, cx, Act::FoldPanel);
    tip(cx, "rename-start", "Rename this step's id (⏎)");
    cx.simulate_keystrokes("i");
    cx.run_until_parked();
    tip(
        cx,
        "factory-setting-channel",
        "Type the value; ⇥ moves on, ⏎ sets it",
    );
    // W76: a new Slack step has no channel yet.
    shell.read_with(cx, |shell, _| {
        let place = shell.state.desk.place.clone().unwrap_or_default();
        let view = shell.settings_view(&place);
        let fields = view.map(|view| view.fields).unwrap_or_default();
        assert!(fields.iter().any(|field| field.line.text.is_empty()));
    });
    cx.simulate_keystrokes("escape escape");
    // W75: a way to add an output says what it does.
    let step = line(&shell, cx)
        .lines()
        .find_map(|line| line.trim().strip_prefix("- id: "))
        .map(str::to_string);
    factory_act(
        &shell,
        cx,
        Act::Inspect(Place::Step(step.unwrap_or_default())),
    );
    let said = shell.read_with(cx, |shell, _| {
        let first = shell.action_views().into_iter().next();
        first.map(|one| one.tip.to_string()).unwrap_or_default()
    });
    assert!(!said.is_empty());
    tip(cx, "factory-output-0", said.leak());
    cx.simulate_keystrokes("escape");
    // A file that no longer parses cannot take a trigger.
    shell.update(cx, |shell, cx| {
        if let Some(line) = shell.factory() {
            line.draft.change("trigger: [".into());
        }
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("p");
    heard(&shell, cx, "The line is as it was.");
    // W54: nor is it written.
    cx.simulate_keystrokes("cmd-s");
    heard(&shell, cx, "Nothing was saved.");
    clean(&a);
}

/// W49: ⌫ on the only trigger is refused with the reason.
#[gpui::test]
fn deleting_the_only_trigger_is_refused(cx: &mut TestAppContext) {
    cx.update(spiral_gpui::menus::native::bind);
    let (a, _) = projects("delete");
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    let before = line(&shell, cx);
    factory_act(&shell, cx, Act::Pick(Place::Trigger));
    cx.simulate_keystrokes("backspace");
    heard(&shell, cx, "A line needs a trigger");
    assert_eq!(line(&shell, cx), before);
    clean(&a);
}

/// W55: the panel's handle says what it does, and a width that cannot be
/// kept is said.
#[gpui::test]
fn a_panel_width_that_cannot_be_kept_is_said(cx: &mut TestAppContext) {
    let (a, _) = projects("width");
    let (shell, cx) = window(cx, None, &[&a]);
    shell.read_with(cx, |shell, _| {
        assert!(std::fs::create_dir_all(shell.home.join("gpui-factory-panel")).is_ok());
    });
    factory(&shell, cx);
    shell.update(cx, |shell, _| shell.toast = None);
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    tip(
        cx,
        "factory-panel-handle",
        "Drag to resize ([ and ]). Double-click for the usual width.",
    );
    shell.update(cx, |shell, _| shell.toast = None);
    cx.simulate_keystrokes("[");
    heard(&shell, cx, "The panel's width was not kept");
    clean(&a);
}

/// W46, W71 and W74: an empty canvas has no wire to work; a refused wire
/// made by the keys says why.
#[gpui::test]
fn wires_are_empty_on_a_new_canvas_and_refused_by_keys(cx: &mut TestAppContext) {
    let (a, _) = projects("wires");
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    cx.simulate_keystrokes("w");
    assert!(cx.debug_bounds("factory-start").is_some());
    assert!(cx.debug_bounds("factory-unwire").is_none());
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    let step = line(&shell, cx)
        .lines()
        .find_map(|line| line.trim().strip_prefix("- id: "))
        .map(str::to_string);
    let step = Place::Step(step.unwrap_or_default());
    factory_act(&shell, cx, Act::Pick(step));
    let before = line(&shell, cx);
    // Back to the trigger, which takes no wire.
    cx.simulate_keystrokes("w left enter");
    cx.run_until_parked();
    heard(&shell, cx, "The line is as it was.");
    assert_eq!(line(&shell, cx), before);
    clean(&a);
}

/// W59: each tab of a project with nothing in it says so.
#[gpui::test]
fn each_tab_says_when_it_holds_nothing(cx: &mut TestAppContext) {
    let (_, b) = projects("tabs");
    let (shell, cx) = window(cx, None, &[&b]);
    for (key, part) in [
        ("ctrl-2", "library-empty"),
        ("ctrl-3", "library-empty"),
        ("ctrl-4", "factory-start"),
    ] {
        cx.simulate_keystrokes(key);
        cx.run_until_parked();
        if key == "ctrl-2" {
            // What is installed is this machine's own.
            shell.update(cx, |shell, cx| {
                shell.library.view.list.rows.clear();
                cx.notify();
            });
            cx.run_until_parked();
        }
        assert!(cx.debug_bounds(part).is_some(), "{key}");
    }
    cx.simulate_keystrokes("ctrl-5");
    cx.run_until_parked();
    assert!(screen(&shell, cx) == Screen::Dashboard);
    cx.simulate_keystrokes("ctrl-1");
    cx.run_until_parked();
    assert!(cx.debug_bounds("no-sessions").is_some());
    clean(&b);
}

/// W64, W97 and W100: the narrow window's Projects panel has a key, the zoom
/// buttons say what they do, and a palette that names no work item says so.
#[gpui::test]
fn panels_zoom_and_the_palette_answer(cx: &mut TestAppContext) {
    let (a, _) = projects("panels");
    let (shell, cx) = window(cx, None, &[&a]);
    command(&shell, cx, "no work item is called this");
    assert!(shell.read_with(cx, |shell, _| shell.palette_open));
    assert!(cx.debug_bounds("palette-none: No commands").is_some());
    cx.simulate_keystrokes("escape");
    factory(&shell, cx);
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    tip(cx, "factory-zoom-out", "Zoom out (⌘−)");
    tip(cx, "factory-zoom-in", "Zoom in (⌘=)");
    tip(cx, "factory-zoom-reset", "Back to 100% (⌘0)");
    cx.simulate_resize(gpui::size(gpui::px(800.0), gpui::px(900.0)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("said: Add a project folder").is_none());
    command(&shell, cx, "focus projects");
    assert!(cx.debug_bounds("said: Add a project folder").is_some());
    clean(&a);
}

/// W4 and W25: what the system would not open is said in the window.
#[gpui::test]
fn a_window_or_a_page_that_will_not_open_is_said(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    shell.update(cx, |shell, cx| shell.no_settings("no display".into(), cx));
    heard(&shell, cx, "The Settings window did not open");
    shell.update(cx, |shell, _| {
        shell.browser = Some(|_| Err("no browser".into()));
    });
    act(&shell, cx, ShellAction::OpenChangelog);
    heard(&shell, cx, "The browser did not open https://");
    // MI55: the menu's own line.
    cx.dispatch_action(spiral_gpui::menus::MenuCommand(
        spiral_gpui::menus::Command::Changelog,
    ));
    cx.run_until_parked();
    heard(&shell, cx, "The browser did not open https://");
    assert!(cx.opened_url().is_none());
}

/// W45: Tab picks a card and ⌥ with an arrow moves it, into the file.
#[gpui::test]
fn a_card_is_picked_and_moved_by_keys(cx: &mut TestAppContext) {
    let (a, _) = projects("nudge");
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    let picked = |cx: &mut VisualTestContext| {
        shell.update(cx, |shell, _| {
            let line = shell.factory()?;
            let place = line.draft.picked.clone()?;
            let at = line.drawn.borrow().get(&place.key()).copied()?;
            Some((place, at))
        })
    };
    assert!(picked(cx).is_none(), "nothing is picked yet");
    let before = line(&shell, cx);
    cx.simulate_keystrokes("alt-right");
    assert_eq!(line(&shell, cx), before, "no card, no move");
    cx.simulate_keystrokes("tab tab");
    let second = picked(cx).map(|one| one.0);
    cx.simulate_keystrokes("shift-tab");
    assert_ne!(picked(cx).map(|one| one.0), second);
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    let was = picked(cx);
    assert!(was.is_some(), "a card is picked");
    let Some((place, (x, y))) = was else { return };
    cx.simulate_keystrokes("alt-right");
    cx.run_until_parked();
    assert_eq!(picked(cx), Some((place.clone(), (x + 20, y))));
    cx.simulate_keystrokes("alt-down");
    cx.run_until_parked();
    assert_eq!(picked(cx), Some((place, (x + 20, y + 20))));
    assert_ne!(line(&shell, cx), before, "the place is in the file");
    cx.simulate_keystrokes("cmd-s");
    cx.run_until_parked();
    let saved = std::fs::read_to_string(a.join("spiral.factory.yaml")).unwrap_or_default();
    assert_eq!(saved, line(&shell, cx));
    clean(&a);
}

/// W77: a criterion of the Done card waits until a run has proven it.
#[gpui::test]
fn the_done_card_shows_evidence_only_for_what_a_run_proved(cx: &mut TestAppContext) {
    let (a, _) = projects("done");
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    cx.simulate_keystrokes("1");
    cx.run_until_parked();
    let first = shell.update(cx, |shell, _| {
        let line = shell.factory()?;
        let shown = spiral_core::factory_line::canvas::canvas(line.draft.line());
        let mut criteria = shown.cards.iter().flat_map(|card| card.criteria.clone());
        criteria.next()
    });
    assert!(first.is_some(), "the template says when it is done");
    let Some((name, words)) = first else { return };
    let waiting: &'static str = format!("criterion-waiting: {words}").leak();
    let proven: &'static str = format!("criterion-evidence: {words}").leak();
    assert!(cx.debug_bounds(waiting).is_some(), "{waiting}");
    assert!(cx.debug_bounds(proven).is_none());
    shell.update(cx, |shell, cx| {
        if let Some(line) = shell.factory() {
            line.shown.proven.insert(name);
        }
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds(proven).is_some(), "{proven}");
    let unread: &'static str = format!("criterion-not read: {words}").leak();
    shell.update(cx, |shell, cx| {
        if let Some(line) = shell.factory() {
            line.shown.proven.clear();
            line.shown.unread = true;
        }
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds(unread).is_some(), "{unread}");
    assert!(cx.debug_bounds(waiting).is_none(), "{waiting}");
    clean(&a);
}

/// K16: the version chip counts the file's commits and opens the overview.
#[gpui::test]
fn the_version_chip_opens_the_overview(cx: &mut TestAppContext) {
    let (a, _) = projects("chip");
    let file = a.join("spiral.factory.yaml");
    let text = spiral_core::factory_line::draft::TEMPLATES[0].1;
    assert!(std::fs::write(&file, text).is_ok());
    for args in [
        &["add", "spiral.factory.yaml"][..],
        &["commit", "-qm", "line"][..],
    ] {
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&a)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status();
        assert!(git.is_ok_and(|status| status.success()));
    }
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    let open = |cx: &mut VisualTestContext| {
        shell.update(cx, |shell, _| {
            shell.factory().is_some_and(|line| line.over.is_some())
        })
    };
    assert!(!open(cx));
    click(cx, "factory-version");
    assert!(open(cx), "the overview stands over the canvas");
    clean(&a);
}

/// W66: the canvas and the file both say a line that does not read.
#[gpui::test]
fn switching_views_keeps_saying_what_is_wrong(cx: &mut TestAppContext) {
    let (a, _) = projects("wrong");
    let file = a.join("spiral.factory.yaml");
    assert!(std::fs::write(&file, "nonsense: [").is_ok());
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    assert!(cx.debug_bounds("factory-problems").is_some(), "the canvas");
    cx.simulate_keystrokes("cmd-shift-y");
    cx.run_until_parked();
    assert!(screen(&shell, cx) == Screen::FactoryFile);
    cx.simulate_keystrokes("cmd-shift-y");
    cx.run_until_parked();
    assert!(cx.debug_bounds("factory-problems").is_some(), "and back");
    clean(&a);
}

/// W104: a store that cannot be read is said, and nothing offers an archive.
#[gpui::test]
fn an_unreadable_store_offers_no_archive(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    command(&shell, cx, "focus work items");
    shell.update(cx, |shell, cx| {
        shell.healthy = Some(false);
        shell.unreadable = true;
        assert!(shell.state.items.is_empty());
        assert_eq!(shell.blank().words(), "The trace store cannot be read");
        assert!(shell.archived_chip().is_none());
        cx.notify();
    });
}

/// W35: a palette row says what it is and its key under the pointer.
#[gpui::test]
fn a_palette_row_says_what_it_does(cx: &mut TestAppContext) {
    let (shell, cx) = window(cx, None, &[]);
    shell.update_in(cx, |shell, window, cx| {
        shell.open_palette(window, cx);
    });
    cx.simulate_input("settings");
    cx.run_until_parked();
    let words = shell.update(cx, |shell, cx| {
        let rows = shell.palette_rows(cx);
        rows.first().map(|(label, keys, _)| match keys.is_empty() {
            true => label.to_string(),
            false => format!("{label} ({keys})"),
        })
    });
    assert!(words.is_some(), "a row is listed");
    tip(cx, "palette-row-0", words.unwrap_or_default().leak());
}

/// K9: the Improve layer is shown by press or key, says what is recorded and
/// is still shown after a restart.
#[gpui::test]
fn the_improve_layer_is_shown_kept_and_leads_to_the_overview(cx: &mut TestAppContext) {
    let (a, _) = projects("improve");
    let file = a.join("spiral.factory.yaml");
    let text = spiral_core::factory_line::draft::TEMPLATES[0].1;
    assert!(std::fs::write(&file, text).is_ok());
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    assert!(cx.debug_bounds("improve-layer").is_none());
    click(cx, "factory-improve");
    assert!(cx.debug_bounds("improve-layer").is_some());
    for id in [
        "improve-traces",
        "improve-analysis",
        "improve-proposal",
        "improve-gate",
    ] {
        assert!(cx.debug_bounds(id).is_some(), "{id}");
    }
    let home = shell.update(cx, |shell, _| shell.home.clone());
    assert!(spiral_gpui::factory_panel::improving(&home).is_ok_and(|on| on));
    cx.simulate_keystrokes("m");
    assert!(cx.debug_bounds("improve-layer").is_none());
    cx.simulate_keystrokes("m");
    click(cx, "improve-gate");
    shell.update(cx, |shell, _| {
        assert!(shell.factory().is_some_and(|line| line.over.is_some()));
    });
    assert!(cx.debug_bounds("overview-factory").is_some());
    click(cx, "overview-factory");
    shell.update(cx, |shell, _| {
        assert!(shell.factory().is_some_and(|line| line.over.is_none()));
    });
    clean(&a);
}

/// W74: a way out says what it does under the pointer.
#[gpui::test]
fn a_port_says_how_to_wire_it(cx: &mut TestAppContext) {
    let (a, _) = projects("port");
    let file = a.join("spiral.factory.yaml");
    let text = spiral_core::factory_line::draft::TEMPLATES[0].1;
    assert!(std::fs::write(&file, text).is_ok());
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    let named = shell.update(cx, |shell, _| {
        let line = shell.factory()?;
        let canvas = spiral_core::factory_line::canvas::canvas(line.draft.line());
        canvas.cards.iter().find_map(|card| {
            let out = card.ports.first()?.label().to_string();
            Some((format!("port-{}-{out}", card.place.key()), out))
        })
    });
    assert!(named.is_some());
    if let Some((id, label)) = named {
        let id: &'static str = id.leak();
        let said: &'static str =
            format!("{label}: drag to a card, or click then click a card").leak();
        tip(cx, id, said);
    }
    clean(&a);
}

/// K10: the file view's presses say what they do, and its keys go there and
/// back.
#[gpui::test]
fn the_file_view_says_and_keys_its_presses(cx: &mut TestAppContext) {
    let (a, _) = projects("yaml-tips");
    let file = a.join("spiral.factory.yaml");
    let text = spiral_core::factory_line::draft::TEMPLATES[0].1;
    assert!(std::fs::write(&file, text).is_ok());
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    cx.simulate_keystrokes("cmd-shift-y");
    cx.run_until_parked();
    assert!(screen(&shell, cx) == Screen::FactoryFile);
    tip(
        cx,
        "said: Back to the canvas (⌘⇧Y)",
        "Back to the canvas (⌘⇧Y)",
    );
    tip(cx, "said: Write the file (⌘S)", "Write the file (⌘S)");
    tip(
        cx,
        "said: What each step may touch, and back",
        "What each step may touch, and back",
    );
    cx.simulate_keystrokes("cmd-shift-y");
    cx.run_until_parked();
    assert!(screen(&shell, cx) == Screen::Factory);
    clean(&a);
}

/// The file view's step list says what the newest run did with each step.
#[gpui::test]
fn the_step_list_says_what_the_newest_run_did(cx: &mut TestAppContext) {
    let (a, _) = projects("steps-past");
    let file = a.join("spiral.factory.yaml");
    let text = spiral_core::factory_line::draft::TEMPLATES[0].1;
    assert!(std::fs::write(&file, text).is_ok());
    let (shell, cx) = window(cx, None, &[&a]);
    factory(&shell, cx);
    cx.simulate_keystrokes("cmd-shift-y");
    cx.run_until_parked();
    assert!(cx.debug_bounds("step-state-build: no run yet").is_some());
    shell.update(cx, |shell, cx| {
        if let Some(line) = shell.factory() {
            line.shown.run = Some("r1".into());
            line.shown.past.insert("build".into(), "done".into());
        }
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("step-state-build: done").is_some());
    assert!(cx
        .debug_bounds("step-state-review-draft: not run")
        .is_some());
    clean(&a);
}
