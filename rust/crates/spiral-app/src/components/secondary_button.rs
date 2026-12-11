//! spiral-app::components::secondary_button — the plain bordered button
//! (issue #48): surface3 fill, a 1px border stroke, body-height
//! (control.heightMd); hover keeps the fill and steps the border up to
//! gold600 (DESIGN.md's raised state), pressed steps the fill down one
//! surface; disabled surface2 with muted text, like the whole kit.

use super::{paint_button, ButtonTint, Force};
use egui::Ui;

/// The issue's exact component: the secondary button with `label`.
#[must_use = "the response is how the screen knows the button was used"]
pub fn secondary_button(ui: &mut Ui, label: &str) -> egui::Response {
    paint_button(ui, label, ButtonTint::Secondary, Force::None)
}
