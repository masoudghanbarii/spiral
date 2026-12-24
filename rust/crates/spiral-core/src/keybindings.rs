//! A declarative, scope-aware keybinding registry (issue #1707).
//!
//! Every keyboard shortcut the app answers to is a [`KeyBinding`] in a
//! [`Registry`], each tagged with the [`Scope`] it belongs to. The app
//! resolves a pressed key by walking from the innermost scope outward:
//! the first binding whose key *and* modifiers match the press wins, so
//! an inner scope (a focused text edit, the palette) can claim a key
//! while everything it does not claim falls through to the outer scope
//! (the window). Two rules keep the shortcut set predictable:
//!
//! - a binding that matches but whose action is unavailable in the
//!   current context [`Declines`](Resolve::Declined) instead of
//!   swallowing the event, so the outer scope still sees it; and
//! - a text edit holding focus swallows plain keys unless the press
//!   carries a command/ctrl/alt modifier (the "focus gate"), so typing
//!   never triggers navigation.
//!
//! Pure data and pure functions only — no egui, no I/O — so the whole
//! resolution logic is unit-testable (issue #1707).
//!
//! Platform conditionality: a [`KeyBinding`] can be marked
//! [`skip_on_mac`](KeyBinding::skip_on_mac) — the reserved combos
//! (⌘-digit, ⌃-digit, ⌘-comma …) the OS and the macOS window manager
//! own. The app passes its own platform into [`Registry::resolve`];
//! this module never calls `cfg!` or reads the environment, so the
//! purity tests stay green.

use std::fmt;

/// Which part of the app owns the keyboard right now, innermost first.
///
/// A scope is a layer of the focus stack: the deepest scope that still
/// wants the key is consulted first, and a scope that does not answer
/// lets the event fall through to the next (outer) one. The order in
/// this list *is* the fall-through order, innermost to outermost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// A text edit holds the focus: the palette query, a draft comment,
    /// the trigger-rule editor. Only text editing and the handful of
    /// global combos (⌘K, ⌘↵) resolve here.
    TextEdit,
    /// The command palette's own list is open and focused: the palette
    /// claims the navigation and submission keys.
    Palette,
    /// An overlay window (the agent sheet) shows over the screen: it
    /// claims Escape while it is up; every other key falls through to
    /// the screen beneath it.
    Sheet,
    /// A screen with focusable rows is showing (the work-item list, a
    /// fleet row, a merge-gate table). The screen claims caret and
    /// selection movement; everything else falls through.
    Screen,
    /// The window itself: the outermost scope, holding the global
    /// shortcuts (⌘K, ⌘1…⌘9, ⌘⇧T/⌃⇧Tab, ⌘F…).
    Window,
}

impl Scope {
    /// Every scope, innermost first — the order [`Registry::resolve`]
    /// walks when no scope stack is supplied.
    pub const ALL: [Scope; 5] = [
        Scope::TextEdit,
        Scope::Palette,
        Scope::Sheet,
        Scope::Screen,
        Scope::Window,
    ];

    /// Is this scope inner to (deeper than) `other`?
    pub fn is_inner_to(self, other: Scope) -> bool {
        (self as usize) < (other as usize)
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Scope::TextEdit => "text-edit",
            Scope::Palette => "palette",
            Scope::Sheet => "sheet",
            Scope::Screen => "screen",
            Scope::Window => "window",
        };
        f.write_str(name)
    }
}

/// What a key press carries: the key, and the modifier state at the
/// moment of the press. Kept as plain data (not egui types) so the
/// registry is usable from the pure core and from tests alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Press {
    /// The key the operator pressed.
    pub key: Key,
    /// Modifier flags held at press time.
    pub modifiers: Modifiers,
}

impl Press {
    /// A press with no modifiers held.
    pub fn plain(key: Key) -> Press {
        Press {
            key,
            modifiers: Modifiers::NONE,
        }
    }

    /// A press with the given modifier set.
    pub const fn with(key: Key, modifiers: Modifiers) -> Press {
        Press { key, modifiers }
    }
}

/// The modifier flags a press can carry. The field names mirror the
/// egui ones so translating at the boundary is trivial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Modifiers {
    /// Alt / Option.
    pub alt: bool,
    /// Ctrl (the primary non-command modifier off macOS).
    pub ctrl: bool,
    /// Shift.
    pub shift: bool,
    /// The platform command key: ⌘ on macOS, Ctrl elsewhere.
    pub command: bool,
}

impl Modifiers {
    /// No modifiers held.
    pub const NONE: Modifiers = Modifiers {
        alt: false,
        ctrl: false,
        shift: false,
        command: false,
    };
    /// Only Shift held.
    pub const SHIFT: Modifiers = Modifiers {
        alt: false,
        ctrl: false,
        shift: true,
        command: false,
    };
    /// Only Shift+Ctrl held (the non-mac `Ctrl+Shift` combos).
    pub const SHIFT_CTRL: Modifiers = Modifiers {
        alt: false,
        ctrl: true,
        shift: true,
        command: false,
    };
    /// Only Shift+Command held (⌘⇧ on macOS).
    pub const SHIFT_COMMAND: Modifiers = Modifiers {
        alt: false,
        ctrl: false,
        shift: true,
        command: true,
    };
    /// Only Command held (⌘).
    pub const COMMAND: Modifiers = Modifiers {
        alt: false,
        ctrl: false,
        shift: false,
        command: true,
    };
    /// Only Command+Shift held (⌘⇧).
    pub const COMMAND_SHIFT: Modifiers = Modifiers {
        alt: false,
        ctrl: false,
        shift: true,
        command: true,
    };
    /// Only Ctrl held.
    pub const CTRL: Modifiers = Modifiers {
        alt: false,
        ctrl: true,
        shift: false,
        command: false,
    };
    /// Only Alt held.
    pub const ALT: Modifiers = Modifiers {
        alt: true,
        ctrl: false,
        shift: false,
        command: false,
    };
    /// Alt+Shift held.
    pub const ALT_SHIFT: Modifiers = Modifiers {
        alt: true,
        ctrl: false,
        shift: true,
        command: false,
    };

    /// Does this modifier set match `want` exactly — every flag in
    /// `want` held, and no *other* flag held? Used for whole-modifier
    /// matching (⌘⇧T is Shift+Command, not Shift+Command+Ctrl).
    pub fn matches_logically(self, want: Modifiers) -> bool {
        self.alt == want.alt
            && self.ctrl == want.ctrl
            && self.shift == want.shift
            && self.command == want.command
    }

    /// Does this modifier set contain every flag in `want` (extra flags
    /// allowed)? Used for "at least" checks, e.g. "carries a command".
    pub fn contains(self, want: Modifiers) -> bool {
        self.alt & want.alt
            && self.ctrl & want.ctrl
            && self.shift & want.shift
            && self.command & want.command
    }

    /// Any of Ctrl, Command or Alt held? The focus gate treats a press
    /// with one of these as a deliberate shortcut, never as typing.
    pub fn is_shortcut(self) -> bool {
        self.ctrl || self.command || self.alt
    }
}

/// The key a press carried, as a plain-data stand-in for [`egui::Key`]
/// so the core registry stays egui-free. The app translates
/// `egui::Key` into this at the boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Tab,
    Enter,
    Escape,
    Home,
    End,
    PageUp,
    PageDown,
    Char(char),
    Digit(u8),
    Other,
}

impl Key {
    /// The character of a [`Key::Char`] press, for the registry's
    /// character bindings. `None` for every other key.
    pub const fn as_char(self) -> Option<char> {
        match self {
            Key::Char(c) => Some(c),
            _ => None,
        }
    }
}

/// One declarative shortcut: a key, the modifier set it needs, the
/// scope that owns it, the action it runs, and whether it may decline
/// in the current context (see [`Registry::resolve`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyBinding<A: Copy + Eq + fmt::Debug + 'static> {
    /// The scope this binding belongs to.
    pub scope: Scope,
    /// The key it fires on.
    pub key: Key,
    /// The exact modifier set it needs (see
    /// [`Modifiers::matches_logically`]).
    pub modifiers: Modifiers,
    /// The action the app should run.
    pub action: A,
    /// Human-readable name, for the help sheet and diagnostics.
    pub label: &'static str,
    /// When true, the binding is skipped entirely on macOS — the
    /// reserved combos (⌘-digit, ⌘-comma, ⌃-digit…) the OS and the
    /// window manager own there.
    pub skip_on_mac: bool,
}

impl<A: Copy + Eq + fmt::Debug + 'static> KeyBinding<A> {
    /// A new binding for `scope`, firing on `key` with `modifiers`.
    pub const fn new(
        scope: Scope,
        key: Key,
        modifiers: Modifiers,
        action: A,
        label: &'static str,
    ) -> Self {
        Self {
            scope,
            key,
            modifiers,
            action,
            label,
            skip_on_mac: false,
        }
    }

    /// Mark this binding as skipped on macOS (reserved combos).
    pub const fn mac_reserved(mut self) -> Self {
        self.skip_on_mac = true;
        self
    }

    /// Does this binding fire on `press`, ignoring scope and macOS
    /// reservation? (Key match, and modifiers match exactly.)
    pub fn fires_on(&self, press: Press) -> bool {
        self.key == press.key && self.modifiers.matches_logically(press.modifiers)
    }
}

/// The outcome of resolving a press: what to do, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolve<A: Copy + Eq + fmt::Debug + 'static> {
    /// A binding in some scope claims the press and runs `action`.
    /// The scope and the binding are named so the caller can log or
    /// render the shortcut help.
    Fired {
        /// The scope that claimed the press.
        scope: Scope,
        /// The binding that claimed it.
        binding: &'static KeyBinding<A>,
    },
    /// A binding matched the key, but its action is unavailable in the
    /// current context and the press was *not* consumed: the caller
    /// should keep walking outward (or fall back to typing). This is
    /// the "declined" pattern — an inner scope can see a key it cannot
    /// act on and let the outer scope handle it.
    Declined {
        /// The scope that declined.
        scope: Scope,
        /// The binding that declined.
        binding: &'static KeyBinding<A>,
    },
    /// Nothing in the scope stack claims the press.
    Unbound,
}

impl<A: Copy + Eq + fmt::Debug + 'static> Resolve<A> {
    /// The action to run, if any. `None` for [`Resolve::Declined`]
    /// and [`Resolve::Unbound`].
    pub fn action(self) -> Option<A> {
        match self {
            Resolve::Fired { binding, .. } => Some(binding.action),
            _ => None,
        }
    }

    /// Was the press consumed (an action fired)? A declined press is
    /// *not* consumed: the caller keeps walking or types the key.
    pub fn consumed(self) -> bool {
        matches!(self, Resolve::Fired { .. })
    }
}

/// The registry: the declarative table of every shortcut, plus the
/// resolution rules. Built once at startup with [`Registry::with_defaults`]
/// and extended with [`Registry::push`].
pub struct Registry<A: Copy + Eq + fmt::Debug + 'static> {
    bindings: Vec<&'static KeyBinding<A>>,
}

impl<A: Copy + Eq + fmt::Debug + 'static> Default for Registry<A> {
    fn default() -> Self {
        Self {
            bindings: Vec::new(),
        }
    }
}

impl<A: Copy + Eq + fmt::Debug + 'static> Registry<A> {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// The registry with the app's default bindings baked in (the
    /// window, screen and palette scopes; see [`default_bindings`]).
    pub fn with_defaults(make: impl Fn(Scope, Key, Modifiers, &'static str) -> A) -> Self {
        let mut registry = Self::new();
        for binding in default_bindings::<A>(make) {
            registry.bindings.push(binding);
        }
        registry
    }

    /// Add a binding. Later bindings for the same scope+key are checked
    /// first within the scope (last pushed wins), which lets the app
    /// override a default without removing it.
    pub fn push(&mut self, binding: &'static KeyBinding<A>) {
        self.bindings.push(binding);
    }

    /// Every binding, in push order.
    pub fn bindings(&self) -> &[&'static KeyBinding<A>] {
        &self.bindings
    }

    /// The bindings that belong to `scope`, newest first.
    pub fn bindings_for(&self, scope: Scope) -> Vec<&'static KeyBinding<A>> {
        self.bindings
            .iter()
            .copied()
            .filter(|b| b.scope == scope)
            .rev()
            .collect()
    }

    /// Resolve `press` against `scopes`, innermost first.
    ///
    /// `scopes` is the focus stack: the scopes that currently want the
    /// keyboard, innermost (deepest) first. The press is matched
    /// against each scope in order; within a scope the newest binding
    /// wins. A binding that matches but whose `guard` declines does
    /// not consume the press — resolution continues with the next
    /// scope. A binding marked [`skip_on_mac`](KeyBinding::skip_on_mac)
    /// is ignored entirely when `macos` is true.
    ///
    /// `guard` answers whether a matched binding's action is available
    /// right now (e.g. "there is a tab to the right of the current
    /// one"). It is the hook for context-sensitive decline; the default
    /// guard always allows.
    pub fn resolve(
        &self,
        press: Press,
        scopes: &[Scope],
        macos: bool,
        guard: impl Fn(&A) -> bool,
    ) -> Resolve<A> {
        let mut declined: Option<(Scope, &'static KeyBinding<A>)> = None;
        for &scope in scopes {
            for binding in self.bindings_for(scope) {
                if binding.skip_on_mac && macos {
                    continue;
                }
                if !binding.fires_on(press) {
                    continue;
                }
                if guard(&binding.action) {
                    return Resolve::Fired { scope, binding };
                }
                // Matched, but the action is unavailable here: decline
                // and let the outer scopes try. The declined match is
                // remembered — if every scope declines, the press is
                // reported as declined (not unbound) so the caller can
                // tell "nothing claimed it" from "claimed it but chose
                // not to act".
                declined = Some((scope, binding));
            }
        }
        match declined {
            Some((scope, binding)) => Resolve::Declined { scope, binding },
            None => Resolve::Unbound,
        }
    }

    /// The help rows: every binding that would fire on some press,
    /// newest scope-first, for the shortcut help sheet.
    pub fn help(&self) -> Vec<(&'static KeyBinding<A>, Scope)> {
        let mut rows: Vec<(&KeyBinding<A>, Scope)> =
            self.bindings.iter().map(|b| (*b, b.scope)).collect();
        rows.sort_by_key(|(b, _)| (b.scope as u8, std::cmp::Reverse(b.label)));
        rows
    }
}

/// The focus gate: may a plain (modifier-less) key reach the
/// shortcuts, or is it typing?
///
/// `text_edit_focused` is whether a text edit holds the focus right
/// now; `palette_open` is whether the command palette is showing (its
/// query field is a text edit, but the palette also owns ⌘K and the
/// arrow keys, so the gate lifts for it — same rule as the app's
/// existing `keyboard_msgs` gating).
pub fn focus_gate_passes(press: Press, text_edit_focused: bool, palette_open: bool) -> bool {
    if !text_edit_focused {
        return true;
    }
    if palette_open {
        // The palette's query edit is focused, but the palette scope
        // owns the navigation keys; the gate only stands in the way of
        // the *window* scope's shortcuts.
        return true;
    }
    // A text edit holds the focus: only deliberate shortcuts (a
    // command/ctrl/alt modifier) reach the registry; everything else
    // is typing.
    press.modifiers.is_shortcut()
}

/// The default bindings, in scope order (innermost first), for the
/// action type `A`. The app builds its real table from `Msg`-shaped
/// actions (see `spiral_app::ui::keybinding_table`); this pure
/// instantiation exists so `Registry::with_defaults` is never empty
/// and the resolution rules have something to chew on in tests.
///
/// The defaults mirror the shortcuts the app already answers to
/// (ADR-0001): the arrows move the caret, ⌘K opens the palette, and
/// ⌘1…⌘9 jump to a screen (mac-reserved combos skipped on macOS).
pub fn default_bindings<A: Copy + Eq + fmt::Debug + 'static>(
    make: impl Fn(Scope, Key, Modifiers, &'static str) -> A,
) -> Vec<&'static KeyBinding<A>> {
    let mut out: Vec<&'static KeyBinding<A>> = Vec::new();
    // Screen scope: caret movement, declined when there is nothing to
    // move to (the guard decides at resolve time).
    out.push(Box::leak(Box::new(KeyBinding::new(
        Scope::Screen,
        Key::ArrowLeft,
        Modifiers::NONE,
        make(Scope::Screen, Key::ArrowLeft, Modifiers::NONE, "caret left"),
        "caret left",
    ))));
    out.push(Box::leak(Box::new(KeyBinding::new(
        Scope::Screen,
        Key::ArrowRight,
        Modifiers::NONE,
        make(
            Scope::Screen,
            Key::ArrowRight,
            Modifiers::NONE,
            "caret right",
        ),
        "caret right",
    ))));
    // Window scope: the global combos. ⌘K is the palette; ⌘1…⌘9 jump
    // to a screen and are reserved on macOS.
    out.push(Box::leak(Box::new(KeyBinding::new(
        Scope::Window,
        Key::Char('k'),
        Modifiers::COMMAND,
        make(Scope::Window, Key::Char('k'), Modifiers::COMMAND, "palette"),
        "command palette",
    ))));
    for digit in 1u8..=9 {
        out.push(Box::leak(Box::new(
            KeyBinding::new(
                Scope::Window,
                Key::Digit(digit),
                Modifiers::COMMAND,
                make(
                    Scope::Window,
                    Key::Digit(digit),
                    Modifiers::COMMAND,
                    "screen",
                ),
                "screen jump",
            )
            .mac_reserved(),
        )));
    }
    out
}

/// Most-recently-used tab history (issue #1707).
///
/// The MRU remembers the order in which the operator last visited
/// tabs (screens), so "next tab" walks forward through *recent* tabs,
/// not the fixed screen order. Two rules keep it honest:
///
/// - a visit to a tab already in the history moves it to the front
///   (it becomes the most recent) instead of duplicating it; and
/// - an entry that no longer names a live tab is stale: it is dropped
///   the first time it would be walked to, and the walk continues to
///   the next entry.
///
/// The history is reset (emptied) when the app opens a tab through a
/// path that is not a tab switch — a fresh load, a deep link — because
/// then the previous order says nothing about where the operator is
/// going next.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MruHistory<T: Copy + Eq> {
    /// Visited tabs, most recent first.
    entries: Vec<T>,
    /// The tab the operator is on right now, if any.
    current: Option<T>,
}

impl<T: Copy + Eq> MruHistory<T> {
    /// An empty history.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            current: None,
        }
    }

    /// Record a visit to `tab`: it moves to the front of the history
    /// (or is inserted when new) and becomes the current tab. A repeat
    /// visit never duplicates the entry.
    pub fn visit(&mut self, tab: T) {
        self.entries.retain(|e| *e != tab);
        self.entries.insert(0, tab);
        self.current = Some(tab);
    }

    /// Forget everything: the history and the current tab. Called when
    /// the tab order is no longer meaningful (fresh load, deep link).
    pub fn reset(&mut self) {
        self.entries.clear();
        self.current = None;
    }

    /// The current tab, if any visit has been recorded.
    pub fn current(&self) -> Option<T> {
        self.current
    }

    /// The visit history, most recent first — the current tab is the
    /// front entry. Use [`next`](Self::next) / [`previous`](Self::previous)
    /// to walk to the tabs *other* than the current one.
    pub fn history(&self) -> &[T] {
        &self.entries
    }

    /// Drop every stale entry: ones the caller says no longer name a
    /// live tab. Returns the entries dropped. The current tab is
    /// always kept (it is live by definition — the operator is on it).
    pub fn prune_stale(&mut self, mut is_live: impl FnMut(&T) -> bool) -> Vec<T> {
        let current = self.current;
        let mut dropped = Vec::new();
        self.entries.retain(|e| {
            let live = current.as_ref().is_some_and(|c| c == e) || is_live(e);
            if !live {
                dropped.push(*e);
            }
            live
        });
        dropped
    }

    /// The next tab in MRU order (forward through the history), or
    /// `None` when there is nothing to walk to. Stale entries are
    /// skipped by the caller via [`prune_stale`](Self::prune_stale);
    /// this walk itself is pure.
    pub fn next(&self) -> Option<T> {
        // The MRU "next" is the oldest entry that is not the current
        // tab: walking forward means revisiting in the reverse of the
        // visit order.
        self.entries
            .iter()
            .rev()
            .copied()
            .find(|e| Some(e) != self.current.as_ref())
    }

    /// The previous tab in MRU order (back through the history): the
    /// most recently visited tab that is not the current one.
    pub fn previous(&self) -> Option<T> {
        self.entries
            .iter()
            .copied()
            .find(|e| Some(e) != self.current.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Action {
        Next,
        Prev,
        Palette,
    }

    fn b(scope: Scope, key: Key, mods: Modifiers, action: Action) -> &'static KeyBinding<Action> {
        Box::leak(Box::new(KeyBinding::new(scope, key, mods, action, "test")))
    }

    fn mac_b(
        scope: Scope,
        key: Key,
        mods: Modifiers,
        action: Action,
    ) -> &'static KeyBinding<Action> {
        Box::leak(Box::new(
            KeyBinding::new(scope, key, mods, action, "test").mac_reserved(),
        ))
    }

    #[test]
    fn resolve_walks_inner_to_outer() {
        let mut registry = Registry::<Action>::new();
        registry.push(b(
            Scope::Window,
            Key::ArrowLeft,
            Modifiers::NONE,
            Action::Prev,
        ));
        registry.push(b(
            Scope::TextEdit,
            Key::ArrowLeft,
            Modifiers::NONE,
            Action::Next,
        ));

        let fired = registry.resolve(
            Press::plain(Key::ArrowLeft),
            &[Scope::TextEdit, Scope::Window],
            false,
            |_| true,
        );
        assert_eq!(fired.action(), Some(Action::Next));
        if let Resolve::Fired { scope, .. } = fired {
            assert_eq!(scope, Scope::TextEdit);
        } else {
            panic!("expected Fired");
        }

        // Without the text edit in scope, the window scope claims it.
        let fired = registry.resolve(
            Press::plain(Key::ArrowLeft),
            &[Scope::Window],
            false,
            |_| true,
        );
        assert_eq!(fired.action(), Some(Action::Prev));
    }

    #[test]
    fn declined_binding_falls_through() {
        let mut registry = Registry::<Action>::new();
        registry.push(b(
            Scope::Screen,
            Key::ArrowRight,
            Modifiers::NONE,
            Action::Next,
        ));

        // The guard declines: the press is not consumed, resolution
        // continues outward — here there is no outer binding.
        let declined = registry.resolve(
            Press::plain(Key::ArrowRight),
            &[Scope::Screen, Scope::Window],
            false,
            |_| false,
        );
        assert_eq!(
            declined,
            Resolve::Declined {
                scope: Scope::Screen,
                binding: registry.bindings_for(Scope::Screen)[0],
            }
        );
        assert!(!declined.consumed());
        assert_eq!(declined.action(), None);
    }

    #[test]
    fn mac_reserved_bindings_are_skipped_on_macos() {
        let mut registry = Registry::<Action>::new();
        registry.push(mac_b(
            Scope::Window,
            Key::Digit(1),
            Modifiers::COMMAND,
            Action::Palette,
        ));

        let fired = registry.resolve(
            Press::with(Key::Digit(1), Modifiers::COMMAND),
            &[Scope::Window],
            false,
            |_| true,
        );
        assert!(fired.consumed());

        let unbound = registry.resolve(
            Press::with(Key::Digit(1), Modifiers::COMMAND),
            &[Scope::Window],
            true,
            |_| true,
        );
        assert_eq!(unbound, Resolve::Unbound);
    }

    #[test]
    fn focus_gate_lets_shortcuts_through_a_text_edit() {
        // Plain key while a text edit is focused: typing.
        assert!(!focus_gate_passes(
            Press::plain(Key::Char('a')),
            true,
            false
        ));
        // A command combo: a shortcut, not typing.
        assert!(focus_gate_passes(
            Press::with(Key::Char('k'), Modifiers::COMMAND),
            true,
            false
        ));
        // Palette open: the palette owns the keys, gate lifts.
        assert!(focus_gate_passes(Press::plain(Key::ArrowDown), true, true));
        // No text edit: everything passes.
        assert!(focus_gate_passes(
            Press::plain(Key::ArrowDown),
            false,
            false
        ));
    }

    #[test]
    fn mru_visit_moves_to_front_without_duplicating() {
        let mut mru = MruHistory::new();
        mru.visit("a");
        mru.visit("b");
        mru.visit("c");
        // The history is the visit order, most recent first — the
        // current tab ("c") is the front entry.
        assert_eq!(mru.history(), &["c", "b", "a"][..]);
        // Revisit "a": it jumps to the front, no duplicate.
        mru.visit("a");
        assert_eq!(mru.history(), &["a", "c", "b"][..]);
        assert_eq!(mru.current(), Some("a"));
    }

    #[test]
    fn mru_next_and_previous_walk_the_history() {
        let mut mru = MruHistory::new();
        mru.visit("a");
        mru.visit("b");
        mru.visit("c");
        // Current is "c"; next is the oldest entry, "a".
        assert_eq!(mru.next(), Some("a"));
        // Previous is the most recent other, "b".
        assert_eq!(mru.previous(), Some("b"));
    }

    #[test]
    fn mru_reset_clears_everything() {
        let mut mru = MruHistory::new();
        mru.visit("a");
        mru.visit("b");
        mru.reset();
        assert!(mru.history().is_empty());
        assert_eq!(mru.current(), None);
        assert_eq!(mru.next(), None);
    }
}
