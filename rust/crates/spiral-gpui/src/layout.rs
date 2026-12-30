//! The one place a window's width decides the layout (issue #4673): which
//! side panels stand beside the primary content, and how wide each is.
//!
//! Everything here is a pure function of the width. What the person chose
//! (the Projects sidebar shown or hidden) is kept by the window, and nothing
//! here changes it: a panel the width takes away comes back with the width.

/// Below this width the Projects sidebar no longer stands beside the content.
pub const COMPACT_BELOW: f32 = 1200.0;
/// Below this width no side panel stands beside the content.
pub const NARROW_BELOW: f32 = 900.0;
/// The least width the primary content is left with.
pub const PRIMARY_MIN: f32 = 560.0;
/// The smallest size the main window can be given.
pub const MIN_WINDOW_WIDTH: f32 = 640.0;
pub const MIN_WINDOW_HEIGHT: f32 = 480.0;
/// The width the Kite frames are drawn at.
pub const FRAME_WIDTH: f32 = 1440.0;
/// The width the Settings frame is drawn at.
const SETTINGS_FRAME_WIDTH: f32 = 1000.0;
/// What an open overlay leaves of the window beside it.
const OVERLAY_GUTTER: f32 = 48.0;

/// How much room the window has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Every panel stands beside the content.
    Full,
    /// The Projects sidebar opens on demand.
    Compact,
    /// Every side panel opens on demand.
    Narrow,
}

/// The mode of a window `width` wide.
pub fn mode(width: f32) -> Mode {
    if width < NARROW_BELOW {
        Mode::Narrow
    } else if width < COMPACT_BELOW {
        Mode::Compact
    } else {
        Mode::Full
    }
}

/// A panel at a side of the primary content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    /// The Projects sidebar.
    Projects,
    /// The selected work item's Inspector.
    Inspector,
    /// The factory canvas's blocks.
    Blocks,
    /// The factory file's validation and steps.
    Facts,
    /// A session's uncommitted changes.
    Changes,
    /// The Settings window's list of pages, which always stands.
    SettingsNav,
}

impl Panel {
    /// The least width it can be read at, the width its frame draws, and the
    /// window that frame draws it in.
    fn sizes(self) -> (f32, f32, f32) {
        match self {
            Panel::Projects => (220.0, 260.0, FRAME_WIDTH),
            Panel::Inspector => (280.0, 340.0, FRAME_WIDTH),
            Panel::Blocks => (200.0, 224.0, FRAME_WIDTH),
            Panel::Facts => (260.0, 308.0, FRAME_WIDTH),
            Panel::Changes => (320.0, 420.0, FRAME_WIDTH),
            Panel::SettingsNav => (190.0, 230.0, SETTINGS_FRAME_WIDTH),
        }
    }

    /// Whether it stands beside the content in this mode. When it does not,
    /// it opens over the content on demand.
    pub fn docks(self, mode: Mode) -> bool {
        match self {
            Panel::Projects => mode == Mode::Full,
            Panel::Inspector | Panel::Blocks | Panel::Facts | Panel::Changes => {
                mode != Mode::Narrow
            }
            Panel::SettingsNav => true,
        }
    }

    /// Its width in a window `window` wide: the frame's share of the window,
    /// no wider than the frame draws it and no narrower than it reads.
    pub fn width(self, window: f32) -> f32 {
        let (least, drawn, frame) = self.sizes();
        (window * drawn / frame)
            .round()
            .clamp(least, drawn)
            .min((window - OVERLAY_GUTTER).max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The panels that stand together on each screen of the main window.
    const SCREENS: [&[Panel]; 5] = [
        &[Panel::Projects, Panel::Changes],
        &[Panel::Projects, Panel::Inspector],
        &[Panel::Projects, Panel::Blocks],
        &[Panel::Projects, Panel::Facts],
        &[Panel::Projects],
    ];

    #[test]
    fn the_mode_turns_at_each_breakpoint() {
        assert_eq!(mode(NARROW_BELOW - 1.0), Mode::Narrow);
        assert_eq!(mode(NARROW_BELOW), Mode::Compact);
        assert_eq!(mode(NARROW_BELOW + 1.0), Mode::Compact);
        assert_eq!(mode(COMPACT_BELOW - 1.0), Mode::Compact);
        assert_eq!(mode(COMPACT_BELOW), Mode::Full);
        assert_eq!(mode(COMPACT_BELOW + 1.0), Mode::Full);
    }

    #[test]
    fn panels_collapse_at_their_breakpoint() {
        let docked = |width| {
            [
                Panel::Projects,
                Panel::Inspector,
                Panel::Blocks,
                Panel::Facts,
            ]
            .map(|panel| panel.docks(mode(width)))
        };
        assert_eq!(docked(COMPACT_BELOW), [true, true, true, true]);
        assert_eq!(docked(COMPACT_BELOW - 1.0), [false, true, true, true]);
        assert_eq!(docked(NARROW_BELOW), [false, true, true, true]);
        assert_eq!(docked(NARROW_BELOW - 1.0), [false, false, false, false]);
    }

    #[test]
    fn the_primary_content_keeps_its_least_width_at_every_width() {
        let mut width = MIN_WINDOW_WIDTH;
        while width <= 3840.0 {
            for panels in SCREENS {
                let beside: f32 = panels
                    .iter()
                    .filter(|panel| panel.docks(mode(width)))
                    .map(|panel| panel.width(width))
                    .sum();
                assert!(
                    width - beside >= PRIMARY_MIN,
                    "{panels:?} at {width} leave {}",
                    width - beside
                );
            }
            width += 1.0;
        }
    }

    #[test]
    fn a_panels_width_comes_from_the_windows() {
        assert_eq!(Panel::Projects.width(FRAME_WIDTH), 260.0);
        assert_eq!(Panel::Inspector.width(FRAME_WIDTH), 340.0);
        assert_eq!(Panel::Blocks.width(FRAME_WIDTH), 224.0);
        assert_eq!(Panel::Facts.width(FRAME_WIDTH), 308.0);
        assert_eq!(Panel::SettingsNav.width(1000.0), 230.0);
        assert_eq!(Panel::Inspector.width(1300.0), 307.0);
        assert_eq!(Panel::Inspector.width(900.0), 280.0);
        assert_eq!(Panel::Inspector.width(3000.0), 340.0);
        // An overlay never covers a window whole.
        assert_eq!(Panel::Inspector.width(300.0), 252.0);
    }
}
