//! spiral-app::components::icon_button — the 36px square glyph-only
//! button (issue #48). Its accessible label lives in the signature: an
//! icon button without a name does not compile, so no icon-only control
//! can reach a screen reader unnamed. Styled like the ghost button (no
//! fill, `gold300` glyph; hover the plain gold wash, pressed the
//! selection wash; disabled surface2 with a muted glyph), radius md.

use crate::theme::{self, tokens as t};
use egui::{
    accesskit::Role, vec2, Align2, Color32, CornerRadius, Sense, TextStyle, Ui, WidgetInfo,
};

/// The issue's exact component: a 36px button showing `glyph`, announced
/// to assistive tech (and reachable by kittest) as `accessible_label`.
#[must_use = "the response is how the screen knows the icon was used"]
pub fn icon_button(ui: &mut Ui, glyph: &str, accessible_label: &str) -> egui::Response {
    let enabled = ui.is_enabled();
    // Body: glyphs read slightly larger than a 12px label next to 14px
    // text rows.
    let font = TextStyle::Body.resolve(ui.style());
    let (rect, response) = ui.allocate_exact_size(
        vec2(t::CONTROL_HEIGHT_MD, t::CONTROL_HEIGHT_MD),
        Sense::click(),
    );
    response
        .widget_info(|| WidgetInfo::labeled(Role::Button, enabled, accessible_label.to_owned()));

    let (fill, color) = if !enabled {
        // Disabled: surface2 fill, muted glyph — the kit-wide rule.
        (t::SURFACE_2, t::TEXT_MUTED)
    } else if response.is_pointer_button_down_on() {
        // Pressed: the gold selection wash.
        (t::SELECTION_GOLD, t::GOLD_300)
    } else if response.hovered() {
        // Hover: the plain gold wash (alpha.goldWash).
        (super::tinted(t::GOLD_400, t::ALPHA_GOLD_WASH), t::GOLD_300)
    } else {
        (Color32::TRANSPARENT, t::GOLD_300)
    };
    let painter = ui.painter();
    let radius = CornerRadius::same(t::RADIUS_MD as u8);
    painter.rect_filled(rect, radius, fill);
    painter.text(rect.center(), Align2::CENTER_CENTER, glyph, font, color);
    // Keyboard focus is visible on the control itself (issue #48).
    if response.has_focus() {
        // The ring must not be dropped quietly: the index goes unused,
        // the paint does not (same binding the shell does).
        let _ring = theme::gold_glow(painter, rect);
    }
    response
}
