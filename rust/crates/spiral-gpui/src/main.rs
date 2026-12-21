//! SPR-2584 spike: a GPUI window with the three-zone shell, a tabs panel, and
//! one work-item row built from real `spiral-core` state.
//!
//! This is deliberately a spike, not a screen: it proves the framework,
//! the crate boundary (core stays UI-agnostic), and the token palette
//! before Phase 1 builds the kit and gallery.

use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, Context, SharedString, Window, WindowBounds,
    WindowOptions,
};
use gpui_platform::application;
use spiral_core::app::fleet;
use spiral_core::span::ItemRef;
use spiral_core::state::{ItemState, ItemView};

// Token values from docs/design/kite/tokens/tokens.md. Phase 1 replaces these
// with generated constants in `theme.rs`; a raw hex outside the theme module
// fails the CI hex audit.
const GROUND: u32 = 0x09090B;
const SURFACE1: u32 = 0x0F0F12;
const SURFACE2: u32 = 0x16161A;
const BORDER: u32 = 0x2A2A31;
const TEXT: u32 = 0xF4F1EA;
const TEXT_SOFT: u32 = 0xA8A59C;
const TEXT_MUTED: u32 = 0x8A877E;
const GOLD: u32 = 0xFFC21A;
const ON_GOLD: u32 = 0x1A1200;

struct Shell {
    tabs: Vec<SharedString>,
    active: usize,
    items: Vec<ItemView>,
}

impl Shell {
    fn new() -> Self {
        // Real core state: an `ItemView` (the shape `spiral_core::state::fold`
        // produces) parsed through core's own `ItemRef`, and the fleet count
        // computed by `spiral_core::app::fleet`. Loading spans from the trace
        // store is Phase 2's ingest ticket; this spike proves the types cross
        // the crate boundary without the UI owning any state logic.
        let item = ItemView {
            item: ItemRef::parse("masoudghanbarii/spiral#131").ok(),
            state: Some(ItemState::Building),
            last_ts: Some("2026-12-21T21:03:00Z".into()),
            ..Default::default()
        };
        Self {
            tabs: vec!["New agent conversation".into(), "Settings".into()],
            active: 0,
            items: vec![item],
        }
    }

    fn title_bar(&self) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_4()
            .h(px(44.0))
            .px(px(16.0))
            .bg(rgb(SURFACE1))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(div().size(px(12.0)).rounded_full().bg(rgb(0xF87171)))
                    .child(div().size(px(12.0)).rounded_full().bg(rgb(GOLD)))
                    .child(div().size(px(12.0)).rounded_full().bg(rgb(0x4ADE80))),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_5()
                    .text_size(px(13.0))
                    .text_color(rgb(TEXT_SOFT))
                    .child(div().text_color(rgb(TEXT)).child("Spiral"))
                    .child("File")
                    .child("Edit")
                    .child("View")
                    .child("Tab")
                    .child("Blocks")
                    .child("AI")
                    .child("Drive")
                    .child("Window")
                    .child("Help"),
            )
            .child(
                div()
                    .ml_auto()
                    .mr_auto()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(340.0))
                    .h(px(28.0))
                    .rounded_md()
                    .bg(rgb(SURFACE2))
                    .text_size(px(12.0))
                    .text_color(rgb(TEXT_MUTED))
                    .child("Search sessions, agents, files…"),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(0x4ADE80))
                    .child("● stream healthy"),
            )
    }

    fn tabs_panel(&self) -> impl IntoElement {
        let repo = fleet(&self.items)
            .first()
            .map(|r| r.repo.clone())
            .unwrap_or_else(|| "no repo".into());
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .w(px(240.0))
            .h_full()
            .p(px(12.0))
            .bg(rgb(SURFACE1))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(TEXT_MUTED))
                    .child("Search tabs… ＋"),
            );

        for (i, tab) in self.tabs.iter().enumerate() {
            let active = i == self.active;
            let mut card = div()
                .flex()
                .flex_col()
                .gap_1()
                .p(px(10.0))
                .rounded_md()
                .bg(rgb(if active { SURFACE2 } else { SURFACE1 }));
            if active {
                // The one gold element in this view: the selected tab's edge.
                card = card.border_l(px(3.0)).border_color(rgb(GOLD));
            }
            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .text_size(px(13.0))
                    .text_color(rgb(TEXT))
                    .child(format!("● {tab}"))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("⌘{}", i + 1)),
                    ),
            );
            if active {
                card = card.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(format!("⎇ {repo}")),
                );
            }
            panel = panel.child(card);
        }
        panel
    }

    fn work_item_row(&self) -> impl IntoElement {
        let Some(view) = self.items.first() else {
            return div().child("No work items");
        };
        let issue = view
            .item
            .as_ref()
            .map(|i| format!("{}/{}#{}", i.owner, i.repo, i.issue))
            .unwrap_or_else(|| "—".into());
        let (glyph, label) = match view.state {
            Some(ItemState::Queued) => ("○", "queued"),
            Some(ItemState::Building) => ("●", "building"),
            Some(ItemState::Verifying) => ("●", "verifying"),
            Some(ItemState::ReviewPending) => ("○", "review pending"),
            Some(ItemState::Merged) => ("✓", "merged"),
            Some(ItemState::Released) => ("✓", "released"),
            Some(ItemState::Parked) => ("⚡", "parked"),
            Some(ItemState::Failed) => ("⚡", "failed"),
            _ => ("○", "seen"),
        };
        // Status is glyph + label; only the building glyph is gold.
        let glyph_color = if matches!(view.state, Some(ItemState::Building)) {
            GOLD
        } else if matches!(view.state, Some(ItemState::Merged | ItemState::Released)) {
            0x4ADE80
        } else {
            TEXT_MUTED
        };
        let title = view
            .item
            .as_ref()
            .map(|i| format!("Work item {}", i.issue))
            .unwrap_or_else(|| "Work item".into());

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .h(px(32.0))
            .px(px(14.0))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_md()
            .child(
                div()
                    .w(px(16.0))
                    .text_size(px(14.0))
                    .text_color(rgb(glyph_color))
                    .child(glyph),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .child(div().text_size(px(13.0)).child(title))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_MUTED))
                            .child(issue),
                    ),
            )
            .child(
                div()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(BORDER))
                    .text_size(px(11.0))
                    .text_color(rgb(TEXT_SOFT))
                    .child(label),
            )
    }

    fn work_items(&self) -> impl IntoElement {
        let agents = fleet(&self.items).len();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(18.0))
                    .py(px(14.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .text_color(rgb(TEXT))
                            .child("Work items"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("{agents} repo · 1 item")),
                    ),
            )
            .child(div().h(px(1.0)).bg(rgb(BORDER)))
            .child(
                div()
                    .p(px(14.0))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(self.work_item_row()),
            )
    }
}

impl Render for Shell {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .text_color(rgb(TEXT))
            .child(self.title_bar())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .child(self.tabs_panel())
                    .child(div().w(px(1.0)).h_full().bg(rgb(BORDER)))
                    .child(self.work_items()),
            )
    }
}

fn main() {
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|_| Shell::new()),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
