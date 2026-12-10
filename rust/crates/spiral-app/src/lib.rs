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

pub mod ui;

mod shell;
mod worker;

/// Open the Spiral window. The binary calls exactly this; the headless
/// tests render [`ui::paint`] through `egui_kittest` instead, needing no
/// GPU and no window.
pub fn run() -> eframe::Result {
    shell::run()
}
