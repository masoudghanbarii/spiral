//! spiral-app::components::segmented — the segmented control (issue #48):
//! a surface1 track, a surface3 pill behind the selected segment, the
//! selected segment's label in `gold300` (the others in `textSoft`, so
//! the picked word reads first), one 28px (control.heightSm) row, track
//! radius md. Each segment is a tab: focusable with the keyboard, named
//! and told its selectedness to assistive tech.
//!
//! Returns the index of the segment clicked this frame, `None` when
//! nothing was clicked — the caller owns the selection, so the returned
//! index feeds back as `selected`.

use crate::theme::{self, tokens as t};
use egui::{
    accesskit::Role, pos2, vec2, Align2, Color32, CornerRadius, Rect, Sense, TextStyle, Ui,
    WidgetInfo,
};

/// The issue's exact component: `options` laid out on one track, the
/// pill behind `selected`.
#[must_use = "the picked segment is the point of the control"]
pub fn segmented(ui: &mut Ui, options: &[&str], selected: usize) -> Option<usize> {
    let enabled = ui.is_enabled();
    let font = TextStyle::Button.resolve(ui.style());
    // Measure every segment up front: the track must fit behind them.
    let widths: Vec<f32> = options
        .iter()
        .map(|option| {
            // A dummy colour: the galley's width is all we need.
            ui.painter()
                .layout_no_wrap((*option).to_owned(), font.clone(), Color32::WHITE)
                .size()
                .x
                + 2.0 * t::SPACE_3
        })
        .collect();
    // The inset from the track edge: one space unit, so the pill sits
    // visibly inside the track.
    let inset = t::SPACE_1;
    let height = t::CONTROL_HEIGHT_SM;
    let (track, _track_hover) = ui.allocate_exact_size(
        vec2(inset * 2.0 + widths.iter().sum::<f32>(), height),
        Sense::hover(),
    );
    ui.painter()
        .rect_filled(track, CornerRadius::same(t::RADIUS_MD as u8), t::SURFACE_1);

    // The selected pill, painted before the segments so it sits behind
    // their text; its rect is known from the measured widths. An
    // out-of-range `selected` paints no pill (the labels stay, so the
    // caller's mistake is visible, not fatal).
    let pill_left = track.left() + inset + widths.iter().take(selected).sum::<f32>();
    if let Some(pill_width) = widths.get(selected) {
        let pill = Rect::from_min_size(
            pos2(pill_left, track.top() + inset),
            vec2(*pill_width, height - 2.0 * inset),
        );
        ui.painter()
            .rect_filled(pill, CornerRadius::same((height / 2.0) as u8), t::SURFACE_3);
    }

    // The segments sit at fixed positions inside the already-laid-out
    // track, so each one simply claims its rect here.
    let mut x = track.left() + inset;
    let mut picked: Option<usize> = None;
    for (index, (option, width)) in options.iter().zip(widths).enumerate() {
        let segment = Rect::from_min_size(
            pos2(x, track.top() + inset),
            vec2(width, height - 2.0 * inset),
        );
        let response = ui.allocate_rect(segment, Sense::click());
        response.widget_info(|| {
            WidgetInfo::selected(Role::Tab, enabled, index == selected, (*option).to_owned())
        });
        let text_color = if index == selected {
            t::GOLD_300
        } else {
            t::TEXT_SOFT
        };
        ui.painter().text(
            segment.center(),
            Align2::CENTER_CENTER,
            *option,
            font.clone(),
            text_color,
        );
        if response.has_focus() {
            let _ring = theme::gold_glow(ui.painter(), segment);
        }
        if response.clicked() {
            picked = Some(index);
        }
        x += width;
    }
    picked
}
