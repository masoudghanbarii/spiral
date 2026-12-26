//! The rows of the Projects sidebar, as the Kite frame "Main - New agent
//! conversation" draws them.

use gpui::prelude::*;
use gpui::{canvas, div, point, px, rgb, SharedString, TextAlign, TextRun};

use super::loader;
use crate::theme::{
    BORDER, CAPTION_SIZE, CONTROL_LINE, CONTROL_SIZE, FONT_MONO, FONT_UI, GOLD500, HEADING_WEIGHT,
    LABEL_SIZE, RADIUS_CONTROL, RADIUS_MD, SPACE_S2, SURFACE1, SURFACE2, TEXT, TEXT_MUTED,
    TEXT_SOFT,
};

/// The corner of an open project's card.
pub const CARD_RADIUS: f32 = 10.0;

/// The line height the frame leaves its 11px words.
const CAPTION_LINE: f32 = 13.0;

/// The height of the small capitals over a group.
const LABEL_LINE: f32 = 14.0;

/// How far apart the letters over a group of rows stand.
const SPACING: f32 = 1.2;

/// One session of a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub glyph: SharedString,
    pub color: u32,
    pub name: SharedString,
    pub status: SharedString,
    /// `#131`; empty for a session without a work item.
    pub item: SharedString,
    /// The Flow loader stands in the glyph's place.
    pub busy: bool,
    pub active: bool,
}

pub fn session_row(row: &SessionRow) -> impl IntoElement {
    let ground = if row.active { SURFACE1 } else { SURFACE2 };
    line(8.0)
        // The edge is always there, so a click moves nothing.
        .border_l_2()
        .border_color(if row.active {
            rgb(GOLD500)
        } else {
            rgb(ground)
        })
        .when(row.active, |line| line.bg(rgb(ground)))
        .child(sign(if row.busy {
            loader::flow("session-working", CAPTION_SIZE, ground).into_any_element()
        } else {
            caption(row.color, row.glyph.clone()).into_any_element()
        }))
        .child(name(TEXT, row.name.clone()))
        .child(caption(TEXT_MUTED, row.status.clone()))
        .child(
            caption(TEXT_MUTED, row.item.clone())
                .ml_auto()
                .font_family(FONT_MONO),
        )
}

/// What stands at the right of a [`link_row`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trail {
    Count(usize),
    /// It leads to a screen of its own.
    Onward,
    /// There is nothing to count.
    Bare,
}

/// A row that leads somewhere: `left` is the space before its words.
pub fn link_row(label: &'static str, trail: Trail, left: f32) -> impl IntoElement {
    line(left)
        .text_color(rgb(TEXT_SOFT))
        .child(label)
        .children(match trail {
            Trail::Count(count) => Some(caption(TEXT_MUTED, count.to_string().into()).ml_auto()),
            Trail::Onward => Some(div().ml_auto().text_color(rgb(TEXT_MUTED)).child("›")),
            Trail::Bare => None,
        })
}

/// An open project's name and branch, over its rows.
pub fn project_header(project: SharedString, branch: Option<SharedString>) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S2))
        .pt(px(4.0))
        .px(px(6.0))
        .pb(px(6.0))
        .font_family(FONT_UI)
        .text_size(px(CONTROL_SIZE))
        .line_height(px(CONTROL_LINE))
        .child(sign(caption(TEXT_MUTED, "⌄".into())))
        .child(name(TEXT, project).font_weight(gpui::FontWeight(HEADING_WEIGHT as f32)))
        .children(branch.map(|branch| {
            caption(TEXT_MUTED, format!("⎇ {branch}").into())
                .ml_auto()
                .min_w(px(0.0))
                .flex_shrink(1.0)
                .truncate()
                .font_family(FONT_MONO)
        }))
}

/// The card an open project stands on: its header, then its rows.
pub fn project_card(header: impl IntoElement, rows: gpui::Div) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(2.0))
        .pt(px(6.0))
        .px(px(6.0))
        .pb(px(8.0))
        .rounded(px(CARD_RADIUS))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE2))
        .child(header)
        .child(
            rows.flex()
                .flex_col()
                .gap(px(2.0))
                .ml(px(13.0))
                .pt(px(2.0))
                .pl(px(10.0))
                .border_l_1()
                .border_color(rgb(BORDER)),
        )
}

/// A closed project and how many sessions it holds.
pub fn project_line(project: SharedString, sessions: usize) -> impl IntoElement {
    let count = match sessions {
        1 => "1 session".to_string(),
        count => format!("{count} sessions"),
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S2))
        .py(px(8.0))
        .px(px(10.0))
        .rounded(px(RADIUS_MD))
        .font_family(FONT_UI)
        .text_size(px(CONTROL_SIZE))
        .line_height(px(CONTROL_LINE))
        .child(caption(TEXT_MUTED, "›".into()))
        .child(name(TEXT_SOFT, project))
        .child(caption(TEXT_MUTED, count.into()).ml_auto())
}

/// The small capitals over a group of rows. GPUI has no letter spacing, so
/// each letter is painted where the line would put it, and that much further.
pub fn spaced_label(label: &'static str) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            let run = |len| TextRun {
                len,
                font: gpui::font(FONT_UI),
                color: rgb(TEXT_MUTED).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let shape = |text: &str| {
                window.text_system().shape_line(
                    text.to_string().into(),
                    px(CAPTION_SIZE),
                    &[run(text.len())],
                    None,
                )
            };
            let whole = shape(label);
            let letters: Vec<_> = label
                .char_indices()
                .enumerate()
                .map(|(place, (at, letter))| {
                    let x = whole.x_for_index(at) + px(SPACING * place as f32);
                    (x, shape(&letter.to_string()))
                })
                .collect();
            for (x, letter) in letters {
                // A letter that cannot be painted is left out.
                let _ = letter.paint(
                    bounds.origin + point(x, px(0.0)),
                    px(LABEL_LINE),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        },
    )
    .w_full()
    .h(px(LABEL_LINE))
}

/// The quiet line under a project's sessions that starts another.
pub fn new_session() -> impl IntoElement {
    div()
        .pt(px(2.0))
        .pr(px(8.0))
        .pb(px(6.0))
        .pl(px(26.0))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .line_height(px(super::line_of(LABEL_SIZE, 15.0, "＋")))
        .text_color(rgb(TEXT_MUTED))
        .child("＋ New session")
}

fn line(left: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S2))
        .h(px(32.0))
        .pl(px(left))
        .pr(px(8.0))
        .rounded(px(RADIUS_CONTROL))
        .font_family(FONT_UI)
        .text_size(px(CONTROL_SIZE))
        .line_height(px(CONTROL_LINE))
}

/// The sign before a name. macOS draws the signs wider than the frame has
/// them, and each a width of its own; the names stand where the frame has them.
fn sign(sign: impl IntoElement) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .w(px(7.0))
        .child(sign)
}

/// A name gives way to what stands beside it.
fn name(color: u32, name: SharedString) -> gpui::Div {
    div()
        .min_w(px(0.0))
        .truncate()
        .text_color(rgb(color))
        .child(name)
}

fn caption(color: u32, words: SharedString) -> gpui::Div {
    div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .text_size(px(CAPTION_SIZE))
        .line_height(px(CAPTION_LINE))
        .text_color(rgb(color))
        .child(words)
}
