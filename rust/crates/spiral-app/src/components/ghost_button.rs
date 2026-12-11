//! spiral-app::components::ghost_button — the quiet, borderless button
//! (issue #48): no fill, `gold300` text, control.heightMd tall; hover adds
//! the plain gold wash (alpha.goldWash), pressed deepens it to the selection
//! wash (alpha.goldSelection); disabled surface2 with muted text, and since
//! a ghost shows nothing else its fill is simply the muted text on surface2.

use super::{paint_button, ButtonTint, Force};
use egui::Ui;

/// The issue's exact component: the ghost button with `label`.
#[must_use = "the response is how the screen knows the button was used"]
pub fn ghost_button(ui: &mut Ui, label: &str) -> egui::Response {
    paint_button(ui, label, ButtonTint::Ghost, Force::None)
}
