//! Component gallery (SPR-2590): every kit component on a labelled grid.
//! This is the snapshot subject and the baseline the owner approves.

use gpui::prelude::*;
use gpui::{div, px, rgb, Context, Render, Window};

use crate::kit::{
    block_card, button, compact_button, composer_chip, label_badge, mono_chip, panel, settings_row,
    state_badge, tab_card, toggle, work_item_child_row, work_item_row, BlockCard, ButtonKind,
};

use crate::theme::{
    BODY_SIZE, BORDER, CAPTION_SIZE, CODE_SIZE, GOLD400, GROUND, HEADING_SIZE, INFO, LABEL_SIZE,
    SPACE_S1, SPACE_S2, SPACE_S3, SPACE_S4, SUCCESS, SURFACE1, TEXT, TEXT_MUTED, TEXT_SOFT,
};

const SHEET_WIDTH: f32 = 1100.0;

pub struct Gallery;

impl Gallery {
    fn section(label: &'static str, content: impl IntoElement) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(SPACE_S3))
            .w(px(SHEET_WIDTH))
            .pb(px(SPACE_S1))
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .font_family(crate::theme::FONT_MONO)
                    .text_size(px(CAPTION_SIZE))
                    .text_color(rgb(TEXT_MUTED))
                    .child(label),
            )
            .child(content)
    }
}

impl Render for Gallery {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(SPACE_S2))
            .p(px(SPACE_S3))
            .size_full()
            .bg(rgb(GROUND))
            .text_color(rgb(TEXT))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(SPACE_S2))
                    .child(
                        div()
                            .font_family(crate::theme::FONT_DISPLAY)
                            .font_weight(gpui::FontWeight(700.0))
                            .text_size(px(HEADING_SIZE))
                            .child("Spiral component gallery"),
                    )
                    .child(
                        div()
                            .text_size(px(CAPTION_SIZE))
                            .text_color(rgb(TEXT_MUTED))
                            .child(
                                "Neutrals first · semantic colour on glyphs only · one gold signal",
                            ),
                    ),
            )
            .child(Self::section(
                "BUTTONS",
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(SPACE_S3))
                    .child(button("Primary action".into(), ButtonKind::Primary))
                    .child(button("Secondary".into(), ButtonKind::Secondary))
                    .child(button("Ghost".into(), ButtonKind::Ghost))
                    .child(button("Danger".into(), ButtonKind::Danger))
                    .child(div().w(px(SPACE_S4)))
                    .child(toggle(true))
                    .child(toggle(false))
                    .child(compact_button(
                        "+ Assign".into(),
                        ButtonKind::Primary,
                        12.0,
                        5.0,
                    ))
                    .child(compact_button(
                        "View diff".into(),
                        ButtonKind::Secondary,
                        14.0,
                        7.0,
                    ))
                    .child(mono_chip("All stages ⌄".into())),
            ))
            .child(Self::section(
                "BLOCKS",
                block_card(BlockCard {
                    glyph: "●".into(),
                    title: "cargo test -p spiral-core".into(),
                    title_color: GOLD400,
                    meta: "2.4s · exit 0".into(),
                    meta_color: TEXT_MUTED,
                    border: BORDER,
                    lines: vec![("test result: ok.".into(), SUCCESS)],
                }),
            ))
            .child(Self::section(
                "STATUS — GLYPH + LABEL",
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(SPACE_S3))
                    .child(state_badge("●".into(), "building".into(), GOLD400))
                    .child(state_badge("●".into(), "verifying".into(), INFO))
                    .child(state_badge("✓".into(), "merged".into(), SUCCESS))
                    .child(state_badge(
                        "⚡".into(),
                        "failed".into(),
                        crate::theme::ERROR,
                    ))
                    // The parked state sleeps (issue #1579): the moon
                    // glyph, the WARNING token, the label — never ⚡.
                    .child(state_badge(
                        "🌙".into(),
                        "parked".into(),
                        crate::theme::WARNING,
                    ))
                    .child(label_badge("queued".into(), TEXT_SOFT)),
            ))
            .child(Self::section(
                "TABS",
                div()
                    .flex()
                    .flex_row()
                    .gap(px(SPACE_S3))
                    .child(div().w(px(320.0)).child(tab_card(
                        "claude-opus".into(),
                        "⌘1".into(),
                        Some("building · spiral#131".into()),
                        true,
                    )))
                    .child(div().w(px(320.0)).child(tab_card(
                        "codex".into(),
                        "⌘2".into(),
                        Some("verifying · spiral#140".into()),
                        false,
                    ))),
            ))
            .child(Self::section(
                "WORK ITEMS",
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    // The expanded row with its drill-down children
                    // (issue #1545): the expander is a direct row
                    // affordance, children paint under it.
                    .child(work_item_row(
                        "●".into(),
                        GOLD400,
                        "GPUI shell spike: window + tabs".into(),
                        "spiral#131 · masoudghanbarii/spiral".into(),
                        "building".into(),
                        None,
                        true,
                        false,
                        true,
                        true,
                        |_, _| {},
                    ))
                    .child(work_item_child_row(
                        "⌄".into(),
                        GOLD400,
                        "attempt 1 · Run started · build".into(),
                        "run 3 · ended 2026-12-24T10:00:41Z".into(),
                    ))
                    .child(work_item_child_row(
                        "⌄".into(),
                        crate::theme::TEXT_SOFT,
                        "attempt 2 · Model fallback · build".into(),
                        "run 3 · started 2026-12-24T10:00:42Z".into(),
                    ))
                    .child(work_item_row(
                        "○".into(),
                        TEXT_MUTED,
                        "Fix release gate token validator".into(),
                        "spiral#122 · masoudghanbarii/spiral".into(),
                        "queued".into(),
                        None,
                        false,
                        false,
                        false,
                        false,
                        |_, _| {},
                    ))
                    // The parked row sleeps (issue #1579): moon glyph,
                    // WARNING token, and one flat dim on the whole row.
                    .child(work_item_row(
                        "🌙".into(),
                        crate::theme::WARNING,
                        "SSH remote device-host transport".into(),
                        "spiral#115 · masoudghanbarii/spiral".into(),
                        "parked".into(),
                        None,
                        false,
                        true,
                        false,
                        false,
                        |_, _| {},
                    )),
            ))
            .child(Self::section(
                "SETTINGS",
                panel(
                    Some("Spiral Agent".into()),
                    div()
                        .flex()
                        .flex_col()
                        .child(settings_row(
                            "Next Command".into(),
                            Some("Suggest the next command".into()),
                            toggle(true),
                        ))
                        .child(settings_row("Auto save".into(), None, toggle(false))),
                ),
            ))
            .child(Self::section(
                "COMPOSER",
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(SPACE_S3))
                    .child(composer_chip("▣".into(), "~/repositories".into(), false))
                    .child(composer_chip("⎇".into(), "master".into(), false))
                    .child(composer_chip("⚠".into(), "Out of credits".into(), true)),
            ))
            .child(Self::section(
                "TYPE",
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(SPACE_S3))
                    .text_size(px(BODY_SIZE))
                    .child("Body 14 Inter")
                    .child(
                        div()
                            .font_family(crate::theme::FONT_MONO)
                            .text_size(px(CODE_SIZE))
                            .child("spiral#131"),
                    )
                    .child(
                        div()
                            .text_size(px(LABEL_SIZE))
                            .text_color(rgb(TEXT_SOFT))
                            .child("Label 12"),
                    )
                    .child(
                        div()
                            .text_size(px(CAPTION_SIZE))
                            .text_color(rgb(TEXT_MUTED))
                            .child("Caption 11"),
                    )
                    .child(
                        div()
                            .px(px(SPACE_S2))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .bg(rgb(SURFACE1))
                            .child("chip"),
                    ),
            ))
    }
}
