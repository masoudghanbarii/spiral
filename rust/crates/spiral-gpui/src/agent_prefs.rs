//! What the person chose on the Spiral Agent tab (#4959, S3): the hints of
//! the prompt bar, the tips and the changelog card of a new conversation, and
//! what a prompt sent during a reply does. Kept in `settings.json` under the
//! Spiral home, beside its other keys.
//!
//! The values are read while a frame is painted, so they are kept per thread,
//! as [`crate::look`] keeps its own.

use std::cell::Cell;
use std::path::Path;

use spiral_core::serde_json::{Map, Value};
use spiral_store::settings_file;

const HINTS: &str = "show_input_hint_text";
const TIPS: &str = "show_agent_tips";
const CHANGELOG: &str = "show_agent_changelog";
const INTERRUPT: &str = "interrupt_reply_on_send";

/// What the person chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefs {
    /// The hints and the placeholder of the prompt bar.
    pub hints: bool,
    /// The keys a new conversation tells about.
    pub tips: bool,
    /// The "Latest updates" card of a new conversation.
    pub changelog: bool,
    /// A prompt sent during a reply stops it; else it waits in the field.
    pub interrupt: bool,
}

impl Prefs {
    pub const DEFAULT: Prefs = Prefs {
        hints: true,
        tips: true,
        changelog: true,
        interrupt: false,
    };

    /// A key that is missing, or holds what it cannot, reads as the default.
    fn of(fields: &Map<String, Value>) -> Prefs {
        let is = |key, default| fields.get(key).and_then(Value::as_bool).unwrap_or(default);
        let default = Prefs::DEFAULT;
        Prefs {
            hints: is(HINTS, default.hints),
            tips: is(TIPS, default.tips),
            changelog: is(CHANGELOG, default.changelog),
            interrupt: is(INTERRUPT, default.interrupt),
        }
    }

    /// Write what differs from `before`; the file's other keys stay.
    fn write(&self, before: &Prefs, fields: &mut Map<String, Value>) {
        let switches = [
            (HINTS, self.hints, before.hints),
            (TIPS, self.tips, before.tips),
            (CHANGELOG, self.changelog, before.changelog),
            (INTERRUPT, self.interrupt, before.interrupt),
        ];
        for (key, now, was) in switches {
            if now != was {
                fields.insert(key.into(), now.into());
            }
        }
    }
}

thread_local! {
    static CURRENT: Cell<Prefs> = const { Cell::new(Prefs::DEFAULT) };
}

/// What is in force.
pub fn current() -> Prefs {
    CURRENT.with(Cell::get)
}

/// Take the choices as they are on disk. A file that does not read leaves
/// the defaults, and says why.
pub fn load(home: &Path) -> Option<String> {
    let (prefs, why) = match settings_file::read(home) {
        Ok(fields) => (
            fields.map_or(Prefs::DEFAULT, |fields| Prefs::of(&fields)),
            None,
        ),
        Err(error) => (Prefs::DEFAULT, Some(format!("settings.json: {error}"))),
    };
    CURRENT.with(|current| current.set(prefs));
    why
}

/// Make a choice and save it. Nothing changes unless the file takes it.
pub fn change(home: &Path, change: impl FnOnce(&mut Prefs)) -> Result<(), String> {
    let before = current();
    let mut next = before;
    change(&mut next);
    if next == before {
        return Ok(());
    }
    settings_file::update(home, |fields| next.write(&before, fields))
        .map_err(|error| format!("settings.json: {error}"))?;
    CURRENT.with(|current| current.set(next));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_is_kept_over_a_restart_beside_the_other_keys() {
        let home = std::env::temp_dir().join(format!("spiral-agent-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert!(std::fs::create_dir_all(&home).is_ok());
        let file = home.join("settings.json");
        assert!(std::fs::write(&file, r#"{"shell": "/bin/zsh"}"#).is_ok());
        assert_eq!(load(&home), None);
        assert_eq!(current(), Prefs::DEFAULT);
        assert!(change(&home, |prefs| {
            prefs.hints = false;
            prefs.interrupt = true;
        })
        .is_ok());
        CURRENT.with(|current| current.set(Prefs::DEFAULT));
        assert_eq!(load(&home), None);
        let chosen = Prefs {
            hints: false,
            interrupt: true,
            ..Prefs::DEFAULT
        };
        assert_eq!(current(), chosen);
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(text.contains("\"shell\"") && !text.contains(TIPS), "{text}");
        assert!(std::fs::write(&file, "{").is_ok());
        assert!(change(&home, |prefs| prefs.tips = false).is_err());
        assert_eq!(current(), chosen);
        assert!(load(&home).is_some());
        assert_eq!(current(), Prefs::DEFAULT);
        let _ = std::fs::remove_dir_all(home);
    }
}
