//! Component kit v1 (SPR-2589). Screens compose these; they never style raw.
//!
//! Colors, radii, spacing and type sizes use the generated theme. A few
//! component geometry values are fixed constants documented in the PR
//! (work row padding 11x14, selected edge 3, glyph slot 16, tab
//! selection edge 3, switch 40/23/19/2, 1px hairlines).
//! Gold marks the primary action, the selection and live state, exactly
//! where the named frame draws it; nothing decorative.

pub mod loader;
pub mod press;

use gpui::prelude::*;
use gpui::{div, px, rgb, App, SharedString, StyledText, TextRun, Window};

use press::{press, Feel};
use spiral_core::run_log;

use crate::theme::{
    BADGE_FAMILY, BADGE_SIZE, BADGE_WEIGHT, BODY_SIZE, BORDER, BORDER_STRONG, CAPTION_SIZE,
    CODE_SIZE, CONTROL_HEIGHT_MD, CONTROL_LINE, CONTROL_SIZE, ERROR, FONT_DISPLAY, FONT_MONO,
    FONT_UI, GOLD400, GOLD600, GOLD900, HEADING_WEIGHT, KNOB, LABEL_SIZE, LABEL_WEIGHT,
    MICRO_FAMILY, MICRO_LINE, MICRO_SIZE, MICRO_WEIGHT, ON_GOLD, RADIUS_CONTROL, RADIUS_LG,
    RADIUS_MD, RADIUS_SM, SPACE_S1, SPACE_S2, SPACE_S3, SPACE_S4, SPACE_S5, SURFACE1, SURFACE2,
    SURFACE3, TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_LINE, TITLE_SIZE, TITLE_WEIGHT, WARNING,
};

/// A flat surface card: hairline border, 12px radius, and rows 18px apart.
pub fn panel() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(18.0))
        .p(px(20.0))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
}

/// A tab card, as the Components sheet draws it.
pub fn tab_card(
    title: SharedString,
    shortcut: SharedString,
    detail: SharedString,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S2))
        .p(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .font_family(FONT_UI)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
                .text_size(px(BODY_SIZE))
                .line_height(px(17.0))
                .text_color(rgb(TEXT))
                .child(title)
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .font_weight(gpui::FontWeight(400.0))
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(16.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(shortcut),
                ),
        )
        .child(
            div()
                .text_size(px(LABEL_SIZE))
                .line_height(px(15.0))
                .text_color(rgb(TEXT_MUTED))
                .child(detail),
        )
}

/// One work item, drawn as the Fleet frame draws it: a 3px left edge, 11x14
/// padding, glyph, title over mono meta, state chip and elapsed slot. The
/// selected row takes the gold edge and `GOLD900` fill.
/// `expandable` draws the run drill-down's direct row affordance (issue
/// #1545): a chevron on the row itself - never an overflow menu - whose
/// `on_toggle` flips the run children (issue #1545, pitfall 3).
// The arguments are one flat data bundle (the row's painted fields);
// grouping them would hide the flat row's structure.
#[allow(clippy::too_many_arguments)]
pub fn work_item_row(
    glyph: SharedString,
    glyph_color: u32,
    title: SharedString,
    meta: SharedString,
    state: SharedString,
    elapsed: Option<SharedString>,
    selected: bool,
    // Issue #1545: the run drill-down. `expandable` draws the direct
    // row affordance (the chevron); `expanded` points it down and the
    // `on_toggle` listener is what flips it.
    expandable: bool,
    expanded: bool,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .relative()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .border_b_1()
        .border_color(rgb(BORDER))
        .when(selected, |row| row.bg(rgb(GOLD900)))
        // The edge is always laid out, so selection never shifts content.
        .child(
            div()
                .w(px(3.0))
                .flex_shrink_0()
                .when(selected, |edge| edge.bg(rgb(GOLD400))),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(SPACE_S3))
                .px(px(14.0))
                .py(px(11.0))
                .flex_1()
                .min_w(px(0.0))
                .child(
                    div()
                        .w(px(SPACE_S4))
                        .flex_shrink_0()
                        .text_center()
                        .font_family(FONT_UI)
                        .text_size(px(BODY_SIZE))
                        .line_height(px(17.0))
                        .text_color(rgb(glyph_color))
                        .child(glyph),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
                                .text_size(px(CODE_SIZE))
                                .line_height(px(16.0))
                                .child(title),
                        )
                        .child(
                            div()
                                .font_family(FONT_MONO)
                                .text_size(px(CAPTION_SIZE))
                                .line_height(px(14.0))
                                .text_color(rgb(TEXT_MUTED))
                                .child(meta),
                        ),
                )
                .child(mono_chip(state))
                .child(
                    div()
                        .w(px(44.0))
                        .flex_shrink_0()
                        .text_right()
                        .font_family(FONT_MONO)
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(14.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(elapsed.unwrap_or_else(|| "-".into())),
                ),
        )
        // The expander is a direct row affordance (issue #1545, pitfall 3):
        // it lives on the row itself, never in an overflow menu. It sits in
        // the row's left padding, so the glyph and title stay where the
        // frame draws them.
        .when(expandable, |row| {
            let expander = div()
                // GPUI delivers clicks only to elements with an id.
                .id("expander")
                // Over the expander the row neither lights up nor selects.
                .block_mouse_except_scroll()
                .absolute()
                .left(px(3.0))
                .top_0()
                .bottom_0()
                .w(px(14.0))
                .flex()
                .items_center()
                .justify_center()
                .font_family(FONT_UI)
                .text_size(px(CAPTION_SIZE))
                .line_height(px(17.0))
                .text_color(rgb(TEXT_SOFT))
                .child(if expanded { "⌄" } else { "⌃" });
            row.child(press(
                expander,
                Feel::Fitted(RADIUS_SM),
                move |_event, window, cx| {
                    // The row under it selects on a click.
                    cx.stop_propagation();
                    on_toggle(window, cx)
                },
            ))
        })
}

/// One run child under a work item (issue #1545): the kind's glyph, the
/// attempt label, and the span that names the child, indented under the
/// parent row. Drawn from the `ItemView.children` the core derives from
/// the span stream; no child exists in the UI that the API does not
/// name, so every indicator stays traceable to a named child.
pub fn work_item_child_row(
    glyph: SharedString,
    glyph_color: u32,
    label: SharedString,
    meta: SharedString,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S3))
        // Indented past the parent's glyph slot and its 3px edge, so the
        // hierarchy reads without a line.
        .pl(px(27.0))
        .py(px(7.0))
        .pr(px(14.0))
        .border_b_1()
        .border_color(rgb(BORDER))
        .child(
            div()
                .w(px(SPACE_S4))
                .flex_shrink_0()
                .text_center()
                .font_family(FONT_UI)
                .text_size(px(CAPTION_SIZE))
                .line_height(px(17.0))
                .text_color(rgb(glyph_color))
                .child(glyph),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(SPACE_S3))
                .flex_1()
                .min_w(px(0.0))
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(15.0))
                        .child(label),
                )
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(15.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(meta),
                ),
        )
}

/// The Fleet frame's compact mono chip: work-row state and toolbar filters.
pub fn mono_chip(label: SharedString) -> impl IntoElement {
    let line = match label.as_ref() {
        // The frame draws a chip with nothing in it as its padding alone.
        "" => 0.0,
        label if label.contains('⌄') => 15.0,
        _ => 14.0,
    };
    chip(line).child(label)
}

/// [`mono_chip`] around content of its own, such as a two-color diff count.
pub fn mono_chip_with(content: impl IntoElement) -> impl IntoElement {
    chip(14.0).child(content)
}

fn chip(line: f32) -> gpui::Div {
    div()
        .flex_shrink_0()
        .px(px(SPACE_S2))
        .py(px(SPACE_S1))
        .rounded(px(6.0))
        .border_1()
        .border_color(rgb(BORDER))
        .font_family(FONT_MONO)
        .text_size(px(CAPTION_SIZE))
        .line_height(px(line))
        .text_color(rgb(TEXT_SOFT))
}

/// The height the frames give a line of `text` they set no height for. It is
/// `plain`, unless the text has a sign that comes from another, taller font.
pub fn line_of(size: f32, plain: f32, text: &str) -> f32 {
    let tallest = text
        .chars()
        .map(|sign| match sign {
            '⚡' => 1.6,
            'ⓘ' | '✎' | '◉' => 1.5,
            '＋' => 1.38,
            '⚿' => 1.34,
            _ => 0.0,
        })
        .fold(0.0, f32::max);
    plain.max((size * tallest).ceil())
}

/// The Fleet frame's compact text button, sized by its padding. `Primary`
/// is the zone's gold action; every other kind is the outlined button.
pub fn compact_button(label: SharedString, kind: ButtonKind, pad_x: f32, pad_y: f32) -> gpui::Div {
    let button = div()
        .flex_shrink_0()
        .px(px(pad_x))
        .py(px(pad_y))
        .rounded(px(RADIUS_MD))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .line_height(px(15.0));
    match kind {
        ButtonKind::Primary => button
            .bg(rgb(GOLD400))
            .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
            .text_color(rgb(ON_GOLD)),
        _ => button
            .border_1()
            .border_color(rgb(BORDER_STRONG))
            .text_color(rgb(if kind == ButtonKind::Danger {
                ERROR
            } else {
                TEXT
            })),
    }
    .child(label)
}

/// The title of a session at work, on `ground`: the Flow loader, then its
/// name on one line.
fn working(id: &'static str, ground: u32, name: SharedString) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S1))
        .min_w(px(0.0))
        .child(loader::flow(id, loader::INLINE, ground))
        .child(div().min_w(px(0.0)).truncate().child(name))
}

/// One block card from the Terminal blocks frame: a command, a message or a
/// file, with its outcome at the right and its lines below.
pub struct BlockCard {
    pub glyph: SharedString,
    /// Its session is at work: the Flow loader stands in the glyph's place.
    pub busy: bool,
    pub title: SharedString,
    pub title_color: u32,
    pub meta: SharedString,
    pub meta_color: u32,
    pub border: u32,
    pub lines: Vec<BlockLine>,
}

/// One line of a block card. The tool's lines are runs of color; the
/// agent's reply ([`run_log::reply_markdown`]) carries words with an
/// emphasis, and its fenced lines are read whole.
#[derive(Debug, Clone, PartialEq)]
pub enum BlockLine {
    /// The runs of one line, each colored.
    Plain(Vec<(SharedString, u32)>),
    /// The runs of one reply line: its words and how they read.
    Prose(Vec<(SharedString, run_log::Emphasis)>),
    /// One line of a fenced block, read whole.
    Code(SharedString),
}

pub fn block_card(card: BlockCard) -> impl IntoElement {
    let body = !card.lines.is_empty();
    div()
        .flex()
        .flex_col()
        .w_full()
        .py(px(14.0))
        .px(px(16.0))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(card.border))
        .bg(rgb(SURFACE1))
        .text_size(px(LABEL_SIZE))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .gap(px(SPACE_S4))
                .line_height(px(line_of(LABEL_SIZE, 16.0, &card.meta)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .font_family(FONT_MONO)
                        .text_color(rgb(card.title_color))
                        .map(|title| {
                            if card.busy {
                                title.child(working("card-working", SURFACE1, card.title))
                            } else {
                                title
                                    .truncate()
                                    .child(format!("{} {}", card.glyph, card.title))
                            }
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(FONT_UI)
                        .text_color(rgb(card.meta_color))
                        .child(card.meta),
                ),
        )
        .when(body, |block| {
            block.child(
                div()
                    .mt(px(10.0))
                    .font_family(FONT_MONO)
                    .line_height(px(19.0))
                    .children(card.lines.into_iter().map(block_line)),
            )
        })
}

/// One line of a block, as it paints. A fenced line is a band of its own;
/// two beside each other read as one block.
fn block_line(line: BlockLine) -> gpui::AnyElement {
    match line {
        BlockLine::Plain(runs) => div()
            .min_h(px(19.0))
            .child(colored(FONT_MONO, 400, runs))
            .into_any_element(),
        BlockLine::Prose(runs) => div()
            .min_h(px(19.0))
            .child(reply_line(TEXT_SOFT, runs))
            .into_any_element(),
        BlockLine::Code(words) => div()
            .min_h(px(19.0))
            .w_full()
            .py(px(2.0))
            .px(px(10.0))
            .bg(rgb(SURFACE2))
            .text_color(rgb(TEXT_SOFT))
            .child(colored(FONT_MONO, 400, vec![(words, TEXT_SOFT)]))
            .into_any_element(),
    }
}

/// One line of the agent's reply: bold reads at the heading weight, inline
/// code wears the chip's background, and the words keep the reply's color.
pub fn reply_line(color: u32, runs: Vec<(SharedString, run_log::Emphasis)>) -> StyledText {
    let plain = {
        let mut font = gpui::font(FONT_MONO);
        font.weight = gpui::FontWeight(400.0);
        font
    };
    let bold = {
        let mut font = plain.clone();
        font.weight = gpui::FontWeight(HEADING_WEIGHT as f32);
        font
    };
    let text: String = runs.iter().map(|(words, _)| words.as_ref()).collect();
    StyledText::new(text).with_runs(
        runs.iter()
            .map(|(words, how)| TextRun {
                len: words.len(),
                font: match how {
                    run_log::Emphasis::Bold => bold.clone(),
                    _ => plain.clone(),
                },
                color: rgb(color).into(),
                background_color: matches!(how, run_log::Emphasis::Code)
                    .then(|| rgb(SURFACE3).into()),
                underline: None,
                strikethrough: None,
            })
            .collect(),
    )
}

/// One line of text in several colors.
pub fn colored(family: &'static str, weight: u16, runs: Vec<(SharedString, u32)>) -> StyledText {
    let mut font = gpui::font(family);
    font.weight = gpui::FontWeight(weight as f32);
    let text: String = runs.iter().map(|(words, _)| words.as_ref()).collect();
    StyledText::new(text).with_runs(
        runs.iter()
            .map(|(words, color)| TextRun {
                len: words.len(),
                font: font.clone(),
                color: rgb(*color).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            })
            .collect(),
    )
}

/// A count over what it counts, one of a row of equal cards.
pub fn stat_card(count: SharedString, label: SharedString, color: u32) -> impl IntoElement {
    div()
        .flex_1()
        .py(px(14.0))
        .px(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(
            div()
                .font_family(FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(TITLE_SIZE))
                .line_height(px(TITLE_LINE))
                .text_color(rgb(color))
                .child(count),
        )
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(CAPTION_SIZE))
                .line_height(px(line_of(CAPTION_SIZE, 14.0, &label)))
                .text_color(rgb(TEXT_MUTED))
                .child(label),
        )
}

pub fn state_badge(glyph: SharedString, label: SharedString, color: u32) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(7.0))
        .h(px(26.0))
        .px(px(10.0))
        .rounded(px(999.0))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .line_height(px(15.0))
        .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
        .text_color(rgb(TEXT_SOFT))
        .child(if glyph == "●" {
            div().size(px(6.0)).rounded_full().bg(rgb(color))
        } else {
            div()
                .line_height(px(line_of(LABEL_SIZE, 15.0, &glyph)))
                .text_color(rgb(color))
                .child(glyph)
        })
        .child(label)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

/// Text button. `Primary` is the screen's gold element.
pub fn button(label: SharedString, kind: ButtonKind) -> impl IntoElement {
    let (weight, ink, edge, fill) = match kind {
        ButtonKind::Primary => (HEADING_WEIGHT, ON_GOLD, Some(GOLD400), Some(GOLD400)),
        ButtonKind::Secondary => (LABEL_WEIGHT, TEXT, Some(BORDER), Some(SURFACE2)),
        ButtonKind::Ghost => (LABEL_WEIGHT, TEXT_SOFT, None, None),
        ButtonKind::Danger => (LABEL_WEIGHT, ERROR, Some(BORDER), Some(SURFACE2)),
    };
    div()
        .flex()
        .items_center()
        .h(px(CONTROL_HEIGHT_MD))
        .px(px(SPACE_S4))
        .rounded(px(RADIUS_MD))
        .border_1()
        .when_some(edge, |button, edge| button.border_color(rgb(edge)))
        .when_some(fill, |button, fill| button.bg(rgb(fill)))
        .font_family(FONT_UI)
        .font_weight(gpui::FontWeight(weight as f32))
        .text_size(px(CONTROL_SIZE))
        .line_height(px(CONTROL_LINE))
        .text_color(rgb(ink))
        .child(label)
}

/// The Components sheet's toggle. Settings draws its own, [`switch`].
pub fn toggle(on: bool) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .w(px(40.0))
        .h(px(24.0))
        .p(px(2.0))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(if on { GOLD600 } else { BORDER }))
        .bg(rgb(if on { GOLD600 } else { SURFACE3 }))
        .when(on, |track| track.justify_end())
        .child(div().size(px(18.0)).rounded_full().bg(rgb(TEXT)))
}

/// The Settings screen's toggle: 40×23, gold while on, with a white knob.
pub fn switch(on: bool) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .w(px(40.0))
        .h(px(23.0))
        .p(px(2.0))
        .rounded(px(RADIUS_LG))
        .bg(rgb(if on { GOLD400 } else { SURFACE3 }))
        .when(on, |track| track.justify_end())
        .child(div().size(px(19.0)).rounded_full().bg(rgb(KNOB)))
}

/// A closed drop-down: its current choice and a chevron.
pub fn select(choice: SharedString) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .justify_between()
        .min_w(px(170.0))
        .py(px(7.0))
        .px(px(SPACE_S3))
        .rounded(px(RADIUS_MD))
        .border_1()
        .border_color(rgb(BORDER_STRONG))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .line_height(px(15.0))
        .text_color(rgb(TEXT_SOFT))
        .child(choice)
        .child("⌄")
}

/// A one-line text box showing `text`, or its hint, in the code face.
pub fn text_box(text: SharedString) -> gpui::Div {
    div()
        .py(px(9.0))
        .px(px(SPACE_S3))
        .rounded(px(RADIUS_MD))
        .border_1()
        .border_color(rgb(BORDER_STRONG))
        .bg(rgb(SURFACE2))
        .font_family(FONT_MONO)
        .text_size(px(LABEL_SIZE))
        .line_height(px(if text.is_empty() { 0.0 } else { 16.0 }))
        .text_color(rgb(TEXT_MUTED))
        .overflow_hidden()
        .whitespace_nowrap()
        .child(text)
}

/// A slider filled to `share` of its 220px.
pub fn slider(share: f32) -> impl IntoElement {
    const WIDTH: f32 = 220.0;
    let bar = |width: f32, color: u32| {
        div()
            .w(px(width))
            .h(px(4.0))
            .rounded(px(2.0))
            .bg(rgb(color))
    };
    bar(WIDTH, SURFACE3)
        .flex_shrink_0()
        .child(bar(WIDTH * share, GOLD400))
}

/// A small filled tag, such as a role or a count.
pub fn badge(label: SharedString) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .py(px(2.0))
        .px(px(6.0))
        .rounded(px(RADIUS_SM))
        .bg(rgb(SURFACE3))
        .font_family(BADGE_FAMILY)
        .text_size(px(BADGE_SIZE))
        .line_height(px(12.0))
        .font_weight(gpui::FontWeight(BADGE_WEIGHT as f32))
        .text_color(rgb(TEXT_SOFT))
        .child(label)
}

/// One line of the Settings side list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavItem {
    /// A tab of its own, or a heading, which ends in a chevron.
    Top { heading: bool },
    /// A tab under a heading.
    Sub,
}

pub fn nav_item(label: SharedString, item: NavItem, selected: bool) -> impl IntoElement {
    let row = div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .justify_between()
        .pr(px(10.0))
        .rounded(px(RADIUS_CONTROL))
        .font_family(FONT_UI);
    match item {
        NavItem::Top { heading } => row
            .py(px(6.0))
            .pl(px(10.0))
            .text_size(px(CONTROL_SIZE))
            .line_height(px(CONTROL_LINE))
            .text_color(rgb(TEXT_SOFT))
            .child(label)
            .when(heading, |row| row.child("⌄")),
        NavItem::Sub => row
            .py(px(5.0))
            .pl(px(SPACE_S5))
            .text_size(px(LABEL_SIZE))
            .line_height(px(15.0))
            .text_color(rgb(TEXT_MUTED))
            .child(label),
    }
    .when(selected, |row| {
        row.bg(rgb(GOLD400))
            .text_color(rgb(ON_GOLD))
            .font_weight(gpui::FontWeight(HEADING_WEIGHT as f32))
    })
}

/// One line of a menu: what it does, and its shortcut. A line without what
/// it does is drawn dimmed (issue #3953): it does not look clickable.
pub fn menu_item(label: SharedString, hint: SharedString, enabled: bool) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .justify_between()
        .py(px(7.0))
        .px(px(10.0))
        .rounded(px(RADIUS_CONTROL))
        .font_family(FONT_UI)
        .text_size(px(CONTROL_SIZE))
        .line_height(px(CONTROL_LINE))
        .text_color(rgb(if enabled { TEXT } else { TEXT_MUTED }))
        .when(!enabled, |line| line.opacity(crate::theme::ALPHA_DISABLED))
        .child(label)
        .child(
            div()
                .text_size(px(LABEL_SIZE))
                .text_color(rgb(TEXT_MUTED))
                .child(hint),
        )
}

/// The raised panel a menu's lines sit on.
pub fn menu_panel() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .p(px(SPACE_S2))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER_STRONG))
        .bg(rgb(SURFACE3))
}

/// A row of a [`panel`]: label, optional description, and its control.
pub fn settings_row(
    label: SharedString,
    description: Option<SharedString>,
    control: impl IntoElement,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .font_family(FONT_UI)
        .child(
            div()
                .child(
                    div()
                        .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
                        .text_size(px(BODY_SIZE))
                        .line_height(px(17.0))
                        .child(label),
                )
                .children(description.map(|description| {
                    div()
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(15.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(description)
                })),
        )
        .child(control)
}

/// An inline composer chip: path, branch, or a state with its warning sign.
pub fn composer_chip(warning: Option<SharedString>, text: SharedString) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(7.0))
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(RADIUS_MD))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .font_family(FONT_MONO)
        .text_size(px(LABEL_SIZE))
        .line_height(px(16.0))
        .text_color(rgb(TEXT_SOFT))
        .children(warning.map(|sign| div().text_color(rgb(WARNING)).child(sign)))
        .child(text)
}

/// The small capitals over a section of a sheet, 1.6px apart: GPUI has no
/// letter spacing, so each letter is placed by itself, from the label's start
/// so that rounding does not add up. JetBrains Mono is 0.6 of its size wide.
pub fn section_label(label: &str) -> impl IntoElement {
    let step = CAPTION_SIZE * 0.6 + 1.6;
    let letters: Vec<char> = label.to_uppercase().chars().collect();
    div()
        .relative()
        .flex_shrink_0()
        .w(px(step * letters.len() as f32))
        .h(px(14.0))
        .font_family(FONT_MONO)
        .text_size(px(CAPTION_SIZE))
        .line_height(px(14.0))
        .text_color(rgb(TEXT_MUTED))
        .children(letters.into_iter().enumerate().map(|(place, letter)| {
            div()
                .absolute()
                .top_0()
                .left(px(step * place as f32))
                .child(letter.to_string())
        }))
}

/// A session tab in the vertical tabs panel (SPR-2592). The main frame uses
/// 10×12 padding, an 8px radius, a 13px/600 title and an 11px detail row;
/// selection is the surface2 card fill, not a gold edge.
#[derive(Clone)]
pub struct SessionTab {
    pub glyph: SharedString,
    pub title: SharedString,
    /// The session is at work: the Flow loader stands in the glyph's place,
    /// and the detail says so.
    pub busy: bool,
    pub shortcut: SharedString,
    pub detail: Option<SharedString>,
}

pub fn session_tab(tab: &SessionTab) -> impl IntoElement {
    let detail = match (&tab.detail, tab.busy) {
        (Some(detail), true) => Some(format!("{detail} · working").into()),
        (None, true) => Some("working".into()),
        (detail, false) => detail.clone(),
    };
    div()
        .flex()
        .flex_col()
        .py(px(10.0))
        .px(px(12.0))
        .rounded(px(RADIUS_MD))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE2))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .gap(px(SPACE_S1))
                .text_size(px(CODE_SIZE))
                .line_height(px(17.0))
                .font_weight(gpui::FontWeight(600.0))
                .text_color(rgb(TEXT))
                .child(if tab.busy {
                    working("session-working", SURFACE2, tab.title.clone()).into_any_element()
                } else {
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .child(format!("{} {}", tab.glyph, tab.title))
                        .into_any_element()
                })
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .font_weight(gpui::FontWeight(400.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(tab.shortcut.clone()),
                ),
        )
        .when_some(detail, |card, detail: SharedString| {
            card.child(
                div()
                    .mt(px(2.0))
                    .text_size(px(CAPTION_SIZE))
                    .line_height(px(14.0))
                    .font_weight(gpui::FontWeight(400.0))
                    .text_color(rgb(TEXT_MUTED))
                    .child(detail),
            )
        })
}

/// One agent row in the Fleet sidebar (SPR-2592): coloured status glyph,
/// agent name, shortcut, and a muted `stage · issue` line.
#[derive(Clone)]
pub struct FleetAgent {
    pub name: SharedString,
    pub shortcut: SharedString,
    pub glyph: SharedString,
    pub glyph_color: u32,
    pub detail: SharedString,
    pub active: bool,
}

pub fn fleet_agent_row(agent: &FleetAgent) -> impl IntoElement {
    let mut row = div()
        .flex()
        .flex_col()
        .py(px(9.0))
        .px(px(10.0))
        .rounded(px(RADIUS_MD));
    if agent.active {
        row = row.border_1().border_color(rgb(BORDER)).bg(rgb(SURFACE2));
    }
    row.child(
        div()
            .flex()
            .flex_row()
            .justify_between()
            .text_size(px(CODE_SIZE))
            .line_height(px(line_of(CODE_SIZE, CONTROL_LINE, &agent.glyph)))
            .text_color(rgb(TEXT))
            .child(colored(
                FONT_UI,
                LABEL_WEIGHT,
                vec![
                    (agent.glyph.clone(), agent.glyph_color),
                    (format!(" {}", agent.name).into(), TEXT),
                ],
            ))
            .child(
                div()
                    .font_family(MICRO_FAMILY)
                    .font_weight(gpui::FontWeight(MICRO_WEIGHT as f32))
                    .text_size(px(MICRO_SIZE))
                    .line_height(px(MICRO_LINE))
                    .text_color(rgb(TEXT_MUTED))
                    .child(agent.shortcut.clone()),
            ),
    )
    .child(
        div()
            .mt(px(2.0))
            .text_size(px(CAPTION_SIZE))
            .line_height(px(14.0))
            .font_weight(gpui::FontWeight(400.0))
            .text_color(rgb(TEXT_MUTED))
            .child(agent.detail.clone()),
    )
}
