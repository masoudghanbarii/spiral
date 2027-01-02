//! The Connectors tab, as the Kite frame "Settings - Connectors" draws it:
//! the catalog by group, and for each connector what it may do.

use gpui::prelude::*;
use gpui::{div, rgb, AnyElement};
use spiral_core::connectors::page::{counts, sections, standing, Filter, Fold, Folds};
use spiral_core::connectors::page::{Row, Section, State};
use spiral_core::connectors::sheet::{Does, Field, Sheet};
use spiral_core::connectors::Connections;

use super::listed::hint;
use super::Cursor;
use crate::kit::letters::Letters;
use crate::kit::press::Feel;
use crate::kit::Tip;
use crate::look::px;
use crate::shell::{acts, OnAction, SearchText, ShellAction};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_SIZE, CONTROL_LINE, CONTROL_SIZE, FONT_DISPLAY, FONT_UI,
    HEADING_WEIGHT, LABEL_SIZE, RADIUS_MD, SPACE_S1, SPACE_S2, SPACE_S3, SUCCESS, SURFACE1,
    SURFACE2, TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

const TITLE: f32 = 24.0;
/// The frame spaces its headings by 0.06 of their size.
const SPACING: f32 = 0.72;

/// What a person does on the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// Type into the page's search.
    Search,
    Show(Filter),
    /// Set how far a group is open.
    Fold(&'static str, Fold),
    /// Connect this one, or connect it again.
    Connect(&'static str),
    /// A button of the Connect sheet.
    Sheet(Does),
    /// Write into a field of the sheet.
    Type(Field),
}

/// What the page shows.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub connections: Connections,
    pub filter: Filter,
    pub folds: Folds,
    pub search: SearchText,
    pub sheet: Option<Sheet>,
    /// The sheet's fields, by [`Field::at`]; the key already as dots.
    pub fields: [SearchText; 3],
}

/// The stops Tab makes on the page, top down.
pub fn stops(view: &View) -> Vec<Act> {
    let mut stops = vec![
        Act::Search,
        Act::Show(Filter::All),
        Act::Show(Filter::Connected),
        Act::Show(Filter::Attention),
    ];
    let searching = view.filter != Filter::All || !view.search.text.trim().is_empty();
    for group in sections(
        &view.connections,
        view.filter,
        &view.search.text,
        &view.folds,
    ) {
        if !searching {
            stops.push(Act::Fold(group.title, turned(group.fold)));
            if group.fold == Fold::First && !group.hint.is_empty() {
                stops.push(Act::Fold(group.title, Fold::Open));
            }
        }
        stops.extend(group.rows.iter().map(|row| Act::Connect(row.entry.name)));
    }
    // An open group's head and its hint can ask for the same.
    stops.dedup();
    stops
}

/// What a press on a group's head makes of it.
fn turned(fold: Fold) -> Fold {
    match fold {
        Fold::Closed => Fold::Open,
        _ => Fold::Closed,
    }
}

pub(super) fn connectors(view: &View, cursor: &Cursor, on: &OnAction) -> impl IntoElement {
    let (_, available) = counts();
    let (working, expired) = standing(&view.connections);
    let groups = sections(
        &view.connections,
        view.filter,
        &view.search.text,
        &view.folds,
    );
    let attention = match expired {
        0 => "Needs attention".to_string(),
        count => format!("Needs attention · {count}"),
    };
    let line = |color| {
        div()
            .text_size(px(LABEL_SIZE))
            .line_height(px(15.0))
            .text_color(rgb(color))
    };
    div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S2))
        .child(
            div()
                .flex()
                .gap(px(SPACE_S3))
                .child(
                    div()
                        .font_family(FONT_DISPLAY)
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(TITLE))
                        .line_height(px(31.0))
                        .child("Connectors"),
                )
                .child(
                    line(TEXT_SOFT)
                        .flex()
                        .mt(px(12.0))
                        .ml_auto()
                        .when(working > 0, |line| {
                            line.child(
                                div()
                                    .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                                    .text_color(rgb(SUCCESS))
                                    .child("✓\u{a0}"),
                            )
                        })
                        .child(format!("{working} connected · {available} available")),
                ),
        )
        .child(line(TEXT_SOFT).mt(px(-4.0)).child(
            "Connect once, use in any factory block. Scopes and references only, never secret values.",
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(SPACE_S2))
                .h(px(32.0))
                .child(hint(
                    ("connectors-search-tip", 0),
                    "Narrow the list by name or group (⌘F)",
                    cursor.ring(
                        ShellAction::Connectors(Act::Search),
                        acts(
                            "connectors-search",
                            on,
                            ShellAction::Connectors(Act::Search),
                            Feel::Field,
                            line(TEXT)
                                .w(px(260.0))
                                .py(px(7.0))
                                .px(px(10.0))
                                .rounded(px(RADIUS_MD))
                                .border_1()
                                .border_color(rgb(BORDER))
                                .bg(rgb(SURFACE1))
                                .truncate()
                                .child(view.search.element(PLACEHOLDER, true)),
                        ),
                    ),
                ))
                .child(pill("All".into(), Filter::All, view, cursor, on))
                .child(pill("Connected".into(), Filter::Connected, view, cursor, on))
                .child(pill(attention, Filter::Attention, view, cursor, on)),
        )
        .when(groups.is_empty(), |page| {
            let words = match (view.search.text.trim(), view.filter) {
                ("", Filter::Connected) => "Nothing is connected yet.",
                ("", _) => "Nothing needs attention.",
                _ => "No connector matches.",
            };
            page.child(
                line(TEXT_MUTED)
                    .debug_selector(|| "connectors-none".into())
                    .mt(px(SPACE_S2))
                    .child(words),
            )
        })
        .children({
            let searching = view.filter != Filter::All || !view.search.text.trim().is_empty();
            groups
                .into_iter()
                .map(move |group| section(group, searching, cursor, on))
        })
}

const PLACEHOLDER: &str = "⌕ Search 17 connectors";

fn pill(
    words: String,
    filter: Filter,
    view: &View,
    cursor: &Cursor,
    on: &OnAction,
) -> impl IntoElement {
    let on_now = view.filter == filter;
    let pill = div()
        .py(px(6.0))
        .px(px(10.0))
        .rounded_full()
        .border_1()
        .text_size(px(LABEL_SIZE))
        .line_height(px(15.0));
    let pill = match on_now {
        true => pill
            .border_color(rgb(BORDER_STRONG))
            .bg(rgb(SURFACE2))
            .font_weight(gpui::FontWeight(HEADING_WEIGHT as f32))
            .text_color(rgb(TEXT)),
        false => pill.border_color(rgb(BORDER)).text_color(rgb(TEXT_SOFT)),
    };
    let tip = match filter {
        Filter::All => "Show every connector",
        Filter::Connected => "Show only what is connected",
        Filter::Attention => "Show only what needs to be connected again",
    };
    let show = ShellAction::Connectors(Act::Show(filter));
    hint(
        ("connectors-filter-tip", filter as usize),
        tip,
        cursor.ring(
            show.clone(),
            acts(
                ("connectors-filter", filter as usize),
                on,
                show,
                Feel::Fitted(15.0),
                pill.child(words),
            ),
        ),
    )
}

/// A heading in capitals, as wide as its letters stand.
fn heading(title: &'static str) -> impl IntoElement {
    let letters = Letters {
        family: FONT_UI,
        size: LABEL_SIZE,
        weight: TITLE_WEIGHT as f32,
        color: TEXT,
        line: 15.0,
        spacing: SPACING,
        centered: false,
    };
    div()
        .relative()
        .flex_shrink_0()
        .pr(px(SPACING * title.chars().count() as f32))
        .text_size(px(LABEL_SIZE))
        .line_height(px(15.0))
        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
        // It gives the place its width; the letters are set over it.
        .child(div().invisible().child(title))
        .child(div().absolute().inset_0().child(letters.set(title)))
}

fn section(group: Section, searching: bool, cursor: &Cursor, on: &OnAction) -> AnyElement {
    let title = group.title;
    let closed = group.fold == Fold::Closed;
    let turn = turned(group.fold);
    let small = || {
        div()
            .flex_shrink_0()
            .text_size(px(CAPTION_SIZE))
            .line_height(px(14.0))
            .text_color(rgb(TEXT_MUTED))
    };
    let hint = small().child(group.hint.clone());
    let hint = match group.fold {
        Fold::First if !group.hint.is_empty() => cursor
            .ring(
                ShellAction::Connectors(Act::Fold(title, Fold::Open)),
                acts(
                    (gpui::ElementId::from("connectors-more"), title),
                    on,
                    ShellAction::Connectors(Act::Fold(title, Fold::Open)),
                    Feel::Words,
                    hint,
                ),
            )
            .id((gpui::ElementId::from("connectors-more-tip"), title))
            .debug_selector(move || format!("connectors-more-tip-{title}"))
            .tooltip(|_, cx| cx.new(|_| Tip("Show the whole group".into())).into())
            .into_any_element(),
        _ => hint.into_any_element(),
    };
    let head = div()
        .flex()
        .items_center()
        .gap(px(SPACE_S2))
        .child(match closed {
            true => small().w(px(4.0)).child("›"),
            false => small().w(px(7.0)).child("⌄"),
        })
        .child(heading(title))
        .child(small().child(group.count.to_string()));
    let head = div()
        .flex()
        .items_center()
        .justify_between()
        .h(px(if closed { 30.0 } else { 28.0 }))
        .px(px(SPACE_S1))
        .when(closed, |head| head.border_b_1().border_color(rgb(BORDER)))
        .child(match searching {
            // A search has opened every group it leaves.
            true => head.into_any_element(),
            false => cursor
                .ring(
                    ShellAction::Connectors(Act::Fold(title, turn)),
                    acts(
                        (gpui::ElementId::from("connectors-group"), title),
                        on,
                        ShellAction::Connectors(Act::Fold(title, turn)),
                        Feel::Words,
                        head,
                    ),
                )
                .id((gpui::ElementId::from("connectors-group-tip"), title))
                .debug_selector(move || format!("connectors-group-tip-{title}"))
                .tooltip(move |_, cx| {
                    let words = match closed {
                        true => "Open the group",
                        false => "Close the group",
                    };
                    cx.new(|_| Tip(words.into())).into()
                })
                .into_any_element(),
        })
        .child(hint);
    div()
        .flex()
        .flex_col()
        // Closed groups stand one under the other.
        .when(closed, |section| section.top(px(2.0)).mb(px(-SPACE_S2)))
        .child(head)
        .children(group.rows.into_iter().map(|one| row(one, cursor, on)))
        .into_any_element()
}

fn row(row: Row, cursor: &Cursor, on: &OnAction) -> impl IntoElement {
    let name = row.entry.name;
    let button = |border, words: gpui::Div| {
        words
            .flex()
            .items_center()
            .h(px(28.0))
            .rounded(px(RADIUS_MD))
            .border_1()
            .border_color(rgb(border))
            .bg(rgb(SURFACE2))
    };
    let signed = |sign: &'static str, color, words: &'static str, ink| {
        let sign = div().text_color(rgb(color)).child(sign);
        button(BORDER, div().px(px(10.0)).gap(px(6.0)))
            .child(sign)
            .child(div().text_color(rgb(ink)).child(words))
    };
    let tip = match row.state {
        State::Connect => format!("Connect {name}"),
        State::Connected => format!("See, reconnect or disconnect {name}"),
        State::Expired => format!("{name} stopped accepting the key; connect it again"),
    };
    let connect = |content: gpui::Div| {
        cursor
            .ring(
                ShellAction::Connectors(Act::Connect(name)),
                acts(
                    (gpui::ElementId::from("connect"), name),
                    on,
                    ShellAction::Connectors(Act::Connect(name)),
                    Feel::Fitted(RADIUS_MD),
                    content,
                ),
            )
            .id((gpui::ElementId::from("connect-tip"), name))
            .debug_selector(move || format!("connect-tip-{name}"))
            .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone().into())).into())
            .into_any_element()
    };
    let state = match row.state {
        State::Connect => connect(
            button(BORDER_STRONG, div().px(px(SPACE_S3)))
                .font_weight(gpui::FontWeight(HEADING_WEIGHT as f32))
                .child("Connect"),
        ),
        State::Connected => connect(signed("✓", SUCCESS, "Connected", TEXT_SOFT)),
        State::Expired => connect(signed("⚠", WARNING, "Reconnect", TEXT)),
    };
    div()
        .flex()
        .items_center()
        .gap(px(SPACE_S3))
        .h(px(38.0))
        .px(px(SPACE_S1))
        .border_b_1()
        .border_color(rgb(BORDER))
        .text_size(px(LABEL_SIZE))
        .line_height(px(15.0))
        .child(
            div()
                .w(px(150.0))
                .flex_shrink_0()
                .truncate()
                .text_size(px(CONTROL_SIZE))
                .line_height(px(CONTROL_LINE))
                .font_weight(gpui::FontWeight(HEADING_WEIGHT as f32))
                .child(name),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .text_color(rgb(TEXT_SOFT))
                .child(row.entry.about),
        )
        .child(
            div()
                .flex()
                .justify_end()
                .w(px(152.0))
                .flex_shrink_0()
                .text_size(px(CAPTION_SIZE))
                .text_color(rgb(TEXT_MUTED))
                .child(div().flex_shrink_0().child(row.scope)),
        )
        .child(
            div()
                .flex()
                .justify_end()
                .w(px(118.0))
                .flex_shrink_0()
                .child(state),
        )
}

/// The sheet the frame shows over the page.
pub(super) fn drawn_sheet() -> View {
    use spiral_core::connectors::{manifest, sheet::Step, Reach};
    View {
        sheet: manifest("github").map(|manifest| Sheet {
            manifest,
            step: Step::Ready,
            reach: Reach::Shared,
            was: None,
            project: Some("/spiral".into()),
        }),
        ..drawn()
    }
}

/// The connections the frame shows.
pub(super) fn drawn() -> View {
    use spiral_core::connectors::{Connection, Reach};
    let one = |id: &str, scopes: &[&str], expired| {
        let connection = Connection {
            reach: Reach::Shared,
            scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
            expired,
            ..Connection::default()
        };
        (id.to_string(), connection)
    };
    View {
        connections: Connections::from([
            one("github", &["github-repo", "github-pr"], false),
            one("github-actions", &["github-checks"], false),
            one("github-issues", &["github-issues"], false),
            one("linear", &["linear-issues"], true),
            one("slack", &["slack-post", "slack-read"], false),
        ]),
        ..View::default()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_search_says_how_many_there_are() {
        let (all, _) = spiral_core::connectors::page::counts();
        assert_eq!(super::PLACEHOLDER, format!("⌕ Search {all} connectors"));
    }
}
