//! spiral-app::components::checkbox — the square check (issue #48):
//! checked is a gold box with an `onGold` tick (drawn as two line
//! segments, so the tick never depends on a font's glyphs), unchecked is
//! surface2 with a border stroke, radius sm, the label to the right at
//! one space step. One surface: box and label announce the checkbox role
//! with the label and the checkedness; Space on a focused box flips it.
//!
//! The caller owns the state (`&mut bool`).

use crate::theme::{self, tokens as t};
use egui::{
    accesskit::Role, pos2, vec2, Align2, CornerRadius, Rect, Sense, Shape, Stroke, StrokeKind,
    TextStyle, Ui, WidgetInfo,
};

/// The issue's exact component: the checkbox for `checked`, labelled
/// `label`. The flip happens inside — the response is the caller's
/// layout handle, not the action.
pub fn checkbox(ui: &mut Ui, checked: &mut bool, label: &str) -> egui::Response {
    let enabled = ui.is_enabled();
    let font = TextStyle::Button.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), t::TEXT);
    // The box: 18px — a size no token carries; hugging a 12px label.
    let (box_side, box_gap) = (18.0, t::SPACE_2);
    let size = vec2(
        box_side + box_gap + galley.size().x,
        box_side.max(galley.size().y),
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response
        .widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, *checked, label.to_owned()));
    if enabled && response.clicked() {
        *checked = !*checked;
    }

    let box_rect = Rect::from_min_size(rect.left_top(), vec2(box_side, box_side));
    let hovered = response.hovered();
    let (fill, stroke) = if !enabled {
        // Disabled: surface2, no gold, muted label below — the kit rule.
        (t::SURFACE_2, None)
    } else if *checked {
        // Checked: gold (hover gold300, the primary ramp), no border.
        (if hovered { t::GOLD_300 } else { t::GOLD_400 }, None)
    } else {
        // Unchecked: surface with a border; hover steps the border up.
        (
            t::SURFACE_2,
            Some(Stroke::new(
                1.0,
                if hovered { t::BORDER_STRONG } else { t::BORDER },
            )),
        )
    };
    let painter = ui.painter();
    let radius = CornerRadius::same(t::RADIUS_SM as u8);
    painter.rect_filled(box_rect, radius, fill);
    if let Some(stroke) = stroke {
        painter.rect_stroke(box_rect, radius, stroke, StrokeKind::Inside);
    }
    if *checked {
        // The tick: a short polyline in onGold, centered in the box.
        let s = box_side;
        let left = pos2(box_rect.left() + s * 0.25, box_rect.top() + s * 0.5);
        let corner = pos2(box_rect.left() + s * 0.42, box_rect.bottom() - s * 0.28);
        let right = pos2(box_rect.right() - s * 0.2, box_rect.top() + s * 0.32);
        painter.add(Shape::line(
            vec![left, corner, right],
            Stroke::new(2.0, t::ON_GOLD),
        ));
    }
    painter.text(
        pos2(box_rect.right() + box_gap, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        t::TEXT,
    );
    // Keyboard focus is visible on the box itself (issue #48).
    if response.has_focus() {
        let _ring = theme::gold_glow(painter, box_rect);
    }
    response
}
