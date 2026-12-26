//! Bundled design fonts (OFL): Inter, Space Grotesk, JetBrains Mono.
//! One static file per weight: GPUI's macOS text system loads only a variable
//! font's default weight, so a variable Space Grotesk drew every title at 300.
//! Registered at startup and in the headless snapshot, so no machine-installed
//! font is required.

use std::borrow::Cow;

/// macOS thickens light text on a dark ground, up to a weight. The frames are
/// drawn without that, so the app asks for its own text to be left as it is.
/// Someone who has set the preference keeps what they set.
fn draw_at_true_weight() {
    use objc2_foundation::{NSString, NSUserDefaults};

    let settings = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str("AppleFontSmoothing");
    if settings.objectForKey(&key).is_none() {
        settings.setInteger_forKey(0, &key);
    }
}

pub fn load(cx: &mut gpui::App) {
    draw_at_true_weight();
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/Inter-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/Inter-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/Inter-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/Inter-Bold.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/SpaceGrotesk-Bold.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf")),
    ];
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        eprintln!("font registration failed: {error}");
    }
}
