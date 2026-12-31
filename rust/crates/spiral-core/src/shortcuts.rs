//! The desktop's keyboard shortcuts (issue #4692): what each one does, the
//! keys it answers, the person's own bindings over the defaults, and what
//! the Settings page lists. No I/O and no UI: the shell turns a press into a
//! [`Chord`] and asks [`Keymap::action_for`] what it runs.

use std::collections::BTreeMap;

/// Where a shortcut is answered. Two that share a place cannot share keys.
pub mod context {
    pub const CONVERSATION: u8 = 1;
    pub const TERMINAL: u8 = 1 << 1;
    pub const FACTORY: u8 = 1 << 2;
    /// The work items and their Inspector.
    pub const WORK: u8 = 1 << 3;
    /// The Dashboard and the factory templates.
    pub const OTHER: u8 = 1 << 4;
    /// The Settings window.
    pub const SETTINGS: u8 = 1 << 5;
    /// Anywhere in the main window.
    pub const MAIN: u8 = CONVERSATION | TERMINAL | FACTORY | WORK | OTHER;
    pub const EVERYWHERE: u8 = MAIN | SETTINGS;
}

/// One press: a key and the modifiers held with it. `key` is GPUI's name for
/// it: `k`, `,`, `up`, `backspace`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Chord {
    pub cmd: bool,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    pub key: String,
}

impl Chord {
    /// Read `cmd-shift-up`. `None` when no key is named.
    pub fn parse(text: &str) -> Option<Chord> {
        let mut chord = Chord::default();
        let mut rest = text.trim();
        loop {
            let held = [
                ("cmd-", &mut chord.cmd),
                ("shift-", &mut chord.shift),
                ("alt-", &mut chord.alt),
                ("ctrl-", &mut chord.ctrl),
            ]
            .into_iter()
            .find_map(|(prefix, flag)| {
                let after = rest.strip_prefix(prefix)?;
                *flag = true;
                Some(after)
            });
            match held {
                Some(after) => rest = after,
                None => break,
            }
        }
        if rest.is_empty() || rest.contains(char::is_whitespace) {
            return None;
        }
        chord.key = rest.to_lowercase();
        Some(chord)
    }

    /// The words [`Chord::parse`] reads, as the bindings file keeps them.
    pub fn spelled(&self) -> String {
        let mut said = String::new();
        for (held, word) in [
            (self.cmd, "cmd-"),
            (self.shift, "shift-"),
            (self.alt, "alt-"),
            (self.ctrl, "ctrl-"),
        ] {
            if held {
                said.push_str(word);
            }
        }
        said + &self.key
    }

    /// One cap for each key, as the Mac prints them.
    pub fn caps(&self) -> Vec<String> {
        let mut caps: Vec<String> = [
            (self.cmd, "⌘"),
            (self.shift, "⇧"),
            (self.alt, "⌥"),
            (self.ctrl, "⌃"),
        ]
        .into_iter()
        .filter(|(held, _)| *held)
        .map(|(_, cap)| cap.to_string())
        .collect();
        caps.push(match self.key.as_str() {
            "up" => "↑".into(),
            "down" => "↓".into(),
            "left" => "←".into(),
            "right" => "→".into(),
            "enter" => "↵".into(),
            "backspace" => "⌫".into(),
            "delete" => "⌦".into(),
            "escape" => "esc".into(),
            "tab" => "⇥".into(),
            "space" => "space".into(),
            key => key.to_uppercase(),
        });
        caps
    }

    /// The caps in one line, such as `⌘⇧F`.
    pub fn printed(&self) -> String {
        self.caps().concat()
    }

    /// The words a search for these keys may use.
    fn words(&self) -> Vec<String> {
        let mut words = Vec::new();
        let mut add = |all: &[&str]| words.extend(all.iter().map(|word| word.to_string()));
        if self.cmd {
            add(&["cmd", "command", "⌘"]);
        }
        if self.shift {
            add(&["shift", "⇧"]);
        }
        if self.alt {
            add(&["alt", "option", "opt", "⌥"]);
        }
        if self.ctrl {
            add(&["ctrl", "control", "⌃"]);
        }
        add(&[&self.key]);
        match self.key.as_str() {
            "enter" => add(&["return", "↵"]),
            "escape" => add(&["esc"]),
            "up" => add(&["↑"]),
            "down" => add(&["↓"]),
            "backspace" => add(&["⌫"]),
            "," => add(&["comma"]),
            "\\" => add(&["backslash"]),
            "." => add(&["period"]),
            _ => {}
        }
        words
    }
}

/// A shortcut a person can change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Id {
    Back,
    Forward,
    Palette,
    Settings,
    SearchItems,
    ToggleSidebar,
    NewConversation,
    SwitchSession,
    ClearTerminal,
    StopSession,
    InterruptCommand,
    AskFromTerminal,
    ThinkingUp,
    ThinkingDown,
    SwitchAgent,
    SendFresh,
    ConversationDetails,
    ToggleYaml,
    DeleteBlock,
    SaveLine,
    OpenDashboard,
    GoToConversation,
    GoToTerminal,
    GoToFactory,
}

impl Id {
    /// Its name in the bindings file.
    pub fn name(self) -> &'static str {
        match self {
            Id::Back => "back",
            Id::Forward => "forward",
            Id::Palette => "palette",
            Id::Settings => "settings",
            Id::SearchItems => "search-items",
            Id::ToggleSidebar => "toggle-sidebar",
            Id::NewConversation => "new-conversation",
            Id::SwitchSession => "switch-session",
            Id::ClearTerminal => "clear-terminal",
            Id::StopSession => "stop",
            Id::InterruptCommand => "interrupt-command",
            Id::AskFromTerminal => "ask-from-terminal",
            Id::ThinkingUp => "thinking-up",
            Id::ThinkingDown => "thinking-down",
            Id::SwitchAgent => "switch-agent",
            Id::SendFresh => "send-new-conversation",
            Id::ConversationDetails => "conversation-details",
            Id::ToggleYaml => "toggle-yaml",
            Id::DeleteBlock => "delete-block",
            Id::SaveLine => "save-line",
            Id::OpenDashboard => "dashboard",
            Id::GoToConversation => "go-conversation",
            Id::GoToTerminal => "go-terminal",
            Id::GoToFactory => "go-factory",
        }
    }
}

enum Kind {
    Bound(Id, &'static str),
    /// Keys nobody can change: the system's, a field's, the list's.
    Fixed(&'static [&'static str]),
}

struct Spec {
    name: &'static str,
    about: &'static str,
    context: u8,
    kind: Kind,
}

const fn bound(
    id: Id,
    keys: &'static str,
    context: u8,
    name: &'static str,
    about: &'static str,
) -> Spec {
    Spec {
        name,
        about,
        context,
        kind: Kind::Bound(id, keys),
    }
}

const fn fixed(
    keys: &'static [&'static str],
    context: u8,
    name: &'static str,
    about: &'static str,
) -> Spec {
    Spec {
        name,
        about,
        context,
        kind: Kind::Fixed(keys),
    }
}

struct Section {
    title: &'static str,
    specs: &'static [Spec],
}

use context::{CONVERSATION, EVERYWHERE, FACTORY, MAIN, SETTINGS, TERMINAL, WORK};

/// ⌘1 to ⌘3 move between the zones of the work items instead.
const OFF_WORK: u8 = MAIN & !WORK;

/// The groups, in the order the page shows them. The first four stand in the
/// left column.
static SECTIONS: [Section; 7] = [
    Section {
        title: "GENERAL",
        specs: &[
            bound(
                Id::Palette,
                "cmd-p",
                MAIN,
                "Command palette",
                "Run a command by its name.",
            ),
            bound(
                Id::Settings,
                "cmd-,",
                MAIN,
                "Open Settings",
                "Open the Settings window.",
            ),
            bound(
                Id::SearchItems,
                "cmd-f",
                // In the Terminal these keys find in what it printed.
                MAIN & !TERMINAL,
                "Search work items",
                "Type into the search over the work items.",
            ),
            bound(
                Id::ToggleSidebar,
                "cmd-\\",
                MAIN,
                "Toggle sidebar",
                "Show or hide the Projects sidebar.",
            ),
            bound(
                Id::Back,
                "cmd-alt-[",
                MAIN,
                "Go back",
                "Return to the screen before. Also Backspace outside a field, and the mouse's back button.",
            ),
            bound(
                Id::Forward,
                "cmd-alt-]",
                MAIN,
                "Go forward",
                "Undo going back. Also the mouse's forward button.",
            ),
            fixed(
                &["/", "?"],
                context::CONVERSATION | context::TERMINAL,
                "Palette from an empty line",
                "Open the command palette while the prompt or command line is empty.",
            ),
        ],
    },
    Section {
        title: "SESSIONS / TERMINALS",
        specs: &[
            bound(
                Id::NewConversation,
                "cmd-n",
                MAIN,
                "New session",
                "Start a new agent conversation.",
            ),
            bound(
                Id::SwitchSession,
                "cmd-]",
                CONVERSATION | TERMINAL,
                "Next / previous session",
                "Switch between the conversation and the Terminal.",
            ),
            bound(
                Id::ClearTerminal,
                "cmd-k",
                TERMINAL,
                "Clear terminal",
                "Clear the Terminal's blocks.",
            ),
            bound(
                Id::InterruptCommand,
                "ctrl-c",
                TERMINAL,
                "Interrupt command",
                "Stop the Terminal's running command.",
            ),
            bound(
                Id::StopSession,
                "cmd-.",
                CONVERSATION | TERMINAL,
                "Stop reply or command",
                "Stop the agent's reply or the running command.",
            ),
            bound(
                Id::AskFromTerminal,
                "cmd-enter",
                TERMINAL,
                "Ask the agent",
                "Ask the agent about the command line.",
            ),
            fixed(&["enter"], TERMINAL, "Run command", "Run the command line."),
            fixed(
                &["cmd-f"],
                TERMINAL,
                "Find",
                "Find in the selected blocks, or in all of the Terminal.",
            ),
            fixed(
                &["cmd-b"],
                TERMINAL,
                "Bookmark block",
                "Mark the selected blocks, or take the mark off.",
            ),
            fixed(
                &["cmd-alt-up", "cmd-alt-down"],
                TERMINAL,
                "Previous / next bookmark",
                "Select the marked block before or after.",
            ),
            fixed(
                &["up", "down"],
                TERMINAL,
                "Command history",
                "Recall earlier commands.",
            ),
            fixed(
                &["escape"],
                TERMINAL,
                "Clear command line",
                "Empty the command line.",
            ),
        ],
    },
    Section {
        title: "AGENTS",
        specs: &[
            bound(
                Id::ThinkingUp,
                "shift-up",
                CONVERSATION,
                "Thinking level up",
                "Make the conversation's agent think harder.",
            ),
            bound(
                Id::ThinkingDown,
                "shift-down",
                CONVERSATION,
                "Thinking level down",
                "Make the conversation's agent think less.",
            ),
            bound(
                Id::SwitchAgent,
                "cmd-shift-m",
                CONVERSATION,
                "Switch agent",
                "Go on with the next agent on this Mac, and its model.",
            ),
            bound(
                Id::SendFresh,
                "cmd-enter",
                CONVERSATION,
                "Send as new conversation",
                "Start a new conversation with the prompt.",
            ),
            bound(
                Id::ConversationDetails,
                "cmd-y",
                CONVERSATION,
                "Open conversation details",
                "Show the conversation beside the work items.",
            ),
            fixed(
                &["enter"],
                CONVERSATION,
                "Send prompt",
                "Send the prompt to the agent.",
            ),
            fixed(
                &["escape"],
                CONVERSATION,
                "Back to terminal",
                "Leave the conversation for the Terminal.",
            ),
        ],
    },
    Section {
        title: "SYSTEM",
        specs: &[
            fixed(
                &["ctrl-r"],
                EVERYWHERE,
                "Command search",
                "Open the command palette from the menu bar.",
            ),
            fixed(
                &["cmd-z"],
                EVERYWHERE,
                "Undo",
                "Undo in the field or the factory line.",
            ),
            fixed(
                &["shift-cmd-z"],
                EVERYWHERE,
                "Redo",
                "Redo in the field or the factory line.",
            ),
            fixed(&["cmd-x"], EVERYWHERE, "Cut", "Cut the selection."),
            fixed(&["cmd-c"], EVERYWHERE, "Copy", "Copy the selection."),
            fixed(&["cmd-v"], EVERYWHERE, "Paste", "Paste at the caret."),
            fixed(
                &["cmd-a"],
                EVERYWHERE,
                "Select all",
                "Select the whole field.",
            ),
            fixed(
                &["cmd-=", "cmd--", "cmd-0"],
                EVERYWHERE,
                "Zoom",
                "Zoom in, zoom out or back to 100%; on the canvas, the canvas.",
            ),
            fixed(
                &["ctrl-shift-left", "ctrl-shift-right"],
                MAIN,
                "Move tab up / down",
                "Move the current session in the Projects sidebar.",
            ),
            fixed(
                &["cmd-o"],
                MAIN,
                "Files palette",
                "Find a file of the project and show it in Finder.",
            ),
            fixed(
                &["ctrl-g"],
                MAIN,
                "Go to line",
                "Go to a line of the factory file.",
            ),
            fixed(
                &["cmd-w"],
                EVERYWHERE,
                "Close window",
                "Close the front window.",
            ),
            fixed(
                &["cmd-m"],
                EVERYWHERE,
                "Minimize",
                "Minimize the front window.",
            ),
            fixed(&["cmd-h"], EVERYWHERE, "Hide Spiral", "Hide the app."),
            fixed(
                &["alt-cmd-h"],
                EVERYWHERE,
                "Hide others",
                "Hide every other app.",
            ),
            fixed(&["cmd-q"], EVERYWHERE, "Quit Spiral", "Quit the app."),
            fixed(
                &["shift-cmd-p"],
                EVERYWHERE,
                "Navigation palette",
                "Go to a session by its name.",
            ),
            fixed(
                &["ctrl-shift-space"],
                TERMINAL,
                "Attach selection",
                "Put the selected blocks on the prompt.",
            ),
            fixed(
                &["shift-cmd-c", "alt-shift-cmd-c"],
                TERMINAL,
                "Copy command / output",
                "Copy a selected block's command, or what it printed.",
            ),
            fixed(
                &["cmd-l"],
                MAIN,
                "Focus Terminal input",
                "Show the Terminal and type there.",
            ),
            fixed(
                &["ctrl-space"],
                MAIN,
                "New agent pane",
                "Start a new agent conversation from the menu bar. Not in the Terminal.",
            ),
            fixed(
                &["alt-cmd-o"],
                MAIN,
                "Latest changelog",
                "Open the changelog in the browser.",
            ),
        ],
    },
    Section {
        title: "FACTORY CANVAS",
        specs: &[
            bound(
                Id::ToggleYaml,
                "cmd-shift-y",
                FACTORY,
                "Toggle YAML",
                "Turn from the canvas to the file and back.",
            ),
            bound(
                Id::DeleteBlock,
                "backspace",
                FACTORY,
                "Delete block",
                "Delete the picked block.",
            ),
            bound(
                Id::SaveLine,
                "cmd-s",
                FACTORY,
                "Save line",
                "Save the factory line to its file.",
            ),
        ],
    },
    Section {
        title: "DASHBOARD",
        specs: &[
            bound(
                Id::OpenDashboard,
                "cmd-3",
                OFF_WORK,
                "Open Dashboard",
                "Show the Fleet overview.",
            ),
        ],
    },
    Section {
        title: "NAVIGATION",
        specs: &[
            bound(
                Id::GoToFactory,
                "cmd-4",
                OFF_WORK,
                "Go to Factory",
                "Show the project's factory line.",
            ),
            bound(
                Id::GoToConversation,
                "cmd-1",
                OFF_WORK,
                "Go to conversation",
                "Show the New agent conversation.",
            ),
            bound(
                Id::GoToTerminal,
                "cmd-2",
                OFF_WORK,
                "Go to Terminal",
                "Show the Terminal.",
            ),
            fixed(
                &["cmd-1"],
                WORK,
                "Focus Projects",
                "Move the keyboard to the Projects.",
            ),
            fixed(
                &["cmd-2"],
                WORK,
                "Focus Work items",
                "Move the keyboard to the work items.",
            ),
            fixed(
                &["cmd-3"],
                WORK,
                "Focus Inspector",
                "Move the keyboard to the Inspector.",
            ),
            fixed(
                &["up", "down"],
                WORK,
                "Select work item",
                "Step through the work items.",
            ),
            fixed(
                &["escape"],
                WORK | FACTORY,
                "Go back",
                "Leave what is open.",
            ),
            fixed(
                &["cmd-f"],
                SETTINGS,
                "Find in Settings",
                "Search the Settings window.",
            ),
            fixed(
                &["escape"],
                SETTINGS,
                "Close Settings",
                "Close the Settings window.",
            ),
        ],
    },
];

/// The groups that stand in the page's left column.
pub const LEFT_GROUPS: usize = 4;

fn specs() -> impl Iterator<Item = &'static Spec> {
    SECTIONS.iter().flat_map(|section| section.specs)
}

fn spec_of(id: Id) -> Option<(&'static Spec, &'static str)> {
    specs().find_map(|spec| match spec.kind {
        Kind::Bound(of, keys) if of == id => Some((spec, keys)),
        _ => None,
    })
}

fn title_of(id: Id) -> &'static str {
    spec_of(id).map_or("", |(spec, _)| spec.name)
}

/// Why a binding was not taken. Nothing is ever written over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// It would take a key that types or moves the caret.
    Typing(Chord),
    /// Another shortcut has these keys where this one is answered.
    Taken {
        chord: Chord,
        wanted: &'static str,
        holder: &'static str,
    },
}

impl Refusal {
    /// The words before the colon, and those after.
    pub fn said(&self) -> (String, String) {
        match self {
            Refusal::Typing(chord) => (
                format!("{} not saved:", chord.printed()),
                "it types, edits or moves the caret. Try other keys.".into(),
            ),
            Refusal::Taken {
                chord,
                wanted,
                holder,
            } => (
                format!("{} conflict:", chord.printed()),
                format!("{holder} and {wanted} share a binding. Rebind one to save."),
            ),
        }
    }
}

/// The person's bindings over the defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keymap {
    /// What the bindings file says, by [`Id::name`]. A name or a chord this
    /// version does not know is kept and left alone.
    overrides: BTreeMap<String, String>,
}

/// One row of the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: &'static str,
    pub about: &'static str,
    pub what: What,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    Bound {
        id: Id,
        caps: Vec<String>,
        /// Not the default.
        changed: bool,
        /// Another shortcut answers the same keys.
        conflict: bool,
    },
    Fixed {
        caps: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub title: &'static str,
    pub left: bool,
    pub rows: Vec<Row>,
}

impl Keymap {
    pub fn new(overrides: BTreeMap<String, String>) -> Self {
        Self { overrides }
    }

    pub fn overrides(&self) -> &BTreeMap<String, String> {
        &self.overrides
    }

    /// The keys `id` answers now.
    pub fn chord(&self, id: Id) -> Chord {
        let Some((_, default)) = spec_of(id) else {
            return Chord::default();
        };
        let own = self.overrides.get(id.name());
        own.and_then(|text| Chord::parse(text))
            .filter(|chord| fits(id, chord))
            .or_else(|| Chord::parse(default))
            .unwrap_or_default()
    }

    /// What `chord` runs where the person is, if anything. A binding of the
    /// person's own goes before a default.
    pub fn action_for(&self, chord: &Chord, place: u8) -> Option<Id> {
        let mut found = None;
        for spec in specs() {
            let Kind::Bound(id, default) = spec.kind else {
                continue;
            };
            let mut mine = self.chord(id);
            // A Mac keyboard's ⌦ deletes a block as ⌫ does.
            if id == Id::DeleteBlock && mine.key == "backspace" && chord.key == "delete" {
                mine.key = "delete".into();
            }
            if spec.context & place == 0 || mine != *chord {
                continue;
            }
            if Chord::parse(default).as_ref() != Some(&self.chord(id)) {
                return Some(id);
            }
            found.get_or_insert(id);
        }
        found
    }

    /// The shortcut that already has `chord` where `id` would answer it.
    fn holder(&self, id: Id, chord: &Chord) -> Option<&'static str> {
        let place = spec_of(id)?.0.context;
        specs()
            .filter(|spec| spec.context & place != 0)
            .find(|spec| match spec.kind {
                Kind::Bound(other, _) => other != id && self.chord(other) == *chord,
                Kind::Fixed(keys) => keys
                    .iter()
                    .any(|key| Chord::parse(key).as_ref() == Some(chord)),
            })
            .map(|spec| spec.name)
    }

    /// Give `id` the keys of `chord`, unless they type or are taken.
    pub fn rebind(&mut self, id: Id, chord: Chord) -> Result<(), Refusal> {
        if !fits(id, &chord) {
            return Err(Refusal::Typing(chord));
        }
        if let Some(holder) = self.holder(id, &chord) {
            return Err(Refusal::Taken {
                chord,
                wanted: title_of(id),
                holder,
            });
        }
        let default = spec_of(id).and_then(|(_, keys)| Chord::parse(keys));
        if default.as_ref() == Some(&chord) {
            self.overrides.remove(id.name());
        } else {
            self.overrides.insert(id.name().into(), chord.spelled());
        }
        Ok(())
    }

    /// Back to the default for `id`, unless another shortcut has taken it.
    pub fn reset(&mut self, id: Id) -> Result<(), Refusal> {
        match spec_of(id).and_then(|(_, keys)| Chord::parse(keys)) {
            Some(default) => self.rebind(id, default),
            None => Ok(()),
        }
    }

    pub fn reset_all(&mut self) {
        self.overrides.clear();
    }

    /// The first shared binding, as a hand-edited file may hold one.
    pub fn conflict(&self) -> Option<Refusal> {
        specs().find_map(|spec| {
            let Kind::Bound(id, _) = spec.kind else {
                return None;
            };
            let chord = self.chord(id);
            let holder = self.holder(id, &chord)?;
            Some(Refusal::Taken {
                chord,
                wanted: spec.name,
                holder,
            })
        })
    }

    /// The page's groups, with the rows `query` leaves. It looks in the
    /// action, its description and the keys: `shift up`, `cmd+k`, `⌘K`.
    pub fn groups(&self, query: &str) -> Vec<Group> {
        let needle = query.trim().to_lowercase();
        let tokens: Vec<&str> = needle
            .split(|letter: char| letter.is_whitespace() || letter == '+')
            .filter(|token| !token.is_empty())
            .collect();
        SECTIONS
            .iter()
            .enumerate()
            .filter_map(|(at, section)| {
                let rows: Vec<Row> = section
                    .specs
                    .iter()
                    .filter(|spec| self.matches(spec, &needle, &tokens))
                    .map(|spec| self.row(spec))
                    .collect();
                (!rows.is_empty()).then_some(Group {
                    title: section.title,
                    left: at < LEFT_GROUPS,
                    rows,
                })
            })
            .collect()
    }

    fn chords(&self, spec: &Spec) -> Vec<Chord> {
        match spec.kind {
            Kind::Bound(id, _) => vec![self.chord(id)],
            Kind::Fixed(keys) => keys.iter().filter_map(|key| Chord::parse(key)).collect(),
        }
    }

    fn matches(&self, spec: &Spec, needle: &str, tokens: &[&str]) -> bool {
        if needle.is_empty()
            || spec.name.to_lowercase().contains(needle)
            || spec.about.to_lowercase().contains(needle)
        {
            return true;
        }
        self.chords(spec).iter().any(|chord| {
            let words = chord.words();
            let printed = chord.printed().to_lowercase();
            printed == needle
                || (!tokens.is_empty()
                    && tokens
                        .iter()
                        .all(|token| words.iter().any(|word| word == token)))
        })
    }

    fn row(&self, spec: &Spec) -> Row {
        let caps = || {
            self.chords(spec)
                .iter()
                .flat_map(Chord::caps)
                .collect::<Vec<_>>()
        };
        let what = match spec.kind {
            Kind::Bound(id, default) => {
                let chord = self.chord(id);
                What::Bound {
                    id,
                    caps: caps(),
                    changed: Chord::parse(default).as_ref() != Some(&chord),
                    conflict: self.holder(id, &chord).is_some(),
                }
            }
            Kind::Fixed(_) => What::Fixed { caps: caps() },
        };
        Row {
            name: spec.name,
            about: spec.about,
            what,
        }
    }
}

/// Whether `id` may answer `chord` without taking a key a person types with.
fn fits(id: Id, chord: &Chord) -> bool {
    // With any modifier, these erase, move the caret or select in the
    // fields and the factory file, which the bindings would run ahead of.
    let edits = matches!(
        chord.key.as_str(),
        "backspace"
            | "delete"
            | "left"
            | "right"
            | "up"
            | "down"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
    );
    // ⌘ or ⌃ makes any other key a command.
    if chord.cmd || chord.ctrl {
        return !edits;
    }
    match chord.key.as_str() {
        // The canvas has no field, so its delete may be bare.
        "backspace" | "delete" => id == Id::DeleteBlock,
        // The factory file selects and moves with these.
        "up" | "down" => {
            (chord.shift || chord.alt)
                && spec_of(id).is_some_and(|(spec, _)| spec.context & context::FACTORY == 0)
        }
        "escape" | "enter" | "tab" | "space" | "left" | "right" | "home" | "end" => false,
        // Function keys type nothing.
        key => key.len() > 1 && key.starts_with('f'),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(text: &str) -> Chord {
        Chord::parse(text).unwrap_or_default()
    }

    fn ids() -> Vec<Id> {
        specs()
            .filter_map(|spec| match spec.kind {
                Kind::Bound(id, _) => Some(id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_chord_reads_back_as_it_is_spelled() {
        for text in ["cmd-shift-up", "ctrl-c", "cmd-\\", "cmd--", "backspace"] {
            assert_eq!(chord(text).spelled(), text);
        }
        assert_eq!(chord("shift-cmd-f").printed(), "⌘⇧F");
        assert_eq!(Chord::parse("cmd-"), None);
        assert_eq!(Chord::parse(""), None);
    }

    #[test]
    fn the_defaults_hold_no_conflict_and_every_id_is_listed_once() {
        let keys = Keymap::default();
        assert_eq!(keys.conflict(), None);
        let mut names: Vec<_> = ids().iter().map(|id| id.name()).collect();
        let all = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!((names.len(), all), (24, 24));
        for id in ids() {
            assert!(fits(id, &keys.chord(id)), "{id:?}");
        }
    }

    #[test]
    fn a_press_runs_what_its_place_says() {
        let keys = Keymap::default();
        assert_eq!(
            keys.action_for(&chord("cmd-enter"), context::TERMINAL),
            Some(Id::AskFromTerminal)
        );
        assert_eq!(
            keys.action_for(&chord("cmd-enter"), context::CONVERSATION),
            Some(Id::SendFresh)
        );
        assert_eq!(keys.action_for(&chord("shift-up"), context::TERMINAL), None);
        assert_eq!(keys.action_for(&chord("cmd-1"), context::WORK), None);
        assert_eq!(
            keys.action_for(&chord("delete"), context::FACTORY),
            Some(Id::DeleteBlock)
        );
    }

    #[test]
    fn a_taken_chord_is_refused_and_names_who_has_it() {
        let mut keys = Keymap::default();
        let refused = keys.rebind(Id::ClearTerminal, chord("cmd-p"));
        assert_eq!(
            refused.map_err(|why| why.said()),
            Err((
                "⌘P conflict:".into(),
                "Command palette and Clear terminal share a binding. Rebind one to save.".into()
            ))
        );
        assert_eq!(keys, Keymap::default());
        // A fixed key is taken too.
        assert!(keys.rebind(Id::ClearTerminal, chord("cmd-c")).is_err());
        // Places that never meet may share.
        assert_eq!(keys.rebind(Id::ClearTerminal, chord("cmd-y")), Ok(()));
    }

    #[test]
    fn a_key_that_types_is_refused() {
        let mut keys = Keymap::default();
        for text in ["a", "shift-a", "alt-a", "enter", "escape", "up", "space"] {
            assert_eq!(
                keys.rebind(Id::Palette, chord(text)),
                Err(Refusal::Typing(chord(text))),
                "{text}"
            );
        }
        assert_eq!(keys.rebind(Id::Palette, chord("f5")), Ok(()));
    }

    #[test]
    fn a_rebound_key_moves_and_the_old_one_is_free() {
        let mut keys = Keymap::default();
        assert_eq!(keys.rebind(Id::Palette, chord("cmd-shift-k")), Ok(()));
        assert_eq!(keys.action_for(&chord("cmd-p"), context::WORK), None);
        assert_eq!(
            keys.action_for(&chord("cmd-shift-k"), context::WORK),
            Some(Id::Palette)
        );
        assert_eq!(
            keys.overrides().get("palette").map(String::as_str),
            Some("cmd-shift-k")
        );
        // Rebinding to the default keeps nothing.
        assert_eq!(keys.rebind(Id::Palette, chord("cmd-p")), Ok(()));
        assert!(keys.overrides().is_empty());
    }

    #[test]
    fn a_reset_does_not_write_over_another_binding() {
        let mut keys = Keymap::default();
        assert_eq!(keys.rebind(Id::Palette, chord("cmd-shift-k")), Ok(()));
        assert_eq!(keys.rebind(Id::Settings, chord("cmd-p")), Ok(()));
        assert!(keys.reset(Id::Palette).is_err());
        assert_eq!(keys.chord(Id::Palette), chord("cmd-shift-k"));
        keys.reset_all();
        assert_eq!(keys, Keymap::default());
    }

    #[test]
    fn a_hand_edited_file_cannot_take_typing_and_shows_its_conflicts() {
        let keys = Keymap::new(BTreeMap::from([
            ("palette".into(), "a".into()),
            ("settings".into(), "cmd-f".into()),
            ("from-the-future".into(), "cmd-9".into()),
        ]));
        assert_eq!(keys.chord(Id::Palette), chord("cmd-p"));
        assert!(keys.conflict().is_some());
        // The person's own goes first.
        assert_eq!(
            keys.action_for(&chord("cmd-f"), context::WORK),
            Some(Id::Settings)
        );
        assert!(keys.overrides().contains_key("from-the-future"));
    }

    #[test]
    fn the_editing_chords_cannot_be_taken() {
        let mut keys = Keymap::default();
        for text in [
            "cmd-left",
            "cmd-right",
            "cmd-up",
            "cmd-down",
            "cmd-backspace",
            "cmd-shift-left",
            "ctrl-delete",
            "cmd-home",
        ] {
            assert_eq!(
                keys.rebind(Id::Palette, chord(text)),
                Err(Refusal::Typing(chord(text))),
                "{text}"
            );
        }
        // A file edited by hand cannot take them either.
        let saved = [("palette".to_string(), "cmd-left".to_string())];
        let keys = Keymap::new(saved.into_iter().collect());
        assert_eq!(keys.chord(Id::Palette), chord("cmd-p"));
    }

    #[test]
    fn the_factory_files_selection_keys_stay_with_it() {
        let mut keys = Keymap::default();
        for text in ["shift-up", "shift-down", "alt-up", "alt-shift-down"] {
            for id in [Id::Palette, Id::SaveLine, Id::ToggleYaml] {
                assert_eq!(
                    keys.rebind(id, chord(text)),
                    Err(Refusal::Typing(chord(text))),
                    "{text}"
                );
            }
        }
        // Where there is no editor they are free.
        assert_eq!(keys.rebind(Id::ClearTerminal, chord("alt-up")), Ok(()));
    }

    #[test]
    fn the_empty_line_keys_are_listed() {
        let groups = Keymap::default().groups("empty line");
        let rows: Vec<_> = groups.iter().flat_map(|group| &group.rows).collect();
        assert!(matches!(
            rows.as_slice(),
            [Row {
                what: What::Fixed { caps },
                ..
            }] if caps == &["/", "?"]
        ));
    }

    #[test]
    fn the_search_finds_actions_and_keys() {
        let keys = Keymap::default();
        let found = |query: &str| -> Vec<&'static str> {
            keys.groups(query)
                .iter()
                .flat_map(|group| group.rows.iter().map(|row| row.name))
                .collect()
        };
        assert_eq!(found("shift up"), ["Thinking level up"]);
        assert_eq!(found("cmd+k"), ["Clear terminal"]);
        assert_eq!(found("⌘K"), ["Clear terminal"]);
        assert!(found("PALETTE").contains(&"Command palette"));
        assert!(found("zzz").is_empty());
        assert_eq!(keys.groups("").len(), SECTIONS.len());
    }
}
