//! Component kit v1 (SPR-2589). Screens compose these; they never style raw.
//!
//! Colors, radii, spacing and type sizes use the generated theme. A few
//! component geometry values are fixed constants documented in the PR
//! (work row padding 11x14, selected edge 3, glyph slot 16, tab
//! selection edge 3, switch 40/23/19/2, 1px hairlines).
//! Gold marks the primary action, the selection and live state, exactly
//! where the named frame draws it; nothing decorative.

use gpui::prelude::*;
use gpui::{div, px, rgb, App, SharedString, Window};

use crate::theme::{
    BODY_SIZE, BORDER, BORDER_STRONG, CAPTION_SIZE, CODE_SIZE, CONTROL_HEIGHT_MD, FONT_DISPLAY,
    FONT_MONO, FONT_UI, GOLD400, GOLD600, GOLD900, HEADING_SIZE, HEADING_WEIGHT, LABEL_SIZE,
    LABEL_WEIGHT, MICRO_FAMILY, MICRO_LINE, MICRO_SIZE, MICRO_WEIGHT, ON_GOLD, RADIUS_LG,
    RADIUS_MD, SPACE_S1, SPACE_S2, SPACE_S3, SPACE_S4, SURFACE1, SURFACE2, TEXT, TEXT_MUTED,
    TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

/// The sleep dim (issue #1579): a parked item's row drops to this
/// opacity — one flat layer on the row itself, never compounded down
/// the children, so the row reads as "asleep" without losing its
/// glyph or label legibility. Opacity, not a color: the row keeps its
/// WARNING token colors underneath.
pub const SLEEP_DIM: f32 = 0.55;

/// A flat surface panel: hairline border, 12px radius, 16px padding.
pub fn panel(title: Option<SharedString>, body: impl IntoElement) -> impl IntoElement {
    let mut panel = div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S2))
        .p(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1));
    if let Some(title) = title {
        panel = panel.child(
            div()
                .font_family(FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(HEADING_SIZE))
                .text_color(rgb(TEXT))
                .child(title),
        );
    }
    panel.child(body)
}

/// A tab card in the left panel. Selection is a neutral edge; gold is
/// reserved for live status.
pub fn tab_card(
    title: SharedString,
    shortcut: SharedString,
    detail: Option<SharedString>,
    active: bool,
) -> impl IntoElement {
    let mut card = div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S2))
        .p(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .bg(rgb(if active { SURFACE2 } else { SURFACE1 }))
        .border_l(px(3.0))
        .border_color(rgb(if active { BORDER_STRONG } else { BORDER }));
    card = card.child(
        div()
            .flex()
            .flex_row()
            .justify_between()
            .font_family(FONT_UI)
            .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
            .text_size(px(BODY_SIZE))
            .text_color(rgb(TEXT))
            .child(title)
            .child(
                div()
                    .font_family(FONT_MONO)
                    .text_size(px(LABEL_SIZE))
                    .text_color(rgb(TEXT_MUTED))
                    .child(shortcut),
            ),
    );
    if let Some(detail) = detail {
        card = card.child(
            div()
                .font_family(FONT_UI)
                .text_size(px(LABEL_SIZE))
                .text_color(rgb(TEXT_MUTED))
                .child(detail),
        );
    }
    card
}

/// One work item, drawn as the Fleet frame draws it: a 3px left edge, 11x14
/// padding, glyph, title over mono meta, state chip and elapsed slot. The
/// selected row takes the gold edge and `GOLD900` fill. `dim`
/// sleeps the row (issue #1579): a parked item's whole row — glyph,
/// label and meta together — drops to [`SLEEP_DIM`] opacity, applied
/// once on the row itself so the dim never compounds down the children.
/// `expandable` draws the run drill-down's direct row affordance (issue
/// #1545): a chevron on the row itself — never an overflow menu — whose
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
    dim: bool,
    // Issue #1545: the run drill-down. `expandable` draws the direct
    // row affordance (the chevron); `expanded` points it down and the
    // `on_toggle` listener is what flips it. The slot is laid out even
    // when the row has no children, so adding them never shifts the row.
    expandable: bool,
    expanded: bool,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .border_b_1()
        .border_color(rgb(BORDER))
        .when(selected, |row| row.bg(rgb(GOLD900)))
        .when(dim, |row| row.opacity(SLEEP_DIM))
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
                // The expander is a direct row affordance (issue #1545,
                // pitfall 3): it lives on the row itself, never in an
                // overflow menu. Its slot is always laid out so a row
                // that gains children never shifts its content.
                .child(
                    div()
                        // GPUI delivers clicks only to elements with an id.
                        .id("expander")
                        .w(px(SPACE_S4))
                        .flex_shrink_0()
                        .text_center()
                        .font_family(FONT_UI)
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(17.0))
                        .text_color(rgb(if expandable { TEXT_SOFT } else { TEXT_MUTED }))
                        .when(expandable, |chevron| {
                            chevron
                                .cursor_pointer()
                                .child(if expanded { "⌄" } else { "⌃" })
                                .on_click(move |_event, window, cx| {
                                    // The row under it selects on a click.
                                    cx.stop_propagation();
                                    on_toggle(window, cx)
                                })
                        }),
                )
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
                                .line_height(px(15.0))
                                .child(title),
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
                .child(mono_chip(state))
                .child(
                    div()
                        .w(px(44.0))
                        .flex_shrink_0()
                        .text_right()
                        .font_family(FONT_MONO)
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(15.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(elapsed.unwrap_or_else(|| "—".into())),
                ),
        )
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
    div()
        .flex_shrink_0()
        .px(px(SPACE_S2))
        .py(px(SPACE_S1))
        .rounded(px(6.0))
        .border_1()
        .border_color(rgb(BORDER))
        .font_family(FONT_MONO)
        .text_size(px(CAPTION_SIZE))
        .line_height(px(15.0))
        .text_color(rgb(TEXT_SOFT))
        .child(label)
}

/// The Fleet frame's compact text button, sized by its padding. `Primary`
/// is the zone's gold action; every other kind is the outlined button.
pub fn compact_button(
    label: SharedString,
    kind: ButtonKind,
    pad_x: f32,
    pad_y: f32,
) -> impl IntoElement {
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
            .text_color(rgb(TEXT)),
    }
    .child(label)
}

/// One block card from the Terminal blocks frame: a command, a message or a
/// file, with its outcome at the right and its lines below.
pub struct BlockCard {
    pub glyph: SharedString,
    pub title: SharedString,
    pub title_color: u32,
    pub meta: SharedString,
    pub meta_color: u32,
    pub border: u32,
    /// Each line and its color.
    pub lines: Vec<(SharedString, u32)>,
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
                .line_height(px(16.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .font_family(FONT_MONO)
                        .text_color(rgb(card.title_color))
                        .child(format!("{} {}", card.glyph, card.title)),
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
                    .children(card.lines.into_iter().map(|(line, color)| {
                        div().min_h(px(19.0)).text_color(rgb(color)).child(line)
                    })),
            )
        })
}

/// Label-only status chip, for rows that already show the glyph.
pub fn label_badge(label: SharedString, _color: u32) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .h(px(26.0))
        .px(px(10.0))
        .rounded(px(999.0))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
        .text_color(rgb(TEXT_SOFT))
        .child(label)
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
        .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
        .text_color(rgb(TEXT_SOFT))
        .child(if glyph == "●" {
            div().size(px(6.0)).rounded_full().bg(rgb(color))
        } else {
            div().text_color(rgb(color)).child(glyph)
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
    let mut button = div()
        .flex()
        .items_center()
        .h(px(CONTROL_HEIGHT_MD))
        .px(px(SPACE_S4))
        .rounded(px(RADIUS_MD))
        .font_family(FONT_UI)
        .font_weight(gpui::FontWeight(HEADING_WEIGHT as f32))
        .text_size(px(CODE_SIZE));
    match kind {
        ButtonKind::Primary => {
            button = button.bg(rgb(GOLD400)).text_color(rgb(ON_GOLD));
        }
        ButtonKind::Secondary => {
            button = button
                .border_1()
                .border_color(rgb(BORDER_STRONG))
                .text_color(rgb(TEXT));
        }
        ButtonKind::Ghost => {
            button = button.text_color(rgb(TEXT_SOFT));
        }
        ButtonKind::Danger => {
            button = button
                .border_1()
                .border_color(rgb(BORDER_STRONG))
                .text_color(rgb(TEXT_SOFT));
        }
    }
    button.child(label)
}

/// A switch. `on` is the gold element when enabled.
pub fn toggle(on: bool) -> impl IntoElement {
    let track = div()
        .w(px(40.0))
        .h(px(24.0))
        .p(px(2.0))
        .rounded(px(999.0))
        .flex()
        .items_center()
        .bg(rgb(if on { GOLD600 } else { BORDER_STRONG }));
    let track = if on {
        track.justify_end()
    } else {
        track.justify_start()
    };
    track.child(div().size(px(18.0)).rounded_full().bg(rgb(TEXT)))
}

/// A settings row: label, optional description, and the control on the right.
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
        .gap(px(SPACE_S4))
        .py(px(SPACE_S3))
        .border_b_1()
        .border_color(rgb(BORDER))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .child(
                    div()
                        .font_family(FONT_UI)
                        .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
                        .text_size(px(BODY_SIZE))
                        .child(label),
                )
                .when_some(description, |col, description| {
                    col.child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(LABEL_SIZE))
                            .text_color(rgb(TEXT_MUTED))
                            .child(description),
                    )
                }),
        )
        .child(control)
}

/// An inline composer chip: path, branch, diff or state.
pub fn composer_chip(glyph: SharedString, text: SharedString, warning: bool) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(7.0))
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(RADIUS_MD))
        .border_1()
        .border_color(rgb(BORDER))
        .font_family(crate::theme::FONT_MONO)
        .text_size(px(LABEL_SIZE))
        .text_color(rgb(TEXT_SOFT))
        .child(
            div()
                .text_color(rgb(if warning { WARNING } else { TEXT_SOFT }))
                .child(glyph),
        )
        .child(" ")
        .child(text)
}

/// A session tab in the vertical tabs panel (SPR-2592). The main frame uses
/// 10×12 padding, an 8px radius, a 13px/600 title and an 11px detail row;
/// selection is the surface2 card fill, not a gold edge.
#[derive(Clone)]
pub struct SessionTab {
    pub title: SharedString,
    pub shortcut: SharedString,
    pub detail: Option<SharedString>,
}

pub fn session_tab(tab: &SessionTab) -> impl IntoElement {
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
                .text_size(px(CODE_SIZE))
                .font_weight(gpui::FontWeight(600.0))
                .text_color(rgb(TEXT))
                .child(tab.title.clone())
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .font_weight(gpui::FontWeight(400.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(tab.shortcut.clone()),
                ),
        )
        .when_some(tab.detail.clone(), |card, detail| {
            card.child(
                div()
                    .mt(px(2.0))
                    .text_size(px(CAPTION_SIZE))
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
            .line_height(px(16.0))
            .text_color(rgb(TEXT))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_color(rgb(agent.glyph_color))
                            .child(agent.glyph.clone()),
                    )
                    .child(agent.name.clone()),
            )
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
