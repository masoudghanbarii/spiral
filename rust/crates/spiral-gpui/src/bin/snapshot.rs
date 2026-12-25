//! Renders a view headlessly at 1440×900 and writes a PNG.
//!
//! Usage:
//!   cargo run -p spiral-gpui --bin snapshot -- [output.png]
//!   cargo run -p spiral-gpui --bin snapshot -- title-bar [output.png]
//!   cargo run -p spiral-gpui --bin snapshot -- title-bar-stream [output.png]
//!   cargo run -p spiral-gpui --bin snapshot -- tabs-panel [output.png]
//!   cargo run -p spiral-gpui --bin snapshot -- fleet-sidebar [output.png]
//!   cargo run -p spiral-gpui --bin snapshot -- three-zone [output.png]
//!   cargo run -p spiral-gpui --bin snapshot -- fleet-frame [output.png]
//!   cargo run -p spiral-gpui --bin snapshot -- conversation [output.png]
//!   cargo run -p spiral-gpui --bin snapshot -- new-agent-conversation [output.png]
//!   cargo run -p spiral-gpui --bin snapshot -- command-palette [output.png]
//!
//! The default subject is the component gallery. `title-bar` renders the
//! main-screen diff variant; `title-bar-stream` renders the Fleet stream
//! variant as the Fleet frame draws it.

use std::error::Error;
use std::sync::Arc;

use gpui::{px, size, AppContext as _, HeadlessAppContext};
use gpui_platform::current_headless_renderer;
use spiral_gpui::gallery::Gallery;
use spiral_gpui::screens::new_agent_conversation;
use spiral_gpui::shell::{
    ConversationPreview, FleetSidebarPreview, PalettePreview, TabsPanelPreview, ThreeZonePreview,
    TitleBarPreview, TitleBarStatus,
};

fn default_out(name: &str) -> String {
    std::env::temp_dir()
        .join(name)
        .to_string_lossy()
        .into_owned()
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    let (subject, out) = match first.as_deref() {
        Some("title-bar") => (
            Subject::DiffBar,
            args.next()
                .unwrap_or_else(|| default_out("spiral-title-bar.actual.png")),
        ),
        Some("title-bar-stream") => (
            Subject::StreamBar,
            args.next()
                .unwrap_or_else(|| default_out("spiral-title-bar-stream.actual.png")),
        ),
        Some("tabs-panel") => (
            Subject::TabsPanel,
            args.next()
                .unwrap_or_else(|| default_out("spiral-tabs-panel.actual.png")),
        ),
        Some("fleet-sidebar") => (
            Subject::FleetSidebar,
            args.next()
                .unwrap_or_else(|| default_out("spiral-fleet-sidebar.actual.png")),
        ),
        Some("three-zone") => (
            Subject::ThreeZone { drilldown: true },
            args.next()
                .unwrap_or_else(|| default_out("spiral-three-zone.actual.png")),
        ),
        Some("fleet-frame") => (
            Subject::ThreeZone { drilldown: false },
            args.next()
                .unwrap_or_else(|| default_out("spiral-fleet-frame.actual.png")),
        ),
        Some("conversation") => (
            Subject::Conversation,
            args.next()
                .unwrap_or_else(|| default_out("spiral-conversation.actual.png")),
        ),
        Some("new-agent-conversation") => (
            Subject::NewAgentConversation,
            args.next()
                .unwrap_or_else(|| default_out("spiral-new-agent-conversation.actual.png")),
        ),
        Some("command-palette") => (
            Subject::CommandPalette,
            args.next()
                .unwrap_or_else(|| default_out("spiral-command-palette.actual.png")),
        ),
        Some(path) => (Subject::Gallery, path.to_string()),
        None => (Subject::Gallery, default_out("spiral-gallery.actual.png")),
    };
    if let Some(dir) = std::path::Path::new(&out).parent() {
        std::fs::create_dir_all(dir)?;
    }

    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::current_platform(true).text_system(),
        Arc::new(()),
        current_headless_renderer,
    );
    cx.update(spiral_gpui::fonts::load);
    let image = match subject {
        Subject::Gallery => {
            let handle =
                cx.open_window(size(px(1440.0), px(900.0)), |_, cx| cx.new(|_| Gallery))?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?
        }
        Subject::DiffBar => {
            let handle = cx.open_window(size(px(1440.0), px(900.0)), |_, cx| {
                cx.new(|_| {
                    TitleBarPreview::new(TitleBarStatus::Diff {
                        added: 996,
                        removed: 104,
                    })
                })
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?
        }
        Subject::StreamBar => {
            let handle = cx.open_window(size(px(1440.0), px(900.0)), |_, cx| {
                cx.new(|_| TitleBarPreview::new(TitleBarStatus::Stream { healthy: true }))
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?
        }
        Subject::TabsPanel => {
            let handle = cx.open_window(size(px(1440.0), px(900.0)), |_, cx| {
                cx.new(|_| TabsPanelPreview)
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?
        }
        Subject::FleetSidebar => {
            let handle = cx.open_window(size(px(1440.0), px(900.0)), |_, cx| {
                cx.new(|_| FleetSidebarPreview)
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?
        }
        Subject::Conversation => {
            let handle = cx.open_window(size(px(1440.0), px(900.0)), |_, cx| {
                cx.new(|_| ConversationPreview)
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?
        }
        Subject::ThreeZone { drilldown } => {
            let handle = cx.open_window(size(px(1440.0), px(900.0)), |_, cx| {
                cx.new(|_| ThreeZonePreview { drilldown })
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?
        }
        Subject::NewAgentConversation => {
            let handle = cx.open_window(size(px(1440.0), px(900.0)), |_, cx| {
                cx.new(|_| new_agent_conversation::Preview)
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?
        }
        Subject::CommandPalette => {
            let handle = cx.open_window(size(px(1440.0), px(900.0)), |_, cx| {
                cx.new(|_| PalettePreview)
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(handle.into())?
        }
    };
    // The headless macOS renderer runs at the display scale (2x); the baseline
    // is defined at 1440x900 CSS pixels.
    let image = if (image.width(), image.height()) != (1440, 900) {
        image::imageops::resize(&image, 1440, 900, image::imageops::FilterType::Lanczos3)
    } else {
        image
    };
    image.save(&out)?;
    println!("wrote {out} ({}x{})", image.width(), image.height());
    Ok(())
}

enum Subject {
    Gallery,
    DiffBar,
    StreamBar,
    TabsPanel,
    FleetSidebar,
    ThreeZone { drilldown: bool },
    Conversation,
    NewAgentConversation,
    CommandPalette,
}
