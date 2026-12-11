//! spiral-app::components::danger_button — the destructive button
//! (issue #48): error at 14% alpha fill, error text, the 40%-alpha error
//! border, control.heightMd tall; hover and pressed step the fill up along
//! the same wash ramp the gold buttons use (20% and 25%), for a uniform
//! kit; disabled surface2 with muted text.

use super::{paint_button, ButtonTint, Force};
use egui::Ui;

/// The issue's exact component: the danger button with `label`.
#[must_use = "the response is how the screen knows the button was used"]
pub fn danger_button(ui: &mut Ui, label: &str) -> egui::Response {
    paint_button(ui, label, ButtonTint::Danger, Force::None)
}
