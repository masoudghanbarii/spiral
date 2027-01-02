//! The sidebar's lists: agents and skills, of a project or of all. Kite has
//! no frame for them; they keep the templates page's title and cards.

use crate::look::px;
use gpui::prelude::*;
use gpui::{div, rgb, FontWeight, ScrollHandle};

use crate::kit::press::Feel;
use crate::kit::Tip;
use crate::library::{Entry, Listing};
use crate::shell::{acts, OnAction, ShellAction};
use crate::theme::{
    ALPHA_GOLD_WASH, BORDER, CAPTION_LINE, CAPTION_SIZE, FONT_DISPLAY, FONT_UI, GOLD400, GROUND,
    HEADING_WEIGHT, LABEL_LINE, LABEL_SIZE, PAGE_TITLE_LINE, PAGE_TITLE_SIZE, RADIUS_MD, SURFACE1,
    TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

#[derive(Debug, Clone, Default)]
pub struct View {
    pub title: String,
    pub about: String,
    /// What to say when there is no row.
    pub empty: String,
    pub list: Listing,
    /// The row the keys are on.
    pub selected: usize,
}

pub fn library(view: &View, scroll: &ScrollHandle, on: &OnAction) -> impl IntoElement {
    let caption = |words: String, color: u32| {
        div()
            .text_size(px(CAPTION_SIZE))
            .line_height(px(CAPTION_LINE))
            .text_color(rgb(color))
            .child(words)
    };
    let mut section = "";
    let rows: Vec<_> = view
        .list
        .rows
        .iter()
        .enumerate()
        .map(|(at, one)| {
            let head = (section != one.section).then(|| {
                section = &one.section;
                div()
                    .mt(px(12.0))
                    .mb(px(6.0))
                    .child(caption(one.section.clone(), TEXT_MUTED))
            });
            div()
                .flex_shrink_0()
                .children(head)
                .child(row(at, one, at == view.selected, on))
        })
        .collect();
    let problems = view
        .list
        .problems
        .iter()
        .map(|why| caption(format!("⚠ {why}"), WARNING));
    let empty = view.list.rows.is_empty() && view.list.problems.is_empty();
    div()
        .id("library")
        .debug_selector(|| "library".into())
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .bg(rgb(GROUND))
        .font_family(FONT_UI)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .pt(px(16.0))
        .px(px(24.0))
        .pb(px(18.0))
        .child(
            div()
                .flex_shrink_0()
                .child(
                    div()
                        .font_family(FONT_DISPLAY)
                        .font_weight(FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(PAGE_TITLE_SIZE))
                        .line_height(px(PAGE_TITLE_LINE))
                        .text_color(rgb(TEXT))
                        .child(view.title.clone()),
                )
                .child(
                    div()
                        .mt(px(5.0))
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(LABEL_LINE))
                        .text_color(rgb(TEXT_SOFT))
                        .child(view.about.clone()),
                ),
        )
        .children(problems)
        .when(empty, |page| {
            page.child(
                div()
                    .debug_selector(|| "library-empty".into())
                    .child(caption(view.empty.clone(), TEXT_MUTED)),
            )
        })
        .children(rows)
}

fn row(at: usize, one: &Entry, selected: bool, on: &OnAction) -> impl IntoElement {
    let (label, tip) = one.button();
    let part = tip.clone();
    let button = div()
        .py(px(6.0))
        .px(px(12.0))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(RADIUS_MD))
        .text_size(px(LABEL_SIZE))
        .line_height(px(LABEL_LINE))
        .text_color(rgb(TEXT))
        .child(label);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .py(px(8.0))
        .px(px(12.0))
        .border_1()
        .border_color(rgb(if selected { GOLD400 } else { BORDER }))
        .rounded(px(RADIUS_MD))
        .bg(rgb(SURFACE1))
        .when(selected, |row| {
            row.bg(rgb(GOLD400).opacity(ALPHA_GOLD_WASH))
        })
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .child(
                    div()
                        .font_weight(FontWeight(HEADING_WEIGHT as f32))
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(LABEL_LINE))
                        .text_color(rgb(TEXT))
                        .truncate()
                        .child(one.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(CAPTION_LINE))
                        .text_color(rgb(TEXT_SOFT))
                        .truncate()
                        .child(one.detail.clone()),
                ),
        )
        .child(
            div()
                .id(("library-tip", at))
                .debug_selector(move || format!("said: {part}"))
                .flex_shrink_0()
                .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone().into())).into())
                .child(acts(
                    ("library-row", at),
                    on,
                    ShellAction::Library(one.act.clone()),
                    Feel::Fitted(RADIUS_MD),
                    button,
                )),
        )
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;

    struct Page(View);

    impl Render for Page {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            library(&self.0, &ScrollHandle::new(), &crate::shell::inert())
        }
    }

    /// Matrix W16, W18 and W19: a list with no row says how to fill it, and
    /// one with a problem says the problem instead.
    #[gpui::test]
    fn an_empty_list_says_how_to_fill_it(cx: &mut TestAppContext) {
        let view = View {
            empty: "No agent yet.".into(),
            ..View::default()
        };
        let (page, cx) = cx.add_window_view(|_, _| Page(view));
        cx.run_until_parked();
        assert!(cx.debug_bounds("library-empty").is_some());
        page.update(cx, |page, cx| {
            page.0
                .list
                .problems
                .push("agents.toml does not read".into());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("library-empty").is_none());
    }
}
