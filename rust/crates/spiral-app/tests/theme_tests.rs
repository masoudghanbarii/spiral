//! Theme acceptance tests (issue #47, ADR-0001 D15): the design-system
//! theme applied to an `egui_kittest` harness renders a sample panel in
//! Spiral's look, the shell applies the theme exactly once at startup, and
//! the bundled fonts carry their OFL licenses. No GPU, no window — the
//! harness paints through the same egui context the window uses.

use std::path::PathBuf;

use egui::{Button, CentralPanel, RichText};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use spiral_core::state::ItemState;

use spiral_app::theme;

/// A sample panel in the theme (acceptance criteria, issue #47): the
/// theme's heading style, one primary gold button and one status chip. The
/// button and chip are painted here — and only here, in a test — with the
/// theme's own constants until the component-kit issue makes them
/// reusable; the real screens never set colors by hand.
#[test]
fn sample_panel_renders_heading_button_and_chip() {
    let harness = Harness::builder()
        .with_size(egui::vec2(800.0, 400.0))
        // The harness ships only egui's bundled fonts, so the house glyphs
        // (●) may land as tofu; the accessibility tree carries the labels.
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, _state: &mut ()| {
                theme::apply(ui.ctx());
                CentralPanel::default().show(ui, |ui| {
                    ui.heading("Spiral design");
                    ui.add(
                        Button::new(RichText::new("Run build").color(theme::tokens::ON_GOLD))
                            .fill(theme::tokens::GOLD_500),
                    );
                    ui.label(
                        RichText::new("● Building").color(theme::state_color(ItemState::Building)),
                    );
                });
            },
            (),
        );
    // All three exist by label in the accessibility tree (heading, primary
    // button, status chip):
    harness.get_by_label("Spiral design");
    harness.get_by_label("Run build");
    harness.get_by_label("● Building");
}

/// The shell must call `theme::apply` exactly once, at startup, and no
/// screen sets colors by hand (acceptance criteria, issue #47). Checked on
/// the sources themselves: one `theme::apply(` in the shell, none of the
/// egui styling entry points anywhere in the paint code.
#[test]
fn the_shell_applies_the_theme_once_and_no_screen_sets_colors() {
    let source = |path: &str| {
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path))
            .unwrap_or_else(|e| panic!("spiral-app source {path} not readable: {e}"))
    };

    let shell = source("src/shell.rs");
    assert_eq!(
        shell.matches("theme::apply").count(),
        1,
        "theme::apply must be called exactly once, at startup"
    );

    let ui = source("src/ui.rs");
    for (pattern, what) in [
        ("Color32", "a hand-set color"),
        (".style_mut(", "a hand-pushed style"),
        (".set_style(", "a hand-pushed style"),
        ("set_fonts", "a hand-installed font"),
        ("from_rgb", "a hand-set color"),
    ] {
        assert!(
            !ui.contains(pattern),
            "the screens must not set {what} by hand (ui.rs mentions {pattern:?})"
        );
    }
}

/// Every bundled TTF's family carries its SIL OFL license next to the files
/// (acceptance criteria, issue #47), and the license is the real OFL text.
#[test]
fn every_bundled_font_carries_its_license() {
    let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/fonts");
    let fonts = std::fs::read_dir(&assets)
        .unwrap_or_else(|e| panic!("assets/fonts not readable: {e}"))
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();

    for license in [
        "SpaceGrotesk-OFL.txt",
        "Inter-OFL.txt",
        "JetBrainsMono-OFL.txt",
    ] {
        assert!(
            fonts.iter().any(|name| name == license),
            "{license} must be committed next to the font files"
        );
        let text = std::fs::read_to_string(assets.join(license))
            .unwrap_or_else(|e| panic!("{license} not readable: {e}"));
        assert!(
            text.contains("SIL OPEN FONT LICENSE"),
            "{license} must be the SIL OFL text"
        );
    }

    // Seven static TTFs, no variable fonts (issue #47):
    let ttf_files = fonts.iter().filter(|name| name.ends_with(".ttf")).count();
    assert_eq!(
        ttf_files, 7,
        "the seven bundled static TTFs (Space Grotesk 500/700, Inter 400/500/600, JetBrains Mono 400/500)"
    );
    for font in fonts.iter().filter(|name| name.ends_with(".ttf")) {
        assert!(
            !font.contains("Variable") && !font.contains("[wght]"),
            "{font}: static TTFs only, no variable fonts (issue #47)"
        );
    }
}
