//! spiral-app — the Spiral desktop app (ADR-0001 A1, issue #24): a window
//! title "Spiral", dark theme, with a left **Fleet** sidebar, a central
//! **Work items** panel, a right **Inspector** when an item is selected,
//! and a top bar showing the stream health and the time of the last
//! ingest. All state and logic live in `spiral_core::app` (ADR-0001 D15);
//! this crate paints that state and forwards input as messages.
//!
//! The load effects from the core run on one [`shell`] background reader
//! thread, which reads the trace store through `spiral-store` and answers
//! with messages. It never writes anything (the app never writes to the
//! trace store, ADR-0001 D15): a store whose `traces/` directory does not
//! exist yet is simply read as an empty fleet, and the central panel
//! shows "No traces yet. Run `spiral ingest`."
//!
//! The look is the design system's ([`theme`], issue #47): the theme is
//! applied once, at startup, and no screen sets colors by hand.

/// The Dock icon eframe stamps while the app runs (issue #228): the
/// design-system app icon, so a dev run keeps the logo the bundle ships.
pub mod app_icon;

/// The design-system component kit (issue #48): every reusable control
/// over [`theme`], dumb paint code the screens lean on.
pub mod components;
/// What the onboarding flow's Shell and Project screens wait on (issue
/// #50): the shells from `/etc/shells` and `$SHELL`, the repos under the
/// home folder — the reader thread's work, all of it reading.
pub mod discover;
/// The six first-run onboarding screens (issue #50): paint only — a
/// `Vec<Msg>` out, never a state change here.
pub mod onboarding;
/// The app's own settings file (issue #50): `settings.json` under the
/// Spiral home, the one file onboarding ever writes.
pub mod settings;
pub mod theme;
pub mod ui;

// The worker is public so the headless tests can route the paint's
// effects through the same glue the window uses.
mod shell;
pub mod worker;

/// Open the Spiral window. The binary calls exactly this; the headless
/// tests render [`ui::paint`] through `egui_kittest` instead, needing no
/// GPU and no window.
pub fn run() -> eframe::Result {
    shell::run()
}
