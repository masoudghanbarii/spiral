//! spiral-app::components::status_chip - the state pill (issue #48): one
//! [`ItemState`], the state's color at 14% alpha as the fill, the same
//! color as the text, the state's house glyph and word, 12px (the label
//! style), 28px (control.heightSm) tall, rounded to a pill (half its
//! height - no token for a pill). Not interactive: a chip reports, it
//! does not take input. Announced with the alert role so screen readers
//! treat a state change as news.

use crate::theme::{state_color, tokens as t};
use egui::{accesskit::Role, vec2, Align2, CornerRadius, Sense, TextStyle, Ui, WidgetInfo};
use spiral_core::state::ItemState;

/// The issue's exact component: the chip for `state`, glyph and word.
pub fn status_chip(ui: &mut Ui, state: ItemState) -> egui::Response {
    let color = state_color(state);
    let word = state_word(state);
    let glyph = spiral_core::app::glyph(state);
    let font = TextStyle::Button.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(format!("{glyph} {word}"), font.clone(), color);
    let height = t::CONTROL_HEIGHT_SM;
    let width = galley.size().x + 2.0 * t::SPACE_3;
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Alert, true, word.to_owned()));

    let painter = ui.painter();
    // The pill: 14% state color over whatever the chip sits on (the
    // issue's fill), rounded at half its height.
    let radius = CornerRadius::same((height / 2.0) as u8);
    painter.rect_filled(rect, radius, super::tinted(color, 0.14));
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        format!("{glyph} {word}"),
        font,
        color,
    );
    response
}

/// The word DESIGN.md's state table uses (the same words
/// `theme::state_color`'s test table pins), matching [`ItemState`]'s
/// [`std::fmt::Debug`] names.
fn state_word(state: ItemState) -> &'static str {
    match state {
        ItemState::Seen => "Seen",
        ItemState::Queued => "Queued",
        ItemState::Planning => "Planning",
        ItemState::Building => "Building",
        ItemState::Verifying => "Verifying",
        ItemState::ReviewPending => "ReviewPending",
        ItemState::AwaitingApproval => "AwaitingApproval",
        ItemState::Merged => "Merged",
        ItemState::Released => "Released",
        ItemState::Live => "Live",
        ItemState::Closed => "Closed",
        ItemState::Answered => "Answered",
        ItemState::Failed => "Failed",
        ItemState::Parked => "Parked",
        ItemState::RolledBack => "RolledBack",
        ItemState::Cancelled => "Cancelled",
        // The non-failure stops (issue #217), and the mid-step
        // checkpoint's pause (issue #160).
        ItemState::Interrupted => "Interrupted",
        ItemState::Partial => "Partial",
        ItemState::AwaitingInput => "AwaitingInput",
        // The operator's archive (issue #189).
        ItemState::Archived => "Archived",
        // The operator's run control (issue #4678).
        ItemState::Stopped => "Stopped",
        ItemState::Resuming => "Resuming",
        ItemState::Continued => "Continued",
        // An operational stop (issue #5188).
        ItemState::Blocked => "Blocked",
    }
}
