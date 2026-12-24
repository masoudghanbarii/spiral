//! Headless UI tests for the live active-agent sheet (issue #1709): an
//! `egui_kittest` harness paints `spiral_app::ui::paint` — the top bar's
//! always-visible count indicator, the two-phase agent sheet overlay and
//! its close paths — against a literal state seeded through the pure
//! `spiral_core::app::update`, exactly like the window. Every click,
//! keystroke and sheet state asserts the fold's view of the fleet's
//! running agents; no GPU, no window, no reader thread, and nothing at all
//! is written to disk (the fold's effects drop with the rest).

use egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;

use spiral_app::ui;
use spiral_core::app::{update, AgentSheetState, AppState, Effect, Msg};
use spiral_core::running::{RunningAgent, RunningSnapshot};

/// The window the UI fills: the top bar and the centered sheet window
/// both live inside it, so the accessibility tree is not culled below
/// the fold.
const SIZE: egui::Vec2 = egui::Vec2::new(1280.0, 800.0);

/// Two running agents — one building, one verifying — the fixture the
/// sheet lists and the count indicator names.
fn snapshot() -> RunningSnapshot {
    RunningSnapshot {
        revision: 7,
        agents: vec![
            RunningAgent {
                agent_id: "o/r#1".into(),
                run_id: 3,
                started_at: Some("2026-12-01T10:00:00Z".into()),
                phase: "building".into(),
                elapsed_s: Some(12.0),
            },
            RunningAgent {
                agent_id: "o/r#2".into(),
                run_id: 4,
                started_at: None,
                phase: "verifying".into(),
                elapsed_s: None,
            },
        ],
        stream_health: "ok".into(),
        built_at: 0.0,
    }
}

/// The app state with the sheet's fixture folded in, exactly the way the
/// window's reader thread answers it.
fn state_with_sheet_open() -> AppState {
    let mut state = AppState::default();
    // The sheet opens (Loading) and the answer lands (Loaded).
    update(&mut state, Msg::OpenAgentSheet);
    update(&mut state, Msg::RunningLoaded(snapshot()));
    state
}

/// Paint the app exactly the way the window does, applying every message
/// the paint releases through the pure `update`, so pointer and keyboard
/// events move state the way they would on screen.
fn paint_harness(state: AppState) -> Harness<'static, AppState> {
    Harness::builder()
        .with_size(SIZE)
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, state: &mut AppState| {
                for msg in ui::paint(state, ui) {
                    // The effects the paint asked for (a LoadRunning from
                    // the sheet's re-read) drop, as before: the fixture
                    // answers are already folded in.
                    let _ = update(state, msg);
                }
            },
            state,
        )
}

// ------------------------------------------------------------- pitfall 1 ---

/// The count indicator and the sheet header read the same snapshot
/// (pitfall 1): both show "2 running" from the one fixture — the number
/// is `state.running.count()`, the header is the boxed sheet's count, and
/// they were folded from the same `Msg::RunningLoaded`.
#[test]
fn the_count_and_the_sheet_agree() {
    let harness = paint_harness(state_with_sheet_open());
    // The sheet's header shows the count.
    let header = harness
        .query_all_by_role_and_label(Role::Label, "2 running")
        .count();
    assert!(
        header >= 1,
        "the sheet header names the running agents' count"
    );
    // The indicator shows the same number — one snapshot, one number.
    let indicator = harness
        .query_all_by_role_and_label(Role::Button, "2 running")
        .count();
    assert_eq!(indicator, 1, "the top-bar count button");
    // The indicator's state and the sheet's are the same fold.
    let state = harness.state();
    let sheet = match &state.agent_sheet {
        AgentSheetState::Loaded(boxed) => boxed,
        other => panic!("the sheet is loaded: {other:?}"),
    };
    assert_eq!(
        sheet.revision,
        state.running.as_ref().unwrap().revision,
        "count and sheet share one revision"
    );
}

// ------------------------------------------------------------- pitfall 2 ---

/// Opening the sheet paints the loading frame first (pitfall 2): the
/// fold flips the sheet to `Loading` on `Msg::OpenAgentSheet`, and the
/// paint's next frame shows "loading…" with no list — the placeholder
/// is bounded frame work, never blocked on the fold.
#[test]
fn the_loading_frame_paints_before_the_list() {
    let mut state = AppState::default();
    // The open effect lands, the answer has not yet.
    update(&mut state, Msg::OpenAgentSheet);
    let harness = paint_harness(state);
    // The sheet window exists, in its loading phase.
    assert!(
        harness
            .query_all_by_role_and_label(Role::Window, "Agents")
            .count()
            >= 1,
        "the sheet window is mounted"
    );
    assert!(
        harness
            .query_all_by_role_and_label(Role::Label, "loading…")
            .count()
            >= 1,
        "the loading placeholder paints"
    );
    assert!(
        harness
            .query_all_by_role_and_label(Role::Label, "o/r#1")
            .count()
            == 0,
        "no list row before the answer lands"
    );
}

// ------------------------------------------------------------- pitfall 3 ---

/// The count indicator is always visible (pitfall 3): before the first
/// snapshot it shows `… running` — the slot never disappears — and after
/// a quiet fold it shows "0 running", never hidden.
#[test]
fn the_indicator_is_never_hidden() {
    // Before the first snapshot: the placeholder paints.
    let harness = paint_harness(AppState::default());
    assert_eq!(
        harness
            .query_all_by_role_and_label(Role::Button, "… running")
            .count(),
        1,
        "the count slot paints before the first fold"
    );
    // A quiet fleet: zero agents, still one indicator.
    let mut state = AppState::default();
    update(&mut state, Msg::RunningLoaded(RunningSnapshot::default()));
    let harness = paint_harness(state);
    assert_eq!(
        harness
            .query_all_by_role_and_label(Role::Button, "0 running")
            .count(),
        1,
        "a quiet fleet is a count of zero, not a missing indicator"
    );
}

// ------------------------------------------------------------- pitfall 4 ---

/// The sheet's open/close lifecycle is race-free (pitfall 4): the ✕ and
/// Escape both close it, and a late `Msg::RunningLoaded` after the close
/// never mounts the sheet again — the operator's teardown holds.
#[test]
fn closing_is_final_and_escape_closes() {
    // The ✕ button closes the sheet through the fold.
    let mut harness = paint_harness(state_with_sheet_open());
    harness.get_by_label("✕").click();
    harness.run();
    assert_eq!(harness.state().agent_sheet, AgentSheetState::Closed);

    // A late answer to the closed sheet: the indicator's count lands,
    // the sheet stays shut — the fold drops the answer.
    update(harness.state_mut(), Msg::RunningLoaded(snapshot()));
    harness.run();
    assert_eq!(
        harness.state().agent_sheet,
        AgentSheetState::Closed,
        "the late answer never reopens the sheet"
    );
    assert!(
        harness
            .query_all_by_role_and_label(Role::Window, "Agents")
            .count()
            == 0,
        "no ghost sheet after the teardown"
    );

    // Escape closes the sheet while it shows (the keyboard path).
    let mut harness = paint_harness(state_with_sheet_open());
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert_eq!(harness.state().agent_sheet, AgentSheetState::Closed);
}

// ------------------------------------------------------------- opening ---

/// Clicking the count indicator opens the sheet (the two-phase open):
/// the click emits `Msg::OpenAgentSheet`, the fold flips to Loading, and
/// the answer populates — the whole path through the pure fold.
#[test]
fn clicking_the_indicator_opens_the_sheet() {
    let mut harness = paint_harness(AppState::default());
    harness.get_by_label("… running").click();
    harness.run();
    // The click opened the sheet: Loading, awaiting the answer.
    assert_eq!(harness.state().agent_sheet, AgentSheetState::Loading);
    // The answer arrives (the fold's effect, answered by hand here).
    update(harness.state_mut(), Msg::RunningLoaded(snapshot()));
    harness.run();
    match &harness.state().agent_sheet {
        AgentSheetState::Loaded(boxed) => assert_eq!(boxed.revision, 7),
        other => panic!("the sheet populated: {other:?}"),
    }
    // The list rows paint: the agents the fixture names.
    assert!(
        harness
            .query_all_by_role_and_label(Role::Label, "o/r#1")
            .count()
            >= 1,
        "the first running agent lists"
    );
    assert!(
        harness
            .query_all_by_role_and_label(Role::Label, "o/r#2")
            .count()
            >= 1,
        "the second running agent lists"
    );
}

/// The effects the sheet's paint asked for are answered the way the
/// real reader thread answers them — the fixture answers, never the
/// disk. (The sheet's re-read `Effect::LoadRunning` must not hang the
/// paint loop.)
#[test]
fn the_sheet_re_read_does_not_block_the_paint_loop() {
    let mut state = AppState::default();
    update(&mut state, Msg::OpenAgentSheet);
    update(&mut state, Msg::RunningLoaded(snapshot()));
    let mut harness = paint_harness(state);
    // The live tick keeps the sheet fresh: the fold's tick pushes
    // LoadRunning, which the harness answers with the fixture.
    for _ in 0..5 {
        let effects: Vec<Effect> = update(
            harness.state_mut(),
            Msg::Tick(spiral_core::app::LIVE_INTERVAL_SECONDS + 1),
        );
        for effect in effects {
            if effect == Effect::LoadRunning {
                update(harness.state_mut(), Msg::RunningLoaded(snapshot()));
            }
        }
        harness.run();
    }
    // The sheet stayed loaded and the loop settled.
    assert!(matches!(
        harness.state().agent_sheet,
        AgentSheetState::Loaded(_)
    ));
}
