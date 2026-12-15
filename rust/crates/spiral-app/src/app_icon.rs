//! spiral-app::app_icon — the icon eframe stamps on the Dock (and ⌘-Tab)
//! while the app runs (issue #228).
//!
//! A packaged run already shows the design-system icon: `Info.plist` and
//! `Spiral.icns` in the `.app` bundle (`scripts/bundle-macos.sh`, issue #32)
//! are what the Dock reads while the app is closed. But eframe also *sets*
//! the running process's macOS Dock icon itself, from the window's viewport
//! icon — and when the run is a bare binary (`cargo run -p spiral-app`,
//! ADR-0001 A1) with none set, it substitutes its default egui icon. The
//! dock logo therefore "weirdly changes" the moment the window opens: the
//! spiral while the app is closed, a foreign mark while it runs.
//!
//! The viewport icon below is the design system's own app icon (design
//! system D5), the 512 px member of `design/assets/AppIcon.iconset` — the
//! same plate the bundle ships, so one logo holds in every state: closed,
//! dev run and bundle run. Read once, from bytes, no file system, no new
//! dependency: eframe decodes PNGs natively (`eframe::icon_data`).

use std::sync::Arc;

use egui::IconData;

/// The app icon, PNG bytes: the 512 px member of the design system's macOS
/// icon set (design system D5) — the full logo, spiral over the square, on
/// the dark plate, identical to what `scripts/bundle-macos.sh` puts in the
/// `.app` bundle.
pub const APP_ICON_PNG: &[u8] =
    include_bytes!("../../../../design/assets/AppIcon.iconset/icon_512x512.png");

/// The decoded app icon for the viewport, or `None` when the decode fails
/// (then eframe falls back to its default icon — the old behaviour stays
/// in place rather than a broken window).
#[must_use = "the icon is set on a window, not used"]
pub fn icon() -> Option<Arc<IconData>> {
    match eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        Ok(icon) => Some(Arc::new(icon)),
        Err(error) => {
            eprintln!("spiral-app: app icon decode failed (eframe default stays): {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    /// `…/rust/crates/spiral-app` → `…/design/assets/AppIcon.iconset`:
    /// three levels up is the repository root (as in theme::tokens).
    const ICONSET_MEMBER: &str = "../../../design/assets/AppIcon.iconset/icon_512x512.png";

    #[test]
    fn the_embedded_app_icon_is_the_design_system_icon() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(ICONSET_MEMBER);
        let design = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("design iconset not reachable from spiral-app: {e}"));
        assert_eq!(
            super::APP_ICON_PNG,
            design,
            "the embedded dock icon must be the design system's icon, not a drift"
        );
    }

    #[test]
    fn the_app_icon_decodes_to_512_square_rgba() {
        let icon = eframe::icon_data::from_png_bytes(super::APP_ICON_PNG)
            .expect("the design-system app icon must decode");
        assert_eq!(icon.width, 512, "the iconset member's width");
        assert_eq!(icon.height, 512, "the iconset member's height");
        assert_eq!(
            icon.rgba.len(),
            (icon.width * icon.height * 4) as usize,
            "every pixel carries RGBA"
        );
    }
}
