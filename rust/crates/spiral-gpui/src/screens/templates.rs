//! The lines a project can start from: the shared ones, and those a person
//! kept. Kite has no frame for it. It takes its cards from "Project -
//! Factory overview" (`f3132956-835b-482b-acf1-7e5035b24215`), which names
//! the four shared templates.

use gpui::prelude::*;
use gpui::{div, rgb, Div, FontWeight, SharedString, Window};
use spiral_core::factory_line::canvas::{canvas, Place};
use spiral_core::factory_line::draft::{title_of, Draft, TEMPLATES};
use spiral_core::factory_line::Line;

use crate::kit::letters::Letters;
use crate::kit::press::Feel;
use crate::kit::Tip;

use crate::look::px;
use crate::shell::{acts, framed_screen, inert, OnAction, ShellAction};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_LINE, CAPTION_SIZE, FONT_DISPLAY, FONT_UI, GOLD400, GROUND,
    HEADING_WEIGHT, LABEL_LINE, LABEL_SIZE, ON_GOLD, PAGE_TITLE_LINE, PAGE_TITLE_SIZE,
    RADIUS_CONTROL, RADIUS_LG, RADIUS_MD, SECTION_TITLE_LINE, SECTION_TITLE_SIZE, SURFACE1, TEXT,
    TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

/// The frame's sizes that have no token.
const SMALL_LABEL: f32 = 9.0;
const SMALL_LINE: f32 = 11.0;
const SPACING: f32 = 1.4;
/// The least height that keeps two cards in a row alike.
const CARD_HEIGHT: f32 = 188.0;

#[derive(Debug, Clone, Default)]
pub struct Template {
    /// The person's own, and not a shared one.
    pub own: bool,
    pub id: String,
    pub title: SharedString,
    /// What the file says of itself.
    pub about: SharedString,
    pub flow: Vec<SharedString>,
    /// Why it would not run.
    pub problem: Option<SharedString>,
}

impl Template {
    pub fn of(own: bool, id: &str, text: &str) -> Template {
        let draft = Draft::open(Some(text.into()));
        let first = text.lines().next().unwrap_or("");
        let about = first.strip_prefix('#').map(str::trim).unwrap_or_default();
        Template {
            own,
            id: id.into(),
            title: title_of(id).into(),
            // The demo file's first line is about the file, not the line.
            about: match id {
                "shared/standard-ship" => {
                    "From a prompt to a released and documented change.".into()
                }
                _ if about.is_empty() => "A line you kept.".into(),
                _ => about.to_string().into(),
            },
            flow: flow(draft.line()),
            problem: draft
                .problems()
                .first()
                .map(|problem| problem.message.clone().into()),
        }
    }
}

/// The line's cards in a few words each.
fn flow(line: &Line) -> Vec<SharedString> {
    let cards = canvas(line).cards.into_iter();
    let words = cards.filter_map(|card| match &card.place {
        Place::Made(_) => None,
        Place::Done => Some("✓ Done".into()),
        Place::Trigger => Some(card.title.into()),
        Place::Step(_) if card.kind == "◆ FLOW · CONDITION" => {
            Some(format!("{} ↩", card.title.trim_end_matches('?')).into())
        }
        Place::Step(_) => Some(card.title.into()),
    });
    words.collect()
}

#[derive(Debug, Clone, Default)]
pub struct View {
    /// The project the window is in.
    pub project: Option<SharedString>,
    pub all: Vec<Template>,
}

pub fn templates(view: &View, on: &OnAction) -> impl IntoElement {
    let mut cards: Vec<_> = view
        .all
        .iter()
        .enumerate()
        .map(|(at, one)| card(view, at, one, on).into_any_element())
        .collect();
    cards.push(keep(view, on).into_any_element());
    let mut rows = Vec::new();
    let mut cards = cards.into_iter();
    while let Some(first) = cards.next() {
        let row = div().flex().flex_row().gap(px(16.0)).child(first);
        rows.push(match cards.next() {
            Some(second) => row.child(second),
            None => row.child(div().flex_1()),
        });
    }
    div()
        .id("templates")
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .overflow_y_scroll()
        .bg(rgb(GROUND))
        .font_family(FONT_UI)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(16.0))
                .pt(px(16.0))
                .px(px(24.0))
                .pb(px(18.0))
                .child(
                    div()
                        .child(
                            div()
                                .font_family(FONT_DISPLAY)
                                .font_weight(FontWeight(TITLE_WEIGHT as f32))
                                .text_size(px(PAGE_TITLE_SIZE))
                                .line_height(px(PAGE_TITLE_LINE))
                                .text_color(rgb(TEXT))
                                .child("Factory templates"),
                        )
                        .child(
                            div()
                                .mt(px(5.0))
                                .text_size(px(LABEL_SIZE))
                                .line_height(px(LABEL_LINE))
                                .text_color(rgb(TEXT_SOFT))
                                .child(
                                    "Start a project's line from a shared template, or from one \
                                     of your own. A line you change becomes the project's own.",
                                ),
                        ),
                )
                .children(rows),
        )
}

fn small(words: &'static str) -> impl IntoElement {
    Letters {
        family: FONT_UI,
        size: SMALL_LABEL,
        weight: 400.0,
        color: TEXT_MUTED,
        line: SMALL_LINE,
        spacing: SPACING,
        centered: false,
    }
    .set(words)
}

fn frame() -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(CARD_HEIGHT))
        .gap(px(10.0))
        .py(px(16.0))
        .px(px(18.0))
        .border_1()
        .rounded(px(RADIUS_LG))
}

fn title(words: SharedString) -> Div {
    div()
        .font_weight(FontWeight(HEADING_WEIGHT as f32))
        .text_size(px(SECTION_TITLE_SIZE))
        .line_height(px(SECTION_TITLE_LINE))
        .text_color(rgb(TEXT))
        .child(words)
}

fn card(view: &View, at: usize, one: &Template, on: &OnAction) -> impl IntoElement {
    let steps = one.flow.iter().enumerate().flat_map(|(nth, words)| {
        let arrow = (nth > 0).then(|| {
            div()
                .text_size(px(CAPTION_SIZE))
                .text_color(rgb(TEXT_MUTED))
                .child("→")
        });
        let part = div()
            .flex_shrink_0()
            .py(px(3.0))
            .px(px(8.0))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded(px(RADIUS_CONTROL))
            .text_size(px(CAPTION_SIZE))
            .line_height(px(CAPTION_LINE))
            .text_color(rgb(TEXT_SOFT))
            .child(words.clone());
        [arrow, Some(part)].into_iter().flatten()
    });
    let into = match &view.project {
        Some(project) => format!("Use in {project} ›"),
        None => "Use ›".into(),
    };
    frame()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(title(one.title.clone()).flex_1().min_w(px(0.0)).truncate())
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(CAPTION_LINE))
                        .text_color(rgb(TEXT_SOFT))
                        .child(if one.own { "Your own" } else { "Shared" }),
                ),
        )
        .child(
            div()
                .py(px(9.0))
                .px(px(12.0))
                .border_1()
                .border_color(rgb(BORDER))
                .rounded(px(RADIUS_MD))
                .bg(rgb(GROUND))
                .child(small("MINI FLOW PREVIEW"))
                .child(
                    div()
                        .mt(px(7.0))
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(2.0))
                        .children(steps),
                ),
        )
        .child(
            div()
                .mt_auto()
                .flex()
                .flex_row()
                .items_end()
                .gap(px(12.0))
                .pt(px(9.0))
                .border_t_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(CAPTION_LINE))
                        .text_color(rgb(TEXT_SOFT))
                        .map(|words| match &one.problem {
                            Some(problem) => {
                                words.text_color(rgb(WARNING)).child(format!("⚠ {problem}"))
                            }
                            None => words.child(one.about.clone()),
                        }),
                )
                .child(said(
                    ("use-template-tip", at),
                    "Put this line on the project's canvas; nothing is saved",
                    acts(
                        ("use-template", at),
                        on,
                        ShellAction::UseTemplate(one.own, one.id.clone()),
                        Feel::Fitted(RADIUS_MD),
                        div()
                            .flex_shrink_0()
                            .py(px(6.0))
                            .px(px(12.0))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .rounded(px(RADIUS_MD))
                            .text_size(px(LABEL_SIZE))
                            .line_height(px(LABEL_LINE))
                            .text_color(rgb(TEXT))
                            .debug_selector(move || format!("use-template-{at}"))
                            .child(into),
                    ),
                )),
        )
}

/// `content` with what it does said under the pointer.
fn said(
    id: impl Into<gpui::ElementId>,
    tip: &'static str,
    content: impl IntoElement,
) -> impl IntoElement {
    div()
        .id(id)
        .debug_selector(move || format!("said: {tip}"))
        .flex_shrink_0()
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
        .child(content)
}

/// The last card: keep the project's line for the other projects.
fn keep(view: &View, on: &OnAction) -> impl IntoElement {
    let whose = match &view.project {
        Some(project) => format!("Keep the line of {project} to start other projects from it."),
        None => "Open a project to keep its line for the others.".into(),
    };
    frame()
        .items_center()
        .justify_center()
        .border_dashed()
        .border_color(rgb(BORDER_STRONG))
        .child(title("Your own template".into()))
        .child(
            div()
                .text_size(px(LABEL_SIZE))
                .line_height(px(LABEL_LINE))
                .text_color(rgb(TEXT_SOFT))
                .child(whose),
        )
        .child(said(
            "keep-template-tip",
            "Keep this project's line as your own template",
            acts(
                "keep-template",
                on,
                ShellAction::KeepTemplate,
                Feel::Gold(RADIUS_MD),
                div()
                    .py(px(8.0))
                    .px(px(16.0))
                    .rounded(px(RADIUS_MD))
                    .bg(rgb(GOLD400))
                    .font_weight(FontWeight(HEADING_WEIGHT as f32))
                    .text_size(px(LABEL_SIZE))
                    .line_height(px(LABEL_LINE))
                    .text_color(rgb(ON_GOLD))
                    .child("Save as template"),
            ),
        ))
}

/// Snapshot subject: the shared ones, and one of the person's own that
/// cannot run.
pub struct Preview;

impl Render for Preview {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        let shared = TEMPLATES
            .iter()
            .map(|(id, text)| Template::of(false, id, text));
        let own = "version: 1\nname: night-watch\ntrigger: {type: schedule, cron: \"0 3 * * *\"}\nsteps:\n  - {id: look, block: agent.review, after: nothing}\n";
        let view = View {
            project: Some("spiral".into()),
            all: shared
                .chain([Template::of(true, "night-watch", own)])
                .collect(),
        };
        framed_screen(None, templates(&view, &inert()))
    }
}
