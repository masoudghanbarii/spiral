//! Headless UI tests for the first-run onboarding flow (design system D6,
//! issue #50): an `egui_kittest` harness paints `spiral_app::ui::paint`
//! — which routes every pixel to `spiral_app::onboarding::paint` while
//! `AppState::onboarding` holds — against a literal state seeded through
//! the pure `spiral_core::app::update`, exactly like the window. Every
//! click, keystroke and row pick asserts the fold's view of the flow; no
//! GPU, no window, no reader thread, and nothing at all is written to
//! disk (the fold's `SaveSettings` effect is dropped with the rest).

use egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;

use spiral_app::ui;
use spiral_core::app::{update, AppState, CursorStyle, Effect, Msg, Settings, ShellChoice, Step};

/// The window the flow fills: the six screens stay inside it (the list
/// scrolls inside its own ScrollArea), so the accessibility tree is not
/// culled below the fold.
const SIZE: egui::Vec2 = egui::Vec2::new(1280.0, 800.0);

/// The shells the fixture reader offers, its detected one and the
/// repos the fixture scan names — what the reader thread answers in the
/// real window, fixed here so no test reads the real disk.
const SHELLS: &[&str] = &["/bin/zsh", "/bin/bash", "/bin/fish"];
const DETECTED: &str = "/bin/zsh";
const PROJECTS: &[&str] = &[
    "/Users/hmac/repositories/spiral",
    "/Users/hmac/repositories/dashboard",
    "/Users/hmac/repositories/agent",
];

/// A first-launch state walked straight through the fold: the settings
/// default (`onboarding_done` false) opens the flow, and the two
/// background answers arrive before the first paint — the way the real
/// reader thread answers within a frame.
fn onboarding_state() -> AppState {
    let mut state = AppState::default();
    let _ = update(&mut state, Msg::SettingsLoaded(Settings::default()));
    answer_shells(&mut state);
    answer_projects(&mut state);
    state
}

/// Fold the shells read's answer into the state (the reader thread's
/// [`spiral_core::app::Effect::LoadShells`]).
fn answer_shells(state: &mut AppState) {
    let _ = update(
        state,
        Msg::ShellsFound {
            shells: SHELLS.iter().map(|shell| shell.to_string()).collect(),
            detected: Some(DETECTED.into()),
        },
    );
}

/// Fold the project scan's answer into the state (the reader thread's
/// [`spiral_core::app::Effect::ScanProjects`]).
fn answer_projects(state: &mut AppState) {
    let _ = update(
        state,
        Msg::ProjectsFound(PROJECTS.iter().map(|path| path.to_string()).collect()),
    );
}

/// Paint the app exactly the way the window does, applying every message
/// the paint releases through the pure `update`, so pointer and keyboard
/// events move state the way they would on screen.
fn harness(state: AppState) -> Harness<'static, AppState> {
    Harness::builder()
        .with_size(SIZE)
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, state: &mut AppState| {
                let mut answers = Vec::new();
                for msg in ui::paint(state, ui) {
                    for effect in update(state, msg) {
                        answers.push(effect);
                    }
                }
                // The effects the paint asked for are answered the way
                // the real reader thread answers them — from the fixed
                // fixtures, never the disk. Everything else (the
                // settings write among them) drops, as before.
                for effect in answers {
                    match effect {
                        Effect::LoadShells => answer_shells(state),
                        Effect::ScanProjects => answer_projects(state),
                        _ => {}
                    }
                }
            },
            state,
        )
}

/// Walk the flow from Welcome to `step` by the buttons' own labels: the
/// first step is the Welcome screen's "Get started", the rest are the
/// bottom row's "Continue" — which never skips, by the fold's own rule.
fn walk_to(harness: &mut Harness<AppState>, step: Step) {
    loop {
        // Settle first: a click's state change is folded during the
        // frame it lands in, and the next frame paints its screen.
        harness.run();
        let current = harness
            .state()
            .onboarding
            .as_ref()
            .expect("the flow is still open while walking")
            .step;
        if current == step {
            return;
        }
        let label = if current == Step::Welcome {
            "Get started"
        } else {
            "Continue"
        };
        harness.get_by_label(label).click();
    }
}

#[test]
fn the_flow_walks_all_six_screens_by_label() {
    let mut harness = harness(onboarding_state());

    // The window names the screen it is on, every step of the way.
    harness.get_by_label("Step 1 of 6 — Welcome");
    harness.get_by_label("Get started");

    for (n, title) in [
        (2, "Pick your shell"),
        (3, "Make it yours"),
        (4, "Open your first project"),
        (5, "Three keys"),
        (6, "Ready"),
    ] {
        walk_to(&mut harness, Step::ALL[n - 1]);
        // The window names its screen and where it stands: the strip's
        // one labeled element ("Step N of 6 — <title>") is the testable
        // string, for the tests and screen readers alike.
        let strip = format!("Step {n} of 6 — {title}");
        harness.get_by_label(strip.as_str());
    }

    // Ready's door, and only Ready's.
    harness.get_by_label("Open Spiral").click();
    harness.run();

    // The flow closed and its choices are recorded; the window is the
    // fleet, empty.
    let state = harness.into_state();
    assert_eq!(state.onboarding, None, "the flow is gone after finishing");
    assert!(
        state.settings.onboarding_done,
        "finishing the flow must record it in the settings"
    );
    assert_eq!(state.settings.shell, "/bin/zsh", "the detected shell held");
}

#[test]
fn back_on_welcome_is_a_dead_end() {
    let mut harness = harness(onboarding_state());
    harness.run();

    // The Escape key walks back; on the first screen it has nowhere to
    // go: the fold keeps Welcome.
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert_eq!(
        harness.state().onboarding.as_ref().expect("open").step,
        Step::Welcome,
        "back from Welcome changes nothing"
    );

    // The painted Back stays inert under a click as well: the disabled
    // surface answers nothing.
    harness.get_by_label("Back").click();
    harness.run();
    assert_eq!(
        harness.state().onboarding.as_ref().expect("open").step,
        Step::Welcome,
        "the inert Back button answers a click with nothing"
    );
}

#[test]
fn escape_backs_up_one_screen_from_anywhere_but_welcome() {
    let mut harness = harness(onboarding_state());
    walk_to(&mut harness, Step::Look);

    harness.key_press(egui::Key::Escape);
    harness.run();
    assert_eq!(
        harness.state().onboarding.as_ref().expect("open").step,
        Step::Shell,
        "Escape walks back one screen"
    );

    harness.key_press(egui::Key::Escape);
    harness.run();
    assert_eq!(
        harness.state().onboarding.as_ref().expect("open").step,
        Step::Welcome
    );
}

#[test]
fn enter_with_nothing_focused_advances_exactly_one_screen() {
    let mut harness = harness(onboarding_state());
    harness.run();

    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(
        harness.state().onboarding.as_ref().expect("open").step,
        Step::Shell,
        "one Enter, one screen"
    );

    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(
        harness.state().onboarding.as_ref().expect("open").step,
        Step::Look,
        "one Enter, still one screen"
    );
}

#[test]
fn a_focused_control_takes_enter_once_and_the_flow_never_double_steps() {
    let mut harness = harness(onboarding_state());
    harness.run();

    // Tab focuses the flow's controls; the focused one owns Enter, and
    // the ungated global Enter must not fire on top of it.
    harness.key_press(egui::Key::Tab);
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();

    let state = harness.into_state();
    // Whichever control took the Enter, its single effect is one step:
    // either the focused control ("Skip" or "Get started" on Welcome)
    // acted once, or nothing did — the flow walked on at most once and
    // never twice.
    match state.onboarding {
        // Enter landed on "Skip": one action, the flow closed.
        None => {}
        Some(onboarding) => assert!(
            matches!(onboarding.step, Step::Welcome | Step::Shell),
            "one focused Enter walks one screen, not two (got {:?})",
            onboarding.step
        ),
    }
}

#[test]
fn the_shell_screen_offers_each_row_and_picking_one_chooses_it() {
    let mut harness = harness(onboarding_state());
    walk_to(&mut harness, Step::Shell);

    // Every shell the read offered is a row of its own.
    harness.get_by_label("/bin/zsh");
    harness.get_by_label("/bin/bash");
    harness.get_by_label("/bin/fish");

    // The detected one is held by default (the fold preselected it), and
    // the flow says so.
    harness.get_by_label("detected");

    harness.get_by_label("/bin/bash").click();
    harness.run();
    assert_eq!(
        harness.state().onboarding.as_ref().expect("open").shell,
        ShellChoice {
            path: "/bin/bash".into(),
            custom: false,
        },
        "the picked row is the choice"
    );
}

#[test]
fn typing_into_the_custom_path_is_the_choice_keystroke_by_keystroke() {
    let mut harness = harness(onboarding_state());
    walk_to(&mut harness, Step::Shell);

    // Picking "Custom path…" spreads open the one text field.
    harness.get_by_label("Custom path…").click();
    harness.run();
    let field = harness.get_by_role(Role::TextInput);
    field.focus();
    harness.run();
    harness
        .get_by_role(Role::TextInput)
        .type_text("/opt/homebrew/bin/fish");
    harness.run();

    assert_eq!(
        harness.state().onboarding.as_ref().expect("open").shell,
        ShellChoice {
            path: "/opt/homebrew/bin/fish".into(),
            custom: true,
        },
        "the typed path *is* the choice"
    );
}

#[test]
fn the_import_profiles_toggle_flips_the_flow_state() {
    let mut harness = harness(onboarding_state());
    walk_to(&mut harness, Step::Shell);

    harness
        .get_by_label("Import profiles from Terminal.app")
        .click();
    harness.run();
    assert!(
        harness
            .state()
            .onboarding
            .as_ref()
            .expect("open")
            .import_profiles,
        "the toggle's click flips its state"
    );
}

#[test]
fn the_segmented_control_shapes_the_cursor_and_the_preview_says_so() {
    let mut harness = harness(onboarding_state());
    walk_to(&mut harness, Step::Look);

    // The three options, and the card reading the held shape.
    harness.get_by_label("Preview — cursor Block");

    harness.get_by_label("Bar").click();
    harness.run();
    let onboarding = harness.state().onboarding.as_ref().expect("open");
    assert_eq!(
        onboarding.cursor,
        CursorStyle::Bar,
        "the segmented control's pick is the cursor"
    );

    // And the card answers: the preview's own label follows the shape.
    harness.get_by_label("Preview — cursor Bar");

    harness.get_by_label("Underline").click();
    harness.run();
    harness.get_by_label("Preview — cursor Underline");
}

#[test]
fn a_project_row_picks_and_a_second_click_lets_it_go() {
    let mut harness = harness(onboarding_state());
    walk_to(&mut harness, Step::Project);

    // The scan's repos are rows.
    harness.get_by_label("/Users/hmac/repositories/spiral");
    harness.get_by_label("/Users/hmac/repositories/dashboard");

    harness
        .get_by_label("/Users/hmac/repositories/spiral")
        .click();
    harness.run();
    let onboarding = harness.state().onboarding.as_ref().expect("open");
    assert_eq!(
        onboarding.project.clone().map(|p| p.display().to_string()),
        Some("/Users/hmac/repositories/spiral".into()),
        "the picked row is the project"
    );

    // The same row again deselects: the fold treats a same-value pick
    // as letting it go.
    harness
        .get_by_label("/Users/hmac/repositories/spiral")
        .click();
    harness.run();
    assert_eq!(
        harness.state().onboarding.as_ref().expect("open").project,
        None,
        "picking the held row lets it go"
    );
}

#[test]
fn the_keys_screen_holds_its_toggle_and_only_ever_previews_shell_writes() {
    let mut harness = harness(onboarding_state());
    walk_to(&mut harness, Step::Keys);

    // The three keys to remember.
    harness.get_by_label("⌘K");
    harness.get_by_label("⌘D");
    harness.get_by_label("⌘R");

    // Off, the flow says plainly that no shell file is touched.
    harness.get_by_label_contains("off: Spiral will not touch any shell file");

    harness.get_by_label("Add shell integration").click();
    harness.run();
    let onboarding = harness.state().onboarding.as_ref().expect("open");
    assert!(
        onboarding.shell_integration,
        "the toggle records the preference"
    );

    // On, the preview says the change waits for a later confirm — the
    // flow itself never writes a shell file.
    harness.get_by_label_contains("Nothing is written here");
}

#[test]
fn skip_lands_on_the_fleet_with_the_defaults_recorded() {
    let mut harness = harness(onboarding_state());
    harness.run();

    harness.get_by_label("Skip").click();
    harness.run();

    // The window is the fleet now: the empty store's honest words — the
    // flow is over and the app's own face is back.
    harness.get_by_label("No traces yet. Run `spiral ingest`.");

    let state = harness.into_state();
    assert_eq!(state.onboarding, None, "skipping closes the flow");
    assert!(state.settings.onboarding_done, "the skip is recorded");
    assert_eq!(
        state.settings,
        Settings {
            onboarding_done: true,
            ..Settings::default()
        },
        "skip carries exactly the defaults"
    );
}
