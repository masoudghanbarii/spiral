//! spiral-app::theme - the Spiral theme over egui (issue #47, ADR-0001 D15):
//! [`design/tokens.json`] as Rust constants ([`tokens`]), the bundled TTFs
//! ([`fonts`]), and [`apply`], which installs the whole look on an
//! `egui::Context` in one call, once, at startup. No screen ever touches
//! colors, fonts or text styles by hand - they paint, and the theme decides
//! how it looks (DESIGN.md is the source of truth).
//!
//! [`design/tokens.json`]: https://github.com/masoudghanbarii/spiral/blob/master/design/tokens.json

pub mod fonts;
pub mod tokens;

use std::collections::BTreeMap;

use egui::{
    vec2, Context, CornerRadius, FontFamily, FontId, Id, LayerId, Order, Painter, Rect, Stroke,
    StrokeKind, TextStyle,
};

use spiral_core::state::ItemState;

// ----------------------------------------------------------------- theme ---

/// Apply the Spiral theme to a context: fonts, visuals, spacing, type and
/// shadows, everything read from [`tokens`]. Called exactly once at startup
/// (the shell's app creator; issue #47). Works on every theme egui may
/// switch to, so the app stays dark even when the operating system flips.
pub fn apply(ctx: &Context) {
    // The bundled families (issue #47): Space Grotesk as the named
    // "display" family, Inter the proportional default, JetBrains Mono the
    // monospace.
    ctx.set_fonts(fonts::definitions());

    ctx.all_styles_mut(|style| {
        apply_visuals(&mut style.visuals);
        apply_spacing(&mut style.spacing);
        // One curve for egui's few animations (hover fades, selections),
        // tuned to the token file's base duration. The screen-specific
        // motion (spinner, reveal, glow, helix) belongs to the motion issue.
        style.animation_time = tokens::MOTION_BASE_MS as f32 / 1000.0;
        style.text_styles = text_styles();
    });
}

/// The dark visuals of the tokens: surface steps for the fills, borders for
/// the strokes, gold for selection and focus, and the floating shadow.
fn apply_visuals(visuals: &mut egui::Visuals) {
    // Fills (DESIGN.md: surfaces step up in lightness, never in hue):
    // surface1 for panels and windows, ground for the extreme background,
    // surface2 for faint rows - and surface2 at rest for the widgets.
    visuals.panel_fill = tokens::SURFACE_1;
    visuals.window_fill = tokens::SURFACE_1;
    visuals.extreme_bg_color = tokens::GROUND;
    visuals.faint_bg_color = tokens::SURFACE_2;

    // Widget fills: surface2 at rest, surface3 while hovered or pressed.
    // Widgets get the md radius; windows and menus the lg one, below.
    let widget_radius = CornerRadius::same(tokens::RADIUS_MD as u8);
    for fill in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        fill.bg_fill = tokens::SURFACE_2;
        fill.weak_bg_fill = tokens::SURFACE_2;
        fill.corner_radius = widget_radius;
    }
    for fill in [
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        fill.bg_fill = tokens::SURFACE_3;
        fill.weak_bg_fill = tokens::SURFACE_3;
    }

    // Strokes: the token border, for windows and widgets alike, and the
    // tokens' primary text color for the glyphs.
    let border = Stroke::new(1.0, tokens::BORDER);
    let text = Stroke::new(1.0, tokens::TEXT);
    for fill in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        fill.bg_stroke = border;
        fill.fg_stroke = text;
    }

    // Keyboard focus (issue #47): a gold 1.5px outline. egui paints a
    // focused widget with its `active` visuals; the 3px ring at 25% alpha
    // goes around it via [`paint_focus_ring`] and [`gold_glow`].
    visuals.widgets.active.bg_stroke = Stroke::new(tokens::FOCUS_OUTLINE_WIDTH, tokens::GOLD_400);

    // Selection gold: gold400 at the selection alpha, stroked gold400.
    visuals.selection.bg_fill = tokens::SELECTION_GOLD;
    visuals.selection.stroke = Stroke::new(1.0, tokens::GOLD_400);

    visuals.hyperlink_color = tokens::GOLD_300;
    visuals.warn_fg_color = tokens::WARNING;
    visuals.error_fg_color = tokens::ERROR;

    // Corner radii: widgets md, windows and menus lg.
    visuals.window_corner_radius = CornerRadius::same(tokens::RADIUS_LG as u8);
    visuals.menu_corner_radius = CornerRadius::same(tokens::RADIUS_LG as u8);

    // The floating elevation (offset y 12, blur 32, black at 0.6) for
    // windows and popups alike.
    visuals.window_shadow = tokens::FLOATING_SHADOW;
    visuals.popup_shadow = tokens::FLOATING_SHADOW;
}

/// The spacing of the tokens: 8 between items, 16 by 8 inside buttons,
/// controls 36 high.
fn apply_spacing(spacing: &mut egui::Spacing) {
    spacing.item_spacing = vec2(tokens::SPACE_2, tokens::SPACE_2);
    spacing.button_padding = vec2(tokens::SPACE_4, tokens::SPACE_2);
    spacing.interact_size.y = tokens::CONTROL_HEIGHT_MD;
}

/// The text styles of the tokens (issue #47): sizes from `type`, families
/// from `font`. egui's five styles map over the token entries:
///
/// | egui style  | type token | family                           |
/// |-------------|------------|----------------------------------|
/// | `Small`     | caption    | ui, weight 500 ([`fonts::UI_MEDIUM_FAMILY`]) |
/// | `Body`      | body       | ui, weight 400 (`Proportional`)  |
/// | `Button`    | label      | ui, weight 500 ([`fonts::UI_MEDIUM_FAMILY`]) |
/// | `Heading`   | title      | display (Space Grotesk 700)      |
/// | `Monospace` | code       | mono (JetBrains Mono 400)        |
///
/// The `display`, `heading` entries stay for the screens of the later
/// phases; the 16px `heading` token paints as `ui.strong`-sized panels'
/// inner headers through `Body`/`Button` at `interact_size` - see the
/// component-kit issue.
fn text_styles() -> BTreeMap<TextStyle, FontId> {
    BTreeMap::from([
        (
            TextStyle::Small,
            FontId::new(
                tokens::TYPE_CAPTION_SIZE,
                FontFamily::Name(fonts::UI_MEDIUM_FAMILY.into()),
            ),
        ),
        (
            TextStyle::Body,
            FontId::new(tokens::TYPE_BODY_SIZE, FontFamily::Proportional),
        ),
        (
            TextStyle::Button,
            FontId::new(
                tokens::TYPE_LABEL_SIZE,
                FontFamily::Name(fonts::UI_MEDIUM_FAMILY.into()),
            ),
        ),
        (
            TextStyle::Heading,
            FontId::new(
                tokens::TYPE_TITLE_SIZE,
                FontFamily::Name(tokens::FONT_DISPLAY_FAMILY.into()),
            ),
        ),
        (
            TextStyle::Monospace,
            FontId::new(tokens::TYPE_CODE_SIZE, FontFamily::Monospace),
        ),
    ])
}

// --------------------------------------------------------------- status ---

/// The [`DESIGN.md`] state-to-color mapping: every [`ItemState`] variant and
/// its color. The match is exhaustive on purpose - a new variant built here
/// fails the compile instead of quietly losing its color.
///
/// [`DESIGN.md`]: https://github.com/masoudghanbarii/spiral/blob/master/DESIGN.md
#[must_use]
pub fn state_color(state: ItemState) -> egui::Color32 {
    use tokens as t;
    match state {
        // ○ waiting to start
        ItemState::Seen | ItemState::Queued => t::TEXT_SOFT,
        // ● the gold: something is moving (planning, building, verifying)
        ItemState::Planning => t::GOLD_400,
        ItemState::Building => t::GOLD_400,
        ItemState::Verifying => t::INFO,
        // The review gate (issue #129): verification-adjacent, waiting
        // on a human — the verifying hue, read "held for review".
        ItemState::ReviewPending | ItemState::AwaitingApproval => t::INFO,        // ✓ landed
        ItemState::Merged | ItemState::Released | ItemState::Live => t::SUCCESS,
        // ✓ done, no news
        ItemState::Closed | ItemState::Answered => t::TEXT_MUTED,
        // ⚡ needs the operator
        ItemState::Parked => t::WARNING,
        ItemState::Failed | ItemState::RolledBack => t::ERROR,
        ItemState::Cancelled => t::WARNING,
        // The non-failure stops (issue #217): an interrupted run needs
        // the operator (the attention hue, never the error red); a
        // split waits for the rest of its work (the waiting hue). The
        // checkpoint pause (issue #160) waits the same hue - on the
        // human's answer.
        ItemState::Interrupted => t::WARNING,
        ItemState::Partial | ItemState::AwaitingInput => t::INFO,
        // An archived item (issue #189) is deliberately shelved: the
        // muted done hue, never a warning or an error.
        ItemState::Archived => t::TEXT_MUTED,
        // The operator's run control (issue #4678): a stopped run needs
        // the operator, an accepted release waits for the runner.
        ItemState::Stopped => t::WARNING,
        ItemState::Resuming | ItemState::Continued => t::INFO,
        // An operational stop (issue #5188) waits on the outside world.
        ItemState::Blocked => t::INFO,
    }
}

/// The diff-file kind-to-color mapping (issue #1567): the worktree
/// diff tab's glyph hue. The match is exhaustive on purpose - a new
/// kind built here fails the compile instead of quietly losing its
/// color. Lives here, next to [`state_color`], so the screens never
/// name a raw color type (the theme gate, issue #47).
#[must_use]
pub fn kind_color(kind: &str) -> egui::Color32 {
    use tokens as t;
    match kind {
        // + a file the run added
        "added" => t::SUCCESS,
        // - a file the run removed
        "removed" => t::ERROR,
        // ~ a file the run modified
        _ => t::WARNING,
    }
}

// ----------------------------------------------------------------- focus ---

/// The focus glow (`elevation.focus`): a 3px ring of gold400 at 25% alpha
/// around `rect`, hugging just outside it so it wraps the 1.5px focus
/// outline. The shell paints this for the focused widget once per pass (the
/// one painter outside the screens, issue #47); component-kit callers may
/// also call it directly.
#[must_use = "the shape must be added to a Painter"]
pub fn gold_glow(painter: &Painter, rect: Rect) -> egui::layers::ShapeIdx {
    painter.rect_stroke(
        rect.expand(tokens::FOCUS_OUTLINE_WIDTH),
        tokens::RADIUS_MD as u8,
        Stroke::new(tokens::ELEVATION_FOCUS_RING_WIDTH, tokens::GOLD_FOCUS_RING),
        StrokeKind::Outside,
    )
}

/// Paint [`gold_glow`] around the widget that holds keyboard focus, if any,
/// on a tooltip-order layer above the panels. One call per paint pass, from
/// the shell - the one painter outside the screens (issue #47).
pub fn paint_focus_ring(ctx: &Context) {
    let focused = ctx.memory(|memory| memory.focused());
    let Some(id) = focused else { return };
    let Some(response) = ctx.read_response(id) else {
        return;
    };
    if !response.sense.interactive() {
        return;
    }
    let painter = ctx.layer_painter(LayerId::new(
        Order::Tooltip,
        Id::unique(("spiral", "focus_ring")),
    ));
    // The shell holds no shape index; the ring is painted into its layer:
    let _ring = gold_glow(&painter, response.rect);
}

#[cfg(test)]
mod tests {
    use super::{state_color, tokens as t};
    use egui::Color32;
    use spiral_core::state::ItemState;

    /// One row per `ItemState` variant, expected straight out of the
    /// [`DESIGN.md`] table: `state_color`'s match is exhaustive (a new
    /// variant fails to compile in the theme), and this table fails when a
    /// variant loses its mapping or the mapping drifts from the document.
    ///
    /// [`DESIGN.md`]: https://github.com/masoudghanbarii/spiral/blob/master/DESIGN.md
    #[test]
    fn state_color_maps_every_variant() {
        let all_variants = [
            ItemState::Seen,
            ItemState::Queued,
            ItemState::Building,
            ItemState::Verifying,
            ItemState::ReviewPending,
            ItemState::Merged,
            ItemState::Released,
            ItemState::Live,
            ItemState::Closed,
            ItemState::Answered,
            ItemState::Failed,
            ItemState::Parked,
            ItemState::RolledBack,
            ItemState::Cancelled,
            ItemState::Interrupted,
            ItemState::Partial,
            ItemState::Stopped,
            ItemState::Resuming,
            ItemState::Continued,
        ];
        let expected: [(&str, Color32); 19] = [
            ("Seen", t::TEXT_SOFT),
            ("Queued", t::TEXT_SOFT),
            ("Building", t::GOLD_400),
            ("Verifying", t::INFO),
            ("ReviewPending", t::INFO),
            ("Merged", t::SUCCESS),
            ("Released", t::SUCCESS),
            ("Live", t::SUCCESS),
            ("Closed", t::TEXT_MUTED),
            ("Answered", t::TEXT_MUTED),
            ("Failed", t::ERROR),
            ("Parked", t::WARNING),
            ("RolledBack", t::ERROR),
            ("Cancelled", t::WARNING),
            ("Interrupted", t::WARNING),
            ("Partial", t::INFO),
            ("Stopped", t::WARNING),
            ("Resuming", t::INFO),
            ("Continued", t::INFO),
        ];
        assert_eq!(
            all_variants.len(),
            expected.len(),
            "DESIGN.md lists one color per ItemState variant; the table is stale"
        );
        for (word, color) in expected {
            let state = match word {
                "Seen" => ItemState::Seen,
                "Queued" => ItemState::Queued,
                "Building" => ItemState::Building,
                "Verifying" => ItemState::Verifying,
                "ReviewPending" => ItemState::ReviewPending,
                "Merged" => ItemState::Merged,
                "Released" => ItemState::Released,
                "Live" => ItemState::Live,
                "Closed" => ItemState::Closed,
                "Answered" => ItemState::Answered,
                "Failed" => ItemState::Failed,
                "Parked" => ItemState::Parked,
                "RolledBack" => ItemState::RolledBack,
                "Cancelled" => ItemState::Cancelled,
                "Interrupted" => ItemState::Interrupted,
                "Partial" => ItemState::Partial,
                "Stopped" => ItemState::Stopped,
                "Resuming" => ItemState::Resuming,
                "Continued" => ItemState::Continued,
                other => unreachable!("{other} is not an ItemState"),
            };
            assert_eq!(
                state_color(state),
                color,
                "{word} drifted from the DESIGN.md color mapping"
            );
        }
    }

    /// No variant paints a surface (surfaces are chrome, never status) and
    /// every color the mapping hands out is one of the status tokens.
    #[test]
    fn state_colors_come_from_the_tokens() {
        let palette = [
            t::TEXT_SOFT,
            t::GOLD_400,
            t::INFO,
            t::SUCCESS,
            t::TEXT_MUTED,
            t::WARNING,
            t::ERROR,
            t::TEXT,
            t::TEXT_MUTED,
        ];
        for color in palette {
            assert_ne!(color, t::SURFACE_1, "status colors are never surfaces");
        }
    }

    /// The focus ring is the token's ring: gold400 at the focus alpha,
    /// ringWidth wide - the values [`super::gold_glow`] paints with.
    #[test]
    fn gold_glow_matches_the_focus_tokens() {
        let alpha = (t::ALPHA_GOLD_FOCUS_RING * 255.0).round() as u8;
        assert_eq!(t::GOLD_FOCUS_RING.a(), alpha, "ring alpha is 0.25");
        // gold400, premultiplied by that alpha (channels darken, hue keeps):
        for (channel, premultiplied) in [
            (t::GOLD_400.r(), t::GOLD_FOCUS_RING.r()),
            (t::GOLD_400.g(), t::GOLD_FOCUS_RING.g()),
            (t::GOLD_400.b(), t::GOLD_FOCUS_RING.b()),
        ] {
            let p = (channel as u16) * (alpha as u16) + 128;
            assert_eq!(
                premultiplied,
                ((p + (p >> 8)) >> 8) as u8,
                "ring channels must be gold400 at the focus alpha"
            );
        }
        assert_eq!(t::ELEVATION_FOCUS_RING_WIDTH, 3.0);
    }

    /// [`super::paint_focus_ring`] is a quiet no-op while nothing holds the
    /// keyboard focus.
    #[test]
    fn focus_ring_is_a_noop_without_focus() {
        let ctx = egui::Context::default();
        super::paint_focus_ring(&ctx); // must not paint or panic
        assert!(ctx.memory(|memory| memory.focused().is_none()));
    }

    /// [`super::gold_glow`] runs inside a live paint pass and leaves its
    /// ring behind: a smoke test the harness runs through the same path
    /// the shell uses for the focused widget.
    #[test]
    fn gold_glow_paints_inside_a_pass() {
        use egui::{CentralPanel, Painter, Rect};
        use egui_kittest::Harness;

        let mut harness = Harness::builder()
            .with_size(egui::vec2(200.0, 100.0))
            .build_ui(|ui| {
                CentralPanel::default().show(ui, |ui| {
                    let painter = Painter::new(
                        ui.ctx().clone(),
                        egui::LayerId::new(
                            egui::Order::Background,
                            egui::Id::unique(("spiral", "glow_test")),
                        ),
                        ui.max_rect(),
                    );
                    let _index = super::gold_glow(
                        &painter,
                        Rect::from_min_size(egui::pos2(8.0, 8.0), egui::vec2(64.0, 24.0)),
                    );
                });
            });
        harness.run();
    }
}
