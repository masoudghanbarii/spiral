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
/// Indicator ownership mechanism (issue #133): ensures exactly one
/// component renders the loading indicator for each async state.
pub mod indicator_ownership;
/// The single-instance lock (issue #362): prevents port collisions on the
/// loopback dashboard when multiple copies launch.
pub mod instance_lock;
/// IPC sender validation (issue #362): token-based validation for the egui-to-backend
/// bridge, ensuring every handler validates the sender before executing privileged ops.
pub mod ipc_validator;
/// The app's keybinding table (issue #1707): the declarative registry
/// of every shortcut, the scope stack the state implies, and the
/// resolution from one egui key press to the messages it produces.
pub mod keybindings;
/// The six first-run onboarding screens (issue #50): paint only — a
/// `Vec<Msg>` out, never a state change here.
pub mod onboarding;
pub mod theme;
pub mod ui;

// The worker is public so the headless tests can route the paint's
// effects through the same glue the window uses.
mod shell;

// The UI-free modules both shells share live in `spiral-desktop`.
pub use spiral_desktop::{discover, settings, worker};

/// The app's own window id, in the pane registry's spelling (issue
/// #1516): the owner the app's opens record and its clicks forward.
/// Exported for the tests that assert against the registry.
pub fn shell_main_window() -> &'static str {
    shell::MAIN_WINDOW
}

/// Open the Spiral window. The binary calls exactly this; the headless
/// tests render [`ui::paint`] through `egui_kittest` instead, needing no
/// GPU and no window.
pub fn run() -> eframe::Result {
    // Single-instance lock (issue #362): prevent port collisions.
    let home = spiral_store::trace::spiral_home();
    match instance_lock::acquire(&home) {
        instance_lock::LockResult::Acquired(_) => {
            // We hold the lock. Run the app.
            let result = shell::run();
            // Release on exit.
            instance_lock::release(&home);
            result
        }
        instance_lock::LockResult::Held(_, pid) => {
            // Another instance is running. Exit with a message.
            eprintln!("Spiral is already running (PID {pid}). Exiting.");
            std::process::exit(0);
        }
        instance_lock::LockResult::Error(e) => {
            // Could not acquire lock. Log and continue (best effort).
            eprintln!("Warning: could not acquire instance lock: {e}");
            shell::run()
        }
    }
}
