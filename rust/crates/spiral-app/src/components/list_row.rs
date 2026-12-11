//! spiral-app::components::list_row — the selectable list row (issue #48):
//! the caller's content on one full-width row, gold at 14% behind the
//! selected row (`alpha.goldSelection`), surface2 behind a hovered row,
//! radius sm. The row is one focusable, clickable surface with the list
//! item role, visible keyboard focus ([`theme::gold_glow`]) — so a row
//! works by pointer, by Space and by Enter.
//!
//! The row's own click surface is created *after* the content paints, so
//! in egui it wins the pointer where they overlap: the content of a row
//! must not contain its own interactive widgets. Rows hold text and
//! chips, not buttons.

use crate::theme::{self, tokens as t};
use egui::{accesskit::Role, vec2, Color32, CornerRadius, Sense, Ui, WidgetInfo};

/// The issue's exact component: one row around `add_contents`, `selected`
/// or not.
#[must_use = "the response is how the screen knows the row was picked"]
pub fn list_row<R>(
    ui: &mut Ui,
    selected: bool,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::Response {
    // Paint behind the content (the Frame trick): reserve a shape slot
    // now, fill it once the row's rect is known — the background sits
    // behind everything the row's content paints.
    let placeholder = ui.painter().add(egui::Shape::Noop);
    // The row's id, taken before the content consumes auto ids: stable
    // as long as the same list paints in the same order, which
    // selection (a wash, not a re-layout) keeps true.
    let id = ui.next_auto_id();
    // At least one control-height row; taller content grows it.
    let inner = ui.allocate_ui(vec2(ui.available_width(), t::CONTROL_HEIGHT_SM), |row| {
        add_contents(row)
    });
    let rect = inner.response.rect;
    // The row is one surface: interact over the whole rect, after the
    // content, so the row owns the pointer.
    let response = ui.interact(rect, id, Sense::click());
    response.widget_info(|| WidgetInfo::new(Role::ListItem));

    let fill = if selected {
        // The gold selection wash (alpha.goldSelection, 14%) — the
        // issue's gold 14% behind the selected row.
        t::SELECTION_GOLD
    } else if response.hovered() {
        t::SURFACE_2
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().set(
        placeholder,
        egui::Shape::Rect(egui::epaint::RectShape::filled(
            rect,
            CornerRadius::same(t::RADIUS_SM as u8),
            fill,
        )),
    );
    // Keyboard focus is visible on the row itself (issue #48).
    if response.has_focus() {
        // The ring must not be dropped quietly: the index goes unused,
        // the paint does not (same binding the shell does).
        let _ring = theme::gold_glow(ui.painter(), rect);
    }
    response
}
