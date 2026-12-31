//! The Kite frame "Fleet" (`34ccb24c-5434-4319-8d8b-94956219ecfb`): how
//! much is in each stage, and every agent. It stands beside the Fleet
//! sidebar; a click on an agent shows its work items.

use gpui::prelude::*;
use gpui::{div, rgb, SharedString};
use spiral_core::desk::{Overview, OverviewRow};

use crate::kit::press::Feel;
use crate::kit::{colored, line_of, loader, mono_chip, stat_card, Tip};
use crate::look::px;
use crate::shell::{acts, framed_screen, inert, state_parts, Blank, OnAction, ShellAction};
use crate::theme::{
    BORDER, CONTROL_LINE, CONTROL_SIZE, FONT_DISPLAY, FONT_UI, GOLD400, INFO, LABEL_SIZE,
    LABEL_WEIGHT, SECTION_TITLE_LINE, SECTION_TITLE_SIZE, SPACE_S2, SPACE_S6, SUCCESS, SURFACE1,
    TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_LINE, TITLE_SIZE, TITLE_WEIGHT, WARNING,
};

/// One agent's row, ready to paint.
#[derive(Clone)]
struct Row {
    name: SharedString,
    glyph: SharedString,
    color: u32,
    detail: SharedString,
    status: SharedString,
}

fn row_of(row: &OverviewRow) -> Row {
    let (glyph, _, color) = state_parts(row.agent.state, row.agent.usage_limit);
    let item = row.agent.item.as_ref();
    let detail: Vec<String> = [
        row.title.clone(),
        item.map(|item| format!("{}#{}", item.repo, item.issue)),
        row.note.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    Row {
        name: row.agent.name.clone().into(),
        glyph: glyph.into(),
        color,
        detail: detail.join(" · ").into(),
        status: row.status.clone().into(),
    }
}

/// `blank` stands in place of the agents while there are none; `at` is the
/// row the arrows stand on.
pub fn fleet(
    overview: &Overview,
    at: Option<usize>,
    blank: Blank,
    on: &OnAction,
) -> impl IntoElement {
    content(
        overview,
        overview.rows.iter().map(row_of).collect(),
        at,
        blank,
        on,
    )
}

/// A counter that says what it counts.
fn counter(at: usize, count: usize, label: &'static str, color: u32) -> impl IntoElement {
    let tip = [
        "Runs being built now",
        "Runs being checked now",
        "Items waiting for a slot",
        "Pull requests merged today",
        "Runs that stopped and wait for a decision",
    ][at];
    div()
        .id(("fleet-counter", at))
        .debug_selector(move || format!("fleet-counter-{at}"))
        .flex()
        .flex_1()
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
        .child(stat_card(count.to_string().into(), label.into(), color))
}

fn content(
    overview: &Overview,
    rows: Vec<Row>,
    at: Option<usize>,
    blank: Blank,
    on: &OnAction,
) -> impl IntoElement {
    let counts = [
        (overview.building, "building"),
        (overview.verifying, "verifying"),
        (overview.queued, "queued"),
        (overview.parked, "parked"),
    ];
    let summary = std::iter::once(match rows.len() {
        1 => "1 agent".to_string(),
        count => format!("{count} agents"),
    })
    .chain(
        counts
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, stage)| format!("{count} {stage}")),
    )
    .collect::<Vec<_>>()
    .join(" · ");
    let cards = [
        (overview.building, "● building", GOLD400),
        (overview.verifying, "● verifying", INFO),
        (overview.queued, "○ queued", TEXT_SOFT),
        (overview.merged_today, "✓ merged today", SUCCESS),
        (overview.parked, "⚡ parked", WARNING),
    ];
    div()
        .id("fleet-overview")
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .overflow_y_scroll()
        .py(px(28.0))
        .px(px(36.0))
        .font_family(FONT_UI)
        .text_color(rgb(TEXT))
        .child(
            div()
                .font_family(FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(TITLE_SIZE))
                .line_height(px(TITLE_LINE))
                .child("Fleet"),
        )
        .child(
            div()
                .mt(px(6.0))
                .text_size(px(CONTROL_SIZE))
                .line_height(px(CONTROL_LINE))
                .text_color(rgb(TEXT_SOFT))
                .child(summary),
        )
        .child(
            div().flex().flex_row().gap(px(14.0)).mt(px(38.0)).children(
                cards
                    .into_iter()
                    .enumerate()
                    .map(|(at, (count, label, color))| counter(at, count, label, color)),
            ),
        )
        .child(
            div()
                .mt(px(26.0))
                .mb(px(6.0))
                .font_family(FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(SECTION_TITLE_SIZE))
                .line_height(px(SECTION_TITLE_LINE))
                .child("Agents"),
        )
        .when(rows.is_empty(), |page| {
            page.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(SPACE_S2))
                    .text_size(px(LABEL_SIZE))
                    .text_color(rgb(TEXT_MUTED))
                    .when(blank.reading(), |line| {
                        line.child(loader::draw("fleet-loading", loader::INLINE, TEXT))
                    })
                    .child(blank.words()),
            )
        })
        .children(rows.into_iter().enumerate().map(|(index, row)| {
            let tip = format!("Show {}'s work items (↑ ↓, then ⏎)", row.name);
            div()
                .id(("fleet-agent-tip", index))
                .debug_selector(move || format!("fleet-agent-{index}"))
                .when(at == Some(index), |line| {
                    line.bg(rgb(SURFACE1))
                        .debug_selector(move || format!("fleet-agent-picked-{index}"))
                })
                .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone().into())).into())
                .child(acts(
                    ("fleet-agent", index),
                    on,
                    ShellAction::OpenAgent(row.name.to_string()),
                    Feel::Words,
                    agent_row(row),
                ))
        }))
}

fn agent_row(row: Row) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(SPACE_S6))
        .py(px(11.0))
        .border_b_1()
        .border_color(rgb(BORDER))
        .child(
            div()
                .min_w(px(0.0))
                .child(
                    div()
                        .text_size(px(CONTROL_SIZE))
                        .line_height(px(line_of(CONTROL_SIZE, CONTROL_LINE, &row.glyph)))
                        .child(colored(
                            FONT_UI,
                            LABEL_WEIGHT,
                            vec![
                                (row.glyph, row.color),
                                (format!(" {}", row.name).into(), TEXT),
                            ],
                        )),
                )
                .child(
                    div()
                        .mt(px(3.0))
                        .max_w(px(640.0))
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(16.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(row.detail),
                ),
        )
        .child(mono_chip(row.status))
}

/// Snapshot subject: the whole frame, with its own content.
pub struct Preview;

impl Render for Preview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let said = [
            (
                "claude-opus",
                ("●", GOLD400),
                "GPUI shell spike · spiral#131 · feat/gpui-shell",
                "building 03:12",
            ),
            (
                "codex",
                ("●", INFO),
                "Token codegen · spiral#140 · running validator",
                "verifying 01:47",
            ),
            (
                "opencode-glm",
                ("○", TEXT_MUTED),
                "Release gate fix · spiral#122 · waiting for slot",
                "queued",
            ),
            (
                "deepseek-flash",
                ("✓", SUCCESS),
                "Inspector parity · spiral#118 · merged 20:41",
                "idle",
            ),
            (
                "claude-sonnet",
                ("⚡", WARNING),
                "SSH transport · spiral#115 · needs decision",
                "parked",
            ),
        ];
        let rows = said
            .into_iter()
            .map(|(name, (glyph, color), detail, status)| Row {
                name: name.into(),
                glyph: glyph.into(),
                color,
                detail: detail.into(),
                status: status.into(),
            })
            .collect();
        let overview = Overview {
            building: 1,
            verifying: 1,
            queued: 1,
            merged_today: 1,
            parked: 1,
            rows: Vec::new(),
        };
        framed_screen(
            None,
            content(&overview, rows, None, Blank::default(), &inert()),
        )
    }
}
