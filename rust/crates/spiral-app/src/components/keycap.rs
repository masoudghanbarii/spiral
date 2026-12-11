//! spiral-app::components::keycap — the keyboard-key box (issue #48): the
//! key's text in the monospace face at 11px (the caption size) inside a
//! surface3 box one body line tall, radius sm, with the 3px bottom skirt
//! the key sits on. Not interactive: a keycap shows, it does not take
//! input. Named in the accessibility tree with the label role, so "⌘K"
//! is reachable as text.

use crate::theme::tokens as t;
use egui::{
    accesskit::Role, pos2, vec2, Align2, CornerRadius, FontId, Rect, Sense, Ui, WidgetInfo,
};

/// The issue's exact component: the keycap for `key` (e.g. `"⌘K"`).
pub fn keycap(ui: &mut Ui, key: &str) -> egui::Response {
    // Mono 11px: the caption size over the monospace family (issue #48).
    let font = FontId::new(t::TYPE_CAPTION_SIZE, egui::FontFamily::Monospace);
    let galley = ui
        .painter()
        .layout_no_wrap(key.to_owned(), font.clone(), t::TEXT_SOFT);
    let size = vec2(
        galley.size().x + 2.0 * t::SPACE_2,
        // One body line tall — the box hugs the key.
        t::TYPE_BODY_LINE,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, key.to_owned()));

    let painter = ui.painter();
    let radius = t::RADIUS_SM as u8;
    painter.rect_filled(rect, CornerRadius::same(radius), t::SURFACE_3);
    // The 3px bottom skirt ("3px bottom border"): bottom corners kept
    // round, top corners square.
    let skirt = Rect::from_min_max(
        pos2(rect.left(), rect.bottom() - 3.0),
        pos2(rect.right(), rect.bottom()),
    );
    painter.rect_filled(
        skirt,
        CornerRadius {
            nw: 0,
            ne: 0,
            sw: radius,
            se: radius,
        },
        t::BORDER_STRONG,
    );
    // The key rides just above the skirt, so it reads centered in the
    // box that remains.
    let centered = pos2(rect.center().x, rect.center().y - 1.5);
    painter.text(centered, Align2::CENTER_CENTER, key, font, t::TEXT_SOFT);
    response
}
