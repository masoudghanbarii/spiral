//! The Kite frame "Project - Factory overview"
//! (`f3132956-835b-482b-acf1-7e5035b24215`): the project's line as a
//! scorecard, and its versions (#4959 K16, W94). A project has one line, so
//! there is one card. A figure with nothing recorded is said in words and
//! never drawn.

use gpui::prelude::*;
use gpui::{div, rgb, Div, FontWeight, ScrollHandle, SharedString};
use spiral_core::factory_line::draft::TEMPLATES;
use spiral_exec::line::overview::{Overview, Version};

use crate::kit::press::Feel;
use crate::kit::Tip;
use crate::look::px;
use crate::screens::factory::Act;
use crate::screens::factory_proposals::{proposals, Proposals};
use crate::screens::templates::Template;
use crate::shell::{acts, framed_screen, inert, OnAction, ShellAction};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_LINE, CAPTION_SIZE, FONT_DISPLAY, FONT_UI, GOLD400, GROUND,
    HEADING_WEIGHT, LABEL_LINE, LABEL_SIZE, ON_GOLD, PAGE_TITLE_LINE, PAGE_TITLE_SIZE,
    RADIUS_CONTROL, RADIUS_LG, RADIUS_MD, SECTION_TITLE_LINE, SECTION_TITLE_SIZE, SURFACE1, TEXT,
    TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

#[derive(Debug, Clone, Default)]
pub struct View {
    pub project: SharedString,
    /// `None` when the project has no factory line.
    pub line: Option<Template>,
    /// `None` until the runs and commits have been read once.
    pub read: Option<Result<Overview, String>>,
    /// Seconds since 1970.
    pub now: u64,
    /// `None` until the proposals have been read once.
    pub proposals: Option<Result<Proposals, String>>,
    /// The proposal shown in full.
    pub chosen: Option<String>,
}

/// How long ago `at` was, in one unit.
pub fn ago(now: u64, at: u64) -> String {
    let passed = now.saturating_sub(at);
    match passed {
        0..=59 => "just now".into(),
        60..=3_599 => format!("{}m ago", passed / 60),
        3_600..=86_399 => format!("{}h ago", passed / 3_600),
        _ => format!("{}d ago", passed / 86_400),
    }
}

pub(crate) fn words(color: u32) -> Div {
    div()
        .text_size(px(LABEL_SIZE))
        .line_height(px(LABEL_LINE))
        .text_color(rgb(color))
}

pub(crate) fn panel() -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .py(px(16.0))
        .px(px(18.0))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(RADIUS_LG))
        .bg(rgb(SURFACE1))
}

/// A press with what it does said under the pointer.
pub(crate) fn button(
    id: impl Into<SharedString>,
    words: impl Into<SharedString>,
    tip: &'static str,
    on: &OnAction,
    action: ShellAction,
    gold: bool,
) -> impl IntoElement {
    let id: SharedString = id.into();
    let selector = id.to_string();
    let face = div()
        .debug_selector(move || selector.clone())
        .flex_shrink_0()
        .py(px(6.0))
        .px(px(12.0))
        .border_1()
        .border_color(rgb(if gold { GOLD400 } else { BORDER }))
        .rounded(px(RADIUS_MD))
        .when(gold, |face| face.bg(rgb(GOLD400)))
        .font_weight(FontWeight(HEADING_WEIGHT as f32))
        .text_size(px(LABEL_SIZE))
        .line_height(px(LABEL_LINE))
        .text_color(rgb(if gold { ON_GOLD } else { TEXT }))
        .child(words.into());
    let feel = match gold {
        true => Feel::Gold(RADIUS_MD),
        false => Feel::Fitted(RADIUS_MD),
    };
    div()
        .id(SharedString::from(format!("tip-{id}")))
        .flex_shrink_0()
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
        .child(acts(id, on, action, feel, face))
}

fn stat(value: String, name: &'static str) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .child(
            div()
                .font_family(FONT_DISPLAY)
                .font_weight(FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(SECTION_TITLE_SIZE))
                .line_height(px(SECTION_TITLE_LINE))
                .text_color(rgb(TEXT))
                .child(value),
        )
        .child(
            div()
                .text_size(px(CAPTION_SIZE))
                .line_height(px(CAPTION_LINE))
                .text_color(rgb(TEXT_MUTED))
                .child(name),
        )
}

fn caption(words: &'static str) -> Div {
    div()
        .text_size(px(CAPTION_SIZE))
        .line_height(px(CAPTION_LINE))
        .text_color(rgb(TEXT_MUTED))
        .child(words)
}

/// The line's steps as the frame's small chips, joined by arrows.
fn flow(steps: &[&str]) -> Div {
    let chips = steps.iter().enumerate().map(|(at, step)| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .when(at > 0, |step| step.child(words(TEXT_MUTED).child("→")))
            .child(
                words(TEXT_SOFT)
                    .py(px(2.0))
                    .px(px(8.0))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded(px(RADIUS_CONTROL))
                    .child(step.to_string()),
            )
    });
    div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .py(px(8.0))
        .px(px(12.0))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(RADIUS_MD))
        .child(caption("MINI FLOW PREVIEW"))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(4.0))
                .children(chips),
        )
}

/// The three figures, or why there is none.
fn figures(read: &Overview, now: u64) -> Div {
    if read.runs == 0 {
        return words(TEXT_MUTED).child("No runs of this line yet.");
    }
    let done = match read.ended {
        0 => "none ended".to_string(),
        ended => format!("{}%", read.done * 100 / ended),
    };
    let last = read.last.map_or_else(String::new, |at| ago(now, at));
    div()
        .flex()
        .flex_row()
        .gap(px(28.0))
        .child(stat(read.runs.to_string(), "RUNS"))
        .child(stat(done, "DONE RATE"))
        .child(stat(last, "LAST RUN"))
}

/// The card's note of what waits, or of the traces that no analysis has used.
fn waits(view: &View, runs: usize) -> Option<Div> {
    let open = match &view.proposals {
        Some(Ok(all)) => all.open.len(),
        _ => return None,
    };
    let said = match (open, runs) {
        (0, 0) => return None,
        (0, runs) => format!("Traces collected from {runs} · no proposal waits"),
        (1, _) => "1 proposal waits for you".to_string(),
        (open, _) => format!("{open} proposals wait for you"),
    };
    Some(
        words(if open > 0 { TEXT } else { TEXT_MUTED })
            .debug_selector(|| "overview-waits".into())
            .px(px(12.0))
            .py(px(3.0))
            .border_1()
            .border_dashed()
            .border_color(rgb(BORDER_STRONG))
            .rounded(px(RADIUS_LG))
            .child(said),
    )
}

/// Project, factory and line: the factory's word leads back to the canvas.
fn crumbs(view: &View, on: &OnAction) -> impl IntoElement {
    let slash = || words(TEXT_MUTED).child("/");
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(words(TEXT_SOFT).child(format!("{} project", view.project)))
        .child(slash())
        .child(button(
            "overview-factory",
            "Factory",
            "This line's canvas (⏎)",
            on,
            ShellAction::Factory(Act::CloseOverview),
            false,
        ))
        .child(slash())
        .child(words(TEXT).child(match view.line {
            Some(_) => "1 line",
            None => "No line",
        }))
}

fn card(view: &View, line: &Template, on: &OnAction) -> impl IntoElement {
    let read = view.read.as_ref().and_then(|read| read.as_ref().ok());
    let version = read.filter(|read| read.count > 0);
    let status = read.map(|read| match (read.running, read.runs) {
        (0, 0) => "○ Never run".to_string(),
        (0, _) => "○ Idle".to_string(),
        (count, _) => format!("● {count} running"),
    });
    let head = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .min_w(px(0.0))
                .truncate()
                .font_weight(FontWeight(HEADING_WEIGHT as f32))
                .text_size(px(SECTION_TITLE_SIZE))
                .line_height(px(SECTION_TITLE_LINE))
                .text_color(rgb(TEXT))
                .child(line.title.clone()),
        )
        .children(version.map(|read| {
            words(GOLD400)
                .px(px(8.0))
                .border_1()
                .border_color(rgb(BORDER_STRONG))
                .rounded(px(RADIUS_CONTROL))
                .child(format!("v{}", read.count))
        }))
        .children(status.map(|status| words(TEXT_SOFT).ml_auto().child(status)));
    let steps: Vec<&str> = line.flow.iter().map(|words| &**words).collect();
    let body = match &view.read {
        None => words(TEXT_MUTED).child("Reading the runs…"),
        Some(Err(why)) => words(WARNING).child(format!("⚠ The runs cannot be read: {why}")),
        Some(Ok(read)) => figures(read, view.now),
    };
    let story = version.and_then(|read| read.versions.first());
    panel()
        .child(head)
        .child(body)
        .children(
            read.and_then(|read| waits(view, read.runs))
                .map(|note| div().flex().child(note)),
        )
        .children(
            read.filter(|read| read.unreadable > 0).map(|read| {
                words(WARNING).child(format!("⚠ {} runs do not read.", read.unreadable))
            }),
        )
        .child(flow(&steps))
        .children(
            line.problem
                .clone()
                .map(|problem| words(WARNING).child(format!("⚠ {problem}"))),
        )
        .child(
            div()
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
                        .child(caption("LAST VERSION STORY"))
                        .child(words(TEXT_SOFT).child(match story {
                            Some(last) => {
                                format!("{} · {}", last.subject, ago(view.now, last.at))
                            }
                            None => "No committed version yet.".into(),
                        })),
                )
                .child(button(
                    "overview-canvas",
                    "Open canvas ›",
                    "This line's blocks and file (⏎)",
                    on,
                    ShellAction::Factory(Act::CloseOverview),
                    false,
                )),
        )
}

fn history(view: &View, read: &Overview, on: &OnAction) -> impl IntoElement {
    let rows = read.versions.iter().enumerate().map(|(at, one)| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(words(TEXT).child(format!("v{}", one.number)))
            .child(
                words(TEXT_SOFT)
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .child(one.subject.clone()),
            )
            .child(words(TEXT_MUTED).child(ago(view.now, one.at)))
            .child(button(
                format!("overview-restore-{at}"),
                format!("Restore · {}", at + 1),
                "Put this version on the canvas; nothing is written until you save",
                on,
                ShellAction::Factory(Act::Restore(one.hash.clone())),
                false,
            ))
    });
    panel()
        .child(words(TEXT_MUTED).child("VERSIONS · commits of spiral.factory.yaml"))
        .map(|list| match &read.no_history {
            Some(why) => list.child(words(WARNING).child(format!("⚠ No history: {why}"))),
            None if read.versions.is_empty() => list.child(words(TEXT_MUTED).child(
                "The file has never been committed, so there is no earlier version to return to.",
            )),
            None => list.children(rows),
        })
}

pub fn factory_overview(view: &View, scroll: &ScrollHandle, on: &OnAction) -> impl IntoElement {
    let read = view.read.as_ref().and_then(|read| read.as_ref().ok());
    let waiting = matches!(&view.proposals, Some(Ok(all)) if !all.open.is_empty());
    let asked = || {
        view.proposals
            .as_ref()
            .map(|read| proposals(read, view.chosen.as_deref(), view.now, on))
    };
    let start = panel()
        .border_dashed()
        .border_color(rgb(BORDER_STRONG))
        .items_center()
        .child(words(TEXT).child("Start from a template"))
        .child(words(TEXT_SOFT).child(
            "A project has one line. A template takes its place on the canvas, and nothing is \
             written until you save.",
        ))
        .child(button(
            "overview-templates",
            "Choose a template",
            "The shared templates and your own (T)",
            on,
            ShellAction::OpenTemplates,
            // A proposal that waits is the one gold press.
            !waiting,
        ));
    div()
        .id("factory-overview")
        .debug_selector(|| "factory-overview".into())
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .bg(rgb(GROUND))
        .font_family(FONT_UI)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(16.0))
                .p(px(24.0))
                .child(crumbs(view, on))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .font_family(FONT_DISPLAY)
                                        .font_weight(FontWeight(TITLE_WEIGHT as f32))
                                        .text_size(px(PAGE_TITLE_SIZE))
                                        .line_height(px(PAGE_TITLE_LINE))
                                        .text_color(rgb(TEXT))
                                        .child("Factory overview"),
                                )
                                .child(words(TEXT_SOFT).child(format!(
                                    "{} · its line, what has run and how it changed",
                                    view.project
                                ))),
                        )
                        .child(button(
                            "overview-refresh",
                            "Refresh",
                            "Read the runs and commits again (F)",
                            on,
                            ShellAction::Factory(Act::RefreshOverview),
                            false,
                        )),
                )
                .children(waiting.then(asked).flatten())
                .children(view.line.as_ref().map(|line| card(view, line, on)))
                .when(view.line.is_none(), |page| {
                    page.child(words(TEXT_MUTED).child("This project has no factory line yet."))
                })
                .child(start)
                .children(read.map(|read| history(view, read, on)))
                .children((!waiting).then(asked).flatten()),
        )
}

/// Snapshot subject: the scorecard with a few runs and two versions.
pub struct Preview;

impl gpui::Render for Preview {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        let text = TEMPLATES.first().map_or("", |(_, text)| *text);
        let version = |number: usize, subject: &str| Version {
            number,
            hash: format!("{number}"),
            at: 0,
            subject: subject.into(),
        };
        let view = View {
            project: "spiral".into(),
            line: Some(Template::of(true, "ship", text)),
            read: Some(Ok(Overview {
                runs: 12,
                ended: 10,
                done: 9,
                running: 1,
                last: Some(0),
                count: 2,
                versions: vec![version(2, "add a review gate"), version(1, "first line")],
                ..Overview::default()
            })),
            now: 7_200,
            proposals: None,
            chosen: None,
        };
        framed_screen(
            None,
            factory_overview(&view, &ScrollHandle::new(), &inert()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::ago;

    #[test]
    fn an_age_is_said_in_one_unit() {
        assert_eq!(ago(100, 50), "just now");
        assert_eq!(ago(100, 200), "just now");
        assert_eq!(ago(600, 0), "10m ago");
        assert_eq!(ago(7_200, 0), "2h ago");
        assert_eq!(ago(200_000, 0), "2d ago");
    }
}
