//! The Kite frame "Settings - Shortcuts"
//! (`ea12ee98-7944-4c45-b83c-46686ba44197`): every shortcut in one searchable
//! list, its keys, and the ways to change them. What is listed comes from
//! `spiral_core::shortcuts`.

use gpui::prelude::*;
use gpui::{div, rgb, AnyElement, FontWeight};
use spiral_core::shortcuts::{Group, Id, Keymap, Row, What};

use crate::kit::letters::Letters;
use crate::kit::press::Feel;
use crate::kit::{keycap, Tip};
use crate::look::px;
use crate::shell::{acts, OnAction, SearchText, ShellAction};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_SIZE, FONT_DISPLAY, FONT_UI, GOLD400, LABEL_SIZE, RADIUS_MD,
    SPACE_S2, SURFACE2, TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

/// The frame's sizes that have no token.
const TITLE_SIZE: f32 = 24.0;
const LEAD_SIZE: f32 = 12.5;
const WARNING_SIZE: f32 = 11.5;
const HEADING_SIZE: f32 = 10.5;
const HEADING_LINE: f32 = 13.0;
const ROW: f32 = 30.0;
const CONTROL: f32 = 32.0;
const COLUMN_GAP: f32 = 28.0;
const GROUP_GAP: f32 = 14.0;
const ROW_GAP: f32 = 6.0;
const EDIT: f32 = 14.0;

/// Where the keyboard stands on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Row(Id),
    ResetAll,
}

/// What a person can do on this page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Search,
    /// Wait for the keys that are to run this.
    Record(Id),
    Reset(Id),
    ResetAll,
}

/// What the page shows.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub keymap: Keymap,
    pub search: SearchText,
    /// The shortcut waiting for its new keys.
    pub recording: Option<Id>,
    pub cursor: Option<Target>,
    /// Why the last change was refused: the words before the colon, and
    /// those after.
    pub warning: Option<(String, String)>,
}

impl View {
    /// The rows the keyboard can stand on, then "Reset defaults".
    pub fn targets(&self) -> Vec<Target> {
        let groups = self.keymap.groups(&self.search.text);
        // Down the left column, then down the right one.
        let (left, right): (Vec<_>, Vec<_>) = groups.iter().partition(|group| group.left);
        let rows = left.into_iter().chain(right).flat_map(|group| &group.rows);
        rows.filter_map(|row| match row.what {
            What::Bound { id, .. } => Some(Target::Row(id)),
            _ => None,
        })
        .chain([Target::ResetAll])
        .collect()
    }

    /// How far down the page the row of `id` begins, near enough to bring it
    /// into view.
    pub fn depth(&self, id: Id) -> f32 {
        let groups = self.keymap.groups(&self.search.text);
        for left in [true, false] {
            // The title, its lead and the search.
            let mut at = 130.0;
            for group in groups.iter().filter(|group| group.left == left) {
                at += HEADING_LINE + 2.0;
                for row in &group.rows {
                    if matches!(row.what, What::Bound { id: of, .. } if of == id) {
                        return at;
                    }
                    at += ROW;
                }
                at += GROUP_GAP;
            }
        }
        0.0
    }
}

pub(super) fn page(view: &View, on: &OnAction) -> impl IntoElement {
    let groups = view.keymap.groups(&view.search.text);
    // A file edited by hand can hold two bindings on one key.
    let warning = view
        .warning
        .clone()
        .or_else(|| view.keymap.conflict().map(|shared| shared.said()));
    let mut count = 0;
    let mut column = |left: bool| {
        div().flex().flex_col().flex_1().min_w(px(0.0)).children(
            groups
                .iter()
                .filter(|group| group.left == left)
                .map(|group| section(group, view, &mut count, on))
                .collect::<Vec<_>>(),
        )
    };
    let columns = [column(true), column(false)];
    let about = view.cursor.and_then(|cursor| {
        let rows = groups.iter().flat_map(|group| &group.rows);
        rows.into_iter().find_map(|row| match row.what {
            What::Bound { id, .. } if cursor == Target::Row(id) => Some(row.about),
            _ => None,
        })
    });
    div()
        .flex()
        .flex_col()
        .font_family(FONT_UI)
        .child(
            div()
                .font_family(FONT_DISPLAY)
                .font_weight(FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(TITLE_SIZE))
                .line_height(px(31.0))
                .text_color(rgb(TEXT))
                .child("Shortcuts"),
        )
        .child(
            div()
                .mt(px(4.0))
                .text_size(px(LEAD_SIZE))
                .line_height(px(18.0))
                .text_color(rgb(TEXT_SOFT))
                .child(
                    "Every Spiral shortcut in one place. Click ✎ to rebind; conflicts are \
                     flagged before saving.",
                ),
        )
        .child(toolbar(view, on))
        .when_some(warning, |page, (lead, rest)| {
            page.child(warning_box(lead, rest))
        })
        .when(groups.is_empty(), |page| {
            page.child(
                div()
                    .mb(px(GROUP_GAP))
                    .text_size(px(LABEL_SIZE))
                    .text_color(rgb(TEXT_MUTED))
                    .debug_selector(|| "shortcuts-none".into())
                    .child("No shortcuts match"),
            )
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(COLUMN_GAP))
                .children(columns),
        )
        .child(
            div()
                .mt(px(2.0))
                .text_size(px(CAPTION_SIZE))
                .line_height(px(14.0))
                .text_color(rgb(TEXT_MUTED))
                .child(match about {
                    Some(about) => format!("{about} Enter rebinds, ⌫ resets."),
                    None => "macOS symbols shown. Tab steps through the rows.".into(),
                }),
        )
}

fn toolbar(view: &View, on: &OnAction) -> impl IntoElement {
    let chosen = view.cursor == Some(Target::ResetAll);
    let field = |border: u32| {
        div()
            .h(px(CONTROL))
            .flex()
            .flex_row()
            .items_center()
            .rounded(px(RADIUS_MD))
            .border_1()
            .border_color(rgb(border))
            .text_size(px(LABEL_SIZE))
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S2))
        .mt(px(14.0))
        .mb(px(10.0))
        .child(
            div().flex_1().min_w(px(0.0)).child(super::listed::hint(
                ("shortcuts-search-tip", 0),
                "Find a shortcut by action or keys (⌘F)",
                acts(
                    "shortcuts-search",
                    on,
                    ShellAction::Shortcuts(Act::Search),
                    Feel::Field,
                    field(BORDER)
                        .px(px(10.0))
                        .bg(rgb(SURFACE2))
                        .text_color(rgb(TEXT))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(
                            view.search
                                .element("⌕ Search by action or keys (ex. “shift up”)", true),
                        ),
                ),
            )),
        )
        .child(super::listed::hint(
            ("shortcuts-reset-tip", 0),
            "Put every shortcut back (Tab to it, then Enter)",
            acts(
                "shortcuts-reset",
                on,
                ShellAction::Shortcuts(Act::ResetAll),
                Feel::Fitted(RADIUS_MD),
                field(if chosen { GOLD400 } else { BORDER_STRONG })
                    .px(px(12.0))
                    .text_color(rgb(TEXT_SOFT))
                    .child("Reset defaults"),
            ),
        ))
}

fn warning_box(lead: String, rest: String) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S2))
        .mb(px(GROUP_GAP))
        .py(px(7.0))
        .px(px(10.0))
        .rounded(px(RADIUS_MD))
        .relative()
        .overflow_hidden()
        .border_1()
        .border_color(rgb(BORDER))
        // GPUI gives a box one border color: the warning's side is a bar.
        .child(
            div()
                .absolute()
                .left(px(0.0))
                .top(px(0.0))
                .bottom(px(0.0))
                .w(px(2.0))
                .bg(rgb(WARNING)),
        )
        .text_size(px(WARNING_SIZE))
        .line_height(px(15.0))
        .text_color(rgb(TEXT_SOFT))
        .child(div().text_color(rgb(WARNING)).child("⚠"))
        .child(
            div()
                .flex_shrink_0()
                .font_weight(FontWeight(TITLE_WEIGHT as f32))
                .text_color(rgb(TEXT))
                .child(lead),
        )
        .child(div().flex_1().min_w(px(0.0)).child(rest))
}

fn section(group: &Group, view: &View, count: &mut usize, on: &OnAction) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .mb(px(GROUP_GAP))
        .child(
            div().mb(px(2.0)).child(
                Letters {
                    family: FONT_UI,
                    size: HEADING_SIZE,
                    weight: TITLE_WEIGHT as f32,
                    color: TEXT_MUTED,
                    line: HEADING_LINE,
                    spacing: 1.2,
                    centered: false,
                }
                .set(group.title),
            ),
        )
        .children(
            group
                .rows
                .iter()
                .map(|row| {
                    *count += 1;
                    line(row, view, *count, on)
                })
                .collect::<Vec<_>>(),
        )
}

fn line(row: &Row, view: &View, at: usize, on: &OnAction) -> AnyElement {
    let about = row.about;
    let bound = match row.what {
        What::Bound { id, .. } => Some(id),
        _ => None,
    };
    let recording = bound.is_some() && view.recording == bound;
    let chosen = recording || bound.is_some_and(|id| view.cursor == Some(Target::Row(id)));
    let name = div()
        .flex_1()
        .min_w(px(0.0))
        .truncate()
        .text_size(px(LABEL_SIZE))
        .text_color(rgb(TEXT))
        .child(row.name);
    let line = div()
        .id(("shortcut-row", at))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(ROW_GAP))
        .h(px(ROW))
        .border_b_1()
        .border_color(rgb(if chosen { GOLD400 } else { BORDER }))
        .tooltip(move |_, cx| cx.new(|_| Tip(about.into())).into())
        .child(name);
    let note = |words: &'static str, color: u32| {
        div()
            .flex_shrink_0()
            .text_size(px(HEADING_SIZE))
            .text_color(rgb(color))
            .child(words)
    };
    // The column the pencil stands in, kept where there is none.
    let gap = || div().w(px(EDIT)).flex_shrink_0();
    match &row.what {
        What::Fixed { caps } => line
            .children(caps.iter().map(|cap| keycap(cap.clone().into())))
            .child(gap()),
        What::Bound {
            id,
            caps,
            changed,
            conflict,
        } => {
            let id = *id;
            let line = line.when(*conflict, |line| line.child(note("⚠", WARNING)));
            let line = if recording {
                line.child(note("Press keys · esc cancels", GOLD400))
            } else {
                line.children(caps.iter().map(|cap| keycap(cap.clone().into())))
            };
            let glyph = |words: &'static str| {
                div()
                    .w(px(EDIT))
                    .flex()
                    .justify_center()
                    .text_size(px(CAPTION_SIZE))
                    .text_color(rgb(TEXT_MUTED))
                    .child(words)
            };
            line.when(*changed, |line| {
                line.child(super::listed::hint(
                    ("shortcut-reset-tip", at),
                    "Put the default keys back (⌫ on the row)",
                    acts(
                        ("shortcut-reset", at),
                        on,
                        ShellAction::Shortcuts(Act::Reset(id)),
                        Feel::Fitted(RADIUS_MD),
                        glyph("↺"),
                    ),
                ))
            })
            .child(super::listed::hint(
                ("shortcut-edit-tip", at),
                "Press new keys for it (Enter on the row)",
                acts(
                    ("shortcut-edit", at),
                    on,
                    ShellAction::Shortcuts(Act::Record(id)),
                    Feel::Fitted(RADIUS_MD),
                    glyph("✎"),
                ),
            ))
        }
    }
    .into_any_element()
}
