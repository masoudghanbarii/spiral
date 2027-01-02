//! Renders views headlessly at 1440×900 and writes PNGs.
//!
//! Usage:
//!   cargo run --bin snapshot -- [output.png]            the component gallery
//!   cargo run --bin snapshot -- <subject> [output.png]
//!   cargo run --bin snapshot -- all <folder> [prefix]   every subject
//!
//! A subject is a piece of the shell, such as `title-bar`, or a Kite frame
//! by its file name, such as `settings-account` or `menu-edit`.

use std::error::Error;
use std::sync::Arc;

use gpui::{
    point, px, size, AnyWindowHandle, AppContext as _, HeadlessAppContext, MouseDownEvent,
    MouseMoveEvent, Pixels, PlatformInput, Point, Render,
};
use gpui_platform::current_headless_renderer;
use spiral_core::settings_tabs::SettingsTab;
use spiral_gpui::gallery::{Answers, FrameParts, Gallery, Loaders};
use spiral_gpui::menus::{self, MENUS};
use spiral_gpui::screens::settings::{self, PAGES};
use spiral_gpui::screens::{
    dashboard, factory, factory_overview, factory_yaml, fleet, new_agent_conversation, templates,
    terminal,
};
use spiral_gpui::shell::{
    ConversationPreview, LogoMenuPreview, PalettePreview, ThreeZonePreview, TitleBarPreview,
    TitleBarStatus,
};
use spiral_gpui::sidebar;

const PIECES: [&str; 32] = [
    "dashboard",
    "dashboard-date-filter",
    "new-agent-conversation-thinking",
    "settings-shortcuts",
    "settings-connect-github",
    "settings-mcp-servers",
    "settings-knowledge",
    "settings-privacy",
    "settings-connectors",
    "factory-yaml",
    "factory-yaml-wrong",
    "factory-yaml-scopes",
    "factory-live",
    "factory-templates",
    "factory-busy",
    "factory-blueprint",
    "factory-overview",
    "gallery",
    "frame-parts",
    "loaders",
    "answers",
    "title-bar",
    "title-bar-stream",
    "projects-sidebar",
    "logo-menu",
    "three-zone",
    "fleet-frame",
    "inspector-detail",
    "conversation",
    "new-agent-conversation",
    "command-palette",
    "main-terminal-blocks",
];

fn subjects() -> Vec<String> {
    PIECES
        .iter()
        .map(|name| name.to_string())
        .chain(["fleet".to_string(), "settings-about".to_string()])
        .chain(PAGES.iter().map(|page| format!("settings-{}", page.name)))
        .chain(
            MENUS
                .iter()
                .map(|menu| format!("menu-{}", menu.name.to_lowercase())),
        )
        .collect()
}

fn open<V: Render + 'static>(
    cx: &mut HeadlessAppContext,
    view: V,
) -> Result<AnyWindowHandle, Box<dyn Error>> {
    let window = cx.open_window(size(px(1440.0), px(900.0)), |_, cx| cx.new(|_| view))?;
    Ok(window.into())
}

fn window(cx: &mut HeadlessAppContext, subject: &str) -> Result<AnyWindowHandle, Box<dyn Error>> {
    let zones = |drilldown, detail| ThreeZonePreview { drilldown, detail };
    match subject {
        "gallery" => open(cx, Gallery),
        "dashboard" => open(cx, dashboard::Preview { calendar: false }),
        "dashboard-date-filter" => open(cx, dashboard::Preview { calendar: true }),
        "frame-parts" => open(cx, FrameParts),
        "loaders" => open(cx, Loaders),
        "answers" => open(cx, Answers),
        "title-bar" => open(
            cx,
            TitleBarPreview::new(TitleBarStatus::Diff {
                added: 996,
                removed: 104,
            }),
        ),
        "title-bar-stream" => open(
            cx,
            TitleBarPreview::new(TitleBarStatus::Stream { healthy: true }),
        ),
        "projects-sidebar" => open(cx, sidebar::Preview),
        "logo-menu" => open(cx, LogoMenuPreview),
        "three-zone" => open(cx, zones(true, false)),
        "fleet-frame" => open(cx, zones(false, false)),
        "inspector-detail" => open(cx, zones(false, true)),
        "conversation" => open(cx, ConversationPreview),
        "new-agent-conversation" => open(cx, new_agent_conversation::Preview),
        "new-agent-conversation-thinking" => open(cx, new_agent_conversation::ThinkingPreview),
        "command-palette" => open(cx, PalettePreview),
        "main-terminal-blocks" => open(cx, terminal::Preview),
        "fleet" => open(cx, fleet::Preview),
        "factory-blueprint" => open(cx, factory::Preview),
        "factory-overview" => open(cx, factory_overview::Preview),
        "factory-yaml" => open(
            cx,
            factory_yaml::Preview {
                wrong: false,
                scopes: false,
            },
        ),
        "factory-yaml-scopes" => open(
            cx,
            factory_yaml::Preview {
                wrong: false,
                scopes: true,
            },
        ),
        "factory-templates" => open(cx, templates::Preview),
        "factory-live" => open(cx, factory::LivePreview),
        "factory-yaml-wrong" => open(
            cx,
            factory_yaml::Preview {
                wrong: true,
                scopes: false,
            },
        ),
        // Drawn by hand since #4959; the frozen scripts/ci.sh names it.
        "settings-profiles" => open(cx, settings::TabPreview(SettingsTab::Profiles)),
        "settings-connectors" => open(cx, settings::TabPreview(SettingsTab::Connectors)),
        "settings-shortcuts" => open(cx, settings::TabPreview(SettingsTab::Shortcuts)),
        "settings-mcp-servers" => open(cx, settings::TabPreview(SettingsTab::McpServers)),
        "settings-knowledge" => open(cx, settings::TabPreview(SettingsTab::Knowledge)),
        "settings-privacy" => open(cx, settings::TabPreview(SettingsTab::Privacy)),
        "settings-connect-github" => open(cx, settings::SheetPreview),
        "factory-busy" => open(cx, factory::BusyPreview),
        // The page is gone (#4959, B3), but the frozen scripts/ci.sh still names
        // it, so the name draws the Account tab until the owner drops it there.
        "settings-billing-and-usage" => open(cx, settings::TabPreview(SettingsTab::Account)),
        _ => {
            if subject == "settings-about" {
                return open(cx, settings::TabPreview(SettingsTab::About));
            }
            if let Some(page) = subject
                .strip_prefix("settings-")
                .and_then(|name| PAGES.iter().find(|page| page.name == name))
            {
                return open(cx, settings::Preview(page));
            }
            let menu = subject
                .strip_prefix("menu-")
                .and_then(|name| MENUS.iter().find(|menu| menu.name.to_lowercase() == name))
                .ok_or_else(|| format!("no subject named {subject}"))?;
            open(cx, menus::Preview(menu))
        }
    }
}

/// Where the mouse stands in a picture, and whether it is held down.
struct Mouse {
    at: Point<Pixels>,
    pressed: bool,
}

impl Mouse {
    /// `hover` or `press`, and `x,y` in the window.
    fn parse(what: &str, at: &str) -> Result<Self, Box<dyn Error>> {
        let (x, y) = at.split_once(',').ok_or("the mouse stands at x,y")?;
        Ok(Self {
            at: point(px(x.parse()?), px(y.parse()?)),
            pressed: what == "press",
        })
    }

    fn act(&self, cx: &mut HeadlessAppContext, window: AnyWindowHandle) -> gpui::Result<()> {
        let position = self.at;
        cx.update_window(window, |_, window, cx| {
            let moved = MouseMoveEvent {
                position,
                ..Default::default()
            };
            window.dispatch_event(PlatformInput::MouseMove(moved), cx);
            if self.pressed {
                let down = MouseDownEvent {
                    position,
                    click_count: 1,
                    ..Default::default()
                };
                window.dispatch_event(PlatformInput::MouseDown(down), cx);
            }
        })?;
        cx.run_until_parked();
        Ok(())
    }
}

fn save(
    cx: &mut HeadlessAppContext,
    subject: &str,
    out: &str,
    mouse: Option<Mouse>,
) -> Result<(), Box<dyn Error>> {
    let window = window(cx, subject)?;
    cx.run_until_parked();
    if let Some(mouse) = mouse {
        mouse.act(cx, window)?;
    }
    let image = cx.capture_screenshot(window)?;
    // The headless macOS renderer runs at the display scale (2x); the baseline
    // is defined at 1440x900 CSS pixels.
    let image = if (image.width(), image.height()) != (1440, 900) {
        image::imageops::resize(&image, 1440, 900, image::imageops::FilterType::Lanczos3)
    } else {
        image
    };
    if let Some(dir) = std::path::Path::new(out).parent() {
        std::fs::create_dir_all(dir)?;
    }
    image.save(out)?;
    println!("wrote {out} ({}x{})", image.width(), image.height());
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::current_platform(true).text_system(),
        Arc::new(()),
        current_headless_renderer,
    );
    cx.update(spiral_gpui::fonts::load);
    // A picture holds still.
    cx.update(|cx| cx.set_reduce_motion(true));
    let known = subjects();
    let default_out = |name: &str| {
        std::env::temp_dir()
            .join(format!("spiral-{name}.actual.png"))
            .to_string_lossy()
            .into_owned()
    };
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => save(&mut cx, "gallery", &default_out("gallery"), None),
        ["all", dir, ref rest @ ..] => {
            let prefix = rest.first().copied().unwrap_or("");
            for subject in known.iter().filter(|name| name.starts_with(prefix)) {
                save(&mut cx, subject, &format!("{dir}/{subject}.png"), None)?;
            }
            Ok(())
        }
        [subject] if known.iter().any(|name| name == subject) => {
            save(&mut cx, subject, &default_out(subject), None)
        }
        [out] if out.contains(['/', '.']) => save(&mut cx, "gallery", out, None),
        [subject, out] => save(&mut cx, subject, out, None),
        // How a part answers the mouse: `snapshot fleet out.png hover 400,300`.
        [subject, out, what @ ("hover" | "press"), at] => {
            save(&mut cx, subject, out, Some(Mouse::parse(what, at)?))
        }
        _ => Err(format!(
            "usage: snapshot [subject] [output.png] [hover|press x,y]; subjects: {known:?}"
        )
        .into()),
    }
}
