//! The bindings the app answers to now, one set for both windows (issue
//! #4692). The rules are [`spiral_core::shortcuts`]'s; here they are read,
//! saved and matched against a key press.

use std::path::Path;

use gpui::{App, BorrowAppContext as _, Global, Keystroke, SharedString};
use spiral_core::shortcuts::{Chord, Id, Keymap, Refusal};
use spiral_store::shortcuts as store;

/// The keys in force.
#[derive(Default)]
struct Keys {
    map: Keymap,
    /// Why the file did not read. It is not written over while it stands.
    broken: Option<String>,
}

impl Global for Keys {}

/// Why a change did not happen.
#[derive(Debug, PartialEq, Eq)]
pub enum Trouble {
    Refused(Refusal),
    /// The file did not read or write.
    File(String),
}

/// The keys in force; the defaults until [`load`] has run.
pub fn keymap(cx: &App) -> Keymap {
    cx.try_global::<Keys>()
        .map(|keys| keys.map.clone())
        .unwrap_or_default()
}

/// Take the bindings as they are on disk. A file that does not read leaves
/// the defaults, and says why.
pub fn load(home: &Path, cx: &mut App) -> Option<String> {
    let keys = match store::read(home) {
        Ok(saved) => Keys {
            map: Keymap::new(saved),
            broken: None,
        },
        Err(error) => Keys {
            map: Keymap::default(),
            broken: Some(error.to_string()),
        },
    };
    let broken = keys.broken.clone();
    cx.set_global(keys);
    broken
}

/// Change the bindings and save them. Nothing changes unless both work.
/// `over_broken` is for "Reset defaults", which may replace a file that does
/// not read.
pub fn change(
    home: &Path,
    over_broken: bool,
    cx: &mut App,
    change: impl FnOnce(&mut Keymap) -> Result<(), Refusal>,
) -> Result<(), Trouble> {
    cx.default_global::<Keys>();
    let done = cx.update_global(|keys: &mut Keys, _| {
        if let Some(why) = keys.broken.as_ref().filter(|_| !over_broken) {
            return Err(Trouble::File(why.clone()));
        }
        let mut next = keys.map.clone();
        change(&mut next).map_err(Trouble::Refused)?;
        store::write(home, next.overrides()).map_err(|error| Trouble::File(error.to_string()))?;
        keys.map = next;
        keys.broken = None;
        Ok(())
    });
    // The other window prints the keys too.
    cx.refresh_windows();
    done
}

/// The lines on the screens that print a key, as the keys are bound.
#[derive(Debug, Clone)]
pub struct Hints {
    pub palette: SharedString,
    pub details: SharedString,
    pub send_fresh: SharedString,
    pub stop: SharedString,
}

impl Hints {
    pub fn of(keys: &Keymap) -> Self {
        let print = |id| keys.chord(id).printed();
        Self {
            palette: format!("{} command palette", print(Id::Palette)).into(),
            details: format!("{} open conversation", print(Id::ConversationDetails)).into(),
            send_fresh: format!("{} start a new agent conversation", print(Id::SendFresh)).into(),
            stop: format!("Stop {}", print(Id::StopSession)).into(),
        }
    }
}

impl Default for Hints {
    fn default() -> Self {
        Self::of(&Keymap::default())
    }
}

/// A key press as the bindings spell it.
pub fn chord(keys: &Keystroke) -> Chord {
    Chord {
        cmd: keys.modifiers.platform,
        shift: keys.modifiers.shift,
        alt: keys.modifiers.alt,
        ctrl: keys.modifiers.control,
        key: keys.key.to_lowercase(),
    }
}
