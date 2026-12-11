//! spiral-app::components::toggle — the 38×22 switch (issue #48): on is
//! gold with an `onGold` knob, off is surface2 with a muted knob, radius
//! a full pill, the label to the right at one space step. The switch is
//! one surface: pill and label are one focusable, clickable widget
//! announced with the switch role and its checkedness, so Space on a
//! focused switch flips it.
//!
//! The caller owns the state (`&mut bool`); the toggle flips it only on
//! a genuine click.

use crate::theme::{self, tokens as t};
use egui::{
    accesskit::Role, pos2, vec2, Align2, CornerRadius, Rect, Sense, TextStyle, Ui, WidgetInfo,
};

/// The issue's exact component: the switch for `checked`, labelled
/// `label`. The flip happens inside — the response is the caller's
/// layout handle, not the action.
pub fn toggle(ui: &mut Ui, checked: &mut bool, label: &str) -> egui::Response {
    let enabled = ui.is_enabled();
    let font = TextStyle::Button.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), t::TEXT);
    // The issue's 38×22 — a size no token carries.
    let (pill_width, pill_height): (f32, f32) = (38.0, 22.0);
    let size = vec2(
        pill_width + t::SPACE_2 + galley.size().x,
        pill_height.max(galley.size().y),
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response
        .widget_info(|| WidgetInfo::selected(Role::Switch, enabled, *checked, label.to_owned()));
    if enabled && response.clicked() {
        *checked = !*checked;
    }

    let pill = Rect::from_min_size(rect.left_top(), vec2(pill_width, pill_height));
    let (knob_color, track_color) = if !enabled {
        // Disabled: surface2 track, muted knob — the kit-wide rule.
        (t::TEXT_MUTED, t::SURFACE_2)
    } else if *checked {
        // On: gold (hover gold300, the primary ramp), onGold knob.
        (
            t::ON_GOLD,
            if response.hovered() {
                t::GOLD_300
            } else {
                t::GOLD_400
            },
        )
    } else {
        // Off: surface track, muted knob; hover lifts the track one step.
        (
            t::TEXT_MUTED,
            if response.hovered() {
                t::SURFACE_3
            } else {
                t::SURFACE_2
            },
        )
    };
    let painter = ui.painter();
    painter.rect_filled(
        pill,
        CornerRadius::same((pill_height / 2.0) as u8),
        track_color,
    );
    // The knob: a 16px circle inside 3px of padding, at the side the
    // switch points to.
    let knob = 8.0;
    let knob_x = if *checked {
        pill.right() - 3.0 - knob
    } else {
        pill.left() + 3.0
    };
    painter.circle_filled(pos2(knob_x + knob, pill.center().y), knob, knob_color);
    painter.text(
        pos2(pill.right() + t::SPACE_2, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        t::TEXT,
    );
    // Keyboard focus is visible on the switch itself (issue #48).
    if response.has_focus() {
        let _ring = theme::gold_glow(painter, pill);
    }
    response
}
