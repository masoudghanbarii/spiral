//! How the app behaves, as the person chose it in the Appearance and Features
//! tabs. Kept in `settings.json` under the Spiral home, beside the keys of
//! [`crate::look`], whose `load` reads these too.
//!
//! Kept per thread like the look: the app paints on one thread, and each test
//! runs on its own. A choice nobody made is what the app did before there was
//! a choice.

use std::cell::Cell;
use std::path::Path;

use spiral_core::serde_json::{Map, Value};
use spiral_store::settings_file;

/// The version that ran last, to say once that there is a new one.
const SEEN: &str = "last_seen_version";

/// A thing that is on or off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Ligatures,
    Restore,
    StickyHeader,
    WarnQuit,
    QuitOnClose,
    Changelog,
    HelpBlock,
    DesktopNotices,
    AgentNotices,
    Underline,
    Highlight,
    MiddlePaste,
    SlashCommands,
    MessageLine,
    Bell,
}

/// A thing with a list of answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Mode,
    Shell,
    Folder,
}

/// The switches in the order of the enum: the key and what nobody chose.
const SWITCHES: [(&str, bool); 15] = [
    ("show_ligatures", true),
    ("restore_on_startup", true),
    ("sticky_command_header", true),
    ("warn_before_quitting", true),
    ("quit_when_windows_closed", true),
    ("changelog_toast", true),
    ("help_block", true),
    ("desktop_notifications", false),
    ("agent_notifications", true),
    ("command_error_underline", true),
    ("command_highlighting", true),
    ("middle_click_paste", true),
    ("terminal_slash_commands", true),
    ("terminal_message_line", true),
    ("audible_bell", false),
];

impl Choice {
    fn key(self) -> &'static str {
        match self {
            Choice::Mode => "default_session_mode",
            Choice::Shell => "default_shell",
            Choice::Folder => "working_directory",
        }
    }

    /// Each answer as the file keeps it and as the list says it; the first
    /// is what nobody chose.
    pub fn answers(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Choice::Mode => &[("agent", "Agent"), ("terminal", "Terminal")],
            Choice::Shell => &[
                ("default", "Default"),
                ("zsh", "zsh"),
                ("bash", "bash"),
                ("sh", "sh"),
            ],
            Choice::Folder => &[
                ("previous", "Previous session's directory"),
                ("project", "Project folder"),
                ("home", "Home folder"),
            ],
        }
    }
}

#[derive(Clone, Copy)]
struct Chosen {
    switches: [bool; SWITCHES.len()],
    choices: [usize; 3],
}

impl Chosen {
    fn default() -> Chosen {
        Chosen {
            switches: SWITCHES.map(|(_, default)| default),
            choices: [0; 3],
        }
    }
}

thread_local! {
    static CURRENT: Cell<Option<Chosen>> = const { Cell::new(None) };
}

fn current() -> Chosen {
    CURRENT.with(Cell::get).unwrap_or_else(Chosen::default)
}

/// Whether a switch is on.
pub fn on(switch: Switch) -> bool {
    current().switches[switch as usize]
}

/// The answer in force, as the file keeps it.
pub fn picked(choice: Choice) -> &'static str {
    let at = current().choices[choice as usize];
    choice.answers().get(at).map_or("", |answer| answer.0)
}

/// Take the choices out of the file's keys; a key that is missing, or holds
/// what it cannot, reads as the default.
pub(crate) fn take(fields: &Map<String, Value>) {
    let mut next = Chosen::default();
    for (at, (key, _)) in SWITCHES.iter().enumerate() {
        if let Some(value) = fields.get(*key).and_then(Value::as_bool) {
            next.switches[at] = value;
        }
    }
    for choice in [Choice::Mode, Choice::Shell, Choice::Folder] {
        let held = fields.get(choice.key()).and_then(Value::as_str);
        let answers = choice.answers();
        let at = answers.iter().position(|answer| Some(answer.0) == held);
        next.choices[choice as usize] = at.unwrap_or(0);
    }
    CURRENT.with(|current| current.set(Some(next)));
}

fn write(home: &Path, key: &str, value: Value) -> Result<(), String> {
    settings_file::update(home, |fields| {
        fields.insert(key.into(), value);
    })
    .map_err(|error| format!("settings.json: {error}"))
}

/// Turn a switch and save it. Nothing changes unless the file takes it.
pub fn set(home: &Path, switch: Switch, value: bool) -> Result<(), String> {
    write(home, SWITCHES[switch as usize].0, value.into())?;
    let mut next = current();
    next.switches[switch as usize] = value;
    CURRENT.with(|current| current.set(Some(next)));
    Ok(())
}

/// Take the answer at `at` and save it.
pub fn pick(home: &Path, choice: Choice, at: usize) -> Result<(), String> {
    let Some(answer) = choice.answers().get(at) else {
        return Ok(());
    };
    write(home, choice.key(), answer.0.into())?;
    let mut next = current();
    next.choices[choice as usize] = at;
    CURRENT.with(|current| current.set(Some(next)));
    Ok(())
}

/// What each key of the file means. JSON has no comments, so the file
/// carries these under its own key.
const HELP: [(&str, &str); 27] = [
    (
        "zoom_percent",
        "Size of everything: 80, 90, 100, 110, 125 or 150.",
    ),
    (
        "compact_mode",
        "true: less space around the Terminal's blocks.",
    ),
    ("show_block_dividers", "true: a rule between blocks."),
    (
        "show_jump_to_bottom_button",
        "true: a button to the end of a long block.",
    ),
    ("blinking_cursor", "true: the text caret blinks."),
    (
        "show_ligatures",
        "true: pairs like -> join into one sign in blocks.",
    ),
    (
        "restore_on_startup",
        "true: sessions and blocks come back at the start.",
    ),
    (
        "sticky_command_header",
        "true: the command stays on top while its output is read.",
    ),
    (
        "warn_before_quitting",
        "true: ask before quitting stops a run.",
    ),
    (
        "quit_when_windows_closed",
        "true: closing the last window quits.",
    ),
    (
        "changelog_toast",
        "true: say once that the app was updated.",
    ),
    ("help_block", "true: an empty Terminal says how to begin."),
    (
        "desktop_notifications",
        "true: tell macOS when work ends while Spiral is behind.",
    ),
    (
        "agent_notifications",
        "true: say when a reply ends in a session out of sight.",
    ),
    (
        "command_error_underline",
        "true: underline a command that cannot be found.",
    ),
    ("command_highlighting", "true: color the command line."),
    (
        "middle_click_paste",
        "true: a middle click on the command line pastes.",
    ),
    (
        "terminal_slash_commands",
        "true: / on an empty line opens the commands.",
    ),
    (
        "terminal_message_line",
        "true: a line of hints above the command line.",
    ),
    ("audible_bell", "true: sound when a command rings the bell."),
    (
        "show_input_hint_text",
        "true: hints and a placeholder in the prompt bar.",
    ),
    (
        "show_agent_tips",
        "true: a new conversation tells about its keys.",
    ),
    (
        "show_agent_changelog",
        "true: a new conversation shows the latest updates.",
    ),
    (
        "interrupt_reply_on_send",
        "true: a prompt sent during a reply stops it.",
    ),
    (
        "default_session_mode",
        "Where a window begins: agent or terminal.",
    ),
    (
        "default_shell",
        "The Terminal's shell: default, zsh, bash or sh.",
    ),
    (
        "working_directory",
        "After a restart: previous, project or home.",
    ),
];
const HELP_KEY: &str = "_help";

/// Write the explanations into the file, making it where there is none.
pub fn explain(home: &Path) -> Result<(), String> {
    let help = HELP
        .iter()
        .map(|(key, words)| (key.to_string(), Value::from(*words)));
    write(home, HELP_KEY, Value::Object(help.collect()))
}

/// Note that `version` runs. True when another one ran here before. A file
/// that does not read or write says no.
pub fn updated(home: &Path, version: &str) -> bool {
    let Ok(fields) = settings_file::read(home) else {
        return false;
    };
    let fields = fields.unwrap_or_default();
    let before = fields.get(SEEN).and_then(Value::as_str);
    if before == Some(version) {
        return false;
    }
    let newer = before.is_some();
    write(home, SEEN, version.into()).is_ok() && newer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(name: &str) -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!("spiral-prefs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        home
    }

    #[test]
    fn a_choice_is_kept_over_a_restart_and_a_bad_value_is_the_default() {
        let home = home("kept");
        assert_eq!(set(&home, Switch::Bell, true), Ok(()));
        assert_eq!(set(&home, Switch::WarnQuit, false), Ok(()));
        assert_eq!(pick(&home, Choice::Shell, 2), Ok(()));
        CURRENT.with(|current| current.set(None));
        assert!(!on(Switch::Bell));
        assert_eq!(crate::look::load(&home), None);
        assert!(on(Switch::Bell) && !on(Switch::WarnQuit) && on(Switch::Restore));
        assert_eq!(picked(Choice::Shell), "bash");
        assert_eq!(picked(Choice::Mode), "agent");
        let mut fields = Map::new();
        fields.insert("default_shell".into(), "fish".into());
        fields.insert("audible_bell".into(), "yes".into());
        take(&fields);
        assert!(!on(Switch::Bell));
        assert_eq!(picked(Choice::Shell), "default");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn the_opened_file_explains_every_key_and_keeps_the_rest() {
        let home = home("help");
        assert_eq!(set(&home, Switch::Bell, true), Ok(()));
        assert_eq!(explain(&home), Ok(()));
        let fields = settings_file::read(&home)
            .ok()
            .flatten()
            .unwrap_or_default();
        assert_eq!(fields.get("audible_bell"), Some(&Value::Bool(true)));
        let help = fields.get(HELP_KEY).and_then(Value::as_object);
        for key in SWITCHES.iter().map(|one| one.0) {
            assert!(help.is_some_and(|help| help.contains_key(key)), "{key}");
        }
        for choice in [Choice::Mode, Choice::Shell, Choice::Folder] {
            assert!(help.is_some_and(|help| help.contains_key(choice.key())));
        }
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_new_version_is_told_once_and_not_on_the_first_run() {
        let home = home("seen");
        assert!(!updated(&home, "1.0.0"));
        assert!(!updated(&home, "1.0.0"));
        assert!(updated(&home, "1.1.0"));
        assert!(!updated(&home, "1.1.0"));
        let _ = std::fs::remove_dir_all(home);
    }
}
