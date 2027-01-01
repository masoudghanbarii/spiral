//! What the Settings window shows: its title bar, the side list and the tab
//! beside it, as the Kite frames "Settings - …" draw them.
//!
//! What each tab says is [`pages`], generated from the frames. The frames
//! draw a long tab in parts; the window shows the parts as one page.

use std::borrow::Cow;
use std::cell::Cell;

use gpui::prelude::*;
use gpui::{div, rgb, AnyElement, SharedString, StyledText, TextRun};
use spiral_core::settings_tabs::{entries, Entry, SettingsTab};

use crate::kit::press::{link_text, Feel};
use crate::kit::{
    compact_button, line_of, nav_item, select, switch, text_box, ButtonKind, NavItem,
};
use crate::layout::Panel;
use crate::look::px;
use crate::menus::Command;
use crate::screens::new_agent_conversation::framed_preview;
use crate::settings_window;
use crate::shell::{acts, inert, window_bar, Chrome, OnAction, SearchText, ShellAction};
use crate::theme::{
    BORDER, BORDER_STRONG, CONTROL_LINE, CONTROL_SIZE, FONT_DISPLAY, FONT_UI, GROUND,
    HEADING_WEIGHT, INFO, LABEL_SIZE, LABEL_WEIGHT, PAGE_TITLE_LINE, PAGE_TITLE_SIZE,
    RADIUS_CONTROL, RADIUS_LG, RADIUS_MD, SECTION_TITLE_LINE, SECTION_TITLE_SIZE, SPACE_S2,
    SPACE_S3, SPACE_S4, SPACE_S6, SURFACE1, TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT,
};

mod about;
mod connect_sheet;
pub mod connectors;
mod cursor;
pub mod listed;
pub mod looks;
#[rustfmt::skip]
mod pages;
pub mod prefs_controls;
pub mod provider_keys;
pub mod shortcuts;

pub use connect_sheet::stops as sheet_stops;
pub use cursor::Cursor;
use listed::hint;

/// One drawn frame.
pub struct Page {
    pub name: &'static str,
    nodes: &'static [Node],
}

/// A piece of a page, and the space the frame leaves above and below it.
struct Node {
    top: f32,
    bottom: f32,
    part: Part,
}

enum Part {
    Words {
        face: Face,
        /// The line height, where the frame sets one.
        line: Option<f32>,
        /// The widest a line gets.
        room: Option<f32>,
        lines: &'static [&'static [Run]],
    },
    Group {
        layout: Layout,
        card: bool,
        nodes: &'static [Node],
    },
    Toggle {
        id: &'static str,
        on: bool,
    },
    Select(&'static str),
    Input {
        width: Width,
        text: &'static str,
    },
    Button {
        look: Look,
        /// As wide as its page.
        wide: bool,
        label: &'static str,
    },
}

/// Words in one face and one ink.
struct Run(Face, Ink, &'static str);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Face {
    PageTitle,
    SectionTitle,
    Name,
    Control,
    Small,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ink {
    Text,
    Muted,
    Link,
}

#[derive(Clone, Copy)]
enum Layout {
    Stack,
    /// A setting and its control, over a rule.
    SettingRow,
    Flow(f32),
}

#[derive(Clone, Copy)]
enum Look {
    Primary,
}

#[derive(Clone, Copy)]
enum Width {
    Grow,
}

impl Face {
    fn size(self) -> f32 {
        match self {
            Self::PageTitle => PAGE_TITLE_SIZE,
            Self::SectionTitle => SECTION_TITLE_SIZE,
            Self::Name | Self::Control => CONTROL_SIZE,
            Self::Small => LABEL_SIZE,
        }
    }

    /// The line height the frames leave to the font.
    fn line(self) -> f32 {
        match self {
            Self::PageTitle => PAGE_TITLE_LINE,
            Self::SectionTitle => SECTION_TITLE_LINE,
            Self::Name | Self::Control => CONTROL_LINE,
            Self::Small => 15.0,
        }
    }

    fn family(self) -> &'static str {
        match self {
            Self::PageTitle | Self::SectionTitle => FONT_DISPLAY,
            _ => FONT_UI,
        }
    }

    fn weight(self) -> f32 {
        match self {
            Self::Name => LABEL_WEIGHT as f32,
            Self::PageTitle | Self::SectionTitle => TITLE_WEIGHT as f32,
            _ => 400.0,
        }
    }

    /// How far the baseline is below the middle of a line.
    fn baseline(self) -> f32 {
        let share = match self.family() {
            FONT_DISPLAY => 0.346,
            _ => 0.364,
        };
        self.size() * share
    }
}

impl Ink {
    fn color(self) -> u32 {
        match self {
            Self::Text => TEXT,
            Self::Muted => TEXT_MUTED,
            Self::Link => INFO,
        }
    }
}

/// The frames a tab is drawn in.
pub(crate) fn pages_of(tab: SettingsTab) -> &'static [&'static Page] {
    match tab {
        SettingsTab::Account => &[&pages::ACCOUNT],
        SettingsTab::SpiralAgent => &[&pages::SPIRAL_AGENT, &pages::SPIRAL_AGENT_ATTRIBUTION],
        SettingsTab::Appearance => &[
            &pages::APPEARANCE,
            &pages::APPEARANCE_INPUT,
            &pages::APPEARANCE_TABS,
        ],
        SettingsTab::Features => &[
            &pages::FEATURES_GENERAL,
            &pages::FEATURES_NOTIFICATIONS,
            &pages::FEATURES_TERMINAL_INPUT,
        ],
        SettingsTab::Referrals => &[&pages::REFERRALS],
        // Drawn by hand: [`about`], [`connectors`], [`shortcuts`] and
        // [`listed`].
        SettingsTab::About
        | SettingsTab::Connectors
        | SettingsTab::Shortcuts
        | SettingsTab::Profiles
        | SettingsTab::McpServers
        | SettingsTab::Knowledge
        | SettingsTab::Privacy => &[],
    }
}

/// What the screen shows.
#[derive(Clone)]
pub struct View {
    /// The window's width, which the list of pages takes its own from.
    /// `None` in a picture of the frame.
    pub width: Option<f32>,
    /// The app's own version; `None` leaves what the frames print.
    pub version: Option<String>,
    pub tab: SettingsTab,
    pub search: SearchText,
    pub connectors: connectors::View,
    pub shortcuts: shortcuts::View,
    /// The friend's address on the Referrals tab.
    pub friend: SearchText,
    /// Where the keyboard stands among the Appearance controls.
    pub looks: looks::View,
    /// What the Knowledge, MCP servers and Profiles tabs list.
    pub listed: listed::View,
    /// The providers' keys on the Spiral Agent tab.
    pub keys: provider_keys::View,
    /// Where the open tab is scrolled to.
    pub scroll: gpui::ScrollHandle,
    /// Where Tab has put the keyboard.
    pub cursor: Cursor,
}

/// The whole window: its title bar, and under it the side list and the open
/// tab.
pub fn settings(chrome: Chrome, view: &View, on: &OnAction) -> impl IntoElement {
    let sheet = view.connectors.sheet.as_ref();
    div()
        .relative()
        .size_full()
        .child(layout(chrome, view, pages_of(view.tab), on))
        .children(sheet.map(|sheet| {
            connect_sheet::connect_sheet(sheet, &view.connectors.fields, &view.cursor, on)
        }))
}

fn layout(chrome: Chrome, view: &View, shown: &[&'static Page], on: &OnAction) -> impl IntoElement {
    let painter = Painter {
        friend: (view.tab == SettingsTab::Referrals).then_some(&view.friend),
        version: view.version.as_deref(),
        looks: view.looks,
        cursor: &view.cursor,
        on,
        count: Cell::new(0),
    };
    let parts = shown.iter().enumerate().flat_map(|(at, page)| {
        page.nodes.iter().enumerate().map(move |(index, node)| {
            // A part's first heading has no space above it. Below another
            // part it is a heading like any other.
            let top = if at > 0 && index == 0 { 26.0 } else { node.top };
            (top, node)
        })
    });
    div()
        .flex()
        .flex_col()
        .size_full()
        .font_family(FONT_UI)
        .text_color(rgb(TEXT))
        .child(
            window_bar(chrome).child(
                div()
                    .text_size(px(CONTROL_SIZE))
                    .line_height(px(CONTROL_LINE))
                    .font_weight(gpui::FontWeight(HEADING_WEIGHT as f32))
                    .child("Settings"),
            ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h(px(0.0))
                .child(side_list(view, on))
                .child(
                    div()
                        // A tab keeps its own place.
                        .id(("settings-tab-page", view.tab as usize))
                        .flex_1()
                        .min_w(px(0.0))
                        .h_full()
                        .overflow_y_scroll()
                        .track_scroll(&view.scroll)
                        .map(|page| match view.tab {
                            SettingsTab::Connectors => page.py(px(16.0)).px(px(28.0)),
                            SettingsTab::Shortcuts => page.py(px(26.0)).px(px(36.0)),
                            _ => page.py(px(36.0)).px(px(56.0)),
                        })
                        .children(
                            parts
                                .map(|(top, node)| painter.node(node, top, false))
                                .collect::<Vec<_>>(),
                        )
                        .when(view.tab == SettingsTab::About, |page| {
                            page.child(about::about(view.version.as_deref(), &view.cursor, on))
                        })
                        .when(view.tab == SettingsTab::Connectors, |page| {
                            page.child(connectors::connectors(&view.connectors, &view.cursor, on))
                        })
                        .when(view.tab == SettingsTab::Shortcuts, |page| {
                            page.child(shortcuts::page(&view.shortcuts, on))
                        })
                        .when(view.tab == SettingsTab::SpiralAgent, |page| {
                            page.child(provider_keys::section(&view.keys, &view.cursor, on))
                        })
                        .when(listed::is(view.tab), |page| {
                            page.child(listed::page(view.tab, &view.listed, &view.cursor, on))
                        }),
                ),
        )
}

/// The frame gives the search line and a group's heading more room than a
/// tab, and hangs the heading's chevron under its words.
const NAV_SEARCH_LINE: f32 = 26.0;
const NAV_GROUP_HEIGHT: f32 = 34.0;

fn group_heading(name: &'static str) -> gpui::Div {
    div()
        .relative()
        .flex_shrink_0()
        .h(px(NAV_GROUP_HEIGHT))
        .child(nav_item(
            name.into(),
            NavItem::Top { heading: false },
            false,
        ))
        .child(
            div()
                .absolute()
                .top(px(13.0))
                .right(px(10.0))
                .text_size(px(CONTROL_SIZE))
                .line_height(px(CONTROL_LINE))
                .text_color(rgb(TEXT_SOFT))
                .child("⌄"),
        )
}

fn side_list(view: &View, on: &OnAction) -> impl IntoElement {
    let entries = entries(&view.search.text);
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(1.0))
        .w(px(Panel::SettingsNav.width(
            view.width.unwrap_or(f32::from(settings_window::SIZE.width)),
        )))
        .h_full()
        .py(px(SPACE_S2))
        .px(px(SPACE_S3))
        .border_r_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(hint(
            ("settings-search-tip", 0),
            "Search the settings (⌘F, then ↑ ↓)",
            view.cursor.ring(
                ShellAction::SearchSettings,
                acts(
                    "settings-search",
                    on,
                    ShellAction::SearchSettings,
                    Feel::Field,
                    div()
                        .pt(px(4.0))
                        .pb(px(6.0))
                        .px(px(10.0))
                        .text_size(px(CONTROL_SIZE))
                        .line_height(px(NAV_SEARCH_LINE))
                        .text_color(rgb(TEXT))
                        .truncate()
                        .child(view.search.element("⌕ Search", true)),
                ),
            ),
        ))
        .child(
            div()
                .id("settings-tabs")
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .gap(px(1.0))
                .overflow_y_scroll()
                .when(entries.is_empty(), |list| {
                    list.child(
                        div()
                            .debug_selector(|| "settings-none".into())
                            .px(px(10.0))
                            .text_size(px(LABEL_SIZE))
                            .text_color(rgb(TEXT_MUTED))
                            .child("No settings match"),
                    )
                })
                .children(entries.into_iter().map(|entry| {
                    match entry {
                        Entry::Group(name) => group_heading(name).into_any_element(),
                        Entry::Tab { tab, grouped } => hint(
                            ("settings-tab-tip", tab as usize),
                            format!("Open {} (↑ ↓ step through the tabs)", tab.label()),
                            acts(
                                ("settings-tab", tab as usize),
                                on,
                                ShellAction::Menu(Command::Settings(tab)),
                                if tab == view.tab {
                                    Feel::Gold(RADIUS_CONTROL)
                                } else {
                                    Feel::Fitted(RADIUS_CONTROL)
                                },
                                nav_item(
                                    tab.label().into(),
                                    if grouped {
                                        NavItem::Sub
                                    } else {
                                        NavItem::Top { heading: false }
                                    },
                                    tab == view.tab,
                                ),
                            ),
                        )
                        .into_any_element(),
                    }
                })),
        )
        .child(hint(
            ("settings-file-tip", 0),
            "Open settings.json, where each setting is explained",
            acts(
                "settings-file",
                on,
                ShellAction::Menu(Command::SettingsFile),
                Feel::Fitted(RADIUS_MD),
                compact_button(
                    "⌘ Open settings file".into(),
                    ButtonKind::Secondary,
                    14.0,
                    7.0,
                ),
            ),
        ))
}

/// A button beside a field starts where the field does, so the two are one
/// height in their row.
fn top_of(node: &Node, row: &[Node]) -> f32 {
    let field = row.iter().find(|n| matches!(n.part, Part::Input { .. }));
    match (&node.part, field) {
        (Part::Button { .. }, Some(field)) => field.top,
        _ => node.top,
    }
}

/// The version the frames print.
const FRAME_VERSION: &str = "v0.2026.12.16.08.18.stable_00";

/// The words a toggle's id stands for: `privacy/send-crash-reports`
/// reads "Send crash reports" - the words the frame prints beside it.
fn toggle_name(id: &'static str) -> String {
    let name = id.rsplit('/').next().unwrap_or(id);
    let mut said = String::new();
    for word in name.split('-') {
        if word.is_empty() {
            continue;
        }
        if !said.is_empty() {
            said.push(' ');
        }
        said.push_str(word);
    }
    if let Some(first) = said.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    said
}

struct Painter<'a> {
    /// The address field of the Referrals tab, where it is the one shown.
    friend: Option<&'a SearchText>,
    version: Option<&'a str>,
    looks: looks::View,
    cursor: &'a Cursor,
    on: &'a OnAction,
    /// Counts the pieces that can be clicked, to tell them apart.
    count: Cell<usize>,
}

impl Painter<'_> {
    /// `flex` tells whether the piece sits in a row, where it takes only the
    /// width it needs.
    fn node(&self, node: &'static Node, top: f32, flex: bool) -> AnyElement {
        let place = div().mt(px(top)).mb(px(node.bottom));
        match &node.part {
            Part::Words {
                face,
                line,
                room,
                lines,
            } => place
                .when(flex, |place| place.min_w(px(0.0)))
                .when_some(*room, |place, room| place.max_w(px(room)))
                .child(self.words(*face, *line, lines))
                .into_any_element(),
            Part::Group {
                layout,
                card,
                nodes,
            } => {
                // Beside a control, the words wrap and the control keeps its
                // place.
                let wraps = flex && matches!(layout, Layout::Stack);
                let place = place.when(wraps, |place| place.min_w(px(0.0)));
                self.group(place, *layout, *card, nodes).into_any_element()
            }
            Part::Toggle { id, .. } if looks::of_toggle(id).is_some() => place
                .flex_shrink_0()
                .children(
                    looks::of_toggle(id).map(|control| looks::toggle(self.looks, control, self.on)),
                )
                .into_any_element(),
            Part::Toggle { id, .. } if prefs_controls::of_toggle(id).is_some() => place
                .flex_shrink_0()
                .children(prefs_controls::of_toggle(id).map(|control| {
                    self.cursor.ring(
                        ShellAction::Prefs(control),
                        prefs_controls::control(control, self.on),
                    )
                }))
                .into_any_element(),
            Part::Toggle { id, on } => {
                // The switch says what the frame draws: nothing reads its
                // value yet, so a click says so instead of trading a lie
                // for a lie (issue #3952).
                let on = *on;
                let name = toggle_name(id);
                place
                    .flex_shrink_0()
                    .child(self.unbuilt(
                        Cow::Owned(name),
                        if on {
                            Feel::Gold(RADIUS_LG)
                        } else {
                            Feel::Fitted(RADIUS_LG)
                        },
                        switch(on),
                    ))
                    .into_any_element()
            }
            Part::Select(choice) if looks::of_select(choice).is_some() => place
                .flex_shrink_0()
                .children(
                    looks::of_select(choice)
                        .map(|control| looks::list(self.looks, control, self.on)),
                )
                .into_any_element(),
            Part::Select(choice) if prefs_controls::is_submission(choice) => place
                .flex_shrink_0()
                .child(self.cursor.ring(
                    ShellAction::Prefs(prefs_controls::Control::Submission),
                    prefs_controls::control(prefs_controls::Control::Submission, self.on),
                ))
                .into_any_element(),
            Part::Select(choice) => place
                .flex_shrink_0()
                .child(self.unbuilt(
                    (*choice).into(),
                    Feel::Fitted(RADIUS_MD),
                    select((*choice).into()),
                ))
                .into_any_element(),
            Part::Input { width, text } => {
                let field = match self.friend {
                    // The page's one empty field is the friend's address.
                    Some(friend) if text.is_empty() => hint(
                        ("settings-friend-tip", 0),
                        "Your friend's email address; Enter opens a draft",
                        self.cursor.ring(
                            ShellAction::TypeFriend,
                            acts(
                                "settings-friend",
                                self.on,
                                ShellAction::TypeFriend,
                                Feel::Field,
                                text_box("".into()).child(
                                    div()
                                        .line_height(px(16.0))
                                        .text_color(rgb(TEXT))
                                        .child(friend.element("name@example.com", true)),
                                ),
                            ),
                        ),
                    )
                    .into_any_element(),
                    _ => text_box((*text).into()).into_any_element(),
                };
                match width {
                    Width::Grow => place.flex_1().min_w(px(0.0)),
                }
                .child(field)
                .into_any_element()
            }
            Part::Button { look, wide, label } => {
                let button = |label: SharedString| {
                    let kind = match look {
                        Look::Primary => ButtonKind::Primary,
                    };
                    compact_button(label, kind, 14.0, 7.0).h_full()
                };
                let feel = match look {
                    Look::Primary => Feel::Gold(RADIUS_MD),
                };
                let content = button((*label).into());
                let button = match self.friend {
                    Some(_) if *label == "Send" => hint(
                        ("settings-invite-tip", 0),
                        "Open a draft in your mail app; you send it",
                        self.cursor.ring(
                            ShellAction::InviteFriend,
                            acts(
                                "settings-invite",
                                self.on,
                                ShellAction::InviteFriend,
                                feel,
                                content,
                            ),
                        ),
                    )
                    .into_any_element(),
                    _ => self
                        .unbuilt((*label).into(), feel, content)
                        .into_any_element(),
                };
                if flex {
                    // In a row whose items stretch, the button does too.
                    let place = place.flex().flex_row().flex_shrink_0();
                    place.child(button).into_any_element()
                } else if *wide {
                    place.child(button).into_any_element()
                } else {
                    place.flex().flex_row().child(button).into_any_element()
                }
            }
        }
    }

    fn group(
        &self,
        place: gpui::Div,
        layout: Layout,
        card: bool,
        nodes: &'static [Node],
    ) -> gpui::Div {
        let row = |group: gpui::Div| group.flex().flex_row();
        let (group, flex) = match layout {
            Layout::Stack => (place, false),
            Layout::SettingRow => (
                row(place)
                    .items_center()
                    .justify_between()
                    .gap(px(SPACE_S6))
                    .py(px(11.0))
                    .border_b_1()
                    .border_color(rgb(BORDER)),
                true,
            ),
            Layout::Flow(gap) => (row(place).gap(px(gap)), true),
        };
        group
            .when(card, |group| {
                group
                    .py(px(14.0))
                    .px(px(SPACE_S4))
                    .rounded(px(RADIUS_LG))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .bg(rgb(SURFACE1))
            })
            .children(
                nodes
                    .iter()
                    .map(|node| self.node(node, top_of(node, nodes), flex))
                    .collect::<Vec<_>>(),
            )
    }

    /// A control the app has nothing behind yet: a click says so.
    fn unbuilt(
        &self,
        label: Cow<'static, str>,
        feel: Feel,
        content: impl IntoElement,
    ) -> impl IntoElement {
        let id = self.count.get();
        self.count.set(id + 1);
        acts(
            ("settings-control", id),
            self.on,
            ShellAction::NotBuilt(label),
            feel,
            content,
        )
    }

    fn words(
        &self,
        face: Face,
        line: Option<f32>,
        lines: &'static [&'static [Run]],
    ) -> impl IntoElement {
        div()
            .text_size(px(face.size()))
            .children(lines.iter().map(|runs| {
                let height = line.unwrap_or_else(|| {
                    let tall = |run: &Run| line_of(run.0.size(), face.line(), run.2);
                    runs.iter().map(tall).fold(face.line(), f32::max)
                });
                let line = div().min_h(px(height)).line_height(px(height));
                if runs.iter().all(|run| run.0.size() == face.size()) {
                    line.child(self.linked(runs))
                } else {
                    // Text of several sizes stands on one baseline.
                    line.flex().flex_row().children(runs.iter().map(|run| {
                        div()
                            .relative()
                            .top(px(face.baseline() - run.0.baseline()))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_size(px(run.0.size()))
                            .child(self.linked(std::slice::from_ref(run)))
                    }))
                }
            }))
    }

    /// One line's text; the link in it, where there is one, can be clicked.
    fn linked(&self, runs: &'static [Run]) -> AnyElement {
        let text = one_size(runs, self.version);
        let Some(at) = runs.iter().position(|run| run.1 == Ink::Link) else {
            return text.into_any_element();
        };
        let start: usize = runs[..at]
            .iter()
            .map(|run| said(run.2, self.version).len())
            .sum();
        let label = runs[at].2;
        let id = self.count.get();
        self.count.set(id + 1);
        let on = self.on.clone();
        let link = link_text(id, text, start..start + label.len(), move |window, cx| {
            let action = match label {
                "Refer a friend" => ShellAction::TypeFriend,
                _ => ShellAction::NotBuilt(label.into()),
            };
            on(action, window, cx)
        });
        match label {
            "Refer a friend" => hint(
                ("settings-refer-tip", 0),
                "Invite someone by email",
                self.cursor.ring(ShellAction::TypeFriend, link),
            )
            .into_any_element(),
            _ => link.into_any_element(),
        }
    }
}

/// What the frames say of the app itself, put right for the running one.
fn said(text: &'static str, version: Option<&str>) -> String {
    match version {
        Some(version) if text.contains(FRAME_VERSION) => text.replace(FRAME_VERSION, version),
        // Nothing looks for updates yet.
        Some(_) if text.trim() == "Up to date" => text.replace("Up to date", "Not checked"),
        _ => text.to_string(),
    }
}

fn one_size(runs: &[Run], version: Option<&str>) -> StyledText {
    let texts: Vec<String> = runs.iter().map(|run| said(run.2, version)).collect();
    StyledText::new(texts.concat()).with_runs(
        runs.iter()
            .zip(&texts)
            .map(|(Run(face, ink, _), text)| {
                let mut font = gpui::font(face.family());
                font.weight = gpui::FontWeight(face.weight());
                TextRun {
                    len: text.len(),
                    font,
                    color: rgb(ink.color()).into(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }
            })
            .collect(),
    )
}

/// Snapshot subject: one Settings frame.
pub struct Preview(pub &'static Page);

/// Every frame, for the snapshots.
pub static PAGES: &[Page] = &pages::ALL;

/// Where the frame has the window, over the main one.
const PLACE: (f32, f32) = (380.0, 80.0);

/// The window over the main one, with its edge and shadow, which are macOS's
/// own in the app.
fn over_the_main_window(window: impl IntoElement) -> impl IntoElement {
    framed_preview(None).relative().child(
        div()
            .absolute()
            .left(px(PLACE.0))
            .top(px(PLACE.1))
            .w(crate::settings_window::SIZE.width)
            .h(crate::settings_window::SIZE.height)
            .rounded(px(RADIUS_LG))
            .border_1()
            .border_color(rgb(BORDER_STRONG))
            .bg(rgb(GROUND))
            .overflow_hidden()
            .shadow(vec![gpui::BoxShadow {
                color: gpui::black().opacity(0.55),
                offset: gpui::point(px(0.0), px(24.0)),
                blur_radius: px(64.0),
                spread_radius: px(0.0),
                inset: false,
            }])
            .child(window),
    )
}

impl Render for Preview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let tab = SettingsTab::ALL
            .into_iter()
            .find(|tab| pages_of(*tab).iter().any(|page| page.name == self.0.name))
            .unwrap_or_default();
        let view = View {
            width: None,
            version: None,
            tab,
            search: SearchText::default(),
            connectors: Default::default(),
            shortcuts: Default::default(),
            friend: Default::default(),
            looks: Default::default(),
            listed: Default::default(),
            keys: Default::default(),
            scroll: Default::default(),
            cursor: Default::default(),
        };
        over_the_main_window(layout(Chrome::Drawn, &view, &[self.0], &inert()))
    }
}

/// Snapshot subject: a tab drawn by hand, as its frame shows it.
pub struct TabPreview(pub SettingsTab);

impl Render for TabPreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let view = View {
            width: None,
            version: None,
            tab: self.0,
            search: SearchText::default(),
            connectors: connectors::drawn(),
            shortcuts: Default::default(),
            friend: Default::default(),
            looks: Default::default(),
            listed: match self.0 {
                SettingsTab::Profiles => listed::drawn(),
                _ => Default::default(),
            },
            keys: Default::default(),
            scroll: Default::default(),
            cursor: Default::default(),
        };
        over_the_main_window(settings(Chrome::Drawn, &view, &inert()))
    }
}

/// Snapshot subject: the sheet that connects a service, over its page.
pub struct SheetPreview;

impl Render for SheetPreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let view = View {
            width: None,
            version: None,
            tab: SettingsTab::Connectors,
            search: SearchText::default(),
            connectors: connectors::drawn_sheet(),
            shortcuts: Default::default(),
            friend: Default::default(),
            looks: Default::default(),
            listed: Default::default(),
            keys: Default::default(),
            scroll: Default::default(),
            cursor: Default::default(),
        };
        over_the_main_window(settings(Chrome::Drawn, &view, &inert()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn a_toggle_id_reads_as_the_words_the_frame_prints_it_with() {
        assert_eq!(
            toggle_name("privacy/send-crash-reports"),
            "Send crash reports"
        );
        assert_eq!(
            toggle_name("appearance/input/dim-inactive-panes"),
            "Dim inactive panes"
        );
        assert_eq!(toggle_name("account/settings-sync"), "Settings sync");
    }

    #[test]
    fn every_toggle_has_a_worded_name() {
        for page in PAGES {
            fn toggles(nodes: &'static [Node], into: &mut Vec<&'static str>) {
                for node in nodes {
                    match &node.part {
                        Part::Toggle { id, .. } => into.push(id),
                        Part::Group { nodes, .. } => toggles(nodes, into),
                        _ => {}
                    }
                }
            }
            let mut ids = Vec::new();
            toggles(page.nodes, &mut ids);
            for id in ids {
                let name = toggle_name(id);
                assert!(
                    !name.trim().is_empty() && name.chars().next().is_some_and(char::is_uppercase),
                    "{id} reads as {name:?}"
                );
            }
        }
    }

    /// #4959: no control of a drawn page is left without something behind it.
    #[test]
    fn every_drawn_control_is_wired() {
        fn walk(node: &'static Node, unwired: &mut Vec<String>) {
            match &node.part {
                Part::Toggle { id, .. } => {
                    if looks::of_toggle(id).is_none() && prefs_controls::of_toggle(id).is_none() {
                        unwired.push((*id).into());
                    }
                }
                Part::Select(choice) => {
                    if looks::of_select(choice).is_none() && !prefs_controls::is_submission(choice)
                    {
                        unwired.push((*choice).into());
                    }
                }
                Part::Button { label, .. } if *label != "Send" => unwired.push((*label).into()),
                Part::Words { lines, .. } => unwired.extend(
                    lines
                        .iter()
                        .flat_map(|runs| runs.iter())
                        .filter(|run| run.1 == Ink::Link && run.2 != "Refer a friend")
                        .map(|run| run.2.into()),
                ),
                Part::Group { nodes, .. } => nodes.iter().for_each(|node| walk(node, unwired)),
                Part::Button { .. } | Part::Input { .. } => {}
            }
        }
        let mut unwired = Vec::new();
        for node in PAGES.iter().flat_map(|page| page.nodes) {
            walk(node, &mut unwired);
        }
        assert_eq!(unwired, Vec::<String>::new());
    }

    #[test]
    fn every_frame_belongs_to_one_tab() {
        let mut shown: Vec<_> = SettingsTab::ALL
            .into_iter()
            .flat_map(|tab| pages_of(tab).iter().map(|page| page.name))
            .collect();
        shown.sort_unstable();
        let mut drawn: Vec<_> = PAGES.iter().map(|page| page.name).collect();
        drawn.sort_unstable();
        assert_eq!(shown, drawn);
    }

    #[test]
    fn no_two_toggles_share_a_name() {
        fn toggles(nodes: &'static [Node], into: &mut Vec<&'static str>) {
            for node in nodes {
                match &node.part {
                    Part::Toggle { id, .. } => into.push(id),
                    Part::Group { nodes, .. } => toggles(nodes, into),
                    _ => {}
                }
            }
        }
        let mut names = Vec::new();
        for page in PAGES {
            toggles(page.nodes, &mut names);
        }
        let unique: BTreeSet<_> = names.iter().copied().collect();
        assert!(!names.is_empty());
        assert_eq!(unique.len(), names.len());
    }
}
