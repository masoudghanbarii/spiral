//! What a project without a factory line shows on its canvas (#4959 W68):
//! the templates to choose from, and nothing filled in until one is chosen.

use crate::look::px;
use gpui::prelude::*;
use gpui::{div, rgb, FontWeight, SharedString};
use spiral_core::factory_line::draft::TEMPLATES;

use crate::kit::press::Feel;
use crate::kit::Tip;
use crate::screens::templates::Template;
use crate::shell::{acts, OnAction, ShellAction};
use crate::theme::{
    BORDER, CAPTION_LINE, CAPTION_SIZE, FONT_DISPLAY, FONT_UI, HEADING_WEIGHT, LABEL_LINE,
    LABEL_SIZE, RADIUS_MD, SECTION_TITLE_LINE, SECTION_TITLE_SIZE, SURFACE1, TEXT, TEXT_MUTED,
    TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

const WIDTH: f32 = 560.0;

#[derive(Debug, Clone, Default)]
pub struct Start {
    pub all: Vec<Template>,
    /// Why the person's own templates are not listed.
    pub error: Option<SharedString>,
}

/// The shared templates, then the person's own, in the order the number keys
/// count them: whether it is their own, its id and its text.
pub fn entries(own: &[(String, String)]) -> Vec<(bool, &str, &str)> {
    let shared = TEMPLATES.iter().map(|(id, text)| (false, *id, *text));
    let own = own
        .iter()
        .map(|(id, text)| (true, id.as_str(), text.as_str()));
    shared.chain(own).collect()
}

pub fn start(view: &Start, on: &OnAction) -> impl IntoElement {
    let words = |color: u32| {
        div()
            .text_size(px(LABEL_SIZE))
            .line_height(px(LABEL_LINE))
            .text_color(rgb(color))
    };
    let none_own = !view.all.iter().any(|one| one.own);
    div()
        .id("factory-start")
        .debug_selector(|| "factory-start".into())
        .size_full()
        .overflow_y_scroll()
        .font_family(FONT_UI)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .mx_auto()
                .max_w(px(WIDTH))
                .p(px(24.0))
                .child(
                    div()
                        .font_family(FONT_DISPLAY)
                        .font_weight(FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(SECTION_TITLE_SIZE))
                        .line_height(px(SECTION_TITLE_LINE))
                        .text_color(rgb(TEXT))
                        .child("Choose a template"),
                )
                .child(words(TEXT_SOFT).child(
                    "This project has no factory line. Nothing is written until you choose a \
                     template and save it. Press its number, or click it.",
                ))
                .children(
                    view.all
                        .iter()
                        .enumerate()
                        .map(|(at, one)| choice(at, one, on)),
                )
                .children(view.error.clone().map(|why| words(WARNING).child(why)))
                .when(none_own && view.error.is_none(), |list| {
                    list.child(words(TEXT_MUTED).child("You have kept no templates of your own."))
                }),
        )
}

fn choice(at: usize, one: &Template, on: &OnAction) -> gpui::AnyElement {
    let whose = if one.own { "Your own" } else { "Shared" };
    let about = match &one.problem {
        Some(problem) => format!("⚠ Cannot be used: {problem}"),
        None => one.about.to_string(),
    };
    let flow: Vec<&str> = one.flow.iter().map(|words| &**words).collect();
    let card = div()
        .debug_selector(move || format!("factory-start-{at}"))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .p(px(12.0))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(RADIUS_MD))
        .bg(rgb(SURFACE1))
        .text_size(px(CAPTION_SIZE))
        .line_height(px(CAPTION_LINE))
        .text_color(rgb(TEXT_SOFT))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .text_size(px(LABEL_SIZE))
                .font_weight(FontWeight(HEADING_WEIGHT as f32))
                .text_color(rgb(TEXT))
                .child(format!("{}. {}", at + 1, one.title))
                .child(
                    div()
                        .ml_auto()
                        .text_color(rgb(TEXT_MUTED))
                        .child(whose.to_string()),
                ),
        )
        .child(
            div()
                .when(one.problem.is_some(), |line| line.text_color(rgb(WARNING)))
                .child(about),
        )
        .child(div().text_color(rgb(TEXT_MUTED)).child(flow.join(" → ")));
    if one.problem.is_some() {
        return card.into_any_element();
    }
    let tip = SharedString::from(format!("Put “{}” on the canvas", one.title));
    let action = ShellAction::UseTemplate(one.own, one.id.clone());
    div()
        .id(("factory-start-tip", at))
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
        .child(acts(
            ("factory-start", at),
            on,
            action,
            Feel::Fitted(RADIUS_MD),
            card,
        ))
        .into_any_element()
}
