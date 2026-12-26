//! The Kite frame "Main - Terminal blocks"
//! (`9678611e-d5ff-46f1-932c-705bb5b939a8`): each command and what it
//! printed is one card.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, px, rgb};

use super::prompt_bar::{prompt_bar, stop_button, tree_chips};
use super::settings::settings_card;
use crate::kit::{block_card, mono_chip, BlockCard, BlockLine, SessionTab};
use crate::shell::{
    card_list, framed, inert, tabs_panel, title_bar, Chrome, Field, OnAction, PaneScroll, PaneView,
    SearchText, ShellAction, WorkingTree,
};
use crate::theme::{
    BORDER, FONT_UI, GOLD400, GOLD600, INFO, SUCCESS, TEXT, TEXT_MUTED, TEXT_SOFT, WARNING,
};

/// What the screen shows.
#[derive(Clone, Default)]
pub struct View {
    /// The folder the next command runs in.
    pub tree: Option<WorkingTree>,
    pub prompt: SearchText,
    pub healthy: Option<bool>,
    /// The commands so far; `None` before the first.
    pub blocks: Option<Rc<PaneView>>,
    pub running: bool,
}

/// The tabs panel's card for the terminal, `busy` while a command runs.
pub fn session_card(tree: Option<&WorkingTree>, busy: bool) -> SessionTab {
    let branch = tree.and_then(|tree| tree.branch.as_deref());
    let title = match (branch, tree) {
        (Some(branch), Some(tree)) => format!("{branch} - {}", tree.path),
        (None, Some(tree)) => tree.path.to_string(),
        _ => "Terminal".to_string(),
    };
    SessionTab {
        glyph: "●".into(),
        title: title.into(),
        busy,
        shortcut: "⌘1".into(),
        detail: branch.map(|branch| format!("⎇ {branch}").into()),
    }
}

pub fn terminal(view: &View, scroll: &PaneScroll, on: &OnAction) -> impl IntoElement {
    let body = match &view.blocks {
        Some(blocks) => card_list(blocks.clone(), scroll, 32.0).into_any_element(),
        None => div().flex_1().into_any_element(),
    };
    layout(
        view,
        body,
        session_card(view.tree.as_ref(), view.running),
        on,
    )
}

fn layout(
    view: &View,
    body: gpui::AnyElement,
    session: SessionTab,
    on: &OnAction,
) -> impl IntoElement {
    let chips = tree_chips(view.tree.as_ref())
        .when_some(view.healthy, |chips, healthy| {
            chips.child(mono_chip(
                if healthy {
                    "● stream healthy"
                } else {
                    "● stream offline"
                }
                .into(),
            ))
        })
        .when(view.running, |chips| {
            chips.child(stop_button("stop-command", ShellAction::StopCommand, on))
        });
    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h(px(0.0))
        .font_family(FONT_UI)
        .text_color(rgb(TEXT))
        .child(tabs_panel(&session, &settings_card(), on))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .child(body)
                .child(prompt_bar(
                    [
                        "? for help",
                        "/ for commands",
                        "⌃R command search",
                        "⌘P command palette",
                    ],
                    "Run a command or ask the agent…",
                    &view.prompt,
                    Field::Command,
                    chips,
                    on,
                )),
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
        let soft = |line: &'static str| BlockLine::Plain(vec![(line.into(), TEXT_SOFT)]);
        let blocks = [
            BlockCard {
                glyph: "●".into(),
                busy: false,
                title: "cargo test -p spiral-core".into(),
                title_color: GOLD400,
                meta: "2.4s · exit 0 · ⎇ master".into(),
                meta_color: TEXT_MUTED,
                border: BORDER,
                lines: vec![
                    soft("running 148 tests"),
                    BlockLine::Plain(vec![
                        ("test result: ok.".into(), SUCCESS),
                        (" 148 passed; 0 failed; finished in 1.92s".into(), TEXT_SOFT),
                    ]),
                ],
            },
            BlockCard {
                glyph: "●".into(),
                busy: false,
                title: "agent: fix CI gate failure #122".into(),
                title_color: GOLD400,
                meta: "⚡ building · 03:12".into(),
                meta_color: WARNING,
                border: GOLD600,
                lines: vec![
                    soft("Reading release gate annotations…"),
                    soft("Editing scripts/ci.sh - token validator path"),
                    BlockLine::Plain(vec![
                        ("● verifying".into(), INFO),
                        (" running design token validation".into(), TEXT_SOFT),
                    ]),
                ],
            },
            BlockCard {
                glyph: "✓".into(),
                busy: false,
                title: "git push origin master".into(),
                title_color: TEXT,
                meta: "0.8s · exit 0".into(),
                meta_color: TEXT_MUTED,
                border: BORDER,
                lines: Vec::new(),
            },
        ];
        let body = div()
            .flex()
            .flex_col()
            .flex_1()
            .pt(px(40.0))
            .px(px(32.0))
            .gap(px(30.0))
            .children(blocks.into_iter().map(block_card))
            .into_any_element();
        let session = session_card(
            Some(&WorkingTree {
                path: "~/repositories".into(),
                branch: Some("master".into()),
                files: 0,
                added: 0,
                removed: 0,
            }),
            false,
        );
        let view = View {
            tree: Some(WorkingTree {
                path: "~/repositories/spiral".into(),
                branch: Some("master".into()),
                files: 0,
                added: 0,
                removed: 0,
            }),
            healthy: Some(true),
            ..View::default()
        };
        framed()
            .child(title_bar(
                Chrome::Drawn,
                None,
                &SearchText::default(),
                &inert(),
            ))
            .child(layout(&view, body, session, &inert()))
    }
}
