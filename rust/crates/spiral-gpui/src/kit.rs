//! Component kit v1 (SPR-2589). Screens compose these; they never style raw.
//!
//! Colors, radii, spacing and type sizes use the generated theme. A few
//! component geometry values are fixed constants documented in the PR
//! (row 32, row content padding 14, live edge 3, glyph slot 16, tab
//! selection edge 3, switch 40/23/19/2, 1px hairlines).
//! One gold element per view: `Button::primary`, `Toggle` on, or a live
//! row's left edge — never more than one per view. A live row's glyph is
//! neutral so the edge is its only gold.

use gpui::prelude::*;
use gpui::{div, px, rgb, SharedString};

use crate::theme::{
    BODY_SIZE, BORDER, BORDER_STRONG, CAPTION_SIZE, CODE_SIZE, FONT_DISPLAY, FONT_MONO, FONT_UI,
    GOLD400, HEADING_SIZE, LABEL_SIZE, LABEL_WEIGHT, ON_GOLD, RADIUS_LG, RADIUS_MD, RADIUS_SM,
    SPACE_S1, SPACE_S2, SPACE_S3, SPACE_S4, SURFACE1, SURFACE2, TEXT, TEXT_MUTED, TEXT_SOFT,
    TITLE_WEIGHT, WARNING,
};

/// A flat surface panel: hairline border, 12px radius, 16px padding.
pub fn panel(title: Option<SharedString>, body: impl IntoElement) -> impl IntoElement {
    let mut panel = div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S2))
        .p(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1));
    if let Some(title) = title {
        panel = panel.child(
            div()
                .font_family(FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(HEADING_SIZE))
                .text_color(rgb(TEXT))
                .child(title),
        );
    }
    panel.child(body)
}

/// A tab card in the left panel. Selection is a neutral edge; gold is
/// reserved for live status.
pub fn tab_card(
    title: SharedString,
    shortcut: SharedString,
    detail: Option<SharedString>,
    active: bool,
) -> impl IntoElement {
    let mut card = div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S1))
        .p(px(SPACE_S3))
        .rounded(px(RADIUS_MD))
        .bg(rgb(if active { SURFACE2 } else { SURFACE1 }))
        .border_l(px(3.0))
        .border_color(rgb(if active { BORDER_STRONG } else { BORDER }));
    card = card.child(
        div()
            .flex()
            .flex_row()
            .justify_between()
            .font_family(FONT_UI)
            .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
            .text_size(px(CODE_SIZE))
            .text_color(rgb(TEXT))
            .child(title)
            .child(
                div()
                    .font_family(FONT_MONO)
                    .text_size(px(CAPTION_SIZE))
                    .text_color(rgb(TEXT_MUTED))
                    .child(shortcut),
            ),
    );
    if let Some(detail) = detail {
        card = card.child(
            div()
                .font_family(FONT_UI)
                .text_size(px(CAPTION_SIZE))
                .text_color(rgb(TEXT_MUTED))
                .child(detail),
        );
    }
    card
}

/// One work item, 32px row: glyph, title, meta, state label.
pub fn work_item_row(
    glyph: SharedString,
    glyph_color: u32,
    title: SharedString,
    meta: SharedString,
    state: SharedString,
    live: bool,
) -> impl IntoElement {
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .h(px(32.0))
        .border_b_1()
        .border_color(rgb(BORDER));
    if live {
        row = row.child(div().w(px(3.0)).h_full().bg(rgb(GOLD400)));
    }
    row.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(SPACE_S3))
            .px(px(14.0))
            .flex_1()
            .child(
                div()
                    .w(px(SPACE_S4))
                    .font_family(FONT_UI)
                    .text_size(px(BODY_SIZE))
                    .text_color(rgb(if live { TEXT_SOFT } else { glyph_color }))
                    .child(glyph),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
                            .text_size(px(CODE_SIZE))
                            .child(title),
                    )
                    .child(
                        div()
                            .font_family(FONT_MONO)
                            .text_size(px(CAPTION_SIZE))
                            .text_color(rgb(TEXT_MUTED))
                            .child(meta),
                    ),
            )
            .child(label_badge(state, TEXT_SOFT)),
    )
}

/// Label-only status chip, for rows that already show the glyph.
pub fn label_badge(label: SharedString, color: u32) -> impl IntoElement {
    div()
        .px(px(SPACE_S2))
        .py(px(SPACE_S1))
        .rounded(px(RADIUS_SM))
        .border_1()
        .border_color(rgb(BORDER))
        .font_family(FONT_MONO)
        .text_size(px(CAPTION_SIZE))
        .text_color(rgb(color))
        .child(label)
}

/// Status is always glyph + label; the caller passes both together.
pub fn state_badge(glyph: SharedString, label: SharedString, color: u32) -> impl IntoElement {
    div()
        .px(px(SPACE_S2))
        .py(px(SPACE_S1))
        .rounded(px(RADIUS_SM))
        .border_1()
        .border_color(rgb(BORDER))
        .font_family(FONT_MONO)
        .text_size(px(CAPTION_SIZE))
        .text_color(rgb(color))
        .child(glyph)
        .child(" ")
        .child(label)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

/// Text button. `Primary` is the screen's gold element.
pub fn button(label: SharedString, kind: ButtonKind) -> impl IntoElement {
    let mut button = div()
        .px(px(SPACE_S3))
        .py(px(SPACE_S2))
        .rounded(px(RADIUS_MD))
        .font_family(FONT_UI)
        .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
        .text_size(px(LABEL_SIZE));
    match kind {
        ButtonKind::Primary => {
            button = button.bg(rgb(GOLD400)).text_color(rgb(ON_GOLD));
        }
        ButtonKind::Secondary => {
            button = button
                .border_1()
                .border_color(rgb(BORDER_STRONG))
                .text_color(rgb(TEXT));
        }
        ButtonKind::Ghost => {
            button = button.text_color(rgb(TEXT_SOFT));
        }
        ButtonKind::Danger => {
            button = button
                .border_1()
                .border_color(rgb(BORDER_STRONG))
                .text_color(rgb(crate::theme::ERROR));
        }
    }
    button.child(label)
}

/// A switch. `on` is the gold element when enabled.
pub fn toggle(on: bool) -> impl IntoElement {
    let track = div()
        .w(px(40.0))
        .h(px(23.0))
        .p(px(2.0))
        .rounded(px(RADIUS_LG))
        .flex()
        .items_center()
        .bg(rgb(if on { GOLD400 } else { BORDER_STRONG }));
    let track = if on {
        track.justify_end()
    } else {
        track.justify_start()
    };
    track.child(div().size(px(19.0)).rounded_full().bg(rgb(TEXT)))
}

/// A settings row: label, optional description, and the control on the right.
pub fn settings_row(
    label: SharedString,
    description: Option<SharedString>,
    control: impl IntoElement,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(SPACE_S4))
        .py(px(SPACE_S3))
        .border_b_1()
        .border_color(rgb(BORDER))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .child(
                    div()
                        .font_family(FONT_UI)
                        .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
                        .text_size(px(CODE_SIZE))
                        .child(label),
                )
                .when_some(description, |col, description| {
                    col.child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(CAPTION_SIZE))
                            .text_color(rgb(TEXT_MUTED))
                            .child(description),
                    )
                }),
        )
        .child(control)
}

/// An inline composer chip: path, branch, diff or state.
pub fn composer_chip(glyph: SharedString, text: SharedString, warning: bool) -> impl IntoElement {
    div()
        .px(px(SPACE_S2))
        .py(px(SPACE_S1))
        .rounded(px(RADIUS_SM))
        .border_1()
        .border_color(rgb(BORDER))
        .font_family(crate::theme::FONT_MONO)
        .text_size(px(CAPTION_SIZE))
        .text_color(rgb(if warning { WARNING } else { TEXT_SOFT }))
        .child(glyph)
        .child(" ")
        .child(text)
}
