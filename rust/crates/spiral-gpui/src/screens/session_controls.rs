//! What the session screen's chips open: a picker over the prompt bar, and
//! the panel of uncommitted changes. No Kite frame draws either, so both
//! are the logo menu's card and the diff pane's cards.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, rgb, SharedString};

use crate::kit::press::Feel;
use crate::kit::{compact_button, loader, ButtonKind};
use crate::look::px;
use crate::session::{Act, Menu};
use crate::shell::{acts, card_list, tipped, OnAction, PaneScroll, PaneView, ShellAction};
use crate::theme::{
    ALPHA_DISABLED, ALPHA_GOLD_WASH, BORDER, BORDER_STRONG, CAPTION_SIZE, FONT_UI, GOLD400, GROUND,
    LABEL_SIZE, RADIUS_CONTROL, RADIUS_LG, SPACE_S2, SPACE_S4, SURFACE1, TEXT, TEXT_MUTED,
};

/// A picker that is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picker {
    pub menu: Menu,
    pub rows: Vec<Row>,
    /// The row ↑, ↓ and ⏎ are on.
    pub selected: usize,
    /// An empty list, an error or why nothing can be picked.
    pub said: Option<SharedString>,
}

/// One choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub label: SharedString,
    pub note: SharedString,
    /// It is the one in use.
    pub current: bool,
    /// What a pick does, or why it cannot.
    pub act: Result<Act, SharedString>,
}

fn title(menu: Menu) -> &'static str {
    match menu {
        Menu::Folder => "Folder",
        Menu::Branch => "Branch",
        Menu::Agent => "Coding agent",
        Menu::Thinking => "Thinking",
    }
}

/// The picker, `left` from the window's edge, above the chips. A press
/// beside it closes it.
pub fn picker(view: &Picker, left: f32, on: &OnAction) -> impl IntoElement {
    let close = on.clone();
    let rows = view.rows.iter().enumerate().map(|(at, row)| {
        let mark = if row.current { "●" } else { "○" };
        let note = match &row.act {
            Err(why) if row.note.is_empty() && view.said.as_ref() != Some(why) => why.clone(),
            _ => row.note.clone(),
        };
        let line = div()
            .debug_selector(move || format!("pick-{at}"))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(SPACE_S2))
            .px(px(SPACE_S4))
            .py(px(SPACE_S2))
            .rounded(px(RADIUS_CONTROL))
            .when(at == view.selected, |line| {
                line.bg(rgb(GOLD400).opacity(ALPHA_GOLD_WASH))
            })
            .when(row.act.is_err(), |line| line.opacity(ALPHA_DISABLED))
            .child(div().flex_shrink_0().child(mark))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w(px(0.0))
                    .child(div().truncate().child(row.label.clone()))
                    .when(!note.is_empty(), |words| {
                        words.child(
                            div()
                                .text_size(px(CAPTION_SIZE))
                                .text_color(rgb(TEXT_MUTED))
                                .child(note),
                        )
                    }),
            );
        acts(
            ("pick", at),
            on,
            ShellAction::PickRow(at),
            Feel::Fitted(RADIUS_CONTROL),
            line,
        )
    });
    gpui::deferred(
        div()
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                close(ShellAction::Session(Act::Close), window, cx)
            })
            .child(
                div()
                    .absolute()
                    .left(px(left))
                    .bottom(px(56.0))
                    .w(px(360.0))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .py(px(SPACE_S2))
                    .rounded(px(RADIUS_LG))
                    .border_1()
                    .border_color(rgb(BORDER_STRONG))
                    .bg(rgb(SURFACE1))
                    .font_family(FONT_UI)
                    .text_size(px(LABEL_SIZE))
                    .text_color(rgb(TEXT))
                    .debug_selector(|| "picker".into())
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .px(px(SPACE_S4))
                            .pb(px(SPACE_S2))
                            .text_size(px(CAPTION_SIZE))
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("{} · ↑↓ ⏎ · Esc closes", title(view.menu))),
                    )
                    .when_some(view.said.clone(), |card, said| {
                        card.child(
                            div()
                                .px(px(SPACE_S4))
                                .pb(px(SPACE_S2))
                                .text_color(rgb(TEXT_MUTED))
                                .child(said),
                        )
                    })
                    .child(
                        div()
                            .id("picker-rows")
                            .flex()
                            .flex_col()
                            .max_h(px(260.0))
                            .overflow_y_scroll()
                            .children(rows),
                    ),
            ),
    )
}

/// The changes panel's state.
#[derive(Clone)]
pub enum Changes {
    Reading,
    Failed(SharedString),
    /// The cards, the count, and the new files too many to show.
    Read {
        view: Rc<PaneView>,
        hidden: usize,
    },
}

/// The uncommitted changes, beside the session.
pub fn changes_panel(
    changes: &Changes,
    scroll: &PaneScroll,
    width: f32,
    on: &OnAction,
) -> impl IntoElement {
    let said = |words: SharedString| {
        div()
            .flex_1()
            .p(px(SPACE_S4))
            .text_color(rgb(TEXT_MUTED))
            .child(words)
            .into_any_element()
    };
    let (summary, body) = match changes {
        Changes::Reading => (
            SharedString::default(),
            loader::loading_panel(
                loader::draw("changes-loading", loader::LARGE, TEXT),
                "Reading the changes…",
            )
            .into_any_element(),
        ),
        Changes::Failed(why) => {
            let retry = acts(
                "retry-changes",
                on,
                ShellAction::Session(Act::RetryChanges),
                Feel::Fitted(RADIUS_CONTROL),
                compact_button("Retry".into(), ButtonKind::Secondary, 12.0, 4.0),
            );
            let body = div()
                .flex()
                .flex_col()
                .flex_1()
                .child(
                    div()
                        .p(px(SPACE_S4))
                        .text_color(rgb(TEXT_MUTED))
                        .child(why.clone()),
                )
                .child(
                    div()
                        .flex()
                        .px(px(SPACE_S4))
                        .child(div().debug_selector(|| "retry-changes".into()).child(retry)),
                )
                .into_any_element();
            (SharedString::default(), body)
        }
        Changes::Read { view, hidden } => {
            let body = if view.cards.is_empty() {
                said("No changes since the last commit.".into())
            } else {
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(card_list(view.clone(), scroll, SPACE_S4, None))
                    .when(*hidden > 0, |body| {
                        body.child(
                            div()
                                .p(px(SPACE_S4))
                                .text_color(rgb(TEXT_MUTED))
                                .child(format!("{hidden} more new files are not shown.")),
                        )
                    })
                    .into_any_element()
            };
            (view.subtitle.clone().into(), body)
        }
    };
    div()
        .debug_selector(|| "changes-panel".into())
        .flex()
        .flex_col()
        .flex_shrink_0()
        .w(px(width))
        .h_full()
        .border_l_1()
        .border_color(rgb(BORDER))
        .bg(rgb(GROUND))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .text_color(rgb(TEXT))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .justify_between()
                .gap(px(SPACE_S2))
                .p(px(SPACE_S4))
                .border_b_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .child(format!("Changes {summary}")),
                )
                .child(tipped(
                    "close-changes-tip",
                    "Close changes (Esc)",
                    acts(
                        "close-changes",
                        on,
                        ShellAction::Session(Act::CloseChanges),
                        Feel::Fitted(RADIUS_CONTROL),
                        compact_button("✕".into(), ButtonKind::Secondary, 10.0, 4.0),
                    ),
                )),
        )
        .child(body)
}
