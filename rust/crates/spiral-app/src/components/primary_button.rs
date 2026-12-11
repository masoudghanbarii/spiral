//! spiral-app::components::primary_button — the gold call-to-action
//! (issue #48): `gold400` fill, `onGold` text, 44px (control.heightLg),
//! radius md; hover `gold300`, pressed `gold500`; disabled surface2 with
//! muted text. A plain paint: data in ([`egui::Ui`] + label), [`egui::Response`]
//! out, no business logic (ADR-0001 D15).

use super::{paint_button, ButtonTint, Force};
use egui::Ui;

/// The issue's exact component: the primary gold button with `label`.
#[must_use = "the response is how the screen knows the button was used"]
pub fn primary_button(ui: &mut Ui, label: &str) -> egui::Response {
    paint_button(ui, label, ButtonTint::Primary, Force::None)
}
