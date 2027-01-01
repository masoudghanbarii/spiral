//! The find line over the Terminal's blocks: the words looked for, which
//! match is shown, and the way to the next.

use gpui::prelude::*;
use gpui::{div, rgb};

use crate::kit::press::Feel;
use crate::kit::{compact_button, ButtonKind};
use crate::look::px;
use crate::shell::{
    acts, acts_clicked, clicked_on, tipped, Field, OnAction, SearchText, ShellAction,
};
use crate::theme::{BORDER, FONT_MONO, LABEL_SIZE, RADIUS_MD, SURFACE1, TEXT, TEXT_MUTED};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Previous,
    Next,
    Close,
}

/// What the line shows.
#[derive(Clone, Default)]
pub struct View {
    pub words: SearchText,
    /// Looking in the selected blocks only.
    pub in_block: bool,
    /// Which match is shown, and out of how many; or why there is none.
    pub said: String,
}

pub fn find_bar(view: &View, on: &OnAction) -> impl IntoElement {
    let button = |id: &'static str, label: &'static str, tip: &'static str, act: Act| {
        let content = compact_button(label.into(), ButtonKind::Secondary, 10.0, 4.0);
        let press = ShellAction::Find(act);
        div().debug_selector(move || id.into()).child(tipped(
            id,
            tip,
            acts(id, on, press, Feel::Fitted(RADIUS_MD), content),
        ))
    };
    let hint = if view.in_block {
        "Find in the selected blocks"
    } else {
        "Find in the Terminal"
    };
    div()
        .debug_selector(|| "find-bar".into())
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(32.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .text_size(px(LABEL_SIZE))
        .child(
            div().flex_1().min_w(px(0.0)).child({
                let (words, measure) = view.words.measured(hint, true);
                acts_clicked(
                    "find-words",
                    on,
                    measure,
                    clicked_on(Field::Find),
                    div()
                        .font_family(FONT_MONO)
                        .text_color(rgb(TEXT))
                        .truncate()
                        .child(words),
                )
            }),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_color(rgb(TEXT_MUTED))
                .child(view.said.clone()),
        )
        .child(button(
            "find-previous",
            "↑",
            "Previous match (⇧⏎)",
            Act::Previous,
        ))
        .child(button("find-next", "↓", "Next match (⏎)", Act::Next))
        .child(button("find-close", "✕", "Close find (esc)", Act::Close))
}
