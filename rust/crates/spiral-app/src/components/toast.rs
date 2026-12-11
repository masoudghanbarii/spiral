//! spiral-app::components::toast — the floating toast (issue #48): the
//! caller decides visibility (`open`); every frame while it is open, the
//! toast paints docked at the window's bottom-right (rightBottom), on
//! its own top layer, surface2 with the floating elevation
//! ([`tokens::FLOATING_SHADOW`]), radius lg, one body-text message and a
//! ghost "Dismiss" button that closes it (`*open = false`).
//!
//! No timer here: a toast that dismisses itself would need a clock, and
//! the kit has none (ADR-0001 D15) — the host flips `open` for itself.
//! The message is an [`egui::Label`], so screen readers (and the kittest
//! tests) find the toast by its text.

use crate::theme::tokens as t;
use egui::{vec2, Align2, Area, Frame, Id, Order, Ui};

/// The issue's exact component: the toast showing `message`, open while
/// `open` says so. Call every frame; a closed toast paints nothing.
pub fn toast(ui: &Ui, message: &str, open: &mut bool) {
    if !*open {
        return;
    }
    let id = Id::unique(("components::toast", message));
    Area::new(id)
        .order(Order::Foreground)
        .anchor(Align2::RIGHT_BOTTOM, vec2(-t::SPACE_5, -t::SPACE_5))
        .show(ui.ctx(), |toast_ui| {
            Frame::default()
                .fill(t::SURFACE_2)
                .corner_radius(t::RADIUS_LG as u8)
                .shadow(t::FLOATING_SHADOW)
                .inner_margin(t::SPACE_4 as i8)
                .show(toast_ui, |toast_ui| {
                    toast_ui.label(message);
                    if super::ghost_button(toast_ui, "Dismiss").clicked() {
                        *open = false;
                    }
                });
        });
}
