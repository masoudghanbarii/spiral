//! spiral-app::components — the reusable component kit over the theme
//! (issue #48, design system D3, ADR-0001 D15).
//!
//! The components are dumb paint code: each takes plain data, paints exactly
//! one control, returns its [`egui::Response`] (or the action the user
//! picked, [`segmented`]), and knows nothing about Spiral's business logic.
//! Every colour, font, radius and height comes from [`crate::theme`]; the
//! issue's exact specifications are cited on each function. No clock, no
//! I/O, no spawning anywhere: animation time is read from
//! `ctx.input(|i| i.time)` and nothing else (ADR-0001 D15).
//!
//! Every interactive component names itself at paint time
//! ([`egui::Response::widget_info`]), so it is reachable by label from
//! screen readers and from the kittest-based tests, and it paints its own
//! focus glow ([`crate::theme::gold_glow`]) so keyboard focus is visible on
//! it, whatever the host screen paints. [`icon_button`] carries its
//! accessible label in its signature: an icon button without one does not
//! compile.
//!
//! [`loading`] is the motion set (issue #49, design system D4): the Spiral
//! mark itself as the loading imagery — spinner, reveal, glow, the
//! determinate bar and the helix loader, time from `ctx.input(|i| i.time)`
//! and static under reduced motion.
//!
//! [`--gallery`] opens [`gallery::run_gallery`], which shows every
//! component in every state and doubles as the canvas the component tests
//! paint.
//!
//! [`--gallery`]: https://github.com/masoudghanbarii/spiral

pub mod checkbox;
pub mod composer;
pub mod danger_button;
pub mod dialog;
pub mod gallery;
pub mod ghost_button;
pub mod icon_button;
pub mod keycap;
pub mod list_row;
pub mod loading;
pub mod primary_button;
pub mod progress_bar;
pub mod row_menu;
pub mod secondary_button;
pub mod segmented;
pub mod status_chip;
pub mod toast;
pub mod toggle;

pub use checkbox::checkbox;
pub use composer::{
    paint as composer, route_pointer as composer_route_pointer, Composer, ComposerMsg, Suggestion,
    Undo, ACCEPT_KEY as COMPOSER_ACCEPT_KEY,
};
pub use danger_button::danger_button;
pub use dialog::dialog;
pub use gallery::{gallery_ui, run_gallery, GalleryState};
pub use ghost_button::ghost_button;
pub use icon_button::icon_button;
pub use keycap::keycap;
pub use list_row::list_row;
pub use loading::{helix_loader, spiral_glow, spiral_progress_bar, spiral_reveal, spiral_spinner};
pub use primary_button::primary_button;
pub use progress_bar::progress_bar;
pub use row_menu::{row_menu_popup, row_menu_trigger, RowAction};
pub use secondary_button::secondary_button;
pub use segmented::segmented;
pub use status_chip::status_chip;
pub use toast::toast;
pub use toggle::toggle;

use crate::theme;
use crate::theme::tokens as t;
use egui::{
    accesskit::Role, vec2, Align2, Color32, CornerRadius, Response, Sense, Stroke, StrokeKind,
    TextStyle, Ui, WidgetInfo,
};

/// The four button tints the kit's buttons share: one paint routine
/// ([`paint_button`]), one colour table ([`button_colors`]) per tint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ButtonTint {
    /// The gold call-to-action.
    Primary,
    /// The plain surface button, bordered.
    Secondary,
    /// The quiet, borderless text button.
    Ghost,
    /// The destructive button.
    Danger,
}

/// A static preview state the gallery paints for hover and pressed row.
/// The real components derive these from egui's interaction state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Force {
    /// Derive everything from the response, like the real components.
    None,
    /// Paint the hover colours even without a pointer on the control.
    Hover,
    /// Paint the pressed colours even without a held pointer.
    Pressed,
}

/// Paint one button of [`ButtonTint`] with `label`, per the issue's specs:
/// the label centered, the tint's fill and text, radius md, and the shared
/// focus glow when the button holds keyboard focus.
pub(crate) fn paint_button(
    ui: &mut Ui,
    label: &str,
    tint: ButtonTint,
    force: Force,
) -> egui::Response {
    let enabled = ui.is_enabled();
    let font = TextStyle::Button.resolve(ui.style());
    // Measure with a dummy colour: the galley's width sizes the button.
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), t::TEXT);
    let height = match tint {
        // 44 — control.heightLg, the primary buttons' row (issue #48).
        ButtonTint::Primary => t::CONTROL_HEIGHT_LG,
        // 36 — control.heightMd, the default button height.
        ButtonTint::Secondary | ButtonTint::Ghost | ButtonTint::Danger => t::CONTROL_HEIGHT_MD,
    };
    let size = vec2(
        (galley.size().x + 2.0 * t::SPACE_5).max(t::CONTROL_MIN_TOUCH),
        height,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label.to_owned()));

    let (fill, text_color, stroke) = button_colors(tint, &response, force, enabled);
    let painter = ui.painter();
    let radius = CornerRadius::same(t::RADIUS_MD as u8);
    painter.rect_filled(rect, radius, fill);
    if let Some(stroke) = stroke {
        painter.rect_stroke(rect, radius, stroke, StrokeKind::Inside);
    }
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font,
        text_color,
    );
    // Keyboard focus is visible on the control itself (issue #48).
    if response.has_focus() {
        // The ring must not be dropped quietly: the index goes unused,
        // the paint does not (same binding the shell does).
        let _ring = theme::gold_glow(painter, rect);
    }
    response
}

/// One colour table for the four tints: disabled always reads surface2 with
/// muted text (the issue's primary rule, applied kit-wide), pressed and
/// hover follow the ramp each issue entry or DESIGN.md gives the tint.
fn button_colors(
    tint: ButtonTint,
    response: &Response,
    force: Force,
    enabled: bool,
) -> (Color32, Color32, Option<Stroke>) {
    if !enabled {
        // Disabled: surface2 fill, muted text, no border (issue #48).
        return (t::SURFACE_2, t::TEXT_MUTED, None);
    }
    let pressed = matches!(force, Force::Pressed) || response.is_pointer_button_down_on();
    let hovered = matches!(force, Force::Hover) || response.hovered();
    match tint {
        ButtonTint::Primary => {
            // gold400; hover gold300; pressed gold500 (the issue's ramp).
            if pressed {
                (t::GOLD_500, t::ON_GOLD, None)
            } else if hovered {
                (t::GOLD_300, t::ON_GOLD, None)
            } else {
                (t::GOLD_400, t::ON_GOLD, None)
            }
        }
        ButtonTint::Secondary => {
            if pressed {
                // Pressed: one surface step down, the reverse of the raised hover.
                (
                    t::SURFACE_2,
                    t::TEXT,
                    Some(Stroke::new(1.0, t::BORDER_STRONG)),
                )
            } else if hovered {
                // Hover (DESIGN.md, raised): the fill stays, the border steps
                // up to the quiet gold outline (gold600).
                (t::SURFACE_3, t::TEXT, Some(Stroke::new(1.0, t::GOLD_600)))
            } else {
                (t::SURFACE_3, t::TEXT, Some(Stroke::new(1.0, t::BORDER)))
            }
        }
        ButtonTint::Ghost => {
            if pressed {
                // Pressed: the gold selection wash (alpha.goldSelection).
                (t::SELECTION_GOLD, t::GOLD_300, None)
            } else if hovered {
                // Hover: the plain gold wash (alpha.goldWash).
                (tinted(t::GOLD_400, t::ALPHA_GOLD_WASH), t::GOLD_300, None)
            } else {
                (Color32::TRANSPARENT, t::GOLD_300, None)
            }
        }
        ButtonTint::Danger => {
            // The issue fixes the rest (14% fill, 40% border); hover and
            // pressed step the fill up in the same rhythm as the gold washes
            // (wash → selection above), which keeps the whole kit on one ramp.
            let border = Some(Stroke::new(1.0, tinted(t::ERROR, 0.40)));
            if pressed {
                (tinted(t::ERROR, 0.25), t::ERROR, border)
            } else if hovered {
                (tinted(t::ERROR, 0.20), t::ERROR, border)
            } else {
                (tinted(t::ERROR, 0.14), t::ERROR, border)
            }
        }
    }
}

/// `color` at `alpha` (0..1), the way every non-token tinted fill in this
/// kit is composed: the kit itself owns no RGB values (issue #48: all
/// colours come from the theme).
pub(crate) fn tinted(color: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (alpha * 255.0).round() as u8,
    )
}
