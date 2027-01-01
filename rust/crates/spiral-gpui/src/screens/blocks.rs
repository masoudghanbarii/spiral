//! The Terminal's and the conversation's blocks, with the button that jumps
//! to the end of the block that runs out of sight.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, rgb, AnyElement};

use crate::kit::press::Feel;
use crate::kit::{compact_button, ButtonKind};
use crate::look::{self, px};
use crate::prefs::{self, Switch};
use crate::shell::{acts, card_list, tipped, OnAction, PaneScroll, PaneView, ShellAction};
use crate::theme::{BORDER, CAPTION_SIZE, FONT_MONO, RADIUS_MD, SURFACE1};

/// Far enough into a block that its command line is out of sight.
const HEADER_GONE: f32 = 40.0;

/// The command of the Terminal's block that is being read, once its own line
/// has left the top.
fn sticky_header(view: &PaneView, scroll: &PaneScroll, pad: f32) -> Option<gpui::Div> {
    if view.key != "terminal" || !prefs::on(Switch::StickyHeader) || scroll.into_top() < HEADER_GONE
    {
        return None;
    }
    let card = view.cards.get(scroll.top())?;
    Some(
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .px(px(pad))
            .py(px(6.0))
            .bg(rgb(SURFACE1))
            .border_b_1()
            .border_color(rgb(BORDER))
            .font_family(FONT_MONO)
            .text_size(px(CAPTION_SIZE))
            .truncate()
            // A click here is not one on the block that lies under it.
            .block_mouse_except_scroll()
            .debug_selector(|| "sticky-header".into())
            .child(card.title.clone()),
    )
}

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
        .child(card_list(
            view.clone(),
            scroll,
            pad,
            (view.key == "terminal").then_some(on),
        ))
        .children(sticky_header(&view, scroll, pad))
        .children(button)
        .into_any_element()
}
