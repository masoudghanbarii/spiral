//! The Terminal's and the conversation's blocks, with the button that jumps
//! to the end of the block that runs out of sight.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, AnyElement};

use crate::kit::press::Feel;
use crate::kit::{compact_button, ButtonKind};
use crate::look::{self, px};
use crate::shell::{acts, card_list, tipped, OnAction, PaneScroll, PaneView, ShellAction};
use crate::theme::RADIUS_MD;

/// The list, and over its foot the jump button while a block is cut off.
pub(crate) fn block_list(
    view: Rc<PaneView>,
    scroll: &PaneScroll,
    pad: f32,
    on: &OnAction,
) -> AnyElement {
    let cut = scroll.cut_card().filter(|_| look::current().jump);
    let button = cut.map(|card| {
        let label = compact_button("↓ Bottom of block".into(), ButtonKind::Secondary, 12.0, 6.0);
        let press = ShellAction::JumpToBottom(card);
        let button = acts("jump-to-bottom", on, press, Feel::Fitted(RADIUS_MD), label);
        div()
            .absolute()
            .right(px(pad))
            .bottom(px(8.0))
            .debug_selector(|| "jump-to-bottom".into())
            .child(tipped(
                "jump-to-bottom",
                "Jump to the bottom of this block",
                button,
            ))
    });
    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .child(card_list(view, scroll, pad))
        .children(button)
        .into_any_element()
}
