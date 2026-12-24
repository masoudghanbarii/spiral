//! spiral-app::theme::tokens — the design tokens of [`design/tokens.json`] as
//! Rust constants (issue #47, ADR-0001 D15). Hand-written, but the `tests`
//! below compare every constant against the JSON file and fail on drift, so
//! the file stays the single source of truth (DESIGN.md).
//!
//! [`design/tokens.json`]: https://github.com/masoudghanbarii/spiral/blob/master/design/tokens.json

use egui::{Color32, Shadow};

// ---------------------------------------------------------------- colors ---

/// `ground`: app background, darkest surface.
pub const GROUND: Color32 = Color32::from_rgb(0x09, 0x09, 0x0B);
/// `surface1`: first surface step — panels, cards.
pub const SURFACE_1: Color32 = Color32::from_rgb(0x0F, 0x0F, 0x12);
/// `surface2`: second surface step — raised rows, popovers.
pub const SURFACE_2: Color32 = Color32::from_rgb(0x16, 0x16, 0x1A);
/// `surface3`: third surface step — overlays, dialogs.
pub const SURFACE_3: Color32 = Color32::from_rgb(0x1E, 0x1E, 0x24);
/// `border`: default hairline between surfaces.
pub const BORDER: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x31);
/// `borderStrong`: emphasised borders and separators.
pub const BORDER_STRONG: Color32 = Color32::from_rgb(0x34, 0x34, 0x3C);
/// `text`: primary text on any surface.
pub const TEXT: Color32 = Color32::from_rgb(0xF4, 0xF1, 0xEA);
/// `textSoft`: secondary text, waiting-state items.
pub const TEXT_SOFT: Color32 = Color32::from_rgb(0xA8, 0xA5, 0x9C);
/// `textMuted`: muted text, closed/answered items.
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x8A, 0x87, 0x7E);
/// `gold100`: subtle gold highlights on dark.
pub const GOLD_100: Color32 = Color32::from_rgb(0xFF, 0xE0, 0x8A);
/// `gold300`: hover states on gold accents.
pub const GOLD_300: Color32 = Color32::from_rgb(0xFF, 0xD3, 0x4D);
/// `gold400`: the gold — focus ring, Building, primary accents.
pub const GOLD_400: Color32 = Color32::from_rgb(0xFF, 0xC2, 0x1A);
/// `gold500`: gold fills, pressed gold buttons.
pub const GOLD_500: Color32 = Color32::from_rgb(0xF5, 0xA8, 0x00);
/// `gold600`: borders on gold, secondary gold accents.
pub const GOLD_600: Color32 = Color32::from_rgb(0xCC, 0x8A, 0x00);
/// `gold700`: quiet gold outlines, large fills.
pub const GOLD_700: Color32 = Color32::from_rgb(0x8F, 0x5F, 0x00);
/// `gold900`: washes and shadows behind gold.
pub const GOLD_900: Color32 = Color32::from_rgb(0x3A, 0x28, 0x00);
/// `onGold`: text on top of any gold fill.
pub const ON_GOLD: Color32 = Color32::from_rgb(0x1A, 0x12, 0x00);
/// `success`: positive, running-late states (with glyph).
pub const SUCCESS: Color32 = Color32::from_rgb(0x86, 0xA9, 0x8F);
/// `warning`: parked attention (with glyph).
pub const WARNING: Color32 = Color32::from_rgb(0xC9, 0x90, 0x4F);
/// `error`: failure and rollback (with glyph).
pub const ERROR: Color32 = Color32::from_rgb(0xC9, 0x6F, 0x63);
/// `info`: verifying state (with glyph).
pub const INFO: Color32 = Color32::from_rgb(0x8B, 0x95, 0xA7);

// ----------------------------------------------------------------- alpha ---

/// `alpha.goldSelection`: alpha of the selected-row and node gold tint.
pub const ALPHA_GOLD_SELECTION: f32 = 0.14;
/// `alpha.goldFocusRing`: alpha of the 3px focus ring.
pub const ALPHA_GOLD_FOCUS_RING: f32 = 0.25;
/// `alpha.goldWash`: alpha of hover and progress gold washes.
pub const ALPHA_GOLD_WASH: f32 = 0.08;

/// `gold400` at the selection alpha (0.14 × 255 rounds to 36), the fill of
/// `selection.bg_fill`.
pub const SELECTION_GOLD: Color32 = Color32::from_rgba_unmultiplied_const(0xFF, 0xC2, 0x1A, 36);
/// `gold400` at the focus-ring alpha (0.25 × 255 rounds to 64), the colour of
/// [`crate::theme::gold_glow`].
pub const GOLD_FOCUS_RING: Color32 = Color32::from_rgba_unmultiplied_const(0xFF, 0xC2, 0x1A, 64);

// ----------------------------------------------------------------- fonts ---

/// `font.display`: the named text family for display and title text.
pub const FONT_DISPLAY_FAMILY: &str = "display";
/// `font.display`: Space Grotesk, the static TTFs bundled in `assets/fonts`.
pub const FONT_DISPLAY: &str = "Space Grotesk";
/// `font.ui`: Inter, the proportional default.
pub const FONT_UI: &str = "Inter";
/// `font.mono`: JetBrains Mono, monospace (code, ids, logs).
pub const FONT_MONO: &str = "JetBrains Mono";

// ------------------------------------------------------------ type sizes ---

/// `type.display`: 32/36, weight 700 — one big title per view.
pub const TYPE_DISPLAY_SIZE: f32 = 32.0;
pub const TYPE_DISPLAY_LINE: f32 = 36.0;
pub const TYPE_DISPLAY_WEIGHT: u16 = 700;
/// `type.title`: 22/28, weight 700 — section and panel titles.
pub const TYPE_TITLE_SIZE: f32 = 22.0;
pub const TYPE_TITLE_LINE: f32 = 28.0;
pub const TYPE_TITLE_WEIGHT: u16 = 700;
/// `type.heading`: 16/22, weight 600 — headers inside panels.
pub const TYPE_HEADING_SIZE: f32 = 16.0;
pub const TYPE_HEADING_LINE: f32 = 22.0;
pub const TYPE_HEADING_WEIGHT: u16 = 600;
/// `type.body`: 14/20, weight 400 — default reading text.
pub const TYPE_BODY_SIZE: f32 = 14.0;
pub const TYPE_BODY_LINE: f32 = 20.0;
pub const TYPE_BODY_WEIGHT: u16 = 400;
/// `type.label`: 12/16, weight 500 — labels, badges, toggles.
pub const TYPE_LABEL_SIZE: f32 = 12.0;
pub const TYPE_LABEL_LINE: f32 = 16.0;
pub const TYPE_LABEL_WEIGHT: u16 = 500;
/// `type.code`: 13/20, weight 400 — code spans, ids, logs.
pub const TYPE_CODE_SIZE: f32 = 13.0;
pub const TYPE_CODE_LINE: f32 = 20.0;
pub const TYPE_CODE_WEIGHT: u16 = 400;
/// `type.caption`: 11/14, weight 500 — captions, timestamps.
pub const TYPE_CAPTION_SIZE: f32 = 11.0;
pub const TYPE_CAPTION_LINE: f32 = 14.0;
pub const TYPE_CAPTION_WEIGHT: u16 = 500;

// ----------------------------------------------------------------- space ---

/// `space.s1`: 4 — icon-to-label gaps.
pub const SPACE_1: f32 = 4.0;
/// `space.s2`: 8 — inside controls and list rows.
pub const SPACE_2: f32 = 8.0;
/// `space.s3`: 12 — between related controls.
pub const SPACE_3: f32 = 12.0;
/// `space.s4`: 16 — inside panels, default padding.
pub const SPACE_4: f32 = 16.0;
/// `space.s5`: 24 — between panels and groups.
pub const SPACE_5: f32 = 24.0;
/// `space.s6`: 32 — page gutters, section spacing.
pub const SPACE_6: f32 = 32.0;
/// `space.s7`: 48 — largest separation between regions.
pub const SPACE_7: f32 = 48.0;

// --------------------------------------------------------------- radius ---

/// `radius.sm`: 4 — tags, badges, inputs.
pub const RADIUS_SM: f32 = 4.0;
/// `radius.md`: 8 — buttons, knobs, list rows.
pub const RADIUS_MD: f32 = 8.0;
/// `radius.lg`: 12 — panels, cards, menus, windows.
pub const RADIUS_LG: f32 = 12.0;
/// `radius.xl`: 16 — dialogs, floating overlays.
pub const RADIUS_XL: f32 = 16.0;

// --------------------------------------------------------------- control ---

/// `control.heightSm`: 28 — compact rows, small toggles.
pub const CONTROL_HEIGHT_SM: f32 = 28.0;
/// `control.heightMd`: 36 — default buttons, inputs, selects.
pub const CONTROL_HEIGHT_MD: f32 = 36.0;
/// `control.heightLg`: 44 — primary buttons.
pub const CONTROL_HEIGHT_LG: f32 = 44.0;
/// `control.minTouch`: 44 — minimum touch target, anywhere.
pub const CONTROL_MIN_TOUCH: f32 = 44.0;

// ------------------------------------------------------------- elevation ---

/// `elevation.focus.ringWidth`: 3 — the ring [`crate::theme::gold_glow`]
/// draws.
pub const ELEVATION_FOCUS_RING_WIDTH: f32 = 3.0;

/// The gold 1.5px outline around the focused widget (issue #47's
/// `theme::apply` brief; the ring width and alpha are `elevation.focus`).
pub const FOCUS_OUTLINE_WIDTH: f32 = 1.5;

/// `elevation.floating.offsetY`: 12.
pub const ELEVATION_FLOATING_OFFSET_Y: i8 = 12;
/// `elevation.floating.blur`: 32.
pub const ELEVATION_FLOATING_BLUR: u8 = 32;
/// `elevation.floating.alpha`: 0.6 (0.60 × 255 rounds to 153) of `#000000`,
/// for windows and popups.
pub const ELEVATION_FLOATING_ALPHA: f32 = 0.6;

/// `elevation.floating` as a ready `Shadow`: offset y 12, blur 32,
/// `#000000` at 153/255.
pub const FLOATING_SHADOW: Shadow = Shadow {
    offset: [0, ELEVATION_FLOATING_OFFSET_Y],
    blur: ELEVATION_FLOATING_BLUR,
    spread: 0,
    color: Color32::from_rgba_unmultiplied_const(0x00, 0x00, 0x00, 153),
};

// ---------------------------------------------------------------- motion ---

/// `motion.fastMs`: 90 — hovers, presses, toggles.
pub const MOTION_FAST_MS: u64 = 90;
/// `motion.baseMs`: 160 — general UI transitions.
pub const MOTION_BASE_MS: u64 = 160;
/// `motion.slowMs`: 280 — panel reveals, view changes.
pub const MOTION_SLOW_MS: u64 = 280;
/// `motion.easeOut`: the one curve; no bounce anywhere.
pub const MOTION_EASE_OUT: [f32; 4] = [0.2, 0.8, 0.2, 1.0];
/// `motion.spinnerMs`: 1600 — small spiral spin loop.
pub const MOTION_SPINNER_MS: u64 = 1600;
/// `motion.revealMs`: 1800 — spiral mark reveal animation.
pub const MOTION_REVEAL_MS: u64 = 1800;
/// `motion.glowMs`: 2400 — slow glow pulse on live elements.
pub const MOTION_GLOW_MS: u64 = 2400;
/// `motion.helixLoopMs`: 9000 — helix animation loop.
pub const MOTION_HELIX_LOOP_MS: u64 = 9000;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use spiral_core::serde_json::Value;

    /// `…/rust/crates/spiral-app` → `…/design/tokens.json`:
    /// three levels up is the repository root.
    const TOKENS_JSON: &str = "../../../design/tokens.json";

    fn tokens_json() -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(TOKENS_JSON);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("design/tokens.json not reachable from spiral-app: {e}"));
        spiral_core::serde_json::from_str(&text).expect("design/tokens.json must parse")
    }

    /// `#0F0F12` → `[15, 15, 18]`.
    fn hex_rgb(hex: &str) -> [u8; 3] {
        let hex = hex.strip_prefix('#').expect("token colors are `#rrggbb`");
        let mut rgb = [0u8; 3];
        for (index, channel) in rgb.iter_mut().enumerate() {
            *channel = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                .unwrap_or_else(|e| panic!("bad hex in {hex:?}: {e}"));
        }
        rgb
    }

    /// `alpha` as an sRGBA byte: 0.25 × 255 rounds to 64.
    fn alpha_byte(alpha: f64) -> u8 {
        (alpha * 255.0).round() as u8
    }

    /// egui's fixed-point premultiply (`ecolor::mul_frac_round`): channel ×
    /// alpha/255, rounded half-up. Reproduced here so the test compares the
    /// exact bytes egui's const constructor stores (`Color32` keeps
    /// premultiplied channels, and an 8-bit sRGBA round-trip drifts by ±1).
    fn premultiplied_byte(channel: u8, alpha: u8) -> u8 {
        let p = (channel as u16) * (alpha as u16) + 128;
        ((p + (p >> 8)) >> 8) as u8
    }

    fn assert_color(actual: egui::Color32, name: &str, hex: &str) {
        let expected = hex_rgb(hex);
        assert_eq!(
            [actual.r(), actual.g(), actual.b()],
            expected,
            "color token `{name}` ({hex}) drifted from design/tokens.json"
        );
    }

    /// Every constant above against its token in `design/tokens.json`.
    #[test]
    fn constants_match_design_tokens_json() {
        let json = tokens_json();

        for (name, actual) in [
            ("ground", super::GROUND),
            ("surface1", super::SURFACE_1),
            ("surface2", super::SURFACE_2),
            ("surface3", super::SURFACE_3),
            ("border", super::BORDER),
            ("borderStrong", super::BORDER_STRONG),
            ("text", super::TEXT),
            ("textSoft", super::TEXT_SOFT),
            ("textMuted", super::TEXT_MUTED),
            ("gold100", super::GOLD_100),
            ("gold300", super::GOLD_300),
            ("gold400", super::GOLD_400),
            ("gold500", super::GOLD_500),
            ("gold600", super::GOLD_600),
            ("gold700", super::GOLD_700),
            ("gold900", super::GOLD_900),
            ("onGold", super::ON_GOLD),
            ("success", super::SUCCESS),
            ("warning", super::WARNING),
            ("error", super::ERROR),
            ("info", super::INFO),
        ] {
            let hex = json["color"][name].as_str().unwrap_or_else(|| {
                panic!("design/tokens.json is missing color.{name}");
            });
            assert_color(actual, name, hex);
        }

        let alpha = |name: &str| {
            json["alpha"][name].as_f64().unwrap_or_else(|| {
                panic!("design/tokens.json is missing alpha.{name}");
            })
        };
        // The constants are f32, so compare through the alpha byte (both
        // sides of `0.14` round to 36/255):
        for (name, actual) in [
            ("goldSelection", super::ALPHA_GOLD_SELECTION),
            ("goldFocusRing", super::ALPHA_GOLD_FOCUS_RING),
            ("goldWash", super::ALPHA_GOLD_WASH),
        ] {
            let expected = alpha_byte(alpha(name));
            assert_eq!(
                (actual * 255.0).round(),
                f32::from(expected),
                "alpha token `{name}` drifted from design/tokens.json"
            );
        }
        // The derived colors carry the alphas. `Color32` stores channels
        // premultiplied, so compare against the premultiplied bytes:
        for (actual, token, hex) in [
            (super::SELECTION_GOLD, "goldSelection", "gold400"),
            (super::GOLD_FOCUS_RING, "goldFocusRing", "gold400"),
        ] {
            let [r, g, b] = hex_rgb(json["color"][hex].as_str().unwrap());
            let a = alpha_byte(alpha(token));
            assert_eq!(
                actual.to_array(),
                [
                    premultiplied_byte(r, a),
                    premultiplied_byte(g, a),
                    premultiplied_byte(b, a),
                    a
                ],
                "premultiplied {hex} at the `{token}` alpha drifted"
            );
        }

        let font = &json["font"];
        assert_eq!(super::FONT_DISPLAY_FAMILY, "display");
        assert_eq!(super::FONT_DISPLAY, font["display"].as_str().unwrap());
        assert_eq!(super::FONT_UI, font["ui"].as_str().unwrap());
        assert_eq!(super::FONT_MONO, font["mono"].as_str().unwrap());

        let type_token = |name: &str| {
            let entry = &json["type"][name];
            (
                format!("type.{name}"),
                entry["size"].as_f64().expect("type size"),
                entry["line"].as_f64().expect("type line"),
                entry["weight"].as_u64().expect("type weight") as u16,
            )
        };
        let all_types = [
            (
                "display",
                super::TYPE_DISPLAY_SIZE,
                super::TYPE_DISPLAY_LINE,
                super::TYPE_DISPLAY_WEIGHT,
            ),
            (
                "title",
                super::TYPE_TITLE_SIZE,
                super::TYPE_TITLE_LINE,
                super::TYPE_TITLE_WEIGHT,
            ),
            (
                "heading",
                super::TYPE_HEADING_SIZE,
                super::TYPE_HEADING_LINE,
                super::TYPE_HEADING_WEIGHT,
            ),
            (
                "body",
                super::TYPE_BODY_SIZE,
                super::TYPE_BODY_LINE,
                super::TYPE_BODY_WEIGHT,
            ),
            (
                "label",
                super::TYPE_LABEL_SIZE,
                super::TYPE_LABEL_LINE,
                super::TYPE_LABEL_WEIGHT,
            ),
            (
                "code",
                super::TYPE_CODE_SIZE,
                super::TYPE_CODE_LINE,
                super::TYPE_CODE_WEIGHT,
            ),
            (
                "caption",
                super::TYPE_CAPTION_SIZE,
                super::TYPE_CAPTION_LINE,
                super::TYPE_CAPTION_WEIGHT,
            ),
        ];
        for (name, size, line, weight) in all_types {
            let (token_name, expected_size, expected_line, expected_weight) = type_token(name);
            assert_eq!(size as f64, expected_size, "{token_name}.size drifted");
            assert_eq!(line as f64, expected_line, "{token_name}.line drifted");
            assert_eq!(weight, expected_weight, "{token_name}.weight drifted");
        }

        let space = |name: &str| json["space"][name].as_f64().expect("space value");
        for (name, actual) in [
            ("s1", super::SPACE_1),
            ("s2", super::SPACE_2),
            ("s3", super::SPACE_3),
            ("s4", super::SPACE_4),
            ("s5", super::SPACE_5),
            ("s6", super::SPACE_6),
            ("s7", super::SPACE_7),
        ] {
            assert_eq!(actual as f64, space(name), "space token `{name}` drifted");
        }

        let radius = |name: &str| json["radius"][name].as_f64().expect("radius value");
        for (name, actual) in [
            ("sm", super::RADIUS_SM),
            ("md", super::RADIUS_MD),
            ("lg", super::RADIUS_LG),
            ("xl", super::RADIUS_XL),
        ] {
            assert_eq!(actual as f64, radius(name), "radius token `{name}` drifted");
        }

        let control = |name: &str| json["control"][name].as_f64().expect("control value");
        for (name, actual) in [
            ("heightSm", super::CONTROL_HEIGHT_SM),
            ("heightMd", super::CONTROL_HEIGHT_MD),
            ("heightLg", super::CONTROL_HEIGHT_LG),
            ("minTouch", super::CONTROL_MIN_TOUCH),
        ] {
            assert_eq!(
                actual as f64,
                control(name),
                "control token `{name}` drifted"
            );
        }

        let focus = &json["elevation"]["focus"];
        assert_eq!(
            super::ELEVATION_FOCUS_RING_WIDTH as f64,
            focus["ringWidth"]
                .as_f64()
                .expect("elevation.focus.ringWidth"),
            "elevation.focus.ringWidth drifted"
        );
        assert_eq!(
            alpha_byte(super::ALPHA_GOLD_FOCUS_RING as f64),
            alpha_byte(
                focus["ringAlpha"]
                    .as_f64()
                    .expect("elevation.focus.ringAlpha")
            ),
            "elevation.focus.ringAlpha drifted"
        );
        assert_eq!(
            focus["border"].as_str().expect("elevation.focus.border"),
            "gold400",
            "gold_glow must keep drawing the token's border color"
        );

        let floating = &json["elevation"]["floating"];
        assert_eq!(
            i32::from(super::ELEVATION_FLOATING_OFFSET_Y),
            floating["offsetY"].as_i64().expect("floating.offsetY") as i32,
            "elevation.floating.offsetY drifted"
        );
        assert_eq!(
            u32::from(super::ELEVATION_FLOATING_BLUR),
            floating["blur"].as_u64().expect("floating.blur") as u32,
            "elevation.floating.blur drifted"
        );
        assert_eq!(
            alpha_byte(super::ELEVATION_FLOATING_ALPHA as f64),
            alpha_byte(floating["alpha"].as_f64().expect("floating.alpha")),
            "elevation.floating.alpha drifted"
        );
        let [shadow_r, shadow_g, shadow_b] =
            hex_rgb(floating["color"].as_str().expect("floating.color"));
        assert_eq!(
            super::FLOATING_SHADOW.color.a(),
            alpha_byte(super::ELEVATION_FLOATING_ALPHA as f64)
        );
        assert_eq!(
            [
                super::FLOATING_SHADOW.color.r(),
                super::FLOATING_SHADOW.color.g(),
                super::FLOATING_SHADOW.color.b()
            ],
            [shadow_r, shadow_g, shadow_b],
        );
        assert_eq!(super::FLOATING_SHADOW.blur, super::ELEVATION_FLOATING_BLUR);
        assert_eq!(
            super::FLOATING_SHADOW.offset[1],
            super::ELEVATION_FLOATING_OFFSET_Y
        );

        let motion = |name: &str| {
            json["motion"][name].as_u64().unwrap_or_else(|| {
                panic!("design/tokens.json is missing motion.{name}");
            })
        };
        for (actual, token) in [
            (super::MOTION_FAST_MS, "fastMs"),
            (super::MOTION_BASE_MS, "baseMs"),
            (super::MOTION_SLOW_MS, "slowMs"),
            (super::MOTION_SPINNER_MS, "spinnerMs"),
            (super::MOTION_REVEAL_MS, "revealMs"),
            (super::MOTION_GLOW_MS, "glowMs"),
            (super::MOTION_HELIX_LOOP_MS, "helixLoopMs"),
        ] {
            assert_eq!(actual, motion(token), "motion token `{token}` drifted");
        }
        let ease_out: Vec<f64> = json["motion"]["easeOut"]
            .as_array()
            .expect("motion.easeOut")
            .iter()
            .map(|value| value.as_f64().expect("motion.easeOut element"))
            .collect();
        for (actual, expected) in super::MOTION_EASE_OUT.iter().zip(ease_out) {
            assert_eq!(*actual, expected as f32, "motion.easeOut drifted");
        }
    }
}
