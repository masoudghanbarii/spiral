//! Scope-aware keybinding tests (issue #1707): the registry's resolution
//! rules — scope fall-through, the focus gate, platform-conditional
//! (mac-reserved) bindings, declined actions — plus the MRU tab history
//! and its fold: `Msg::ShowScreen` records the visit, `Msg::SelectNextTab`
//! / `Msg::SelectPrevTab` walk the recent tabs, stale entries drop, and a
//! reset clears the walk.
//!
//! The registry itself is pure data (see `spiral_core::keybindings`), so
//! these tests pin the *fold's* behaviour: what the messages do to
//! `AppState` and which effects they carry.

use spiral_core::app::{AppState, Effect, Msg, Screen};
use spiral_core::keybindings::{
    focus_gate_passes, Key, KeyBinding, Modifiers, MruHistory, Press, Registry, Resolve, Scope,
};

// ------------------------------------------------------------- toy actions

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    NextTab,
    PrevTab,
    Palette,
    CaretLeft,
}

fn binding(scope: Scope, key: Key, mods: Modifiers, action: Action) -> &'static KeyBinding<Action> {
    Box::leak(Box::new(KeyBinding::new(scope, key, mods, action, "test")))
}

fn mac_binding(
    scope: Scope,
    key: Key,
    mods: Modifiers,
    action: Action,
) -> &'static KeyBinding<Action> {
    Box::leak(Box::new(
        KeyBinding::new(scope, key, mods, action, "test").mac_reserved(),
    ))
}

// ------------------------------------------------- scope fall-through

/// The innermost scope that claims a key wins: the text edit's caret
/// binding fires before the window's, and with the text edit gone the
/// window's binding fires instead.
#[test]
fn innermost_scope_wins_then_falls_through() {
    let mut registry = Registry::<Action>::new();
    registry.push(binding(
        Scope::Window,
        Key::ArrowLeft,
        Modifiers::NONE,
        Action::PrevTab,
    ));
    registry.push(binding(
        Scope::TextEdit,
        Key::ArrowLeft,
        Modifiers::NONE,
        Action::CaretLeft,
    ));

    // Both scopes in the stack: the text edit (innermost) claims it.
    let fired = registry.resolve(
        Press::plain(Key::ArrowLeft),
        &[Scope::TextEdit, Scope::Window],
        false,
        |_| true,
    );
    assert_eq!(fired.action(), Some(Action::CaretLeft));
    match fired {
        Resolve::Fired { scope, .. } => assert_eq!(scope, Scope::TextEdit),
        other => panic!("expected Fired, got {other:?}"),
    }

    // The text edit left the stack: the window claims it.
    let fired = registry.resolve(
        Press::plain(Key::ArrowLeft),
        &[Scope::Window],
        false,
        |_| true,
    );
    assert_eq!(fired.action(), Some(Action::PrevTab));
}

/// A binding that matches but whose action is unavailable (the guard
/// declines) does *not* consume the press: resolution continues with the
/// next outer scope.
#[test]
fn declined_action_falls_through_to_the_outer_scope() {
    let mut registry = Registry::<Action>::new();
    // The screen scope claims ⌘⇧T, but only when there is a tab to walk
    // to; the window scope always claims it as the palette.
    registry.push(binding(
        Scope::Window,
        Key::Char('t'),
        Modifiers::SHIFT_COMMAND,
        Action::Palette,
    ));
    registry.push(binding(
        Scope::Screen,
        Key::Char('t'),
        Modifiers::SHIFT_COMMAND,
        Action::NextTab,
    ));

    // No tab to walk to: the screen declines, the window fires.
    let fired = registry.resolve(
        Press::with(Key::Char('t'), Modifiers::SHIFT_COMMAND),
        &[Scope::Screen, Scope::Window],
        false,
        |action| *action != Action::NextTab,
    );
    assert_eq!(fired.action(), Some(Action::Palette));
    match fired {
        Resolve::Fired { scope, .. } => assert_eq!(scope, Scope::Window),
        other => panic!("expected Fired, got {other:?}"),
    }

    // A tab to walk to: the screen claims it.
    let fired = registry.resolve(
        Press::with(Key::Char('t'), Modifiers::SHIFT_COMMAND),
        &[Scope::Screen, Scope::Window],
        false,
        |_| true,
    );
    assert_eq!(fired.action(), Some(Action::NextTab));
}

/// A press nothing claims is `Unbound` — the caller types it on.
#[test]
fn unclaimed_press_is_unbound() {
    let registry = Registry::<Action>::new();
    let resolved = registry.resolve(Press::plain(Key::Char('x')), &Scope::ALL, false, |_| true);
    assert_eq!(resolved, Resolve::Unbound);
    assert!(!resolved.consumed());
}

// ------------------------------------------------------- focus gating

/// The focus gate: a plain key while a text edit holds the focus is
/// typing, not a shortcut; a command/ctrl/alt combo is a shortcut and
/// reaches the registry; the palette lifts the gate for its own keys.
#[test]
fn focus_gate_silences_plain_keys_but_not_shortcuts() {
    // Typing in a focused text edit: plain keys are silenced.
    assert!(!focus_gate_passes(
        Press::plain(Key::Char('a')),
        true,
        false
    ));
    assert!(!focus_gate_passes(
        Press::plain(Key::ArrowDown),
        true,
        false
    ));
    // A deliberate shortcut reaches the registry.
    assert!(focus_gate_passes(
        Press::with(Key::Char('k'), Modifiers::COMMAND),
        true,
        false
    ));
    assert!(focus_gate_passes(
        Press::with(Key::Char('t'), Modifiers::SHIFT_COMMAND),
        true,
        false
    ));
    // The palette is open: its query field is focused, but the palette
    // scope owns the navigation keys — the gate lifts.
    assert!(focus_gate_passes(Press::plain(Key::ArrowDown), true, true));
    // No text edit focused: everything passes.
    assert!(focus_gate_passes(
        Press::plain(Key::ArrowDown),
        false,
        false
    ));
}

// ------------------------------------------------- platform conditionality

/// A mac-reserved binding (⌘-digit, ⌘-comma …) is skipped on macOS —
/// the OS and the window manager own those combos there — and fires
/// everywhere else.
#[test]
fn mac_reserved_bindings_are_skipped_only_on_macos() {
    let mut registry = Registry::<Action>::new();
    registry.push(mac_binding(
        Scope::Window,
        Key::Digit(1),
        Modifiers::COMMAND,
        Action::Palette,
    ));

    // Off macOS: the binding fires.
    let fired = registry.resolve(
        Press::with(Key::Digit(1), Modifiers::COMMAND),
        &[Scope::Window],
        false,
        |_| true,
    );
    assert!(fired.consumed());

    // On macOS: the binding is skipped entirely — nothing claims it.
    let resolved = registry.resolve(
        Press::with(Key::Digit(1), Modifiers::COMMAND),
        &[Scope::Window],
        true,
        |_| true,
    );
    assert_eq!(resolved, Resolve::Unbound);
}

// --------------------------------------------------------------- MRU fold

/// `Msg::ShowScreen` records the visit in the MRU history (issue #1707):
/// the screen moves to the front, a repeat visit never duplicates it.
#[test]
fn show_screen_records_the_mru_visit() {
    let mut state = AppState::default();
    update(&mut state, Msg::ShowScreen(Screen::Factory));
    update(&mut state, Msg::ShowScreen(Screen::Triggers));
    assert_eq!(state.screen, Screen::Triggers);
    assert_eq!(state.mru.current(), Some(Screen::Triggers));
    // The visit order, most recent first — the current tab leads.
    assert_eq!(
        state.mru.history(),
        &[Screen::Triggers, Screen::Factory][..]
    );

    // Revisit the factory: it jumps to the front, no duplicate.
    update(&mut state, Msg::ShowScreen(Screen::Factory));
    assert_eq!(state.mru.current(), Some(Screen::Factory));
    assert_eq!(
        state.mru.history(),
        &[Screen::Factory, Screen::Triggers][..]
    );
}

/// `Msg::SelectNextTab` walks the MRU forward (issue #1707): the next tab
/// is the most recently visited other one; `Msg::SelectPrevTab` walks
/// back.
#[test]
fn tab_messages_walk_the_mru() {
    let mut state = AppState::default();
    // Visit two screens in order: factory, triggers. The work items
    // screen is the default but was never *visited*, so it is not in
    // the history. Current: triggers; history: triggers, factory.
    update(&mut state, Msg::ShowScreen(Screen::Factory));
    update(&mut state, Msg::ShowScreen(Screen::Triggers));
    assert_eq!(
        state.mru.history(),
        &[Screen::Triggers, Screen::Factory][..]
    );

    // Next tab: the most recently visited other — the factory.
    update(&mut state, Msg::SelectNextTab);
    assert_eq!(state.screen, Screen::Factory);
    assert_eq!(state.mru.current(), Some(Screen::Factory));
    assert_eq!(
        state.mru.history(),
        &[Screen::Factory, Screen::Triggers][..]
    );

    // Prev tab: back to the triggers.
    update(&mut state, Msg::SelectPrevTab);
    assert_eq!(state.screen, Screen::Triggers);
    assert_eq!(
        state.mru.history(),
        &[Screen::Triggers, Screen::Factory][..]
    );
}

/// A tab walk with an empty history is a no-op: nothing to walk to, the
/// screen does not move.
#[test]
fn tab_walk_on_an_empty_history_is_a_noop() {
    let mut state = AppState::default();
    // A fresh state: the MRU is empty (no visit recorded yet).
    assert!(state.mru.history().is_empty());
    update(&mut state, Msg::SelectNextTab);
    update(&mut state, Msg::SelectPrevTab);
    assert_eq!(state.screen, Screen::WorkItems);
}

/// The MRU reset (issue #1707): a fresh load or a deep link that opens a
/// screen outside the tab-switch path empties the history, so the next
/// walk starts clean.
#[test]
fn mru_reset_clears_the_walk() {
    let mut state = AppState::default();
    update(&mut state, Msg::ShowScreen(Screen::Factory));
    update(&mut state, Msg::ShowScreen(Screen::Triggers));
    assert!(!state.mru.history().is_empty());

    // A deep-link style reset: the fold clears the history.
    state.mru.reset();
    assert!(state.mru.history().is_empty());
    assert_eq!(state.mru.current(), None);
}

/// Stale entries drop (issue #1707): `prune_stale` keeps the current tab
/// and every live one, and returns the dropped ones.
#[test]
fn prune_stale_drops_dead_entries_but_keeps_the_current() {
    let mut mru = MruHistory::new();
    mru.visit(Screen::Factory);
    mru.visit(Screen::Triggers);
    mru.visit(Screen::Memory);
    // Current: Memory; the visit order is Memory, Triggers, Factory.
    assert_eq!(
        mru.history(),
        &[Screen::Memory, Screen::Triggers, Screen::Factory][..]
    );
    // The triggers entry is stale, the rest live.
    let dropped = mru.prune_stale(|s| *s != Screen::Triggers);
    assert_eq!(dropped, &[Screen::Triggers][..]);
    assert_eq!(mru.current(), Some(Screen::Memory));
    // The stale entry is gone from the history; the live ones remain.
    assert_eq!(mru.history(), &[Screen::Memory, Screen::Factory][..]);
}

// ------------------------------------------------------------------ fold

/// The fold wrapper: `update` on the MRU messages, so the tests assert
/// the real message path, not the helper directly.
fn update(state: &mut AppState, msg: Msg) -> Vec<Effect> {
    spiral_core::app::update(state, msg)
}
