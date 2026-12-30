//! The kit, drawn on two sheets. [`Gallery`] is the Kite sheet "Design System
//! Components" (`design-system-components.html`): the baseline the owner
//! approves. [`FrameParts`] holds the pieces the screens' own frames draw.

use gpui::prelude::*;
use gpui::{div, rgb, Context, Render, Window};

use crate::kit::press::{posed, Feel, State};
use crate::kit::sidebar::{
    link_row, new_session, project_card, project_header, project_line, session_row, spaced_label,
    SessionRow, Trail,
};
use crate::kit::{
    badge, block_card, button, compact_button, composer_chip, keycap, loader, logo, menu_item,
    menu_panel, mono_chip, nav_item, panel, section_label, select, settings_row, slider, stat_card,
    state_badge, switch, tab_card, text_box, toggle, work_item_child_row, work_item_row, BlockCard,
    BlockLine, ButtonKind, NavItem, Tip,
};
use crate::look::px;
use crate::shell::assign_button;
use crate::theme::{
    BODY_SIZE, BORDER, CAPTION_SIZE, DISPLAY_LINE, DISPLAY_SIZE, DISPLAY_WEIGHT, ERROR,
    FONT_DISPLAY, FONT_MONO, FONT_UI, GOLD400, GOLD500, GROUND, INFO, LABEL_SIZE, LABEL_WEIGHT,
    RADIUS_CONTROL, RADIUS_LG, RADIUS_MD, SPACE_S1, SPACE_S2, SPACE_S3, SPACE_S4, SUCCESS, TEXT,
    TEXT_MUTED, TEXT_SOFT, TITLE_LINE, TITLE_SIZE, TITLE_WEIGHT, WARNING,
};

fn sheet(title: &'static str, about: &'static str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(36.0))
        .p(px(48.0))
        .size_full()
        .overflow_hidden()
        .bg(rgb(GROUND))
        .font_family(FONT_UI)
        .text_color(rgb(TEXT))
        .child(
            div()
                .flex_shrink_0()
                .child(
                    div()
                        .font_family(FONT_DISPLAY)
                        .font_weight(gpui::FontWeight(DISPLAY_WEIGHT as f32))
                        .text_size(px(DISPLAY_SIZE))
                        .line_height(px(DISPLAY_LINE))
                        .child(title),
                )
                .child(
                    div()
                        .mt(px(SPACE_S2))
                        .text_size(px(BODY_SIZE))
                        .line_height(px(20.0))
                        .text_color(rgb(TEXT_SOFT))
                        .child(about),
                ),
        )
}

fn section(label: &str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(SPACE_S4))
        .child(section_label(label))
}

fn line() -> gpui::Div {
    div().flex().flex_row().items_center().gap(px(SPACE_S3))
}

fn columns(left: impl IntoElement, right: impl IntoElement) -> impl IntoElement {
    let column = || div().flex_1().min_w(px(0.0));
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .gap(px(48.0))
        .child(column().child(left))
        .child(column().child(right))
}

fn stack() -> gpui::Div {
    div().flex().flex_col().gap(px(SPACE_S4))
}

fn text(size: f32, line: f32) -> gpui::Div {
    div().text_size(px(size)).line_height(px(line))
}

fn item(
    glyph: &'static str,
    ink: u32,
    title: &'static str,
    at: (&'static str, &'static str),
) -> impl IntoElement {
    let selected = at.1 == "building";
    work_item_row(
        glyph.into(),
        ink,
        title.into(),
        at.0.into(),
        at.1.into(),
        None,
        None,
        selected,
        false,
        false,
        |_, _| {},
    )
}

pub struct Gallery;

impl Render for Gallery {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let left = stack()
            .child(
                section("Buttons · Toggle").child(
                    line()
                        .child(button("Primary action".into(), ButtonKind::Primary))
                        .child(button("Secondary".into(), ButtonKind::Secondary))
                        .child(button("Ghost".into(), ButtonKind::Ghost))
                        .child(button("Danger".into(), ButtonKind::Danger))
                        .child(toggle(true))
                        .child(toggle(false)),
                ),
            )
            .child(
                section("Status - glyph + label").child(
                    line()
                        .child(state_badge("●".into(), "building".into(), GOLD400))
                        .child(state_badge("●".into(), "verifying".into(), INFO))
                        .child(state_badge("✓".into(), "merged".into(), SUCCESS))
                        .child(state_badge("⚡".into(), "failed".into(), ERROR))
                        .child(state_badge("○".into(), "queued".into(), TEXT_MUTED)),
                ),
            )
            .child(
                section("Tab cards").child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(SPACE_S3))
                        .w(px(320.0))
                        .child(tab_card(
                            "claude-opus".into(),
                            "⌘1".into(),
                            "building · spiral#131".into(),
                        ))
                        .child(tab_card(
                            "codex".into(),
                            "⌘2".into(),
                            "verifying · spiral#140".into(),
                        )),
                ),
            );
        let right = stack()
            .child(
                section("Composer chips").child(
                    line()
                        .child(composer_chip(None, "~/repositories".into()))
                        .child(composer_chip(None, "⎇ master".into()))
                        .child(composer_chip(Some("⚠".into()), "Out of credits".into())),
                ),
            )
            .child(
                section("Type")
                    .child(
                        text(TITLE_SIZE, TITLE_LINE)
                            .font_family(FONT_DISPLAY)
                            .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                            .child("Title 22 · Space Grotesk"),
                    )
                    .child(text(BODY_SIZE, 17.0).child("Body 14 · Inter - the quick brown fox"))
                    .child(
                        text(LABEL_SIZE, 16.0)
                            .font_family(FONT_MONO)
                            .text_color(rgb(TEXT_MUTED))
                            .child("Code 13 · JetBrains Mono · spiral#131"),
                    )
                    .child(
                        text(CAPTION_SIZE, 14.0)
                            .font_weight(gpui::FontWeight(LABEL_WEIGHT as f32))
                            .text_color(rgb(TEXT_MUTED))
                            .child("Caption 11 · Inter"),
                    ),
            );
        sheet(
            "Components",
            "Neutrals first. Gold means moving. Semantic colour lives in the glyph only.",
        )
        .child(columns(left, right))
        .child(
            // The rows are the Work items frame's: it and this sheet draw
            // them differently, and the app follows the frame.
            section("Work items").child(
                div()
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .child(item(
                        "●",
                        GOLD400,
                        "GPUI shell spike: window + tabs",
                        ("spiral#131 · masoudghanbarii/spiral", "building"),
                    ))
                    .child(item(
                        "○",
                        TEXT_MUTED,
                        "Fix release gate token validator",
                        ("spiral#122 · masoudghanbarii/spiral", "queued"),
                    )),
            ),
        )
        .child(
            section("Settings").child(
                panel()
                    .child(settings_row(
                        "Next Command".into(),
                        Some("Suggest the next command".into()),
                        toggle(true),
                    ))
                    .child(settings_row("Auto save".into(), None, toggle(false))),
            ),
        )
    }
}

pub struct FrameParts;

impl Render for FrameParts {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let left = stack()
            .child(
                section("Compact buttons · chips").child(
                    line()
                        .child(compact_button(
                            "+ Assign".into(),
                            ButtonKind::Primary,
                            12.0,
                            5.0,
                        ))
                        .child(compact_button(
                            "View diff".into(),
                            ButtonKind::Secondary,
                            14.0,
                            7.0,
                        ))
                        .child(compact_button(
                            "Delete".into(),
                            ButtonKind::Danger,
                            14.0,
                            7.0,
                        ))
                        .child(mono_chip("All stages ⌄".into()))
                        .child(mono_chip("queued".into()))
                        .child(badge("Free".into())),
                ),
            )
            .child(
                section("Key caps · tooltip").child(
                    line()
                        .child(keycap("⌘".into()))
                        .child(keycap("⇧".into()))
                        .child(keycap("↑".into()))
                        .child(cx.new(|_| Tip("What the row does.".into()))),
                ),
            )
            .child(
                section("Settings controls")
                    .child(
                        line()
                            .child(switch(true))
                            .child(switch(false))
                            .child(select("Default".into()))
                            .child(slider(0.4)),
                    )
                    .child(text_box("⌕ Search by name".into())),
            )
            .child(
                section("Settings side list").child(
                    div()
                        .w(px(206.0))
                        .child(nav_item(
                            "Agents".into(),
                            NavItem::Top { heading: true },
                            false,
                        ))
                        .child(nav_item("Profiles".into(), NavItem::Sub, true))
                        .child(nav_item(
                            "Account".into(),
                            NavItem::Top { heading: false },
                            false,
                        )),
                ),
            )
            .child(
                section("Counts").child(
                    line()
                        .child(stat_card("1".into(), "● building".into(), GOLD400))
                        .child(stat_card("1".into(), "⚡ parked".into(), WARNING)),
                ),
            )
            .child(section("Logo").child(line().child(logo::mark()).child(logo::large())));
        let right = stack()
            .child(
                section("Menu").child(
                    menu_panel()
                        .w(px(300.0))
                        .child(menu_item("Settings…".into(), "⌘,".into(), true))
                        .child(menu_item("Hide Spiral".into(), "⌘H".into(), true)),
                ),
            )
            .child(
                section("Projects sidebar").child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(SPACE_S1))
                        .w(px(235.0))
                        .child(project_card(
                            project_header("spiral".into(), Some("master".into())),
                            div()
                                .child(spaced_label("SESSIONS"))
                                .child(session_row(&SessionRow {
                                    glyph: "●".into(),
                                    color: GOLD500,
                                    name: "Claude".into(),
                                    status: "building".into(),
                                    item: "#131".into(),
                                    busy: false,
                                    active: true,
                                }))
                                .child(new_session())
                                .child(link_row("Agents", Trail::Count(5), 8.0)),
                        ))
                        .child(project_line("nyx-protocol".into(), 3)),
                ),
            )
            .child(section("Block").child(block_card(BlockCard {
                glyph: "●".into(),
                busy: false,
                title: "cargo test -p spiral-core".into(),
                title_color: GOLD400,
                meta: "2.4s · exit 0".into(),
                meta_color: TEXT_MUTED,
                border: BORDER,
                lines: vec![BlockLine::Plain(vec![
                    ("test result: ok.".into(), SUCCESS),
                    (" 148 passed".into(), TEXT_SOFT),
                ])],
            })));
        sheet(
            "Frame parts",
            "What the screens' own frames draw beside the Components sheet.",
        )
        .child(columns(left, right))
        .child(
            section("A work item with its runs").child(
                div()
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .child(work_item_row(
                        "●".into(),
                        GOLD400,
                        "GPUI shell spike: window + tabs".into(),
                        "spiral#131 · masoudghanbarii/spiral".into(),
                        "building".into(),
                        Some("03:12".into()),
                        None,
                        true,
                        true,
                        true,
                        |_, _| {},
                    ))
                    .child(work_item_child_row(
                        "⌄".into(),
                        GOLD400,
                        "attempt 1 · Run started · build".into(),
                        "run 3 · ended 2026-12-24T10:00:41Z".into(),
                    ))
                    .child(work_item_child_row(
                        "⌄".into(),
                        TEXT_SOFT,
                        "attempt 2 · Model fallback · build".into(),
                        "run 3 · started 2026-12-24T10:00:42Z".into(),
                    )),
            ),
        )
    }
}

/// The two loaders, held at five moments of their loop, and where they stand.
pub struct Loaders;

impl Render for Loaders {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let moments = |make: fn(&'static str, f32) -> loader::Loader| {
            [loader::LARGE, loader::INLINE].map(|size| {
                line()
                    .gap(px(36.0))
                    .children([0.1, 0.3, 0.5, 0.7, 0.9].map(|at| make("moment", size).held(at)))
            })
        };
        let left = stack()
            .child(
                section("Flow - a session at work")
                    .children(moments(|id, size| loader::flow(id, size, GROUND))),
            )
            .child(
                section("A session of a project").child(div().w(px(211.0)).child(session_row(
                    &SessionRow {
                        glyph: "●".into(),
                        color: GOLD500,
                        name: "Claude".into(),
                        status: "building".into(),
                        item: "#131".into(),
                        busy: true,
                        active: true,
                    },
                ))),
            )
            .child(section("A running command").child(block_card(BlockCard {
                glyph: "●".into(),
                busy: true,
                title: "cargo test -p spiral-core".into(),
                title_color: GOLD400,
                meta: "⚡ running · 03:12".into(),
                meta_color: WARNING,
                border: BORDER,
                lines: Vec::new(),
            })));
        let right = stack()
            .child(
                section("Draw - all other loading")
                    .children(moments(|id, size| loader::draw(id, size, TEXT))),
            )
            .child(
                section("A pane being read").child(div().flex().h(px(200.0)).child(
                    loader::loading_panel(
                        loader::draw("pane", loader::LARGE, TEXT),
                        "Reading the trace store…",
                    ),
                )),
            )
            .child(
                section("A button at work").child(line().child(assign_button(
                    "Working…",
                    true,
                    None,
                ))),
            );
        sheet(
            "Loaders",
            "The logo in motion: Flow while a session works, Draw for all other loading.",
        )
        .child(columns(left, right))
    }
}

/// What clickable parts answer with: at rest, under the mouse, and pressed.
pub struct Answers;

impl Render for Answers {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let column = |name: &'static str, state: State| {
            let fitted = Feel::Fitted;
            stack().child(section(name)).child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(SPACE_S4))
                    .child(posed(
                        div().w(px(211.0)).child(session_row(&SessionRow {
                            glyph: "●".into(),
                            color: GOLD500,
                            name: "Claude".into(),
                            status: "building".into(),
                            item: "#131".into(),
                            busy: false,
                            active: false,
                        })),
                        fitted(RADIUS_CONTROL),
                        state,
                    ))
                    .child(posed(
                        compact_button("Assign".into(), ButtonKind::Primary, 14.0, 7.0),
                        Feel::Gold(RADIUS_MD),
                        state,
                    ))
                    .child(posed(
                        compact_button("View diff".into(), ButtonKind::Secondary, 14.0, 7.0),
                        fitted(RADIUS_MD),
                        state,
                    ))
                    .child(posed(
                        mono_chip("Sort: Status ⌄".into()),
                        fitted(RADIUS_CONTROL),
                        state,
                    ))
                    .child(posed(switch(true), Feel::Gold(RADIUS_LG), state))
                    .child(posed(select("Dark".into()), fitted(RADIUS_MD), state))
                    .child(posed(
                        div()
                            .text_size(px(LABEL_SIZE))
                            .text_color(rgb(TEXT_SOFT))
                            .child("View changelog ↗"),
                        Feel::Words,
                        state,
                    )),
            )
        };
        sheet(
            "Answers",
            "A clickable part lights up under the mouse, and more while it is pressed; gold darkens.",
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(SPACE_S4))
                .child(column("At rest", State::Rest))
                .child(column("Under the mouse", State::Hovered))
                .child(column("Pressed", State::Pressed)),
        )
    }
}
