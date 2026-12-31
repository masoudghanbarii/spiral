//! The Kite frame "Main - New agent conversation"
//! (`033311f9-67a0-4ab1-ba4f-0abb792a1e0e`): the main window.
//!
//! What the frame draws but the app cannot know is an `Option` here. The
//! preview fills every one, so its picture is the whole frame; the window
//! leaves out what would be untrue, such as a credit balance.

use crate::shortcuts::Hints;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, rgb, SharedString};

use super::blocks::block_list;
use super::prompt_bar::{chip_button, prompt_bar, stop_button, tree_chips};
use crate::agent_prefs;
use crate::kit::press::Feel;
use crate::kit::{compact_button, mono_chip, mono_chip_with, ButtonKind};
use crate::look::px;
use crate::session::{Act, Menu};
use crate::shell::tipped;
use crate::shell::{
    acts, framed_screen, inert, message, notice, notice_card, Field, OnAction, PaneScroll,
    PaneView, SearchText, ShellAction, TitleBarStatus, WorkingTree,
};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_SIZE, CODE_SIZE, ERROR, FONT_DISPLAY, FONT_UI, LABEL_SIZE,
    MICRO_SIZE, RADIUS_MD, SPACE_S1, SPACE_S2, SPACE_S4, SUCCESS, TEXT, TEXT_MUTED, TEXT_SOFT,
    TITLE_SIZE, TITLE_WEIGHT, WARNING,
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
    /// The agent the person chose; `None` is the Spiral Agent.
    pub agent: Option<SharedString>,
    /// The thinking level asked of it; `None` is its own.
    pub thinking: Option<SharedString>,
    pub hints: Hints,
    /// A reply is on its way.
    pub replying: bool,
}

/// The conversation, beside the Projects sidebar.
pub fn new_agent_conversation(view: &View, scroll: &PaneScroll, on: &OnAction) -> impl IntoElement {
    let title = view.talk.as_ref().map(|talk| talk.title.as_str());
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .font_family(FONT_UI)
        .text_color(rgb(TEXT))
        .child(header(&view.back, title.unwrap_or(NAME), on))
        .child(match &view.talk {
            Some(talk) => talking(talk, view, scroll, on).into_any_element(),
            None => start(view, on).into_any_element(),
        })
        .child(composer(view, on))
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
        .child(tipped(
            "leave-conversation-tip",
            "Go to the Terminal (Esc)",
            acts(
                "leave-conversation",
                on,
                ShellAction::LeaveConversation,
                Feel::Words,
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
            ),
        ))
        .child(
            div()
                .mx_auto()
                .min_w(px(0.0))
                .truncate()
                .text_color(rgb(TEXT_SOFT))
                .child(format!("▣ {title}")),
        )
        // The frame's ⋮ opens the conversation's own menu; no such menu is
        // drawn yet, so it waits dimmed (issue #3953).
        .child(tipped(
            "conversation-menu-tip",
            "This conversation has no menu yet",
            div().opacity(crate::theme::ALPHA_DISABLED).child("⋮"),
        ))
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
        .child(block_list(talk.clone(), scroll, 48.0, on))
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
                .line_height(px(29.0))
                .child(match &view.agent {
                    Some(name) => format!("▣ New conversation with {name}"),
                    None => "▣ New Spiral Agent conversation".into(),
                }),
        )
        .child(
            div()
                .mt(px(6.0))
                .text_size(px(CODE_SIZE))
                .line_height(px(16.0))
                .text_color(rgb(TEXT_SOFT))
                .child("Send a prompt below to start a new conversation"),
        )
        .when(agent_prefs::current().changelog, |start| {
            start.child(
                notice_card()
                    .debug_selector(|| "latest-updates-card".into())
                    .text_size(px(LABEL_SIZE))
                    .line_height(px(15.0))
                    .text_color(rgb(TEXT_SOFT))
                    // The frame's "› Latest updates" opens them, which the
                    // app holds in the changelog (issue #3953).
                    .child(tipped(
                        "latest-updates-tip",
                        "Open the release notes in your browser",
                        acts(
                            "latest-updates",
                            on,
                            ShellAction::OpenChangelog,
                            Feel::Words,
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
                        ),
                    ))
                    .child(tipped(
                        "changelog-tip",
                        "The same release notes (Help > View Latest Changelog)",
                        acts(
                            "changelog",
                            on,
                            ShellAction::OpenChangelog,
                            Feel::Words,
                            "View changelog ↗",
                        ),
                    )),
            )
        })
        .when(agent_prefs::current().tips, |start| {
            start.child(
                div()
                    .debug_selector(|| "agent-tips".into())
                    .mt(px(14.0))
                    .text_size(px(LABEL_SIZE))
                    .line_height(px(22.0))
                    .text_color(rgb(TEXT_SOFT))
                    .child(div().child(view.hints.send_fresh.clone()))
                    .child(div().child("⌘⇧↵ start a new cloud agent conversation")),
            )
        })
        .when_some(view.notice.clone(), |start, said| {
            start.child(notice(said, on))
        })
        .when_some(view.top_up.clone(), |start, top_up| {
            start.child(
                notice_card()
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

fn composer(view: &View, on: &OnAction) -> impl IntoElement {
    let chips = tree_chips(view.tree.as_ref(), on)
        .when_some(view.tree.as_ref().filter(|tree| tree.git), |chips, tree| {
            chips.child(chip_button(
                "changes-chip",
                "Uncommitted changes: show or hide them",
                Act::ToggleChanges,
                mono_chip_with(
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
                ),
                on,
            ))
        })
        // The frame's "A⌃" chip: which agent answers.
        .child(chip_button(
            "agent-chip",
            "Coding agent: choose who answers (⇧⌘M)",
            Act::Open(Menu::Agent),
            mono_chip(match &view.agent {
                Some(name) => format!("{name}⌃").into(),
                None => "A⌃".into(),
            }),
            on,
        ))
        // How hard it thinks, once the person has said.
        .when_some(view.thinking.clone(), |chips, level| {
            chips.child(chip_button(
                "thinking-chip",
                "How hard the agent thinks: choose (⇧↑ ⇧↓)",
                Act::Open(Menu::Thinking),
                mono_chip(format!("Thinking: {level}").into()),
                on,
            ))
        })
        .when(view.replying, |chips| {
            chips.child(stop_button(
                "stop-reply",
                view.hints.stop.clone(),
                ShellAction::StopReply,
                on,
            ))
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
        });
    prompt_bar(
        [
            "? for help".into(),
            "/ for commands".into(),
            "& send task to the cloud".into(),
            view.hints.details.clone(),
        ],
        PLACEHOLDER,
        &view.prompt,
        Field::Prompt,
        chips,
        on,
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
        framed_preview(Some(TitleBarStatus::Diff {
            added: 996,
            removed: 104,
        }))
    }
}

/// Snapshot subject: the screen once a thinking level is asked for, which no
/// frame draws.
pub struct ThinkingPreview;

impl Render for ThinkingPreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        framed(None, Some("high".into()))
    }
}

/// The frame's own window. The Settings window's frames stand over it.
pub(crate) fn framed_preview(status: Option<TitleBarStatus>) -> gpui::Div {
    framed(status, None)
}

fn framed(status: Option<TitleBarStatus>, thinking: Option<SharedString>) -> gpui::Div {
    let view = View {
        thinking,
        tree: Some(WorkingTree {
            path: "~/repositories".into(),
            git: true,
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
    framed_screen(
        status,
        new_agent_conversation(&view, &PaneScroll::default(), &inert()),
    )
}
