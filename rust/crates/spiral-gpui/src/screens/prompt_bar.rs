//! The bar at the foot of the Terminal and the conversation: a line of
//! hints, the prompt, and chips that tell where it runs.

use gpui::prelude::*;
use gpui::{div, px, rgb};

use crate::kit::{compact_button, mono_chip, ButtonKind};
use crate::shell::{acts, Field, OnAction, SearchText, ShellAction, WorkingTree};
use crate::theme::{
    BORDER, CAPTION_SIZE, CODE_SIZE, FONT_MONO, GOLD400, SPACE_S2, SPACE_S4, SURFACE1, TEXT,
    TEXT_MUTED,
};

pub(super) fn prompt_bar(
    hints: [&'static str; 4],
    placeholder: &'static str,
    prompt: &SearchText,
    field: Field,
    chips: impl IntoElement,
    on: &OnAction,
) -> impl IntoElement {
    let empty = prompt.text.is_empty();
    let words = match (empty, prompt.active) {
        (true, _) => placeholder.to_string(),
        (false, true) => format!("{}▏", prompt.text),
        (false, false) => prompt.text.clone(),
    };
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .pt(px(14.0))
        .px(px(48.0))
        .pb(px(18.0))
        .border_t_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(SPACE_S4))
                .mb(px(10.0))
                .text_size(px(CAPTION_SIZE))
                .line_height(px(14.0))
                .text_color(rgb(TEXT_MUTED))
                .children(hints),
        )
        .child(acts(
            "prompt",
            on,
            ShellAction::Edit(field),
            div()
                .w_full()
                .border_l_2()
                .border_color(rgb(GOLD400))
                .pl(px(10.0))
                .font_family(FONT_MONO)
                .text_size(px(CODE_SIZE))
                .line_height(px(17.0))
                .text_color(rgb(if empty { TEXT_MUTED } else { TEXT }))
                .child(words),
        ))
        .child(chips)
}

/// The row of chips, begun with the folder and its branch.
pub(super) fn tree_chips(tree: Option<&WorkingTree>) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S2))
        .mt(px(12.0))
        .when_some(tree, |chips, tree| {
            chips
                .child(mono_chip(format!("▣ {}", tree.path).into()))
                .when_some(tree.branch.as_ref(), |chips, branch| {
                    chips.child(mono_chip(format!("⎇ {branch}").into()))
                })
        })
}

pub(super) fn stop_button(
    id: &'static str,
    action: ShellAction,
    on: &OnAction,
) -> impl IntoElement {
    div().ml_auto().child(acts(
        id,
        on,
        action,
        compact_button("Stop ⌘.".into(), ButtonKind::Secondary, 12.0, 4.0),
    ))
}
