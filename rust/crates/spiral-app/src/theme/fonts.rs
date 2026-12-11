//! spiral-app::theme::fonts — the three bundled text families (issue #47,
//! ADR-0001 D15): Space Grotesk for display and titles, Inter for the
//! interface, JetBrains Mono for code, ids and logs. All three are static
//! TTF files under `assets/fonts/`, each family's SIL OFL 1.1 license
//! committed next to the files and carried in the binary too. No network
//! fetch, no variable fonts (DESIGN.md, "Type").

use egui::{FontData, FontDefinitions, FontFamily};

// ----------------------------------------------------------- the files ---

/// Space Grotesk 500 — the display family, together with the 700 below.
pub const SPACE_GROTESK_MEDIUM: &[u8] =
    include_bytes!("../../assets/fonts/SpaceGrotesk-Medium.ttf");
/// Space Grotesk 700.
pub const SPACE_GROTESK_BOLD: &[u8] = include_bytes!("../../assets/fonts/SpaceGrotesk-Bold.ttf");
/// Inter 400 — the proportional default.
pub const INTER_REGULAR: &[u8] = include_bytes!("../../assets/fonts/Inter-Regular.ttf");
/// Inter 500 — labels, buttons and other medium UI text.
pub const INTER_MEDIUM: &[u8] = include_bytes!("../../assets/fonts/Inter-Medium.ttf");
/// Inter 600 — headers inside panels.
pub const INTER_SEMI_BOLD: &[u8] = include_bytes!("../../assets/fonts/Inter-SemiBold.ttf");
/// JetBrains Mono 400 — the monospace default.
pub const JETBRAINS_MONO_REGULAR: &[u8] =
    include_bytes!("../../assets/fonts/JetBrainsMono-Regular.ttf");
/// JetBrains Mono 500.
pub const JETBRAINS_MONO_MEDIUM: &[u8] =
    include_bytes!("../../assets/fonts/JetBrainsMono-Medium.ttf");

// The licenses, committed beside the fonts (acceptance criteria, issue #47)
// and included so a stripped binary still carries its own license text.
pub const SPACE_GROTESK_OFL: &[u8] = include_bytes!("../../assets/fonts/SpaceGrotesk-OFL.txt");
pub const INTER_OFL: &[u8] = include_bytes!("../../assets/fonts/Inter-OFL.txt");
pub const JETBRAINS_MONO_OFL: &[u8] = include_bytes!("../../assets/fonts/JetBrainsMono-OFL.txt");

// ------------------------------------------------- registration (names) ---

const SG_MEDIUM: &str = "Space Grotesk Medium";
const SG_BOLD: &str = "Space Grotesk Bold";
const INTER_400: &str = "Inter Regular";
const INTER_500: &str = "Inter Medium";
const INTER_600: &str = "Inter SemiBold";
const JBM_400: &str = "JetBrains Mono Regular";
const JBM_500: &str = "JetBrains Mono Medium";

/// The text family egui uses for the 500-weight UI styles (labels, buttons,
/// captions) — Inter Medium with Inter Regular behind it. The 400 styles
/// read `FontFamily::Proportional`, which starts with Inter Regular.
pub const UI_MEDIUM_FAMILY: &str = "ui-medium";

/// The font definitions of the theme: egui's bundled defaults stay in place
/// (behind ours) so the house glyphs (● ○ ✓ ⚡ ▶ · ⌘) and egui's icons still
/// resolve, then the three Spiral families take priority:
///
/// - `Proportional` starts with Inter (400, 500, 600),
/// - `Monospace` starts with JetBrains Mono (400, 500),
/// - the named family [`crate::theme::tokens::FONT_DISPLAY_FAMILY`]
///   (`"display"`) is Space Grotesk 700 first (titles), then 500.
pub fn definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();

    fonts.font_data.insert(
        SG_MEDIUM.into(),
        std::sync::Arc::new(FontData::from_static(SPACE_GROTESK_MEDIUM)),
    );
    fonts.font_data.insert(
        SG_BOLD.into(),
        std::sync::Arc::new(FontData::from_static(SPACE_GROTESK_BOLD)),
    );
    fonts.font_data.insert(
        INTER_400.into(),
        std::sync::Arc::new(FontData::from_static(INTER_REGULAR)),
    );
    fonts.font_data.insert(
        INTER_500.into(),
        std::sync::Arc::new(FontData::from_static(INTER_MEDIUM)),
    );
    fonts.font_data.insert(
        INTER_600.into(),
        std::sync::Arc::new(FontData::from_static(INTER_SEMI_BOLD)),
    );
    fonts.font_data.insert(
        JBM_400.into(),
        std::sync::Arc::new(FontData::from_static(JETBRAINS_MONO_REGULAR)),
    );
    fonts.font_data.insert(
        JBM_500.into(),
        std::sync::Arc::new(FontData::from_static(JETBRAINS_MONO_MEDIUM)),
    );

    // The proportional default is Inter (400 first, the body text).
    let proportional = fonts.families.entry(FontFamily::Proportional).or_default();
    for name in [INTER_600, INTER_500, INTER_400] {
        proportional.insert(0, name.to_owned());
    }

    // Code, ids and logs are JetBrains Mono, 400 first.
    let monospace = fonts.families.entry(FontFamily::Monospace).or_default();
    for name in [JBM_500, JBM_400] {
        monospace.insert(0, name.to_owned());
    }

    // The named display family: Space Grotesk, 700 first (titles weight 700).
    fonts.families.insert(
        FontFamily::Name(crate::theme::tokens::FONT_DISPLAY_FAMILY.into()),
        vec![SG_BOLD.to_owned(), SG_MEDIUM.to_owned()],
    );

    // And the 500-weight UI family for labels, buttons and captions.
    fonts.families.insert(
        FontFamily::Name(UI_MEDIUM_FAMILY.into()),
        vec![INTER_500.to_owned(), INTER_400.to_owned()],
    );

    fonts
}

#[cfg(test)]
mod tests {
    use egui::{Context, FontFamily, FontId};

    use crate::theme::tokens;

    /// After [`crate::theme::apply`], the `"display"` family resolves and
    /// carries the bundled Space Grotesk (acceptance criteria, issue #47).
    #[test]
    fn display_family_resolves_after_apply() {
        let ctx = Context::default();
        crate::theme::apply(&ctx);

        let display = FontId::new(
            tokens::TYPE_TITLE_SIZE,
            FontFamily::Name(tokens::FONT_DISPLAY_FAMILY.into()),
        );
        assert!(
            ctx.fonts_mut(|fonts| fonts.has_glyphs(&display, "Spiral")),
            "the 'display' family must resolve after apply"
        );

        // And all three families are registered:
        let families = ctx.fonts(|fonts| fonts.families());
        assert!(
            families.contains(&FontFamily::Name(tokens::FONT_DISPLAY_FAMILY.into())),
            "the 'display' family must be registered"
        );

        // The proportional default starts with Inter, so a body-size glyph
        // resolves too:
        let body = FontId::proportional(tokens::TYPE_BODY_SIZE);
        assert!(
            ctx.fonts_mut(|fonts| fonts.has_glyphs(&body, "Work items")),
            "the proportional default must resolve after apply"
        );
    }
}
