//! The app's keybinding table (issue #1707): the declarative
//! [`Registry`] of every shortcut the app answers to, over a `Copy`/`Eq`
//! action type, and the mapping from a fired action to the [`Msg`] the
//! fold runs.
//!
//! The registry lives in `spiral_core::keybindings` (pure data, no egui);
//! this module is the app's instantiation of it: the actions the app
//! actually runs, the scope stack the current state implies, and the
//! platform flag. [`resolve_press`] resolves one egui key press against
//! the registry and returns the messages it produced — the same
//! messages [`crate::ui::keyboard_msgs`] used to build by hand.
//!
//! The mapping is deliberately one action per message, in the fold's
//! shape: [`KeyAction`] never carries data the fold needs beyond what
//! the state already knows, so `Msg`'s payload types (strings, tokens)
//! stay out of the table.

use spiral_core::app::{AppState, Msg, Screen};
use spiral_core::keybindings::{
    focus_gate_passes, Key, KeyBinding, Modifiers, Press, Registry, Resolve, Scope,
};

/// What a shortcut runs, as far as the registry is concerned. The
/// registry requires `Copy + Eq + Debug`; [`KeyAction::to_msg`] maps an
/// action to the message the fold owns. Actions that need a payload the
/// state already knows (the palette cursor, the staged comment) carry
/// none: the fold reads the state itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyAction {
    /// ⌘K: open the command palette from anywhere ([A5], issue #31).
    OpenPalette,
    /// ⌘Enter: submit the staged comment as the editor holds it
    /// ([A5], issue #31). The fold reads `palette.pending_text` itself
    /// and drops the message when no draft is staged, so the table
    /// stays payload-free.
    SubmitText,
    /// Arrow keys walk the work-item selection (ADR-0001 A2):
    /// `SelectNext` / `SelectPrevious`.
    SelectNext,
    SelectPrevious,
    /// Escape clears the selection (ADR-0001 A2).
    ClearSelection,
    /// The palette owns these while it shows (issue #31): the arrows
    /// move the row cursor, Enter runs, Escape closes.
    PaletteDown,
    PaletteUp,
    PaletteRun,
    ClosePalette,
    /// ⌘⇧T / ⌃⇧Tab walk the MRU tab history (issue #1707).
    NextTab,
    PrevTab,
    /// ⌘1…⌘8 jump straight to a screen (issue #1707). The digit rides
    /// the action because the fold wants the screen it names; the
    /// mapping is [`screen_for_digit`].
    ScreenJump(u8),
    /// The agent sheet (issue #1709) owns Escape while it shows.
    CloseAgentSheet,
}

impl KeyAction {
    /// The message the fold runs for this action. `None` when the action
    /// needs context the caller must supply (never: the fold reads the
    /// state itself for every action today — this hook keeps the seam
    /// honest if that changes).
    pub fn to_msg(self) -> Msg {
        match self {
            KeyAction::OpenPalette => Msg::OpenPalette,
            KeyAction::SubmitText => Msg::SubmitText(String::new()),
            KeyAction::SelectNext => Msg::SelectNext,
            KeyAction::SelectPrevious => Msg::SelectPrevious,
            KeyAction::ClearSelection => Msg::ClearSelection,
            KeyAction::PaletteDown => Msg::PaletteMove(1),
            KeyAction::PaletteUp => Msg::PaletteMove(-1),
            KeyAction::PaletteRun => Msg::PaletteRun,
            KeyAction::ClosePalette => Msg::ClosePalette,
            KeyAction::NextTab => Msg::SelectNextTab,
            KeyAction::PrevTab => Msg::SelectPrevTab,
            // The screen jumps map to `Msg::ShowScreen` with the
            // digit's screen — `resolve_press` handles them; the fold
            // never sees this arm.
            KeyAction::ScreenJump(_) => Msg::ShowScreen(Screen::default()),
            KeyAction::CloseAgentSheet => Msg::CloseAgentSheet,
        }
    }
}

/// Build a leaked binding — the table is static for the process's life.
fn binding(
    scope: Scope,
    key: Key,
    mods: Modifiers,
    action: KeyAction,
    label: &'static str,
) -> &'static KeyBinding<KeyAction> {
    Box::leak(Box::new(KeyBinding::new(scope, key, mods, action, label)))
}

/// Build a leaked binding marked mac-reserved: the combo the OS owns on
/// macOS (⌘-digit), skipped entirely there.
fn mac_binding(
    scope: Scope,
    key: Key,
    mods: Modifiers,
    action: KeyAction,
    label: &'static str,
) -> &'static KeyBinding<KeyAction> {
    Box::leak(Box::new(
        KeyBinding::new(scope, key, mods, action, label).mac_reserved(),
    ))
}

/// The app's binding table (issue #1707). Built once; the scopes are
/// resolved per press against the live state, so the table itself never
/// changes.
///
/// The table mirrors what [`crate::ui::keyboard_msgs`] answered to by
/// hand before this issue, plus the two new MRU tab walks:
///
/// - **Window scope** — the global combos: ⌘K opens the palette, ⌘Enter
///   submits the staged comment, and the MRU tab walks (⌘⇧T / ⌃Tab
///   forward, ⌃⇧Tab back). The ⌘-digit screen jumps are marked
///   mac-reserved: on macOS the OS owns them. ⌘9 is the automations
///   panel (issue #1650).
/// - **Palette scope** — the palette's own keys while it shows: the
///   arrows, Enter, Escape.
/// - **Sheet scope** — the agent sheet (issue #1709) owns Escape while
///   it shows; every other key falls through to the screen beneath.
/// - **Screen scope** — the arrow keys walk the selection, Escape
///   clears it.
///
/// The caret keys belong to a focused text edit — egui's text editing
/// owns them there — so they are not in this table: the registry's
/// fall-through (a scope that does not claim a key lets it pass) is what
/// keeps them working, not a binding.
///
/// The automations editor (issue #1650) owns Escape while it shows: the
/// gate in [`resolve_press`] routes Escape to
/// [`Msg::CancelAutomationEdit`] whenever the automations draft is open,
/// ahead of the registry. The draft is state, not a scope — the table
/// stays static and the scope stack is untouched — so the sheet's own
/// Escape (inner scope, still claimed first) and every other screen's
/// Escape are unaffected.
///
/// The rename editor (issue #1595) owns Escape and Enter while a rename
/// draft is open, through the same state-driven gate: Escape cancels the
/// edit, Enter submits it. Both sit ahead of the focus gate (the inline
/// title field holds the caret) and follow the automations gate.
pub fn keybinding_table() -> &'static Registry<KeyAction> {
    static TABLE: std::sync::OnceLock<Registry<KeyAction>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut registry = Registry::<KeyAction>::new();
        // -- Window scope: the global combos ------------------------------
        // ⌘K opens the palette from anywhere, even over a focused text
        // field (the focus gate lifts for it — see [`resolve_press`]).
        registry.push(binding(
            Scope::Window,
            Key::Char('k'),
            Modifiers::COMMAND,
            KeyAction::OpenPalette,
            "command palette",
        ));
        // ⌘Enter submits the staged comment (issue #31). The guard
        // declines it while no draft is staged, so the press falls
        // through — and nothing claims it (the palette's own Enter is
        // a modifier-less press), so the keypress is left to egui.
        registry.push(binding(
            Scope::Window,
            Key::Enter,
            Modifiers::COMMAND,
            KeyAction::SubmitText,
            "submit text",
        ));
        // The MRU tab walks (issue #1707). ⌘⇧T is the documented
        // next-tab combo (macOS); the ctrl pair follows the universal
        // convention — ⌃Tab walks forward, ⌃⇧Tab walks back. All three
        // fire on every platform: ⌘ is Ctrl off macOS, so the combos
        // never collide, and none of them is OS-reserved.
        registry.push(binding(
            Scope::Window,
            Key::Char('t'),
            Modifiers::SHIFT_COMMAND,
            KeyAction::NextTab,
            "next tab",
        ));
        registry.push(binding(
            Scope::Window,
            Key::Tab,
            Modifiers::CTRL,
            KeyAction::NextTab,
            "next tab",
        ));
        registry.push(binding(
            Scope::Window,
            Key::Tab,
            Modifiers::SHIFT_CTRL,
            KeyAction::PrevTab,
            "previous tab",
        ));
        // -- Palette scope: the palette's own keys (issue #31) ------------
        registry.push(binding(
            Scope::Palette,
            Key::ArrowDown,
            Modifiers::NONE,
            KeyAction::PaletteDown,
            "palette down",
        ));
        registry.push(binding(
            Scope::Palette,
            Key::ArrowUp,
            Modifiers::NONE,
            KeyAction::PaletteUp,
            "palette up",
        ));
        registry.push(binding(
            Scope::Palette,
            Key::Enter,
            Modifiers::NONE,
            KeyAction::PaletteRun,
            "palette run",
        ));
        registry.push(binding(
            Scope::Palette,
            Key::Escape,
            Modifiers::NONE,
            KeyAction::ClosePalette,
            "close palette",
        ));
        // -- Sheet scope: the agent sheet (issue #1709) -------------------
        registry.push(binding(
            Scope::Sheet,
            Key::Escape,
            Modifiers::NONE,
            KeyAction::CloseAgentSheet,
            "close agents sheet",
        ));
        // -- Screen scope: the selection walk (ADR-0001 A2) ---------------
        registry.push(binding(
            Scope::Screen,
            Key::ArrowDown,
            Modifiers::NONE,
            KeyAction::SelectNext,
            "select next",
        ));
        registry.push(binding(
            Scope::Screen,
            Key::ArrowUp,
            Modifiers::NONE,
            KeyAction::SelectPrevious,
            "select previous",
        ));
        registry.push(binding(
            Scope::Screen,
            Key::Escape,
            Modifiers::NONE,
            KeyAction::ClearSelection,
            "clear selection",
        ));
        // -- Window scope: the ⌘-digit screen jumps (issue #1707) ---------
        // ⌘1…⌘8 jump straight to a screen. Reserved on macOS: the OS
        // owns ⌘-digit there, so the registry skips them entirely.
        for digit in 1u8..=9 {
            registry.push(mac_binding(
                Scope::Window,
                Key::Digit(digit),
                Modifiers::COMMAND,
                KeyAction::ScreenJump(digit),
                "screen jump",
            ));
        }
        registry
    })
}

/// Translate an egui key into the registry's plain [`Key`].
fn translate_key(key: egui::Key) -> Key {
    match key {
        egui::Key::ArrowLeft => Key::ArrowLeft,
        egui::Key::ArrowRight => Key::ArrowRight,
        egui::Key::ArrowUp => Key::ArrowUp,
        egui::Key::ArrowDown => Key::ArrowDown,
        egui::Key::Tab => Key::Tab,
        egui::Key::Enter => Key::Enter,
        egui::Key::Escape => Key::Escape,
        egui::Key::Home => Key::Home,
        egui::Key::End => Key::End,
        egui::Key::PageUp => Key::PageUp,
        egui::Key::PageDown => Key::PageDown,
        egui::Key::A => Key::Char('a'),
        egui::Key::B => Key::Char('b'),
        egui::Key::C => Key::Char('c'),
        egui::Key::D => Key::Char('d'),
        egui::Key::E => Key::Char('e'),
        egui::Key::F => Key::Char('f'),
        egui::Key::G => Key::Char('g'),
        egui::Key::H => Key::Char('h'),
        egui::Key::I => Key::Char('i'),
        egui::Key::J => Key::Char('j'),
        egui::Key::K => Key::Char('k'),
        egui::Key::L => Key::Char('l'),
        egui::Key::M => Key::Char('m'),
        egui::Key::N => Key::Char('n'),
        egui::Key::O => Key::Char('o'),
        egui::Key::P => Key::Char('p'),
        egui::Key::Q => Key::Char('q'),
        egui::Key::R => Key::Char('r'),
        egui::Key::S => Key::Char('s'),
        egui::Key::T => Key::Char('t'),
        egui::Key::U => Key::Char('u'),
        egui::Key::V => Key::Char('v'),
        egui::Key::W => Key::Char('w'),
        egui::Key::X => Key::Char('x'),
        egui::Key::Y => Key::Char('y'),
        egui::Key::Z => Key::Char('z'),
        egui::Key::Num0 => Key::Digit(0),
        egui::Key::Num1 => Key::Digit(1),
        egui::Key::Num2 => Key::Digit(2),
        egui::Key::Num3 => Key::Digit(3),
        egui::Key::Num4 => Key::Digit(4),
        egui::Key::Num5 => Key::Digit(5),
        egui::Key::Num6 => Key::Digit(6),
        egui::Key::Num7 => Key::Digit(7),
        egui::Key::Num8 => Key::Digit(8),
        egui::Key::Num9 => Key::Digit(9),
        _ => Key::Other,
    }
}

/// Translate egui's modifier flags into the registry's [`Modifiers`].
/// egui's `mac_cmd` is the platform command key (⌘ on macOS, Ctrl
/// elsewhere) — the same meaning as the registry's `command`.
fn translate_modifiers(mods: &egui::Modifiers) -> Modifiers {
    Modifiers {
        alt: mods.alt,
        ctrl: mods.ctrl,
        shift: mods.shift,
        command: mods.command || mods.mac_cmd,
    }
}

/// The scope stack for the current state, innermost first (issue
/// #1707): the palette owns the keyboard while it shows (its query edit
/// is a text edit, so the text-edit scope rides inside it); otherwise a
/// focused text edit owns the caret; otherwise the screen (the work
/// items) owns the selection walk. The agent sheet, when it shows, sits
/// between the palette and the screen: it claims Escape, and every other
/// key falls through to the screen beneath it. The window scope is
/// always outermost.
///
/// `text_edit_focused` is the egui context's focus answer, threaded in
/// so the resolver stays a pure function of the state and the flag.
fn scope_stack(state: &AppState, text_edit_focused: bool) -> Vec<Scope> {
    let mut scopes = Vec::new();
    if state.palette.open {
        // The palette's query edit is focused; its scope owns the
        // navigation keys, and the text edit inside it types. The
        // screen is not in the stack: the palette's own keys claim
        // every key the screen would answer to (the arrows, Enter,
        // Escape), so nothing could ever fall through to it.
        scopes.push(Scope::TextEdit);
        scopes.push(Scope::Palette);
    } else {
        if text_edit_focused {
            scopes.push(Scope::TextEdit);
        }
        if !matches!(state.agent_sheet, spiral_core::app::AgentSheetState::Closed) {
            scopes.push(Scope::Sheet);
        }
        scopes.push(Scope::Screen);
    }
    scopes.push(Scope::Window);
    scopes
}

/// Resolve one egui key press against the registry (issue #1707) and
/// return the messages it produced. The focus gate runs first: a plain
/// key while a text edit holds the caret is typing, not a shortcut
/// (unless the palette is open over it — its own keys own the
/// navigation). The scope stack comes from the live state, so an inner
/// scope claims its keys and the rest fall through.
///
/// `text_edit_focused` is the egui context's focus answer; `macos` is
/// the platform flag the registry resolves against: the mac-reserved
/// bindings (⌘-digit …) are skipped there.
pub fn resolve_press(
    state: &AppState,
    key: egui::Key,
    modifiers: &egui::Modifiers,
    text_edit_focused: bool,
    macos: bool,
) -> Vec<Msg> {
    let press = Press::with(translate_key(key), translate_modifiers(modifiers));
    let sheet_open = !matches!(state.agent_sheet, spiral_core::app::AgentSheetState::Closed);

    // The automations editor's Escape (issue #1650): while the draft
    // shows, a plain Escape cancels the edit and consumes the press —
    // it never reaches the screen's clear-selection. The gate sits
    // before the focus gate because the editor's YAML text area holds
    // the caret: a plain Escape there is the operator's cancel, not
    // typing. The sheet keeps its own Escape (it claims Escape while it
    // shows, and this gate defers to it below), and every other screen
    // keeps its existing Escape behavior.
    if state.automation_draft.is_some()
        && key == egui::Key::Escape
        && !press.modifiers.is_shortcut()
        && !sheet_open
    {
        return vec![Msg::CancelAutomationEdit];
    }

    // The rename editor's keys (issue #1595): while a rename draft is
    // open, Escape cancels it and Enter submits it — the same state-driven
    // gate pattern as the automations editor above, and for the same
    // reason: the inline title text edit holds the caret, so a plain
    // Escape or Enter there is the operator's cancel/submit, not typing.
    // The gate sits before the focus gate (the editor's field is focused)
    // and after the automations gate (which defers to the sheet). Every
    // other key falls through to the normal registry resolution.
    if state.rename_target.is_some() && !press.modifiers.is_shortcut() && !sheet_open {
        match key {
            egui::Key::Escape => return vec![Msg::CancelRename],
            egui::Key::Enter => return vec![Msg::SubmitRename],
            _ => {}
        }
    }

    // The focus gate: a plain key over a focused text edit is typing
    // (unless the palette is open over it). Same rule as the app's
    // pre-#1707 gating: the agent sheet has no text field of its own,
    // so while it shows the gate lifts for plain keys too — the sheet
    // only silences what the screen beneath claims.
    let gate_focused = text_edit_focused && !sheet_open;
    if !focus_gate_passes(press, gate_focused, state.palette.open) {
        return Vec::new();
    }

    let scopes = scope_stack(state, text_edit_focused);
    // The guard: an action whose context makes it a no-op declines, so
    // the outer scope still sees the press. The MRU tab walks decline
    // when the history has nothing else to walk to — and while the
    // palette shows, which is modal: the operator's keyboard belongs to
    // the palette, so the tab walks stay blocked (issue #1707's focus
    // gating). ⌘K and ⌘Enter — the palette's own combos — stay live.
    let guard = |action: &KeyAction| match action {
        KeyAction::NextTab | KeyAction::PrevTab => {
            !state.palette.open && mru_target(state, *action).is_some()
        }
        KeyAction::SubmitText => state.palette.pending_text.is_some(),
        _ => true,
    };

    match keybinding_table().resolve(press, &scopes, macos, guard) {
        Resolve::Fired { binding, .. } => match binding.action {
            // The screen jumps carry their target as a digit; the fold
            // wants the screen.
            KeyAction::ScreenJump(digit) => screen_for_digit(digit)
                .map(|screen| vec![Msg::ShowScreen(screen)])
                .unwrap_or_default(),
            // The staged comment posts exactly as the editor holds it
            // (ADR-0001 D3): the draft rides the message, not the
            // action — the table stays payload-free. The guard already
            // declined the press when no draft is staged.
            KeyAction::SubmitText => state
                .palette
                .pending_text
                .clone()
                .map(|draft| vec![Msg::SubmitText(draft)])
                .unwrap_or_default(),
            action => vec![action.to_msg()],
        },
        // Declined or unbound: the press is not consumed — egui's own
        // handling (caret, text editing) owns it.
        Resolve::Declined { .. } | Resolve::Unbound => Vec::new(),
    }
}

/// The tab the MRU walk would land on for `action`, or `None` when the
/// history has nothing else to walk to (the guard's answer for the tab
/// walks, issue #1707).
fn mru_target(state: &AppState, action: KeyAction) -> Option<Screen> {
    match action {
        KeyAction::NextTab => state.mru.next(),
        KeyAction::PrevTab => state.mru.previous(),
        _ => None,
    }
}

/// The screens the ⌘1…⌘9 screen jumps reach, in order (issue #1707).
/// The window scope's digit bindings are mac-reserved (the OS owns
/// ⌘-digit on macOS); off macOS they jump straight to the screen.
pub fn screen_for_digit(digit: u8) -> Option<Screen> {
    match digit {
        1 => Some(Screen::WorkItems),
        2 => Some(Screen::Factory),
        3 => Some(Screen::Triggers),
        4 => Some(Screen::Memory),
        5 => Some(Screen::MergeGate),
        6 => Some(Screen::Dora),
        7 => Some(Screen::Integrations),
        8 => Some(Screen::Pipelines),
        9 => Some(Screen::Automations),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::app::{AgentSheetState, Screen};

    /// A minimal state for the resolver tests: the screen fields the
    /// scope stack reads (the palette, the agent sheet) plus a visited
    /// MRU entry so the tab walks have somewhere to go.
    fn state_with_mru() -> AppState {
        let mut state = AppState::default();
        state.mru.visit(Screen::Triggers);
        state.mru.visit(Screen::Factory);
        state
    }

    /// Resolve with the egui-side types the resolver takes, for the
    /// common case of a plain state.
    fn press(
        state: &AppState,
        key: egui::Key,
        mods: egui::Modifiers,
        text_edit_focused: bool,
        macos: bool,
    ) -> Vec<Msg> {
        resolve_press(state, key, &mods, text_edit_focused, macos)
    }

    #[test]
    fn the_palette_combo_opens_the_palette_from_anywhere() {
        let state = state_with_mru();
        assert_eq!(
            press(&state, egui::Key::K, egui::Modifiers::COMMAND, false, false),
            vec![Msg::OpenPalette]
        );
        // The combo is not mac-reserved: it fires on macOS too.
        assert_eq!(
            press(&state, egui::Key::K, egui::Modifiers::COMMAND, false, true),
            vec![Msg::OpenPalette]
        );
        // Without the command key, no message.
        assert_eq!(
            press(&state, egui::Key::K, egui::Modifiers::NONE, false, false),
            Vec::<Msg>::new()
        );
    }

    #[test]
    fn a_plain_key_while_a_text_edit_holds_the_caret_is_typing() {
        // The issue's focus gate: the screen-scope arrows must not fire
        // while a text edit owns the caret — the press is typing, and
        // egui's own handling keeps it.
        let state = state_with_mru();
        let msgs = press(
            &state,
            egui::Key::ArrowDown,
            egui::Modifiers::NONE,
            true,
            false,
        );
        assert_eq!(msgs, Vec::<Msg>::new());
        // Escape too: the screen's clear-selection is a plain key.
        assert_eq!(
            press(
                &state,
                egui::Key::Escape,
                egui::Modifiers::NONE,
                true,
                false
            ),
            Vec::<Msg>::new()
        );
        // The same presses with no text edit focused: the screen
        // scope answers them.
        assert_eq!(
            press(
                &state,
                egui::Key::ArrowDown,
                egui::Modifiers::NONE,
                false,
                false
            ),
            vec![Msg::SelectNext]
        );
        assert_eq!(
            press(
                &state,
                egui::Key::Escape,
                egui::Modifiers::NONE,
                false,
                false
            ),
            vec![Msg::ClearSelection]
        );
    }

    #[test]
    fn the_palette_owns_the_arrows_while_it_shows() {
        // The palette's own keys ride its scope: the arrows move the
        // cursor, Enter runs, Escape closes. The gate lifts for the
        // palette (its query edit is focused, but the palette owns the
        // navigation — the same rule as the app's pre-#1707 gating).
        let mut state = state_with_mru();
        state.palette.open = true;
        assert_eq!(
            press(
                &state,
                egui::Key::ArrowDown,
                egui::Modifiers::NONE,
                true,
                false
            ),
            vec![Msg::PaletteMove(1)]
        );
        assert_eq!(
            press(
                &state,
                egui::Key::ArrowUp,
                egui::Modifiers::NONE,
                true,
                false
            ),
            vec![Msg::PaletteMove(-1)]
        );
        assert_eq!(
            press(&state, egui::Key::Enter, egui::Modifiers::NONE, true, false),
            vec![Msg::PaletteRun]
        );
        assert_eq!(
            press(
                &state,
                egui::Key::Escape,
                egui::Modifiers::NONE,
                true,
                false
            ),
            vec![Msg::ClosePalette]
        );
    }

    #[test]
    fn the_sheet_owns_escape_and_lets_the_rest_fall_through() {
        // The sheet claims Escape while it shows (issue #1709) and every
        // other key falls through to the screen beneath.
        let mut state = state_with_mru();
        state.agent_sheet = AgentSheetState::Loading;
        assert_eq!(
            press(
                &state,
                egui::Key::Escape,
                egui::Modifiers::NONE,
                false,
                false
            ),
            vec![Msg::CloseAgentSheet]
        );
        // The screen beneath still answers the arrows.
        assert_eq!(
            press(
                &state,
                egui::Key::ArrowDown,
                egui::Modifiers::NONE,
                false,
                false
            ),
            vec![Msg::SelectNext]
        );
        // With the sheet closed, Escape belongs to the screen again.
        state.agent_sheet = AgentSheetState::Closed;
        assert_eq!(
            press(
                &state,
                egui::Key::Escape,
                egui::Modifiers::NONE,
                false,
                false
            ),
            vec![Msg::ClearSelection]
        );
    }

    #[test]
    fn the_automations_editor_owns_escape_while_its_draft_shows() {
        // Issue #1650's Escape gate: while the automations draft is
        // open, a plain Escape cancels the edit — even while the YAML
        // text area holds the caret (the editor's own text edit), and
        // on any screen the draft survives into.
        let mut state = state_with_mru();
        state.automation_draft = Some(spiral_core::app::AutomationDraft {
            editing: None,
            body: String::new(),
        });
        // The caret inside the editor's text area does not silence it.
        assert_eq!(
            press(
                &state,
                egui::Key::Escape,
                egui::Modifiers::NONE,
                true,
                false
            ),
            vec![Msg::CancelAutomationEdit]
        );
        // Plain keys still fall through (the arrows walk the list).
        assert_eq!(
            press(
                &state,
                egui::Key::ArrowDown,
                egui::Modifiers::NONE,
                false,
                false
            ),
            vec![Msg::SelectNext]
        );
        // A shortcut modifier is not the cancel: ⌘-digit still jumps.
        assert_eq!(
            press(
                &state,
                egui::Key::Num2,
                egui::Modifiers::COMMAND,
                false,
                false
            ),
            vec![Msg::ShowScreen(Screen::Factory)]
        );
        // With the draft closed, Escape belongs to the screen again —
        // the gate is the draft's, never the screen's.
        state.automation_draft = None;
        assert_eq!(
            press(
                &state,
                egui::Key::Escape,
                egui::Modifiers::NONE,
                false,
                false
            ),
            vec![Msg::ClearSelection]
        );
    }

    #[test]
    fn the_agent_sheet_keeps_escape_over_the_automations_editor() {
        // The sheet's Escape ownership outranks the automations gate:
        // with both showing, Escape closes the sheet (issue #1709), and
        // the draft survives for the next Escape.
        let mut state = state_with_mru();
        state.automation_draft = Some(spiral_core::app::AutomationDraft {
            editing: Some("nightly".to_string()),
            body: "version: 1".to_string(),
        });
        state.agent_sheet = AgentSheetState::Loading;
        assert_eq!(
            press(
                &state,
                egui::Key::Escape,
                egui::Modifiers::NONE,
                false,
                false
            ),
            vec![Msg::CloseAgentSheet]
        );
        assert!(state.automation_draft.is_some());
    }

    #[test]
    fn the_tab_walks_decline_while_the_palette_shows_or_history_is_empty() {
        // The palette is modal: the tab walks stay blocked while it
        // shows (issue #1707's focus gating) — ⌘K and ⌘Enter stay live.
        let mut state = state_with_mru();
        state.palette.open = true;
        assert_eq!(
            press(
                &state,
                egui::Key::T,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                false,
                false
            ),
            Vec::<Msg>::new()
        );
        assert_eq!(
            press(
                &state,
                egui::Key::Tab,
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                false,
                false
            ),
            Vec::<Msg>::new()
        );

        // The guard declines the walk when the history has nothing else
        // to walk to — the first press on a fresh state is a no-op, not
        // a crash.
        let fresh = AppState::default();
        assert_eq!(
            press(
                &fresh,
                egui::Key::T,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                false,
                false
            ),
            Vec::<Msg>::new()
        );

        // With history to walk, the documented combos fire: ⌘⇧T and ⌃Tab
        // walk forward, ⌃⇧Tab walks back.
        let walked = state_with_mru();
        assert_eq!(
            press(
                &walked,
                egui::Key::T,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                false,
                false
            ),
            vec![Msg::SelectNextTab]
        );
        assert_eq!(
            press(&walked, egui::Key::Tab, egui::Modifiers::CTRL, false, false),
            vec![Msg::SelectNextTab]
        );
        assert_eq!(
            press(
                &walked,
                egui::Key::Tab,
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                false,
                false
            ),
            vec![Msg::SelectPrevTab]
        );
    }

    #[test]
    fn the_digit_jumps_fire_off_macos_and_are_skipped_on_macos() {
        // The platform conditionality (issue #1707): the ⌘-digit jumps
        // fire off macOS and are skipped there — the OS owns ⌘-digit on
        // macOS, so the registry drops the bindings entirely.
        let state = state_with_mru();
        assert_eq!(
            press(
                &state,
                egui::Key::Num2,
                egui::Modifiers::COMMAND,
                false,
                false
            ),
            vec![Msg::ShowScreen(Screen::Factory)]
        );
        assert_eq!(
            press(
                &state,
                egui::Key::Num3,
                egui::Modifiers::COMMAND,
                false,
                true
            ),
            Vec::<Msg>::new()
        );
        // Every digit in the table maps to its screen, off macOS.
        let screens = [
            (egui::Key::Num1, Screen::WorkItems),
            (egui::Key::Num2, Screen::Factory),
            (egui::Key::Num3, Screen::Triggers),
            (egui::Key::Num4, Screen::Memory),
            (egui::Key::Num5, Screen::MergeGate),
            (egui::Key::Num6, Screen::Dora),
            (egui::Key::Num7, Screen::Integrations),
            (egui::Key::Num8, Screen::Pipelines),
            (egui::Key::Num9, Screen::Automations),
        ];
        for (key, screen) in screens {
            assert_eq!(
                press(&state, key, egui::Modifiers::COMMAND, false, false),
                vec![Msg::ShowScreen(screen)]
            );
        }
        // ⌘0 is unbound (the table starts at ⌘1) and ⌘-digit without
        // the command key types a digit, not a jump.
        assert_eq!(
            press(
                &state,
                egui::Key::Num0,
                egui::Modifiers::COMMAND,
                false,
                false
            ),
            Vec::<Msg>::new()
        );
        assert_eq!(
            press(&state, egui::Key::Num2, egui::Modifiers::NONE, false, false),
            Vec::<Msg>::new()
        );
    }

    #[test]
    fn the_digit_map_covers_the_screens_in_order() {
        assert_eq!(screen_for_digit(1), Some(Screen::WorkItems));
        assert_eq!(screen_for_digit(2), Some(Screen::Factory));
        assert_eq!(screen_for_digit(3), Some(Screen::Triggers));
        assert_eq!(screen_for_digit(4), Some(Screen::Memory));
        assert_eq!(screen_for_digit(5), Some(Screen::MergeGate));
        assert_eq!(screen_for_digit(6), Some(Screen::Dora));
        assert_eq!(screen_for_digit(7), Some(Screen::Integrations));
        assert_eq!(screen_for_digit(8), Some(Screen::Pipelines));
        assert_eq!(screen_for_digit(9), Some(Screen::Automations));
        assert_eq!(screen_for_digit(0), None);
        assert_eq!(screen_for_digit(10), None);
    }

    #[test]
    fn the_submit_combo_carries_the_staged_draft_and_declines_without_one() {
        // The guard declines ⌘Enter while no draft is staged, and
        // nothing claims the press (the palette's own Enter is a
        // modifier-less press) — the keypress is left to egui.
        let mut state = state_with_mru();
        state.palette.open = true;
        state.palette.pending_text = None;
        assert_eq!(
            press(
                &state,
                egui::Key::Enter,
                egui::Modifiers::COMMAND,
                true,
                false
            ),
            Vec::<Msg>::new()
        );
        // With a draft staged, ⌘Enter posts it: the draft rides the
        // message, not the action — the table stays payload-free.
        state.palette.pending_text = Some("ship it".to_string());
        assert_eq!(
            press(
                &state,
                egui::Key::Enter,
                egui::Modifiers::COMMAND,
                true,
                false
            ),
            vec![Msg::SubmitText("ship it".to_string())]
        );
    }
}
