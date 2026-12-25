//! The Kite frame "Main — New agent conversation"
//! (`033311f9-67a0-4ab1-ba4f-0abb792a1e0e`): the main window.
//!
//! What the frame draws but the app cannot know is an `Option` here. The
//! preview fills every one, so its picture is the whole frame; the window
//! leaves out what would be untrue, such as a credit balance.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, px, rgb, SharedString};

use crate::kit::{compact_button, mono_chip, mono_chip_with, ButtonKind, SessionTab};
use crate::shell::{
    acts, card_list, inert, tabs_panel, title_bar, Chrome, Field, OnAction, PaneScroll, PaneView,
    SearchText, ShellAction, TitleBarStatus, WorkingTree,
};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_SIZE, CODE_SIZE, ERROR, FONT_DISPLAY, FONT_MONO, FONT_UI,
    GOLD400, GROUND, HEADING_WEIGHT, LABEL_SIZE, MICRO_SIZE, RADIUS_LG, RADIUS_MD, SPACE_S1,
    SPACE_S2, SPACE_S4, SUCCESS, SURFACE1, TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_SIZE, TITLE_WEIGHT,
    WARNING,
};

const NAME: &str = "New agent conversation";
const PLACEHOLDER: &str =
    "Ask Spiral anything e.g. Help me debug why my Python tests are failing in CI";

/// What the screen shows.
#[derive(Clone, Default)]
pub struct View {
    pub tree: Option<WorkingTree>,
    pub prompt: SearchText,
    /// Where ← ESC leads.
    pub back: SharedString,
    /// How many updates the changelog card counts.
    pub updates: Option<u32>,
    /// The credit top-up on offer, once the account has run out.
    pub top_up: Option<SharedString>,
    /// What the last action has to say: a title and a sentence.
    pub notice: Option<(SharedString, SharedString)>,
    /// The conversation so far; `None` before the first prompt.
    pub talk: Option<Rc<PaneView>>,
    /// A reply is on its way.
    pub replying: bool,
}

/// The tabs panel and the conversation beside it, below the title bar.
pub fn new_agent_conversation(view: &View, scroll: &PaneScroll, on: &OnAction) -> impl IntoElement {
    let title = view.talk.as_ref().map(|talk| talk.title.as_str());
    let branch = view.tree.as_ref().and_then(|tree| tree.branch.clone());
    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h(px(0.0))
        .font_family(FONT_UI)
        .text_color(rgb(TEXT))
        .child(tabs_panel(
            &SessionTab {
                title: format!("● {}", title.map_or_else(|| NAME.to_string(), tab_title)).into(),
                shortcut: "⌘1".into(),
                detail: branch.map(|branch| format!("⎇ {branch}").into()),
            },
            &SessionTab {
                title: "⚙ Settings".into(),
                shortcut: "⌘2".into(),
                detail: None,
            },
            on,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .child(header(&view.back, title.unwrap_or(NAME), on))
                .child(match &view.talk {
                    Some(talk) => talking(talk, view, scroll, on).into_any_element(),
                    None => start(view, on).into_any_element(),
                })
                .child(composer(view, on)),
        )
}

/// The tab card has room for this much of a prompt.
fn tab_title(title: &str) -> String {
    const ROOM: usize = 20;
    match title.char_indices().nth(ROOM) {
        Some((at, _)) => format!("{}…", title[..at].trim_end()),
        None => title.to_string(),
    }
}

fn header(back: &SharedString, title: &str, on: &OnAction) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(12.0))
        .h(px(36.0))
        .px(px(SPACE_S4))
        .border_b_1()
        .border_color(rgb(BORDER))
        .text_size(px(LABEL_SIZE))
        .text_color(rgb(TEXT_MUTED))
        .child(acts(
            "leave-conversation",
            on,
            ShellAction::LeaveConversation,
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(3.0))
                .child("←")
                .child(
                    div()
                        .text_size(px(MICRO_SIZE))
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_color(rgb(TEXT_SOFT))
                        .child("ESC"),
                )
                .child(format!("for {back}")),
        ))
        .child(
            div()
                .mx_auto()
                .min_w(px(0.0))
                .truncate()
                .text_color(rgb(TEXT_SOFT))
                .child(format!("▣ {title}")),
        )
        .child("⋮")
}

/// The conversation so far, as the Terminal blocks frame's cards.
fn talking(
    talk: &Rc<PaneView>,
    view: &View,
    scroll: &PaneScroll,
    on: &OnAction,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .child(card_list(talk.clone(), scroll, 48.0))
        .when_some(view.notice.clone(), |talking, said| {
            talking.child(
                div()
                    .flex_shrink_0()
                    .px(px(48.0))
                    .pb(px(SPACE_S4))
                    .child(notice(said, on)),
            )
        })
}

fn notice((title, body): (SharedString, SharedString), on: &OnAction) -> impl IntoElement {
    card().child(message(title, body)).child(acts(
        "close-notice",
        on,
        ShellAction::CloseNotice,
        div().text_color(rgb(TEXT_MUTED)).child("✕"),
    ))
}

/// The empty conversation: what it is, what is new, and how to begin.
fn start(view: &View, on: &OnAction) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .justify_end()
        .flex_1()
        .min_h(px(0.0))
        .overflow_hidden()
        .py(px(32.0))
        .px(px(48.0))
        .child(
            div()
                .font_family(FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(TITLE_SIZE))
                .line_height(px(28.0))
                .child("▣ New Spiral Agent conversation"),
        )
        .child(
            div()
                .mt(px(6.0))
                .text_size(px(CODE_SIZE))
                .line_height(px(16.0))
                .text_color(rgb(TEXT_SOFT))
                .child("Send a prompt below to start a new conversation"),
        )
        .child(
            card()
                .text_size(px(LABEL_SIZE))
                .line_height(px(17.0))
                .text_color(rgb(TEXT_SOFT))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(3.0))
                        .child("›")
                        .child(
                            div()
                                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                                .text_color(rgb(TEXT))
                                .child("Latest updates"),
                        )
                        .when_some(view.updates, |line, updates| {
                            line.child(format!("{updates} updates"))
                        }),
                )
                .child(acts(
                    "changelog",
                    on,
                    ShellAction::OpenChangelog,
                    "View changelog ↗",
                )),
        )
        .child(
            div()
                .mt(px(14.0))
                .text_size(px(LABEL_SIZE))
                .line_height(px(22.0))
                .text_color(rgb(TEXT_SOFT))
                .child(div().child("⌘↵ start a new agent conversation"))
                .child(div().child("⌘⇧↵ start a new cloud agent conversation")),
        )
        .when_some(view.notice.clone(), |start, said| {
            start.child(notice(said, on))
        })
        .when_some(view.top_up.clone(), |start, top_up| {
            start.child(
                card()
                    .child(message(
                        "ⓘ Out of credits".into(),
                        "Add more credits to your account to continue using the Spiral Agent."
                            .into(),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(SPACE_S2))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .min_w(px(150.0))
                                    .py(px(7.0))
                                    .px(px(12.0))
                                    .rounded(px(RADIUS_MD))
                                    .border_1()
                                    .border_color(rgb(BORDER_STRONG))
                                    .text_size(px(LABEL_SIZE))
                                    .line_height(px(15.0))
                                    .text_color(rgb(TEXT_SOFT))
                                    .child(top_up)
                                    .child("⌄"),
                            )
                            .child(compact_button("Buy".into(), ButtonKind::Primary, 14.0, 7.0))
                            .child(div().text_color(rgb(TEXT_MUTED)).child("✕")),
                    ),
            )
        })
}

fn card() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(SPACE_S4))
        .w_full()
        .mt(px(SPACE_S4))
        .py(px(14.0))
        .px(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
}

fn message(title: SharedString, body: SharedString) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(0.0))
        .child(
            div()
                .text_size(px(CODE_SIZE))
                .line_height(px(18.0))
                .font_weight(gpui::FontWeight(HEADING_WEIGHT as f32))
                .child(title),
        )
        .child(
            div()
                .text_size(px(LABEL_SIZE))
                .line_height(px(16.0))
                .text_color(rgb(TEXT_MUTED))
                .child(body),
        )
}

fn composer(view: &View, on: &OnAction) -> impl IntoElement {
    let empty = view.prompt.text.is_empty();
    let prompt = match (empty, view.prompt.active) {
        (true, _) => PLACEHOLDER.to_string(),
        (false, true) => format!("{}▏", view.prompt.text),
        (false, false) => view.prompt.text.clone(),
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
                .line_height(px(13.0))
                .text_color(rgb(TEXT_MUTED))
                .child("? for help")
                .child("/ for commands")
                .child("& send task to the cloud")
                .child("⌘Y open conversation"),
        )
        .child(acts(
            "prompt",
            on,
            ShellAction::Edit(Field::Prompt),
            div()
                .w_full()
                .border_l_2()
                .border_color(rgb(GOLD400))
                .pl(px(10.0))
                .font_family(FONT_MONO)
                .text_size(px(CODE_SIZE))
                .line_height(px(17.0))
                .text_color(rgb(if empty { TEXT_MUTED } else { TEXT }))
                .child(prompt),
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(SPACE_S2))
                .mt(px(12.0))
                .when_some(view.tree.as_ref(), |chips, tree| {
                    chips
                        .child(mono_chip(format!("▣ {}", tree.path).into()))
                        .when_some(tree.branch.as_ref(), |chips, branch| {
                            chips.child(mono_chip(format!("⎇ {branch}").into()))
                        })
                        .child(mono_chip_with(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(6.0))
                                .child(format!("{} •", tree.files))
                                .child(
                                    div()
                                        .text_color(rgb(SUCCESS))
                                        .child(format!("+{}", tree.added)),
                                )
                                .child(
                                    div()
                                        .text_color(rgb(ERROR))
                                        .child(format!("-{}", tree.removed)),
                                ),
                        ))
                })
                .child(mono_chip("A⌃".into()))
                .when(view.replying, |chips| {
                    chips.child(div().ml_auto().child(acts(
                        "stop-reply",
                        on,
                        ShellAction::StopReply,
                        compact_button("Stop ⌘.".into(), ButtonKind::Secondary, 12.0, 4.0),
                    )))
                })
                .when(view.top_up.is_some(), |chips| {
                    chips.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(SPACE_S1))
                            .ml_auto()
                            .text_size(px(CAPTION_SIZE))
                            .text_color(rgb(WARNING))
                            .child("⚠ Out of credits")
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                                    .child("Add credits"),
                            ),
                    )
                }),
        )
}

/// Snapshot subject: the whole frame, with its own content.
pub struct Preview;

impl Render for Preview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let view = View {
            tree: Some(WorkingTree {
                path: "~/repositories".into(),
                branch: Some("master".into()),
                files: 29,
                added: 996,
                removed: 104,
            }),
            back: "terminal".into(),
            updates: Some(4),
            top_up: Some("$10 / 555 credits".into()),
            ..View::default()
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .child(title_bar(
                Chrome::Drawn,
                Some(TitleBarStatus::Diff {
                    added: 996,
                    removed: 104,
                }),
                &SearchText::default(),
                &inert(),
            ))
            .child(new_agent_conversation(
                &view,
                &PaneScroll::default(),
                &inert(),
            ))
    }
}
