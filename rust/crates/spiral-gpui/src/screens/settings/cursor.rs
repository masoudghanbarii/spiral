//! Where Tab has put the keyboard on a tab of the Settings window, and the
//! ring that shows it.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{canvas, div, rgb, Div, ScrollHandle};

use crate::look::px;
use crate::shell::ShellAction;
use crate::theme::{GOLD400, RADIUS_MD};

#[derive(Clone, Default)]
pub struct Cursor {
    /// What Enter does.
    pub at: Option<ShellAction>,
    /// Set by the key that moved it: the page scrolls to it once.
    pub follow: Rc<Cell<bool>>,
    /// The open tab's scroll.
    pub scroll: ScrollHandle,
}

impl Cursor {
    /// `content`, ringed while the keyboard stands on `action`. The ring lies
    /// over it, so nothing moves.
    pub(super) fn ring(&self, action: ShellAction, content: impl IntoElement) -> Div {
        let ring = (self.at.as_ref() == Some(&action)).then(|| {
            let (follow, scroll) = (self.follow.clone(), self.scroll.clone());
            let into_view = canvas(
                move |bounds, window, _| {
                    if !follow.replace(false) {
                        return;
                    }
                    let shown = scroll.bounds();
                    let mut offset = scroll.offset();
                    if bounds.bottom() > shown.bottom() {
                        offset.y -= bounds.bottom() - shown.bottom();
                    } else if bounds.top() < shown.top() {
                        offset.y += shown.top() - bounds.top();
                    } else {
                        return;
                    }
                    scroll.set_offset(offset);
                    window.refresh();
                },
                |_, _, _, _| {},
            );
            div()
                .absolute()
                .inset_0()
                .rounded(px(RADIUS_MD))
                .border_2()
                .border_color(rgb(GOLD400))
                .debug_selector(|| "keyboard-ring".into())
                .child(into_view.size_full())
        });
        div().relative().child(content).children(ring)
    }
}
