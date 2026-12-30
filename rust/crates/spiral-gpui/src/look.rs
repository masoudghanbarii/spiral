//! How the app looks, as the person chose it: the zoom, compact blocks, the
//! block dividers, the jump button and the caret's blink. Kept in
//! `settings.json` under the Spiral home, beside its other keys.
//!
//! The values are read while a frame is painted, so they are kept per thread:
//! the app paints on one thread, and each test paints on its own.

use std::cell::Cell;
use std::path::Path;

use spiral_core::serde_json::{Map, Value};
use spiral_store::settings_file;

/// The sizes zoom steps through, in percent.
pub const ZOOMS: [u16; 6] = [80, 90, 100, 110, 125, 150];

const ZOOM: &str = "zoom_percent";
const COMPACT: &str = "compact_mode";
const DIVIDERS: &str = "show_block_dividers";
const JUMP: &str = "show_jump_to_bottom_button";
const BLINK: &str = "blinking_cursor";

/// What the person chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    pub zoom: u16,
    pub compact: bool,
    pub dividers: bool,
    pub jump: bool,
    pub blink: bool,
}

impl Look {
    /// As the frames draw it.
    pub const DEFAULT: Look = Look {
        zoom: 100,
        compact: false,
        dividers: true,
        jump: true,
        blink: true,
    };

    /// The next size up; the largest stays.
    pub fn closer(self) -> u16 {
        let next = ZOOMS.iter().find(|size| **size > self.zoom);
        next.copied().unwrap_or(self.zoom)
    }

    /// The next size down; the smallest stays.
    pub fn farther(self) -> u16 {
        let next = ZOOMS.iter().rev().find(|size| **size < self.zoom);
        next.copied().unwrap_or(self.zoom)
    }

    /// A key that is missing, or holds what it cannot, reads as the default.
    fn of(fields: &Map<String, Value>) -> Look {
        let is = |key, default| fields.get(key).and_then(Value::as_bool).unwrap_or(default);
        let zoom = fields
            .get(ZOOM)
            .and_then(Value::as_u64)
            .and_then(|size| u16::try_from(size).ok())
            .filter(|size| ZOOMS.contains(size));
        let default = Look::DEFAULT;
        Look {
            zoom: zoom.unwrap_or(default.zoom),
            compact: is(COMPACT, default.compact),
            dividers: is(DIVIDERS, default.dividers),
            jump: is(JUMP, default.jump),
            blink: is(BLINK, default.blink),
        }
    }

    /// Write what differs from `before`; the file's other keys stay.
    fn write(&self, before: &Look, fields: &mut Map<String, Value>) {
        if self.zoom != before.zoom {
            fields.insert(ZOOM.into(), self.zoom.into());
        }
        let switches = [
            (COMPACT, self.compact, before.compact),
            (DIVIDERS, self.dividers, before.dividers),
            (JUMP, self.jump, before.jump),
            (BLINK, self.blink, before.blink),
        ];
        for (key, now, was) in switches {
            if now != was {
                fields.insert(key.into(), now.into());
            }
        }
    }
}

thread_local! {
    static CURRENT: Cell<Look> = const { Cell::new(Look::DEFAULT) };
}

/// What is in force.
pub fn current() -> Look {
    CURRENT.with(Cell::get)
}

/// How much larger than drawn the app paints.
pub fn scale() -> f32 {
    f32::from(current().zoom) / 100.0
}

/// A length of the design, as large as the zoom paints it. What the window
/// system measures is in [`gpui::px`] already, and is not passed here.
pub fn px(length: f32) -> gpui::Pixels {
    gpui::px(length * scale())
}

/// Take the choices as they are on disk. A file that does not read leaves
/// the defaults, and says why.
pub fn load(home: &Path) -> Option<String> {
    match settings_file::read(home) {
        Ok(fields) => {
            let fields = fields.unwrap_or_default();
            crate::prefs::take(&fields);
            let look = Look::of(&fields);
            CURRENT.with(|current| current.set(look));
            None
        }
        Err(error) => {
            crate::prefs::take(&Map::new());
            CURRENT.with(|current| current.set(Look::DEFAULT));
            Some(format!("settings.json: {error}"))
        }
    }
}

/// Make a choice and save it. Nothing changes unless the file takes it.
pub fn change(home: &Path, change: impl FnOnce(&mut Look)) -> Result<(), String> {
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

    fn home(name: &str) -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!("spiral-look-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        home
    }

    #[test]
    fn a_choice_is_kept_over_a_restart_beside_the_other_keys() {
        let home = home("kept");
        assert!(std::fs::create_dir_all(&home).is_ok());
        let file = home.join("settings.json");
        assert!(std::fs::write(&file, r#"{"shell": "/bin/zsh"}"#).is_ok());
        assert_eq!(load(&home), None);
        assert_eq!(current(), Look::DEFAULT);
        let chosen = Look {
            zoom: 125,
            compact: true,
            dividers: false,
            jump: false,
            blink: false,
        };
        assert_eq!(change(&home, |look| *look = chosen), Ok(()));
        CURRENT.with(|current| current.set(Look::DEFAULT));
        assert_eq!(load(&home), None);
        assert_eq!(current(), chosen);
        assert_eq!(px(100.0), gpui::px(125.0));
        let written = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(written.contains("/bin/zsh"), "{written}");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_file_that_does_not_read_is_left_and_nothing_changes() {
        let home = home("broken");
        assert!(std::fs::create_dir_all(&home).is_ok());
        let file = home.join("settings.json");
        assert!(std::fs::write(&file, "{").is_ok());
        assert!(load(&home).is_some());
        assert!(change(&home, |look| look.compact = true).is_err());
        assert!(!current().compact);
        assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), Some("{"));
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn zoom_stops_at_both_ends_and_a_bad_value_is_the_default() {
        let mut look = Look::DEFAULT;
        for _ in 0..10 {
            look.zoom = look.closer();
        }
        assert_eq!(look.zoom, 150);
        for _ in 0..10 {
            look.zoom = look.farther();
        }
        assert_eq!(look.zoom, 80);
        let mut fields = Map::new();
        fields.insert(ZOOM.into(), 37.into());
        fields.insert(BLINK.into(), "yes".into());
        assert_eq!(Look::of(&fields), Look::DEFAULT);
    }
}
