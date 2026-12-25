//! spiral-app::components::dialog — the modal dialog (issue #48): a
//! centered modal over a backdrop, surface1 at the floating elevation,
//! radius xl (the issue's dialog corner), the title in the display face
//! at the title size, a body label, and the two closing buttons — a gold
//! "Confirm" and a ghost "Cancel". The caller decides visibility
//! (`open`); every frame while it is open, the modal paints (egui's
//! [`egui::Modal`], which blocks input to the rest of the UI), and each
//! closing button sets `*open = false`.
//!
//! Accessibility: the modal announces itself with `Role::Dialog` and the
//! title as its accessible name (issue #1563), so a screen reader reads
//! "dialog, [title]" when it opens.

use crate::theme::tokens as t;
use egui::{accesskit::Role, FontId, Frame, Id, Sense, Ui, WidgetInfo};

/// The issue's exact component: the modal titled `title` with `body`,
/// open while `open` says so. Call every frame; a closed dialog paints
/// nothing.
pub fn dialog(ui: &Ui, title: &str, body: &str, open: &mut bool) {
    if !*open {
        return;
    }
    let id = Id::unique(("components::dialog", title));
    egui::Modal::new(id)
        .frame(
            Frame::default()
                .fill(t::SURFACE_1)
                .corner_radius(t::RADIUS_XL as u8)
                .shadow(t::FLOATING_SHADOW)
                .inner_margin(t::SPACE_5 as i8),
        )
        .show(ui.ctx(), |dialog_ui| {
            // Announce the dialog's role and name to assistive tech.
            let (_rect, response) =
                dialog_ui.allocate_at_least(egui::vec2(0.0, 0.0), Sense::hover());
            response.widget_info(|| WidgetInfo::labeled(Role::Dialog, true, title.to_owned()));

            // The title in the display face, at the title size
            // (issue #48: "the dialog title in the display family").
            dialog_ui.label(egui::RichText::new(title).font(FontId::new(
                t::TYPE_TITLE_SIZE,
                egui::FontFamily::Name(t::FONT_DISPLAY_FAMILY.into()),
            )));
            dialog_ui.label(body);
            dialog_ui.add_space(t::SPACE_4);
            dialog_ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center),
                |dialog_ui| {
                    if super::primary_button(dialog_ui, "Confirm").clicked() {
                        *open = false;
                    }
                    if super::ghost_button(dialog_ui, "Cancel").clicked() {
                        *open = false;
                    }
                },
            );
        });
}
