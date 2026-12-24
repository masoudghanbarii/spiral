//! Bundled design fonts (OFL): Inter, Space Grotesk, JetBrains Mono.
//! Registered at startup and in the headless snapshot, so no machine-installed
//! font is required.

use std::borrow::Cow;

pub fn load(cx: &mut gpui::App) {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/Inter.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/SpaceGrotesk.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono.ttf")),
    ];
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        eprintln!("font registration failed: {error}");
    }
}
