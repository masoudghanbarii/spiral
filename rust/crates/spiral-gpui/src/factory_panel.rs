//! How wide the person made the canvas's YAML panel (#4959 W55), kept in
//! Spiral's home so a restart shows it the same.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

const FILE: &str = "gpui-factory-panel";
/// The frame draws the panel this wide.
pub const DRAWN: f32 = 560.0;
/// The narrowest its head still reads at.
pub const MIN: f32 = 300.0;
/// How far a key widens or narrows it.
pub const STEP: f32 = 40.0;
/// The panel's distance from the canvas's right side.
pub const RIGHT: f32 = 31.0;
/// What stays free to its left, for the zoom control.
const LEFT: f32 = 160.0;

/// A width that fits on a canvas `canvas` wide.
pub fn fit(width: f32, canvas: f32) -> f32 {
    width.clamp(MIN, (canvas - RIGHT - LEFT).max(MIN)).round()
}

/// The kept width; the frame's without one.
pub fn read(home: &Path) -> io::Result<f32> {
    match fs::read_to_string(home.join(FILE)) {
        Ok(text) => Ok(text
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|width| width.is_finite())
            .map_or(DRAWN, |width| width.max(MIN))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(DRAWN),
        Err(error) => Err(error),
    }
}

pub fn write(home: &Path, width: f32) -> io::Result<()> {
    fs::create_dir_all(home)?;
    fs::write(home.join(FILE), format!("{width}\n"))
}

const IMPROVE: &str = "gpui-factory-improve";

/// Whether the canvas shows the Improve layer; without a file, it does not.
pub fn improving(home: &Path) -> io::Result<bool> {
    match fs::read_to_string(home.join(IMPROVE)) {
        Ok(text) => Ok(text.trim() == "on"),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn keep_improving(home: &Path, on: bool) -> io::Result<()> {
    fs::create_dir_all(home)?;
    fs::write(home.join(IMPROVE), if on { "on\n" } else { "off\n" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_width_is_kept_and_read_back_within_bounds() -> io::Result<()> {
        let home = std::env::temp_dir().join(format!("spiral-panel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        assert_eq!(read(&home)?, DRAWN);
        write(&home, 720.0)?;
        assert_eq!(read(&home)?, 720.0);
        fs::write(home.join(FILE), "nonsense")?;
        assert_eq!(read(&home)?, DRAWN);
        assert_eq!(fit(2000.0, 1000.0), 809.0);
        assert_eq!(fit(10.0, 1000.0), MIN);
        assert!(!improving(&home)?);
        keep_improving(&home, true)?;
        assert!(improving(&home)?);
        fs::remove_dir_all(&home)
    }
}
