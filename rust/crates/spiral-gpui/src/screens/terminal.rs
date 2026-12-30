//! The Kite frame "Main - Terminal blocks"
//! (`9678611e-d5ff-46f1-932c-705bb5b939a8`): each command and what it
//! printed is one card.

use crate::shortcuts::Hints;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, rgb};

use super::blocks::block_list;
use super::find_bar::{find_bar, View as FindView};
use super::prompt_bar::{prompt_bar, stop_button, tree_chips};
use crate::kit::{block_card, mono_chip, BlockCard, BlockLine};
use crate::look::px;
use crate::prefs::{self, Switch};
use crate::shell::tipped;
use crate::shell::{
    framed_screen, inert, Field, OnAction, PaneScroll, PaneView, SearchText, ShellAction,
    WorkingTree,
};
use crate::theme::{
    BORDER, FONT_UI, GOLD400, GOLD600, INFO, LABEL_SIZE, SUCCESS, TEXT, TEXT_MUTED, TEXT_SOFT,
    WARNING,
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
    pub hints: Hints,
    /// The find line, while it is open.
    pub find: Option<FindView>,
}

pub fn terminal(view: &View, scroll: &PaneScroll, on: &OnAction) -> impl IntoElement {
    let body = match &view.blocks {
        Some(blocks) => block_list(blocks.clone(), scroll, 32.0, on),
        None if prefs::on(Switch::HelpBlock) => help_block(),
        None => div().flex_1().into_any_element(),
    };
    layout(view, body, on)
}

/// The message line above the input: empty while it is off, and it keeps its
/// height.
fn hints(view: &View) -> [gpui::SharedString; 4] {
    if !prefs::on(Switch::MessageLine) {
        return Default::default();
    }
    let slash = match prefs::on(Switch::SlashCommands) {
        true => "/ for commands".into(),
        false => Default::default(),
    };
    [
        "? for help".into(),
        slash,
        "⌃R command search".into(),
        view.hints.palette.clone(),
    ]
}

/// What a Terminal with nothing run yet says of itself.
fn help_block() -> gpui::AnyElement {
    let lines = [
        "Type a command and press Return: it runs in your shell, one block each.",
        "⌃R searches the commands run here, and ↑ walks back through them.",
        "Press ? on an empty line for every command of the app.",
    ];
    div()
        .flex_1()
        .py(px(24.0))
        .px(px(32.0))
        .text_size(px(LABEL_SIZE))
        .text_color(rgb(TEXT_MUTED))
        .debug_selector(|| "terminal-help".into())
        .children(lines)
        .into_any_element()
}

fn layout(view: &View, body: gpui::AnyElement, on: &OnAction) -> impl IntoElement {
    let chips = tree_chips(view.tree.as_ref(), on)
        .when_some(view.healthy, |chips, healthy| {
            chips.child(tipped(
                "stream-chip",
                "Whether work items are arriving from agents",
                mono_chip(
                    if healthy {
                        "● stream healthy"
                    } else {
                        "● stream offline"
                    }
                    .into(),
                ),
            ))
        })
        .when(view.running, |chips| {
            chips.child(stop_button(
                "stop-command",
                view.hints.stop.clone(),
                ShellAction::StopCommand,
                on,
            ))
        });
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .font_family(FONT_UI)
        .text_color(rgb(TEXT))
        .children(view.find.as_ref().map(|find| find_bar(find, on)))
        .child(body)
        .child(prompt_bar(
            hints(view),
            "Run a command or ask the agent…",
            &view.prompt,
            Field::Command,
            chips,
            on,
        ))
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
        let view = View {
            tree: Some(WorkingTree {
                path: "~/repositories/spiral".into(),
                git: true,
                branch: Some("master".into()),
                files: 0,
                added: 0,
                removed: 0,
            }),
            healthy: Some(true),
            ..View::default()
        };
        framed_screen(None, layout(&view, body, &inert()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_line_is_said_only_while_on() {
        let home = std::env::temp_dir().join(format!("spiral-hints-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let view = View::default();
        assert!(!hints(&view)[0].is_empty());
        assert_eq!(prefs::set(&home, Switch::MessageLine, false), Ok(()));
        assert!(hints(&view).iter().all(|hint| hint.is_empty()));
        let _ = std::fs::remove_dir_all(home);
    }
}
