//! Shell chrome shared by every screen: the title bar (with its diff or
//! stream-health slot), the logo's menu, the work items and Inspector zones,
//! and the command palette.

use crate::shortcuts::Hints;
use std::path::Path;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    div, list, rgb, App, FollowMode, ListAlignment, ListOffset, ListState, SharedString, Window,
};

use crate::change;
use spiral_core::app::AppState;
use spiral_core::branch_status::BranchStatus;
use spiral_core::desk::{self as core_desk, status_name, DeskRow, InspectorView};
use spiral_core::run_diff::Change;
use spiral_core::run_log::{self, Card, Tone};
use spiral_core::span::ItemRef;
use spiral_core::state::{ItemState, RunChild};
use spiral_core::terminal_blocks::Hit;

use crate::kit::press::{press, Feel};
use crate::kit::{
    badge, block_card, compact_button, line_of, loader, logo, menu_item, menu_panel, mono_chip,
    BlockCard, BlockLine, ButtonKind, Tip,
};
use crate::layout::{Panel, FRAME_WIDTH};
use crate::look::px;
use crate::menus;
use crate::prefs::Switch;
use crate::sidebar::{self, projects_sidebar};
use crate::syntax::Mark;
use crate::theme::{
    ALPHA_GOLD_SELECTION, ALPHA_GOLD_WASH, BODY_SIZE, BORDER, BORDER_STRONG, CAPTION_SIZE,
    CHROME_CLOSE, CHROME_MINIMIZE, CHROME_ZOOM, CODE_SIZE, ERROR, FONT_MONO, FONT_UI, GOLD400,
    GOLD600, GROUND, HEADING_WEIGHT, INFO, LABEL_SIZE, ON_GOLD, RADIUS_CONTROL, RADIUS_LG,
    RADIUS_MD, SIDEBAR_TITLE_SIZE, SPACE_S2, SPACE_S4, SUCCESS, SURFACE1, SURFACE2, TEXT,
    TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

/// The menus' names, as the macOS menu bar stacks them. File and Help have no
/// frame.
pub(crate) const MENUS: [&str; 10] = [
    "Spiral", "File", "Edit", "View", "Tab", "Blocks", "AI", "Drive", "Window", "Help",
];

/// What a click in the shell asks for. The painters only report it; the
/// window turns it into a core message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellAction {
    /// Type into a search field.
    Edit(Field),
    /// The pointer clicked a field's line: the field takes the keys, and
    /// the caret stands where the click landed (issue #6874).
    Click(Field, Spot),
    ToggleAgent(String),
    /// Show or hide the archived work items (issue #5180).
    ToggleArchived,
    /// Open the name of the Inspector's item, or of the picked step.
    StartRename,
    /// Keep the name that is typed.
    CommitRename,
    CancelRename,
    Select(ItemRef),
    /// Open or close a row's run drill-down (issue #1545).
    ToggleExpanded(ItemRef),
    CycleStage,
    CycleSort,
    CloseInspector,
    /// Open or close a side panel the window has no room to stand beside.
    TogglePanel(Panel),
    /// The session screen's chips, their pickers and the changes panel.
    Session(crate::session::Act),
    /// Pick the open picker's row.
    PickRow(usize),
    /// Leave the New agent conversation screen (← ESC).
    LeaveConversation,
    OpenSettings,
    /// A middle click on the command line.
    MiddlePaste,
    /// Type into the Settings side list's search.
    SearchSettings,
    /// Settings: write a friend's address, on the Referrals tab.
    TypeFriend,
    /// Settings: invite the friend whose address is written.
    InviteFriend,
    /// Put words on the clipboard.
    Copy(SharedString),
    /// An Appearance control that changes how the app looks.
    Look(crate::screens::settings::looks::Act),
    /// A Spiral Agent control that changes how the app behaves.
    Prefs(crate::screens::settings::prefs_controls::Control),
    /// A tab that lists what is on this computer.
    Listed(crate::screens::settings::listed::Act),
    /// A provider's key.
    Key(crate::screens::settings::provider_keys::Act),
    /// Something on the Terminal's find line.
    Find(crate::screens::find_bar::Act),
    /// Show the end of a block that runs out of sight.
    JumpToBottom(usize),
    /// Select the Terminal block clicked, or let it go.
    PickBlock(usize),
    /// A control, a line or a switch that has nothing behind it yet.
    NotBuilt(std::borrow::Cow<'static, str>),
    /// Pick a folder to add as a project.
    AddProject,
    /// Take a project off the list.
    RemoveProject(String),
    Menu(menus::Command),
    /// Show a session of the Projects sidebar: its work item.
    OpenItem(ItemRef),
    /// Open or close a project of the sidebar.
    ToggleProject(String),
    /// Show a project's own conversation or Terminal.
    OpenOwn(String, menus::Command),
    /// Show another of the window's conversations: its project and number.
    OpenSession(String, u64),
    /// Start a session in this project.
    NewSession(String),
    /// Open or close the logo's menu.
    ToggleLogoMenu,
    /// The Fleet screen, over every agent.
    OpenFleet,
    /// Show one agent's work items.
    OpenAgent(String),
    /// Show a project's factory line.
    OpenFactory(String),
    /// Show the lines a project can start from.
    OpenTemplates,
    /// Put a template in the project's line: a shared one, or, with `true`,
    /// one of the person's own.
    UseTemplate(bool, String),
    /// Keep the project's line as a template.
    KeepTemplate,
    /// Search sessions, agents, files and work items.
    Search,
    /// Narrow the work items to these words, and show them.
    FilterItems(String),
    /// Show one of the sidebar's lists.
    OpenLibrary(crate::library::Kind),
    /// One of the project's tabs.
    ProjectTab(crate::screens::dashboard::Tab),
    /// A filter of the Dashboard.
    Dashboard(spiral_core::dashboard::FilterAct),
    /// Read the Dashboard's store again.
    RefreshDashboard,
    /// A list's row.
    Library(crate::library::Act),
    /// A change on the factory's canvas.
    Factory(crate::screens::factory::Act),
    /// Something on the Connectors tab.
    Connectors(crate::screens::settings::connectors::Act),
    /// Something on the Shortcuts tab.
    Shortcuts(crate::screens::settings::shortcuts::Act),
    StopCommand,
    OpenChangelog,
    CloseNotice,
    /// Stop the agent's reply.
    StopReply,
}

/// The shell's text fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Field {
    /// The title bar's search, over the work items.
    Items,
    /// The Projects sidebar's search.
    Projects,
    /// The New agent conversation screen's prompt.
    Prompt,
    /// The Terminal's command line.
    Command,
    /// The command palette's query line.
    Palette,
    /// The name being given to a work item or a step.
    Rename,
    /// A field of a factory card's open settings.
    Setting,
    /// The words to find in the Terminal's blocks.
    Find,
}

/// Where a click on a field's line landed (issue #6874): the place in
/// the words, and how often the pointer had clicked down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spot {
    /// Where the click landed, in characters into the words.
    pub at: usize,
    /// How many times the pointer had clicked down in a row: one stands
    /// the caret on the spot, two take the word under it, three the
    /// whole line.
    pub clicks: usize,
}

/// Where the painters send their [`ShellAction`]s.
pub type OnAction = Rc<dyn Fn(ShellAction, &mut Window, &mut App)>;

/// The window as the frames draw it, edge included, for the snapshots. In
/// the app the edge is macOS's own.
pub(crate) fn framed() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .size_full()
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(GROUND))
}

/// The snapshot subjects' handler: a picture does nothing.
pub(crate) fn inert() -> OnAction {
    Rc::new(|_, _, _| {})
}

/// The snapshot subjects' palette pick: a picture does nothing.
pub(crate) fn inert_pick() -> OnPick {
    Rc::new(|_, _, _| {})
}

/// Say what a thing is while the pointer rests on it.
pub(crate) fn tipped(
    id: &'static str,
    tip: impl Into<SharedString>,
    content: impl IntoElement,
) -> impl IntoElement {
    let tip: SharedString = tip.into();
    div()
        .id(id)
        .debug_selector(move || format!("tipped-{id}"))
        .flex_shrink_0()
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
        .child(content)
}

/// Make an element send one action when clicked, and answer the mouse as
/// `feel` says.
pub(crate) fn acts(
    id: impl Into<gpui::ElementId>,
    on: &OnAction,
    action: ShellAction,
    feel: Feel,
    content: impl IntoElement,
) -> impl IntoElement {
    let on = on.clone();
    press(
        div().id(id).flex_shrink_0().child(content),
        feel,
        move |_, window, cx| on(action.clone(), window, cx),
    )
}

/// [`acts`] that also says what it does under the pointer. The tip is on the
/// part itself, so nothing is laid out differently.
pub(crate) fn acts_said(
    id: &'static str,
    on: &OnAction,
    action: ShellAction,
    feel: Feel,
    tip: &'static str,
    content: impl IntoElement,
) -> impl IntoElement {
    let on = on.clone();
    let part = div()
        .id(id)
        .debug_selector(move || format!("said: {tip}"))
        .flex_shrink_0()
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
        .child(content);
    press(part, feel, move |_, window, cx| {
        on(action.clone(), window, cx)
    })
}

/// [`acts`] where the field's line answers where its click landed (issue
/// #6874): a click stands the caret on the spot it landed on, and
/// `click` builds the action with that spot - `None` when a keyboard or
/// touch press took the field, which says no place on the line.
/// `measure` is the line's own, from [`SearchText::measured`].
pub(crate) fn acts_clicked(
    id: impl Into<gpui::ElementId>,
    on: &OnAction,
    measure: Measure,
    click: impl Fn(Option<Spot>) -> ShellAction + 'static,
    content: impl IntoElement,
) -> impl IntoElement {
    let on = on.clone();
    press(
        div().id(id).flex_shrink_0().child(content),
        Feel::Field,
        move |event, window, cx| {
            let spot = match event {
                gpui::ClickEvent::Mouse(press) => Some(Spot {
                    at: measure.place(press.down.position),
                    clicks: press.down.click_count,
                }),
                _ => None,
            };
            on(click(spot), window, cx)
        },
    )
}

/// A field's own answer to its line's clicks: the mouse's spot as much
/// as the keys' plain take of it (issue #6874).
pub(crate) fn clicked_on(field: Field) -> impl Fn(Option<Spot>) -> ShellAction + 'static {
    move |spot| match spot {
        Some(spot) => ShellAction::Click(field, spot),
        None => ShellAction::Edit(field),
    }
}

/// A search field's line (issue #3947): what it holds, whether the
/// keyboard types into it, and where its caret stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchText {
    pub text: String,
    pub active: bool,
    /// The caret, in characters into the text.
    pub caret: usize,
    /// The selection's other end, in characters; equals `caret` while
    /// nothing is selected.
    pub anchor: usize,
    /// The caret is in the dark half of its blink (issue #3991). It keeps
    /// its place in the line, so the text around it stands still.
    pub caret_dark: bool,
    /// Stretches of the text to color or underline, by bytes, in order.
    pub marks: Vec<(std::ops::Range<usize>, Mark)>,
}

/// The caret the keys stand for, standing in the line.
const CARET: &str = "▏";

/// The caret in its dark half. A clear color would not do: GPUI blends a
/// highlight's color over the text's own, so a clear one changes nothing.
const DARK: gpui::HighlightStyle = gpui::HighlightStyle {
    color: None,
    font_weight: None,
    font_style: None,
    background_color: None,
    underline: None,
    strikethrough: None,
    fade_out: Some(1.0),
};

/// What a painted field line answers a click through (issue #6874): the
/// line's laid-out measure of itself, its words as painted, and where the
/// caret's mark stood in the painted string, to read the clicked place
/// back in the words alone.
#[derive(Clone)]
pub(crate) struct Measure {
    layout: gpui::TextLayout,
    /// The words the line painted, without the mark. An inactive line
    /// paints its placeholder in the words' place, and that is what the
    /// click is read against; the field's own click carries the caret
    /// there all the same, for the field's words hold nothing.
    words: std::rc::Rc<str>,
    /// The mark's byte in the painted string; `None` when the line
    /// painted no mark (nothing was selected, or the caret is standing
    /// in an inactive line, or a selection stood instead).
    mark: Option<usize>,
}

impl Measure {
    /// The place a click at `at` (a [`gpui::ClickEvent`]'s down place on
    /// the window) landed on, in characters into the words: the painted
    /// string's own nearest place, carried back over the mark.
    pub(crate) fn place(&self, at: gpui::Point<gpui::Pixels>) -> usize {
        let painted = match self.layout.index_for_position(at) {
            Ok(painted) | Err(painted) => painted,
        };
        let bytes = match self.mark {
            // The mark stands where the words split for the caret: a
            // place past its start carries back over it, to the words
            // alone, and a place on its edge lands at its own line.
            Some(mark) => match painted > mark {
                true => mark.max(painted.saturating_sub(CARET.len())),
                false => painted,
            },
            None => painted,
        }
        .min(self.words.len());
        self.words[..bytes].chars().count()
    }
}

impl SearchText {
    /// The field's line as an element. With `caret_in_empty`, an active
    /// empty field shows the caret mark alone - the way the title bar
    /// and the sidebars say *type here* - without it, the caret stands
    /// before the placeholder, the way the prompt bar keeps its words.
    pub(crate) fn element(
        &self,
        placeholder: &'static str,
        caret_in_empty: bool,
    ) -> gpui::AnyElement {
        self.measured(placeholder, caret_in_empty).0
    }

    /// The line as it paints, with what a click on it answers through
    /// (issue #6874): the [`Measure`] of the painted words, taken at
    /// this paint, answers a later click's place in them as they stood.
    pub(crate) fn measured(
        &self,
        placeholder: &'static str,
        caret_in_empty: bool,
    ) -> (gpui::AnyElement, Measure) {
        if !self.active && !self.marks.is_empty() {
            let line = gpui::StyledText::new(self.text.clone()).with_highlights(self.painted(None));
            let measure = Measure {
                layout: line.layout().clone(),
                words: self.text.clone().into(),
                mark: None,
            };
            return (line.into_any_element(), measure);
        }
        if !self.active {
            let (empty, words) = match self.text.is_empty() {
                true => (true, placeholder),
                false => (false, self.text.as_str()),
            };
            let ink = gpui::HighlightStyle {
                color: Some(rgb(if empty { TEXT_MUTED } else { TEXT }).into()),
                ..Default::default()
            };
            let line = gpui::StyledText::new(words).with_highlights([(0..words.len(), ink)]);
            let measure = Measure {
                layout: line.layout().clone(),
                words: words.into(),
                mark: None,
            };
            return (line.into_any_element(), measure);
        }
        if self.selected() {
            // The selection carries the wash; the caret mark only stands
            // in the line while the keys may move it.
            let wash = gpui::HighlightStyle {
                background_color: Some(gpui::Hsla::from(
                    gpui::rgb(GOLD400).opacity(ALPHA_GOLD_SELECTION),
                )),
                ..Default::default()
            };
            let line = gpui::StyledText::new(self.text.clone()).with_highlights([selection_span(
                &self.text,
                self.caret,
                self.anchor,
                wash,
            )]);
            let measure = Measure {
                layout: line.layout().clone(),
                words: self.text.clone().into(),
                mark: None,
            };
            return (line.into_any_element(), measure);
        }
        let at = byte_of(&self.text, self.caret);
        let (before, mut after) = self.text.split_at(at);
        let waiting = self.text.is_empty() && !caret_in_empty;
        if waiting {
            after = placeholder;
        }
        let caret = at..at + CARET.len();
        let mut inks = match waiting {
            true => Vec::new(),
            false => self.painted(Some(at)),
        };
        let first_after = inks.partition_point(|(range, _)| range.start < at);
        if self.caret_dark {
            inks.insert(first_after, (caret.clone(), DARK));
        }
        if waiting {
            let words = caret.end..caret.end + placeholder.len();
            let muted = gpui::HighlightStyle {
                color: Some(rgb(TEXT_MUTED).into()),
                ..Default::default()
            };
            inks.push((words, muted));
        }
        let line = gpui::StyledText::new(format!("{before}{CARET}{after}")).with_highlights(inks);
        let measure = Measure {
            layout: line.layout().clone(),
            words: self.text.clone().into(),
            mark: Some(at),
        };
        (line.into_any_element(), measure)
    }

    /// The marks as they are painted, moved aside for a caret standing at
    /// the byte `caret`.
    fn painted(&self, caret: Option<usize>) -> Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> {
        let mut painted = Vec::new();
        for (range, mark) in &self.marks {
            let style = style_of(*mark);
            match caret {
                Some(at) if at <= range.start => {
                    painted.push((range.start + CARET.len()..range.end + CARET.len(), style));
                }
                Some(at) if at < range.end => {
                    painted.push((range.start..at, style));
                    painted.push((at + CARET.len()..range.end + CARET.len(), style));
                }
                _ => painted.push((range.clone(), style)),
            }
        }
        painted
    }

    /// Whether a span of the line is selected.
    fn selected(&self) -> bool {
        self.caret != self.anchor
    }
}

fn style_of(mark: Mark) -> gpui::HighlightStyle {
    let color = match mark {
        Mark::Command => Some(GOLD400),
        Mark::Flag => Some(INFO),
        Mark::Quoted => Some(SUCCESS),
        Mark::Operator => Some(TEXT_MUTED),
        Mark::Unknown => None,
    };
    gpui::HighlightStyle {
        color: color.map(|color| rgb(color).into()),
        underline: (mark == Mark::Unknown).then(|| gpui::UnderlineStyle {
            color: Some(rgb(ERROR).into()),
            thickness: crate::look::px(1.0),
            wavy: true,
        }),
        ..Default::default()
    }
}

/// The byte span of the selection, to wash on the text as it stands.
fn selection_span(
    text: &str,
    caret: usize,
    anchor: usize,
    wash: gpui::HighlightStyle,
) -> (std::ops::Range<usize>, gpui::HighlightStyle) {
    let from = byte_of(text, caret.min(anchor));
    let to = byte_of(text, caret.max(anchor));
    (from..to, wash)
}

/// The byte offset of the character at `chars` into a string.
fn byte_of(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map(|(at, _)| at)
        .unwrap_or(text.len())
}

/// What the title bar's right-hand slot reports for the current screen.
#[derive(Clone)]
pub enum TitleBarStatus {
    /// Working-tree changes: additions in success, deletions in error.
    Diff { added: u32, removed: u32 },
    /// Background ingest health and the age of the newest ingested span.
    Stream { healthy: bool },
}

/// Who puts the window buttons in the title bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chrome {
    /// The frame's three dots, for the previews.
    Drawn,
    /// macOS floats its own over the bar, which also drags the window.
    Native,
}

/// The frame's three 12px dots with their 8px gaps.
const WINDOW_BUTTONS_WIDTH: f32 = 52.0;

/// A window's title bar up to its content: its line, its buttons, and the
/// drag that moves the window.
pub(crate) fn window_bar(chrome: Chrome) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S4))
        .h(px(TITLE_BAR))
        .px(px(SPACE_S4))
        .flex_shrink_0()
        .border_b_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .font_family(FONT_UI)
        .when(chrome == Chrome::Native, |bar| {
            bar.on_mouse_down(gpui::MouseButton::Left, |event, window, _| {
                if event.click_count == 2 {
                    window.titlebar_double_click();
                } else {
                    window.start_window_move();
                }
            })
        })
        .child(match chrome {
            // The system draws these, at its own size.
            Chrome::Native => div().w(gpui::px(WINDOW_BUTTONS_WIDTH)).flex_shrink_0(),
            Chrome::Drawn => div()
                .flex()
                .flex_row()
                .gap(px(SPACE_S2))
                .child(div().size(px(12.0)).rounded_full().bg(rgb(CHROME_CLOSE)))
                .child(div().size(px(12.0)).rounded_full().bg(rgb(CHROME_MINIMIZE)))
                .child(div().size(px(12.0)).rounded_full().bg(rgb(CHROME_ZOOM))),
        })
}

/// The options of a window whose title bar is ours. macOS keeps its buttons,
/// centered where the frame draws the dots.
pub fn window_options(
    title: &'static str,
    bounds: gpui::Bounds<gpui::Pixels>,
) -> gpui::WindowOptions {
    gpui::WindowOptions {
        window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
        titlebar: Some(gpui::TitlebarOptions {
            title: Some(title.into()),
            appears_transparent: true,
            traffic_light_position: Some(gpui::point(gpui::px(15.0), gpui::px(15.0))),
        }),
        app_owns_titlebar_drag: true,
        ..Default::default()
    }
}

/// The main window's title bar: traffic lights, centered global search,
/// status, and the logo that opens the menu.
pub fn title_bar(
    chrome: Chrome,
    status: Option<TitleBarStatus>,
    search: &SearchText,
    on: &OnAction,
) -> impl IntoElement {
    title_bar_with(chrome, &[], status, search, on)
}

/// [`title_bar`] with a button for each panel in `closed`: the panels that
/// open over the content. The Projects sidebar's stands at the left, where the
/// panel opens, and the others' at the right.
pub fn title_bar_with(
    chrome: Chrome,
    closed: &[Panel],
    status: Option<TitleBarStatus>,
    search: &SearchText,
    on: &OnAction,
) -> impl IntoElement {
    let opener = |panel: Panel| {
        let (id, label) = match panel {
            Panel::Projects => ("open-projects", "☰ Projects"),
            Panel::Inspector => ("open-inspector", "Inspector"),
            Panel::Blocks => ("open-blocks", "Blocks"),
            Panel::Facts => ("open-facts", "Validation"),
            Panel::Changes => ("open-changes", "Changes"),
            Panel::SettingsNav => return None,
        };
        let button = compact_button(label.into(), ButtonKind::Secondary, 10.0, 4.0);
        Some(
            div()
                .flex_shrink_0()
                .debug_selector(move || id.into())
                // A press here opens; it never drags the window.
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(tipped(
                    id,
                    format!("Show or hide the {} panel", label.trim_start_matches("☰ ")),
                    acts(
                        id,
                        on,
                        ShellAction::TogglePanel(panel),
                        Feel::Fitted(RADIUS_MD),
                        button,
                    ),
                )),
        )
    };
    let (left, right): (Vec<Panel>, Vec<Panel>) =
        closed.iter().partition(|panel| **panel == Panel::Projects);
    window_bar(chrome)
        .children(left.into_iter().filter_map(opener))
        .child(
            div()
                .ml_auto()
                .mr_auto()
                .min_w(px(0.0))
                // A press here types; it never drags the window.
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(tipped(
                    "search-tip",
                    "Search sessions, agents, files and work items",
                    acts(
                        "search-items",
                        on,
                        ShellAction::Search,
                        Feel::Field,
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(SEARCH_WIDTH))
                            .max_w_full()
                            .h(px(28.0))
                            .rounded(px(RADIUS_MD))
                            .border_1()
                            .border_color(rgb(if search.active { GOLD400 } else { BORDER }))
                            .bg(rgb(SURFACE2))
                            .text_size(px(LABEL_SIZE))
                            .text_color(rgb(TEXT))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(search.element("Search sessions, agents, files…", true)),
                    ),
                )),
        )
        // The frames keep the slot when it is empty, and with it its gap.
        .child(
            div()
                .flex_shrink_0()
                .children(status.map(|status| status_slot(status, on))),
        )
        .children(right.into_iter().filter_map(opener))
        .child(
            // Like the search: a press here never drags the window.
            div()
                .flex_shrink_0()
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(tipped(
                    "logo-menu-tip",
                    "Spiral menu: Settings",
                    acts(
                        "logo-menu",
                        on,
                        ShellAction::ToggleLogoMenu,
                        Feel::Fitted(RADIUS_MD),
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(LOGO_BUTTON))
                            .rounded(px(RADIUS_MD))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .bg(rgb(SURFACE2))
                            .child(logo::mark()),
                    ),
                )),
        )
}

const TITLE_BAR: f32 = 44.0;
const SEARCH_WIDTH: f32 = 340.0;
const LOGO_BUTTON: f32 = 28.0;

/// The logo's menu, over whatever the window shows. A click outside closes it.
pub fn logo_menu(on: &OnAction) -> impl IntoElement {
    let line = |id: &'static str, action, label: &'static str| {
        acts(
            id,
            on,
            action,
            Feel::Fitted(RADIUS_CONTROL),
            menu_item(label.into(), "".into(), true),
        )
    };
    let close = on.clone();
    gpui::deferred(
        div()
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                close(ShellAction::ToggleLogoMenu, window, cx)
            })
            .child(
                div()
                    .absolute()
                    // The button's right edge, and 8px under the button.
                    .right(px(SPACE_S4))
                    .top(px((TITLE_BAR + LOGO_BUTTON) / 2.0 + SPACE_S2))
                    .w(px(260.0))
                    .rounded(px(RADIUS_LG))
                    .shadow(vec![gpui::BoxShadow {
                        color: gpui::black().opacity(0.45),
                        offset: gpui::point(px(0.0), px(16.0)),
                        blur_radius: px(40.0),
                        spread_radius: px(0.0),
                        inset: false,
                    }])
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(menu_panel().child(line(
                        "menu-settings",
                        ShellAction::OpenSettings,
                        "⚙ Settings",
                    ))),
            ),
    )
}

/// What a click on something without anything behind it says.
pub fn not_built(what: &str) -> (String, &'static str) {
    let what = what.trim_start_matches(['✓', '⚙', '◉', '+', '＋', ' ']);
    (format!("“{what}” isn't built yet"), "Nothing was changed.")
}

/// What the last click has to say, over the lower right of any screen.
pub fn toast(title: SharedString, body: SharedString, on: &OnAction) -> impl IntoElement {
    gpui::deferred(
        div()
            .absolute()
            .right(px(24.0))
            .bottom(px(24.0))
            .w(px(380.0))
            .max_w_full()
            .occlude()
            .child(notice((title, body), on)),
    )
}

fn status_slot(status: TitleBarStatus, on: &OnAction) -> gpui::AnyElement {
    let slot = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S2))
        .flex_shrink_0()
        .whitespace_nowrap()
        .text_size(px(LABEL_SIZE));
    match status {
        TitleBarStatus::Diff { added, removed } => {
            let count = slot
                // The space between two words.
                .gap(px(3.0))
                .text_color(rgb(TEXT_SOFT))
                .child(div().text_color(rgb(SUCCESS)).child(format!("+{added}")))
                .child(div().text_color(rgb(ERROR)).child(format!("-{removed}")));
            div()
                // A press here opens; it never drags the window.
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(tipped(
                    "title-changes-tip",
                    "Uncommitted changes: show or hide them",
                    acts(
                        "title-changes",
                        on,
                        ShellAction::Session(crate::session::Act::ToggleChanges),
                        Feel::Words,
                        count,
                    ),
                ))
                .into_any_element()
        }
        TitleBarStatus::Stream { healthy } => {
            let (label, color) = if healthy {
                ("● stream healthy", SUCCESS)
            } else {
                ("● stream offline", ERROR)
            };
            let tip = "Whether the agent's stream is arriving";
            slot.text_color(rgb(color))
                .child(tipped("stream-state", tip, div().child(label)))
                .into_any_element()
        }
    }
}

/// The folder a new conversation works in, as git sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkingTree {
    /// The folder, with the home folder as `~`.
    pub path: SharedString,
    /// Git reads it; without that there is no branch and no count.
    pub git: bool,
    /// `None` on a detached head.
    pub branch: Option<SharedString>,
    pub files: usize,
    pub added: u32,
    pub removed: u32,
}

/// Read `dir`'s branch and its changes since the last commit, new files
/// included. `None` when the folder is gone. One git cannot report keeps its
/// path and no count, rather than an invented one.
pub fn working_tree(dir: &Path) -> Option<WorkingTree> {
    if !dir.is_dir() {
        return None;
    }
    let path = std::env::var_os("HOME")
        .and_then(|home| {
            dir.strip_prefix(home)
                .ok()
                .map(|rest| Path::new("~").join(rest))
        })
        .unwrap_or_else(|| dir.to_path_buf());
    let path: SharedString = path.display().to_string().into();
    Some(git_tree(dir, path.clone()).unwrap_or(WorkingTree {
        path,
        ..WorkingTree::default()
    }))
}

fn git_tree(dir: &Path, path: SharedString) -> Option<WorkingTree> {
    let read = |dir: &Path, args: &[&str]| change::text(change::git(dir, args)).ok();
    let root = change::root(dir).ok()?;
    let branch = read(&root, &["branch", "--show-current"])?;
    // Nothing is committed yet: only new files can be counted.
    let changes = read(&root, &["diff", "--numstat", "HEAD"])
        .or_else(|| read(&root, &["diff", "--numstat", "--cached"]))?;
    let (mut added, removed) = parse_numstat(&changes);
    let new = change::new_files(&root).ok()?;
    for file in new.iter().take(change::MAX_NEW_FILES) {
        added = added.saturating_add(lines_of(&root.join(file)));
    }
    Some(WorkingTree {
        path,
        git: true,
        branch: Some(branch.trim())
            .filter(|branch| !branch.is_empty())
            .map(|branch| branch.to_string().into()),
        files: changes.lines().count() + new.len(),
        added,
        removed,
    })
}

/// The lines of a new file, as git counts them: none for a binary one.
fn lines_of(file: &Path) -> u32 {
    const MOST: u64 = 4 * 1024 * 1024;
    let small = std::fs::symlink_metadata(file).is_ok_and(|of| of.is_file() && of.len() <= MOST);
    let Some(bytes) = small.then(|| std::fs::read(file).ok()).flatten() else {
        return 0;
    };
    if bytes.iter().take(8000).any(|byte| *byte == 0) {
        return 0;
    }
    let ends = bytes.iter().filter(|byte| **byte == b'\n').count();
    let open = bytes.last().is_some_and(|byte| *byte != b'\n');
    u32::try_from(ends + usize::from(open)).unwrap_or(u32::MAX)
}

/// Sum `--numstat` rows. Binary rows use `-`, which counts as zero lines.
fn parse_numstat(text: &str) -> (u32, u32) {
    let mut added = 0u32;
    let mut removed = 0u32;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(add), Some(del)) = (fields.next(), fields.next()) else {
            continue;
        };
        added = added.saturating_add(add.parse().unwrap_or(0));
        removed = removed.saturating_add(del.parse().unwrap_or(0));
    }
    (added, removed)
}

/// An age in words the way the Inspector's Stream row reads it: `45s`, `5m 3s`,
/// `2h 38m`, `13d 4h` (issue #3951). Two units, and none of the small
/// one when it is zero.
pub fn age_words(age: u64) -> String {
    if age < 60 {
        return format!("{age}s");
    }
    let days = age / 86_400;
    let hours = (age % 86_400) / 3_600;
    let minutes = (age % 3_600) / 60;
    let seconds = age % 60;
    let (big, big_part, small, small_part) = if days > 0 {
        ("d", days, "h", hours)
    } else if hours > 0 {
        ("h", hours, "m", minutes)
    } else {
        ("m", minutes, "s", seconds)
    };
    if small_part > 0 {
        format!("{big_part}{big} {small_part}{small}")
    } else {
        format!("{big_part}{big}")
    }
}

/// A frame of the app: the title bar, the Projects sidebar with the frames'
/// own projects, and `content` beside it.
pub(crate) fn framed_screen(
    status: Option<TitleBarStatus>,
    content: impl IntoElement,
) -> gpui::Div {
    framed()
        .child(title_bar(
            Chrome::Drawn,
            status,
            &SearchText::default(),
            &inert(),
        ))
        .child(beside(
            Some(projects_sidebar(
                &sidebar::preview(),
                Panel::Projects.width(FRAME_WIDTH),
                &inert(),
            )),
            content,
        ))
}

/// What stands below the title bar: the sidebar, if it shows, and a screen.
pub fn beside(sidebar: Option<impl IntoElement>, content: impl IntoElement) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h(px(0.0))
        .children(sidebar)
        .child(content)
}

/// Snapshot subject: the logo's menu, open.
pub struct LogoMenuPreview;

impl Render for LogoMenuPreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        framed_screen(None, div())
            .relative()
            .child(logo_menu(&inert()))
    }
}

/// Snapshot subject: one title-bar state at the top of the window.
pub struct TitleBarPreview {
    pub status: Option<TitleBarStatus>,
}

impl TitleBarPreview {
    pub fn new(status: TitleBarStatus) -> Self {
        Self {
            status: Some(status),
        }
    }
}

impl Render for TitleBarPreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .child(title_bar(
                Chrome::Drawn,
                self.status.clone(),
                &SearchText::default(),
                &inert(),
            ))
    }
}

/// A card with a sentence and a way to close it.
pub(crate) fn notice(
    (title, body): (SharedString, SharedString),
    on: &OnAction,
) -> impl IntoElement {
    notice_card().child(message(title, body)).child(tipped(
        "close-notice-tip",
        "Dismiss this notice",
        acts(
            "close-notice",
            on,
            ShellAction::CloseNotice,
            Feel::Words,
            div().text_color(rgb(TEXT_MUTED)).child("✕"),
        ),
    ))
}

pub(crate) fn notice_card() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(SPACE_S4))
        .w_full()
        .mt(px(SPACE_S4))
        .py(px(14.0))
        .px(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
}

pub(crate) fn message(title: SharedString, body: SharedString) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(0.0))
        .child(
            div()
                .text_size(px(CODE_SIZE))
                .line_height(px(line_of(CODE_SIZE, 16.0, &title)))
                .font_weight(gpui::FontWeight(HEADING_WEIGHT as f32))
                .child(title),
        )
        .child(
            div()
                .text_size(px(LABEL_SIZE))
                .line_height(px(15.0))
                .text_color(rgb(TEXT_MUTED))
                .child(body),
        )
}

/// The state's paint triple: glyph, label and color come from the same fold,
/// so a state flip turns all three in one render pass.
pub(crate) fn state_parts(
    state: Option<ItemState>,
    usage_limit: bool,
) -> (&'static str, String, u32) {
    if usage_limit {
        let label = status_name(state, true).unwrap_or_default();
        return ("⚡", label, crate::theme::WARNING);
    }
    let Some(state) = state else {
        return ("○", "-".to_string(), TEXT_MUTED);
    };
    let color = match state {
        ItemState::Planning | ItemState::Building => crate::theme::GOLD400,
        ItemState::Settling => crate::theme::INFO,
        ItemState::Verifying => crate::theme::INFO,
        ItemState::Seen
        | ItemState::Queued
        | ItemState::ReviewPending
        | ItemState::Partial
        | ItemState::AwaitingInput
        | ItemState::Resuming
        | ItemState::Continued
        | ItemState::Blocked => TEXT_MUTED,
        ItemState::Merged
        | ItemState::Released
        | ItemState::Live
        | ItemState::Closed
        | ItemState::Answered
        | ItemState::Archived => SUCCESS,
        ItemState::Failed | ItemState::RolledBack => ERROR,
        ItemState::Parked | ItemState::Interrupted | ItemState::Stopped | ItemState::Cancelled => {
            crate::theme::WARNING
        }
    };
    // The Fleet frames draw a parked item with the attention glyph; the
    // core's moon (issue #1579) stays in the egui app.
    let glyph = match state {
        ItemState::Parked => "⚡",
        _ => spiral_core::app::glyph(state),
    };
    let label = status_name(Some(state), false).unwrap_or_default();
    (glyph, label, color)
}

/// Position on the frame's linear lifecycle; `None` for states that leave
/// the linear flow (failure, park, checkpoint, archive, terminal variants).
fn stage_rank(state: Option<ItemState>) -> Option<usize> {
    match state {
        Some(ItemState::Queued) => Some(0),
        Some(ItemState::Building) => Some(2),
        Some(ItemState::Verifying) => Some(3),
        Some(ItemState::ReviewPending) => Some(4),
        Some(ItemState::Merged) => Some(5),
        Some(ItemState::Released) => Some(6),
        _ => None,
    }
}

/// A screen over the selected item, in the Work items list's place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Conversation,
    Diff,
}

/// What stands in place of a list that shows nothing: it is still being
/// read, or there is nothing in it to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blank {
    Reading(&'static str),
    Said(&'static str),
}

impl Default for Blank {
    fn default() -> Self {
        Self::Said("")
    }
}

impl Blank {
    pub fn words(self) -> &'static str {
        match self {
            Self::Reading(words) | Self::Said(words) => words,
        }
    }

    pub fn reading(self) -> bool {
        matches!(self, Self::Reading(_))
    }
}

/// A pane, ready to paint (issue #3783): the run log folded into cards.
#[derive(Debug, Clone, PartialEq)]
pub struct PaneView {
    pub pane: Pane,
    pub title: String,
    /// Said beside the title: what the cards are of.
    pub subtitle: String,
    pub cards: Vec<Card>,
    /// Names the list: while it stays, cards only leave at the front and
    /// arrive at the end. A diff's name ends in a line break and the number
    /// of its read, and a new read keeps the reader's file.
    pub key: String,
    /// Cards that already left at the front.
    pub dropped: u64,
    /// Stands in place of the cards while there are none.
    pub blank: Blank,
    /// The card a new list opens at (issue #5306): the followed file.
    pub follow: Option<usize>,
    /// The selected cards: the Terminal's blocks.
    pub picked: Option<std::ops::RangeInclusive<usize>>,
    /// What a search found in the cards, and the match it shows.
    pub found: Vec<Hit>,
    pub shown: Option<Hit>,
}

/// A core card as the kit paints it.
fn block_of(card: &Card) -> BlockCard {
    let (glyph, title_color, meta_color, border) = match card.tone {
        Tone::Live => ("●", GOLD400, WARNING, GOLD600),
        Tone::Bad => ("⚡", ERROR, ERROR, BORDER),
        Tone::Good => ("✓", TEXT, TEXT_MUTED, BORDER),
        Tone::Muted => ("○", TEXT_MUTED, TEXT_MUTED, BORDER),
        Tone::Plain => ("●", TEXT, TEXT_MUTED, BORDER),
    };
    let lines = if card.markdown {
        // The agent's Markdown (issue #3954): its runs, and the fenced
        // lines whole.
        let said: Vec<String> = card.lines.iter().map(|(_, line)| line.clone()).collect();
        run_log::reply_markdown(&said)
            .into_iter()
            .map(|line| {
                if line.code {
                    BlockLine::Code(
                        line.runs
                            .into_iter()
                            .next()
                            .map(|(_, words)| words.into())
                            .unwrap_or_default(),
                    )
                } else {
                    BlockLine::Prose(
                        line.runs
                            .into_iter()
                            .map(|(how, words)| (words.into(), how))
                            .collect(),
                    )
                }
            })
            .collect()
    } else {
        card.lines
            .iter()
            .map(|(tone, line)| BlockLine::Plain(vec![(line.clone().into(), line_color(*tone))]))
            .collect()
    };
    BlockCard {
        glyph: glyph.into(),
        busy: card.tone == Tone::Live,
        title: card.title.clone().into(),
        title_color,
        meta: card.meta.clone().into(),
        meta_color,
        border,
        lines,
    }
}

/// Show what the search found in this card.
fn mark(block: &mut BlockCard, view: &PaneView, card: usize) {
    for hit in view.found.iter().filter(|hit| hit.block == card) {
        let shown = view.shown == Some(*hit);
        let Some(line) = hit.line else {
            block.title_color = INFO;
            if shown {
                block.border = INFO;
            }
            continue;
        };
        if let Some(BlockLine::Plain(runs)) = block.lines.get_mut(line) {
            let runs = std::mem::take(runs);
            block.lines[line] = BlockLine::Found(runs, shown);
        }
    }
}

fn line_color(tone: Tone) -> u32 {
    match tone {
        Tone::Plain => TEXT_SOFT,
        Tone::Muted => TEXT_MUTED,
        Tone::Good => SUCCESS,
        Tone::Bad => ERROR,
        Tone::Live => GOLD400,
    }
}

/// The scroll state of a [`pane_panel`]: it keeps its place while cards
/// arrive, and stays at the end of a conversation that grows.
pub struct PaneScroll {
    key: String,
    dropped: u64,
    /// The titles of a diff's cards, by which the next read finds its place.
    titles: Vec<String>,
    list: ListState,
}

impl Default for PaneScroll {
    fn default() -> Self {
        Self {
            key: String::new(),
            dropped: 0,
            titles: Vec::new(),
            list: ListState::new(0, ListAlignment::Top, px(400.0)),
        }
    }
}

impl PaneScroll {
    /// Follow the view: a new list starts over, a grown one gains rows.
    pub fn sync(&mut self, view: &PaneView) {
        let count = view.cards.len();
        let known = self.list.item_count();
        let gone = usize::try_from(view.dropped.saturating_sub(self.dropped)).unwrap_or(known);
        if view.key != self.key || known == 0 || gone > known || known - gone > count {
            let place = self.place_in(view);
            self.list.reset(count);
            self.list.set_follow_mode(match view.pane {
                Pane::Conversation => FollowMode::Tail,
                Pane::Diff => FollowMode::Normal,
            });
            if let Some(item_ix) = view.follow {
                self.list.scroll_to(ListOffset {
                    item_ix,
                    offset_in_item: px(0.0),
                });
            } else if let Some(place) = place {
                self.list.scroll_to(place);
            }
        } else {
            self.list.splice(0..gone, 0);
            let kept = known - gone;
            // The last card may have gained lines.
            self.list.remeasure_items(kept.saturating_sub(1)..kept);
            self.list.splice(kept..kept, count - kept);
        }
        self.key.clone_from(&view.key);
        self.dropped = view.dropped;
        if view.pane == Pane::Diff {
            self.titles = view.cards.iter().map(|card| card.title.clone()).collect();
        }
    }

    /// Where the reader stands in `view`, when it is another read of the
    /// diff on show: the same file, or the nearest card once it left.
    fn place_in(&self, view: &PaneView) -> Option<ListOffset> {
        let name = |key: &str| key.split_once('\n').map(|(name, _)| name.to_string());
        if view.pane != Pane::Diff || name(&view.key)? != name(&self.key)? {
            return None;
        }
        let top = self.list.logical_scroll_top();
        let title = self.titles.get(top.item_ix);
        let same = view
            .cards
            .iter()
            .position(|card| Some(&card.title) == title);
        Some(match same {
            Some(item_ix) => ListOffset { item_ix, ..top },
            None => ListOffset {
                item_ix: top.item_ix.min(view.cards.len().checked_sub(1)?),
                offset_in_item: px(0.0),
            },
        })
    }

    /// Bring a card into view.
    pub fn reveal(&self, index: usize) {
        self.list.scroll_to_reveal_item(index);
    }

    /// Put the card's first line at the top of the list, or with `bottom`
    /// its last line at the foot.
    pub fn scroll_to_edge(&self, index: usize, bottom: bool) {
        self.list.scroll_to(ListOffset {
            item_ix: index + usize::from(bottom),
            offset_in_item: px(0.0),
        });
        if bottom {
            self.list
                .scroll_by(-self.list.viewport_bounds().size.height);
        }
    }

    /// How far into the top card the list is scrolled.
    pub fn into_top(&self) -> f32 {
        self.list.logical_scroll_top().offset_in_item.into()
    }

    /// The card at the top of the list.
    pub fn top(&self) -> usize {
        self.list.logical_scroll_top().item_ix
    }

    pub fn scroll_by(&self, distance: f32) {
        self.list.scroll_by(px(distance));
    }

    /// Measure every card again: the look they are painted with changed.
    pub fn remeasure(&self) {
        self.list.remeasure();
    }

    /// The card whose end is below the list, while its start is in it.
    pub fn cut_card(&self) -> Option<usize> {
        let view = self.list.viewport_bounds();
        // The space under a card may hang below without the card being cut.
        let edge = view.bottom() + px(card_gap() + 1.0);
        let top = self.list.logical_scroll_top().item_ix;
        (top..self.list.item_count())
            .map_while(|at| Some((at, self.list.bounds_for_item(at)?)))
            .take_while(|(_, card)| card.top() < view.bottom())
            .find(|(_, card)| card.bottom() > edge)
            .map(|(at, _)| at)
    }

    /// Bring one line of a card well into view.
    pub fn scroll_to_line(&self, index: usize, line: Option<usize>) {
        // Above the lines: the card's padding and its title.
        let down = line.map_or(0.0, |line| 40.0 + 19.0 * line as f32);
        self.list.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: px((down - 120.0).max(0.0)),
        });
    }
}

/// The space under a card.
fn card_gap() -> f32 {
    if crate::look::current().compact {
        8.0
    } else {
        30.0
    }
}

/// A pane's cards, `pad` from both sides. It fills what is left of a column.
/// With `pick`, a click on a card's first line selects the card.
pub(crate) fn card_list(
    view: Rc<PaneView>,
    scroll: &PaneScroll,
    pad: f32,
    pick: Option<&OnAction>,
) -> impl IntoElement {
    let pick = pick.cloned();
    let look = crate::look::current();
    let first = if look.compact { 12.0 } else { 40.0 };
    let features = font_features(crate::prefs::on(Switch::Ligatures));
    let mut cards = list(scroll.list.clone(), move |index, _, _| {
        // The list can ask for a row that has just left.
        match view.cards.get(index) {
            Some(card) => {
                let divided = look.dividers && index + 1 < view.cards.len();
                div()
                    .w_full()
                    .px(px(pad))
                    .pt(px(if index == 0 { first } else { 0.0 }))
                    .pb(px(card_gap()))
                    .child(
                        div()
                            .relative()
                            .child(block_card({
                                let mut block = block_of(card);
                                if view.picked.as_ref().is_some_and(|all| all.contains(&index)) {
                                    block.border = GOLD400;
                                }
                                mark(&mut block, &view, index);
                                block
                            }))
                            .children(pick.as_ref().map(|on| pick_zone(index, on))),
                    )
                    .when(divided, |row| {
                        row.child(
                            div()
                                .debug_selector(move || format!("block-divider-{index}"))
                                .mt(px(card_gap()))
                                .h(px(1.0))
                                .w_full()
                                .bg(rgb(BORDER_STRONG)),
                        )
                    })
                    .into_any_element()
            }
            None => div().into_any_element(),
        }
    })
    .flex_1()
    .min_h(px(0.0));
    cards.style().text.font_features = features;
    cards
}

/// The unseen part over a Terminal block's command line that selects it.
fn pick_zone(index: usize, on: &OnAction) -> impl IntoElement {
    let on = on.clone();
    let zone = div()
        .id(("block-pick", index))
        .debug_selector(move || format!("block-pick-{index}"))
        .absolute()
        .top(px(0.0))
        .left(px(0.0))
        .right(px(0.0))
        .h(px(if crate::look::current().compact {
            28.0
        } else {
            44.0
        }))
        .tooltip(|_, cx| {
            cx.new(|_| Tip("Click to select this block, again to let it go".into()))
                .into()
        });
    press(zone, Feel::Fitted(RADIUS_LG), move |_, window, cx| {
        on(ShellAction::PickBlock(index), window, cx)
    })
}

/// What the blocks' text asks of its font: nothing, or ligatures off.
fn font_features(ligatures: bool) -> Option<gpui::FontFeatures> {
    (!ligatures).then(gpui::FontFeatures::disable_ligatures)
}

/// The conversation or the diff in the Work items list's place: a header that leads
/// back, then the Terminal blocks frame's cards.
pub fn pane_panel(
    view: Rc<PaneView>,
    scroll: &PaneScroll,
    on_close: Option<DeskAction>,
    on_open_github: Option<DeskAction>,
    on_follow: Option<DeskAction>,
    on_retry: Option<DeskAction>,
) -> impl IntoElement {
    let body = if view.cards.is_empty() && view.blank.reading() {
        // The run log is a session's; the diff is not.
        let mark = match view.pane {
            Pane::Conversation => loader::flow("pane-loading", loader::LARGE, GROUND),
            Pane::Diff => loader::draw("pane-loading", loader::LARGE, TEXT),
        };
        loader::loading_panel(mark, view.blank.words()).into_any_element()
    } else if view.cards.is_empty() {
        div()
            .flex_1()
            .py(px(24.0))
            .px(px(32.0))
            .text_size(px(LABEL_SIZE))
            .text_color(rgb(TEXT_MUTED))
            .child(view.blank.words())
            .into_any_element()
    } else {
        card_list(view.clone(), scroll, 32.0, None).into_any_element()
    };
    let back = compact_button("‹ Work items".into(), ButtonKind::Secondary, 12.0, 4.0);
    let back = match on_close {
        Some(on_close) => tipped(
            "tip-close-pane",
            "Back to the work items (esc)",
            press(
                div().id("close-pane").flex_shrink_0().child(back),
                Feel::Fitted(RADIUS_MD),
                move |event, window, cx| on_close(event, window, cx),
            ),
        )
        .into_any_element(),
        None => back.into_any_element(),
    };
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .bg(rgb(GROUND))
        .text_color(rgb(TEXT))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(SPACE_S4))
                .py(px(14.0))
                .px(px(18.0))
                .border_b_1()
                .border_color(rgb(BORDER))
                .child(back)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .font_family(crate::theme::FONT_DISPLAY)
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(SIDEBAR_TITLE_SIZE))
                        .child(view.title.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(FONT_MONO)
                        .text_size(px(CAPTION_SIZE))
                        .text_color(rgb(TEXT_MUTED))
                        .child(view.subtitle.clone()),
                )
                .children(on_retry.map(|on_retry| {
                    let button = compact_button("Retry".into(), ButtonKind::Secondary, 12.0, 4.0);
                    tipped(
                        "tip-retry-read",
                        "Read the change again (R)",
                        press(
                            div().id("retry-read").flex_shrink_0().child(button),
                            Feel::Fitted(RADIUS_MD),
                            move |event, window, cx| on_retry(event, window, cx),
                        ),
                    )
                }))
                .children(on_follow.map(|on_follow| {
                    let (words, kind) = match view.follow {
                        Some(_) => ("✓ Following latest", ButtonKind::Primary),
                        None => ("Follow latest", ButtonKind::Secondary),
                    };
                    let button = compact_button(words.into(), kind, 12.0, 4.0);
                    tipped(
                        "tip-follow-latest",
                        "Open the file the run wrote last (L)",
                        press(
                            div().id("follow-latest").flex_shrink_0().child(button),
                            Feel::Fitted(RADIUS_MD),
                            move |event, window, cx| on_follow(event, window, cx),
                        ),
                    )
                }))
                .children(on_open_github.map(|on_open| {
                    let button =
                        compact_button("Open on GitHub ↗".into(), ButtonKind::Secondary, 12.0, 4.0);
                    tipped(
                        "tip-open-github",
                        "The pull request, or the issue, on GitHub (O)",
                        press(
                            div().id("open-github").flex_shrink_0().child(button),
                            Feel::Fitted(RADIUS_MD),
                            move |event, window, cx| on_open(event, window, cx),
                        ),
                    )
                })),
        )
        .child(body)
}

/// The child's display line: kind, phase and attempt. The indeterminate
/// marker (issue #1545, pitfall 2) is not a child - a run whose only
/// trace is the parent's active state, with no child span to resolve it
/// to, reads indeterminate rather than falsely busy; it is painted as a
/// single named marker row by the panel.
fn child_line(child: &RunChild) -> (SharedString, SharedString) {
    let kind = match child.kind.as_str() {
        "run_started" => "Run started",
        "agent_exit" => "Agent exit",
        "model_retry" => "Model fallback",
        "verdict" => "Verdict",
        "ci_completed" => "CI completed",
        "run_finished" => "Run finished",
        other => other,
    };
    (
        format!("attempt {} · {kind} · {}", child.attempt, child.phase).into(),
        format!(
            "run {} · {}",
            child.run,
            child
                .ended_at
                .as_deref()
                .unwrap_or(child.started_at.as_str())
        )
        .into(),
    )
}

/// The glyph color of one child row: the open child of a live run is
/// the one live element (gold); a closed child settles to the soft
/// text tone. Never a decorative color.
fn child_glyph_color(child: &RunChild) -> u32 {
    if child.ended_at.is_none() {
        crate::theme::GOLD400
    } else {
        TEXT_SOFT
    }
}

/// The Inspector's latest command block: the command, its output lines, and
/// the closing line with its highlighted first word.
#[derive(Clone)]
pub struct LatestBlock {
    pub command: SharedString,
    pub output: Vec<SharedString>,
    pub result: Option<(SharedString, SharedString)>,
}

/// The assign/stop actions (issue #3783): the shell builds each with
/// `cx.listener` and the kit paints them read-only-shaped. Rc-shared so the
/// kit's listeners stay plain `Fn`.
pub type DeskAction = std::rc::Rc<dyn Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App)>;

/// The loader in the assign button: no taller than its line of text.
const ASSIGN_LOADER: f32 = 14.0;

/// The header's assign button (issue #3783): dynamic words, one click.
/// On `None` it paints dimmed and inert - a pending action never sends, and
/// shows the Draw loader beside its words.
pub(crate) fn assign_button(
    label: &str,
    assigning: bool,
    on_assign: Option<DeskAction>,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .flex_shrink_0()
        .px(px(12.0))
        .py(px(5.0))
        .rounded(px(RADIUS_MD))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .line_height(px(15.0))
        .bg(rgb(GOLD400))
        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
        .text_color(rgb(ON_GOLD))
        .when(assigning, |button| {
            button.child(loader::draw("assign-loading", ASSIGN_LOADER, ON_GOLD))
        })
        .child(SharedString::from(label.to_string()));
    let base = base.id("desk-assign");
    match on_assign {
        Some(on_assign) => press(base, Feel::Gold(RADIUS_MD), move |event, window, cx| {
            on_assign(event, window, cx)
        }),
        None => base.opacity(0.4),
    }
}

/// The Work items zone's inputs: rows and words, already decided by the core.
pub struct WorkItems<'a> {
    pub rows: Rc<Vec<DeskRow>>,
    pub selected: Option<&'a ItemRef>,
    pub stage: &'a str,
    pub sort: &'a str,
    /// The agent whose items alone show. No frame draws a chip for it, but
    /// without one the list would not say why it is short.
    pub agent: Option<&'a str>,
    /// Shows or hides the archived items (issue #5180); `None` while there
    /// are none.
    pub archived: Option<SharedString>,
    /// Stands in place of the rows while there are none.
    pub blank: Blank,
    pub hints: Hints,
    /// The assign button's action is on its way.
    pub assigning: bool,
    /// Holds one entry per row; [`items_list`] and [`keep_place`] make it so.
    pub scroll: &'a ListState,
}

/// A closed row's height: two 15px lines, 11px padding twice, one hairline.
/// The list reckons with it for rows it has not measured yet.
const ROW_HEIGHT: f32 = 53.0;

/// The Work items list's scroll state for `count` rows.
pub fn items_list(count: usize) -> ListState {
    ListState::new(count, ListAlignment::Top, px(400.0)).with_uniform_item_height(px(ROW_HEIGHT))
}

/// New rows in the same list: measure them again, and stay where it was.
pub fn keep_place(scroll: &ListState, count: usize) {
    let mut top = scroll.logical_scroll_top();
    scroll.reset_with_uniform_height(count, px(ROW_HEIGHT));
    if top.item_ix >= count {
        top.item_ix = count.saturating_sub(1);
        top.offset_in_item = px(0.0);
    }
    scroll.scroll_to(top);
}

/// Work-items zone: header plus the kit row for each item. The header's
/// assign button (issue #3783) reads its words and its click from the
/// caller: `on_assign` of `None` paints it dimmed and inert (a pending
/// action, nothing selected).
pub fn work_items_panel(
    view: WorkItems,
    assign_label: &str,
    on_assign: Option<DeskAction>,
    on: &OnAction,
) -> impl IntoElement {
    let panel = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .bg(rgb(GROUND))
        .text_color(rgb(TEXT))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .py(px(14.0))
                .px(px(18.0))
                .border_b_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .font_family(crate::theme::FONT_DISPLAY)
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(SIDEBAR_TITLE_SIZE))
                        .child("Work items"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(SPACE_S2))
                        .children(view.agent.map(|agent| {
                            tipped(
                                "tip-agent-filter",
                                "Show every agent's items again (F)",
                                acts(
                                    "agent-filter",
                                    on,
                                    ShellAction::ToggleAgent(agent.to_string()),
                                    Feel::Fitted(RADIUS_CONTROL),
                                    mono_chip(format!("{agent} ✕").into()),
                                ),
                            )
                        }))
                        .children(view.archived.map(|words| {
                            tipped(
                                "tip-archived",
                                "Show or hide the archived items (H)",
                                acts(
                                    "archived",
                                    on,
                                    ShellAction::ToggleArchived,
                                    Feel::Fitted(RADIUS_CONTROL),
                                    div()
                                        .debug_selector(|| "archived".into())
                                        .child(mono_chip(words)),
                                ),
                            )
                        }))
                        .child(tipped(
                            "tip-stage",
                            "Step through the stages to show (T)",
                            acts(
                                "stage",
                                on,
                                ShellAction::CycleStage,
                                Feel::Fitted(RADIUS_CONTROL),
                                mono_chip(format!("{} ⌄", view.stage).into()),
                            ),
                        ))
                        .child(tipped(
                            "tip-sort",
                            "Change the order of the items (S)",
                            acts(
                                "sort",
                                on,
                                ShellAction::CycleSort,
                                Feel::Fitted(RADIUS_CONTROL),
                                mono_chip(format!("Sort: {} ⌄", view.sort).into()),
                            ),
                        ))
                        .child(assign_button(assign_label, view.assigning, on_assign)),
                ),
        );
    let count = view.rows.len();
    // The rows scroll on their own, so a long list never hides the footer,
    // and only those in view are built: a fleet holds thousands. One entry
    // is an item with its open drill-down.
    let items = if count == 0 && view.blank.reading() {
        let mark = loader::draw("items-loading", loader::LARGE, TEXT);
        loader::loading_panel(mark, view.blank.words()).into_any_element()
    } else if count == 0 {
        div()
            .flex_1()
            .py(px(14.0))
            .px(px(18.0))
            .text_size(px(LABEL_SIZE))
            .text_color(rgb(TEXT_MUTED))
            .child(view.blank.words())
            .into_any_element()
    } else {
        let rows = view.rows.clone();
        let selected = view.selected.cloned();
        let on = on.clone();
        list(view.scroll.clone(), move |index, _, _| {
            // The list can ask for a row that has just left.
            let Some(row) = rows.get(index) else {
                return div().into_any_element();
            };
            let click = on.clone();
            let item = row.item.clone();
            let entry = div()
                // Keyed by item, so a press stays with its row when the list
                // re-sorts before the release.
                .id(gpui::SharedString::from(row.item.to_string()))
                .flex()
                .flex_col()
                .w_full()
                .child(work_row(row, selected.as_ref() == Some(&row.item), &on))
                .children(child_rows(row));
            press(entry, Feel::Fitted(0.0), move |_, window, cx| {
                click(ShellAction::Select(item.clone()), window, cx)
            })
            .into_any_element()
        })
        .flex_1()
        .min_h(px(0.0))
        .into_any_element()
    };
    panel.child(items).child(
        div()
            .flex_shrink_0()
            .py(px(12.0))
            .px(px(18.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_size(px(CAPTION_SIZE))
            .line_height(px(14.0))
            .text_color(rgb(TEXT_MUTED))
            .child(format!(
                "{count} {} · queue → building → verifying → review → merged → released · {}",
                if count == 1 { "item" } else { "items" },
                view.hints.palette
            )),
    )
}

/// The kit row for one item. Issue #1545: the expander is a direct row
/// affordance (pitfall 3), the chevron on the row itself.
fn work_row(row: &DeskRow, selected: bool, on: &OnAction) -> impl IntoElement {
    let (glyph, label, color) = state_parts(row.state, row.usage_limit);
    let item = row.item.clone();
    let on = on.clone();
    crate::kit::work_item_row(
        glyph.into(),
        color,
        row.title.clone().into(),
        format!(
            "{}#{} · {}/{}",
            item.repo, item.issue, item.owner, item.repo
        )
        .into(),
        label.into(),
        row.elapsed.clone().map(Into::into),
        row.wait.clone().map(Into::into),
        selected,
        row.expandable(),
        row.expanded,
        move |window, cx| on(ShellAction::ToggleExpanded(item.clone()), window, cx),
    )
}

/// The rows under an open drill-down (issue #1545); none while it is closed.
fn child_rows(row: &DeskRow) -> Vec<gpui::AnyElement> {
    if !row.expanded || !row.expandable() {
        return Vec::new();
    }
    if row.children.is_empty() {
        // The indeterminate marker (pitfall 2): a run with no child spans
        // still resolves to one named row, never to an empty or
        // falsely-busy expansion.
        let (_, label, _) = state_parts(row.state, row.usage_limit);
        return vec![crate::kit::work_item_child_row(
            "◌".into(),
            TEXT_MUTED,
            "Indeterminate · no child spans".into(),
            format!("run - · {label}").into(),
        )
        .into_any_element()];
    }
    row.children
        .iter()
        .map(|child| {
            let (line, meta) = child_line(child);
            crate::kit::work_item_child_row("⌄".into(), child_glyph_color(child), line, meta)
                .into_any_element()
        })
        .collect()
}

/// How a title can be renamed where it stands.
#[derive(Debug, Clone, Default)]
pub enum Rename {
    /// No control, as the frames draw it.
    #[default]
    Off,
    Offered,
    Editing {
        line: SearchText,
        /// Why the last save was refused.
        error: Option<SharedString>,
    },
}

/// The rename trigger, or the open editor with its save and cancel.
/// `hint` says what saving does.
pub(crate) fn rename_control(
    rename: &Rename,
    tip: &'static str,
    hint: &'static str,
    on: &OnAction,
) -> Option<gpui::AnyElement> {
    let words = |id: &'static str, words: &'static str, act: ShellAction| {
        acts(
            id,
            on,
            act,
            Feel::Words,
            div()
                .debug_selector(move || id.into())
                .text_color(rgb(TEXT_SOFT))
                .child(words),
        )
    };
    let small = || {
        div()
            .text_size(px(CAPTION_SIZE))
            .line_height(px(14.0))
            .text_color(rgb(TEXT_MUTED))
    };
    match rename {
        Rename::Off => None,
        Rename::Offered => Some(
            small()
                .id("rename-offer")
                .mt(px(4.0))
                .flex()
                .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
                .child(words("rename-start", "✎ Rename", ShellAction::StartRename))
                .into_any_element(),
        ),
        Rename::Editing { line, error } => Some(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .mt(px(6.0))
                .child({
                    let (line, measure) = line.measured("New name", true);
                    acts_clicked(
                        "rename-field",
                        on,
                        measure,
                        clicked_on(Field::Rename),
                        div()
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(RADIUS_CONTROL))
                            .border_1()
                            .border_color(rgb(BORDER_STRONG))
                            .bg(rgb(GROUND))
                            .text_size(px(LABEL_SIZE))
                            .line_height(px(16.0))
                            .child(line),
                    )
                })
                .children(
                    error
                        .clone()
                        .map(|error| small().text_color(rgb(WARNING)).child(error)),
                )
                .child(
                    small()
                        .flex()
                        .gap(px(12.0))
                        .child(words("rename-save", "Save ⏎", ShellAction::CommitRename))
                        .child(words(
                            "rename-cancel",
                            "Cancel esc",
                            ShellAction::CancelRename,
                        )),
                )
                .child(small().child(hint))
                .into_any_element(),
        ),
    }
}

/// What the Inspector's buttons say and do; `None` paints the button inert,
/// or for `stop` leaves it out.
#[derive(Default)]
pub struct InspectorActions {
    /// Opens the run-log pane in the Work items list's place.
    pub conversation: Option<(SharedString, DeskAction)>,
    /// Opens the change pane (issue #3787).
    pub diff: Option<(SharedString, DeskAction)>,
    /// Ends the live run (issue #3783).
    pub stop: Option<(SharedString, DeskAction)>,
    /// The title's rename (issue #5316).
    pub rename: Rename,
    /// Archives the item, or restores it (issue #5180).
    pub archive: Option<(SharedString, DeskAction)>,
}

/// The badge of the live run's worktree (issue #5299); `None` when no
/// worktree was read.
fn ownership(branch: Option<&Result<BranchStatus, String>>) -> Option<&'static str> {
    branch.map(|read| read.as_ref().map_or("unknown", BranchStatus::ownership))
}

/// The core's Details rows with what was last read of the item's change
/// (issue #3787) put in their places. `branch` is the live read of the run's
/// worktree; without one, only a pull request's branch is shown, as such.
fn inspector_details(
    view: &InspectorView,
    change: Option<&Change>,
    branch: Option<&Result<BranchStatus, String>>,
) -> Vec<(&'static str, String)> {
    let mut details = view.details.clone();
    let mut put = |name: &'static str, value: Option<String>| {
        if value.is_none() {
            return;
        }
        match details.iter_mut().find(|(known, _)| *known == name) {
            Some(row) => row.1 = value,
            None => details.push((name, value)),
        }
    };
    put(
        "Branch",
        match branch {
            Some(Ok(status)) => Some(status.label()),
            Some(Err(_)) => Some("unknown (Git failed)".into()),
            None => change
                .filter(|change| change.pull.is_some())
                .and_then(|change| change.branch.as_ref())
                .map(|branch| format!("{branch} (pull request)")),
        },
    );
    put("Diff", change.map(Change::summary));
    put(
        "Pull request",
        change
            .and_then(|change| change.pull.as_ref())
            .map(|pull| format!("#{}", pull.number)),
    );
    details
        .into_iter()
        .map(|(name, value)| (name, value.unwrap_or_else(|| "-".into())))
        .collect()
}

/// Inspector zone: the selected item's lifecycle and real details. The caller
/// gives it its width.
/// It is only composed while an item is selected.
/// `log_block` is the followed log's newest card, shown in place of the
/// recorded `block`; `change` is what was last read of the item's change and
/// `branch` the live branch of its run's worktree.
pub fn inspector(
    view: &InspectorView,
    block: Option<&LatestBlock>,
    log_block: Option<&Card>,
    change: Option<&Change>,
    branch: Option<&Result<BranchStatus, String>>,
    actions: InspectorActions,
    on: &OnAction,
) -> gpui::Stateful<gpui::Div> {
    let InspectorActions {
        conversation,
        diff,
        stop,
        rename,
        archive,
    } = actions;
    let (glyph, label, color) = state_parts(view.state, view.usage_limit);
    let item = &view.item;
    let details = inspector_details(view, change, branch);
    let mut lifecycle = div().flex().flex_col().text_color(rgb(TEXT));
    if let Some(rank) = stage_rank(view.state) {
        let assigned = match &view.agent {
            Some(agent) => format!("Assigned · {agent}"),
            None => "Assigned".to_string(),
        };
        let stages = [
            "Queued".to_string(),
            assigned,
            "Building".to_string(),
            "Verifying".to_string(),
            "Review pending".to_string(),
            "Merged".to_string(),
            "Released".to_string(),
        ];
        for (index, stage) in stages.iter().enumerate() {
            let (stage_glyph, stage_color) = if index < rank {
                ("✓", SUCCESS)
            } else if index == rank {
                ("●", crate::theme::GOLD400)
            } else {
                ("○", TEXT_MUTED)
            };
            lifecycle = lifecycle.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .py(px(5.0))
                    .line_height(px(15.0))
                    .text_size(px(LABEL_SIZE))
                    .child(
                        div()
                            .w(px(14.0))
                            .text_center()
                            .text_color(rgb(stage_color))
                            .child(stage_glyph),
                    )
                    .child(div().flex_1().child(stage.clone()))
                    .when_some(
                        match index == rank {
                            true => view.elapsed.as_ref().map(|for_| format!("{for_} elapsed")),
                            false => view.reached.get(index).cloned(),
                        },
                        |line, said| {
                            line.child(
                                div()
                                    .font_family(FONT_MONO)
                                    .text_size(px(CAPTION_SIZE))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(said),
                            )
                        },
                    ),
            );
        }
    } else {
        lifecycle = lifecycle.child(
            div()
                .flex()
                .flex_row()
                .gap(px(10.0))
                .py(px(5.0))
                .line_height(px(15.0))
                .text_size(px(LABEL_SIZE))
                .child(
                    div()
                        .w(px(14.0))
                        .text_center()
                        .text_color(rgb(color))
                        .child(glyph),
                )
                .child(div().flex_1().child(label.clone())),
        );
    }

    div()
        .id("inspector")
        .flex()
        .flex_col()
        .h_full()
        .p(px(16.0))
        .flex_shrink_0()
        .overflow_x_hidden()
        .overflow_y_scroll()
        .border_l_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .text_color(rgb(TEXT))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .font_family(crate::theme::FONT_DISPLAY)
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(SIDEBAR_TITLE_SIZE))
                        .line_height(px(19.0))
                        .child("Inspector"),
                )
                .child(tipped(
                    "tip-close-inspector",
                    "Close the Inspector (X)",
                    acts(
                        "close-inspector",
                        on,
                        ShellAction::CloseInspector,
                        Feel::Words,
                        div()
                            .line_height(px(19.0))
                            .text_color(rgb(TEXT_MUTED))
                            .child("✕"),
                    ),
                )),
        )
        .child(
            div()
                .mt(px(12.0))
                .text_size(px(BODY_SIZE))
                .font_weight(gpui::FontWeight(crate::theme::HEADING_WEIGHT as f32))
                .line_height(px(20.0))
                .child(view.title.clone()),
        )
        .children(rename_control(
            &rename,
            "Rename this work item (⏎)",
            "Leave it empty to show the issue's title again.",
            on,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .mt(px(4.0))
                .font_family(FONT_MONO)
                .text_size(px(CAPTION_SIZE))
                .line_height(px(14.0))
                .text_color(rgb(TEXT_MUTED))
                .child(format!("{item} · "))
                .child(
                    div()
                        .text_color(rgb(color))
                        .child(format!("{glyph} {label}")),
                ),
        )
        .child(
            div()
                .mt(px(18.0))
                .mb(px(6.0))
                .font_family(crate::theme::FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(CODE_SIZE))
                .line_height(px(17.0))
                .child("Lifecycle"),
        )
        .child(lifecycle)
        .child(
            div()
                .mt(px(16.0))
                .mb(px(4.0))
                .font_family(crate::theme::FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(CODE_SIZE))
                .line_height(px(17.0))
                .child("Details"),
        )
        .children(details.into_iter().map(|(name, value)| {
            let owner = ownership(branch).filter(|_| name == "Branch");
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .justify_between()
                .py(px(7.0))
                .border_b_1()
                .border_color(rgb(BORDER))
                .text_size(px(LABEL_SIZE))
                .line_height(px(16.0))
                .child(div().text_color(rgb(TEXT_MUTED)).child(name))
                .child(
                    div()
                        .flex()
                        .gap(px(6.0))
                        .children(owner.map(|owner| badge(owner.into())))
                        .child(div().font_family(FONT_MONO).child(value)),
                )
        }))
        .child(
            div()
                .mt(px(16.0))
                .mb(px(8.0))
                .font_family(crate::theme::FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(CODE_SIZE))
                .line_height(px(17.0))
                .child("Latest block"),
        )
        .child(match log_block {
            Some(card) => block_card(block_of(card)).into_any_element(),
            None => latest_block(block).into_any_element(),
        })
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .flex_shrink_0()
                .gap(px(SPACE_S2))
                .mt(px(16.0))
                .child(match conversation {
                    Some((label, on_open)) => {
                        let base = div()
                            .flex_shrink_0()
                            .px(px(14.0))
                            .py(px(8.0))
                            .rounded(px(RADIUS_MD))
                            .font_family(FONT_UI)
                            .text_size(px(LABEL_SIZE))
                            .line_height(px(15.0))
                            .bg(rgb(GOLD400))
                            .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                            .text_color(rgb(ON_GOLD))
                            .child(label)
                            .id("desk-conversation");
                        tipped(
                            "tip-desk-conversation",
                            "The log of this item's run (C)",
                            press(base, Feel::Gold(RADIUS_MD), move |event, window, cx| {
                                on_open(event, window, cx)
                            }),
                        )
                        .into_any_element()
                    }
                    None => {
                        compact_button("Open conversation".into(), ButtonKind::Primary, 14.0, 8.0)
                            .into_any_element()
                    }
                })
                .child(match diff {
                    Some((label, on_open)) => {
                        let base = div()
                            .flex_shrink_0()
                            .px(px(14.0))
                            .py(px(7.0))
                            .rounded(px(RADIUS_MD))
                            .font_family(FONT_UI)
                            .text_size(px(LABEL_SIZE))
                            .line_height(px(15.0))
                            .border_1()
                            .border_color(rgb(BORDER_STRONG))
                            .text_color(rgb(TEXT))
                            .child(label)
                            .id("desk-diff");
                        tipped(
                            "tip-desk-diff",
                            "What this item changed (D)",
                            press(base, Feel::Fitted(RADIUS_MD), move |event, window, cx| {
                                on_open(event, window, cx)
                            }),
                        )
                        .into_any_element()
                    }
                    None => compact_button("View diff".into(), ButtonKind::Secondary, 14.0, 7.0)
                        .into_any_element(),
                })
                .children(stop.map(|(label, on_stop)| {
                    let base = div()
                        .flex_shrink_0()
                        .px(px(14.0))
                        .py(px(7.0))
                        .rounded(px(RADIUS_MD))
                        .font_family(FONT_UI)
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(15.0))
                        .border_1()
                        .border_color(rgb(BORDER_STRONG))
                        .text_color(rgb(TEXT))
                        .child(label)
                        .id("desk-stop");
                    tipped(
                        "tip-desk-stop",
                        "End the live run; a second press confirms (⌘⏎)",
                        press(base, Feel::Fitted(RADIUS_MD), move |event, window, cx| {
                            on_stop(event, window, cx)
                        }),
                    )
                }))
                .children(archive.map(|(label, on_archive)| {
                    let base = div()
                        .flex_shrink_0()
                        .px(px(14.0))
                        .py(px(7.0))
                        .rounded(px(RADIUS_MD))
                        .font_family(FONT_UI)
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(15.0))
                        .border_1()
                        .border_color(rgb(BORDER_STRONG))
                        .text_color(rgb(TEXT))
                        .child(label)
                        .id("desk-archive")
                        .debug_selector(|| "desk-archive".into());
                    tipped(
                        "tip-desk-archive",
                        "Put the item away, or bring it back (A)",
                        press(base, Feel::Fitted(RADIUS_MD), move |event, window, cx| {
                            on_archive(event, window, cx)
                        }),
                    )
                })),
        )
}

/// The Inspector's block card. Without a recorded block it says so; it never
/// shows invented output.
fn latest_block(block: Option<&LatestBlock>) -> impl IntoElement {
    let card = div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .mt(px(8.0))
        .py(px(14.0))
        .px(px(16.0))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .font_family(FONT_MONO)
        .text_size(px(CAPTION_SIZE))
        .line_height(px(18.0))
        .text_color(rgb(TEXT_SOFT));
    let Some(block) = block else {
        return card.child(div().text_color(rgb(TEXT_MUTED)).child("No block recorded"));
    };
    card.child(
        div()
            .text_color(rgb(GOLD400))
            .child(format!("● {}", block.command)),
    )
    .children(block.output.iter().map(|line| div().child(line.clone())))
    .when_some(block.result.clone(), |card, (word, rest)| {
        card.child(
            div()
                .flex()
                .flex_row()
                .child(div().text_color(rgb(SUCCESS)).child(word))
                .child(format!(" {rest}")),
        )
    })
}

/// Snapshot subject: the Fleet / Work items / Inspector layout with the
/// frame's eight work items and five agents.
pub struct ThreeZonePreview {
    /// Opens the building row's run drill-down, which the Kite frame does
    /// not draw. Closed, the preview is the frame's own content.
    pub drilldown: bool,
    /// The "Inspector - detail" frame: another row is selected, and the title
    /// bar has no status.
    pub detail: bool,
}

impl Render for ThreeZonePreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let row = |issue: u64, state: ItemState, title: &str, elapsed: Option<&str>| DeskRow {
            item: ItemRef {
                owner: "masoudghanbarii".into(),
                repo: "spiral".into(),
                issue,
            },
            title: title.into(),
            state: Some(state),
            elapsed: elapsed.map(Into::into),
            children: Vec::new(),
            expanded: false,
            indeterminate: false,
            usage_limit: false,
            wait: None,
        };
        use ItemState::*;
        let mut rows = vec![
            row(122, Queued, "Fix release gate token validator", None),
            row(
                131,
                Building,
                "GPUI shell spike: window + tabs",
                Some("03:12"),
            ),
            row(
                140,
                Verifying,
                "Design token codegen from tokens.json",
                Some("01:47"),
            ),
            row(141, ReviewPending, "Component kit + gallery view", None),
            row(118, Merged, "egui inspector parity checklist", None),
            row(115, Parked, "SSH remote device-host transport", None),
            row(132, Failed, "CI gate failure on pricing work", None),
            row(109, Released, "Release v2026.12.21", None),
        ];
        // One expanded row with its derived children (issue #1545 drill-down).
        rows[1].expanded = self.drilldown;
        let children = vec![
            RunChild {
                id: "0a1b2c3d4e5f6071".into(),
                run: 3,
                phase: "build".into(),
                kind: "run_started".into(),
                attempt: 1,
                started_at: "2026-12-24T10:00:00Z".into(),
                ended_at: Some("2026-12-24T10:00:41Z".into()),
            },
            RunChild {
                id: "0a1b2c3d4e5f6072".into(),
                run: 3,
                phase: "build".into(),
                kind: "model_retry".into(),
                attempt: 2,
                started_at: "2026-12-24T10:00:42Z".into(),
                ended_at: None,
            },
        ];
        // The frames' rows have no runs to unfold.
        if self.drilldown {
            rows[1].children = children;
        }
        let agent = Some("claude-opus".to_string());
        let detail = InspectorView {
            item: rows[1].item.clone(),
            title: rows[1].title.clone(),
            state: rows[1].state,
            usage_limit: false,
            elapsed: rows[1].elapsed.clone(),
            reached: vec!["21:02".into(), "21:03".into()],
            agent: agent.clone(),
            details: vec![
                ("Issue", Some("spiral#131".into())),
                ("Agent", agent),
                ("Branch", Some("feat/gpui-shell".into())),
                ("Worktree", Some(".wt-gpui-shell".into())),
                ("Diff", Some("+996 -104 · 29 files".into())),
                ("Stream", Some("healthy · 2s ago".into())),
                ("Tokens", Some("gold = moving".into())),
            ],
        };
        let verifying = rows[2].item.clone();
        let block = LatestBlock {
            command: "cargo build -p spiral-gpui".into(),
            output: vec![" Compiling gpui v0.3.0".into()],
            result: Some(("Finished".into(), "dev profile in 41.2s".into())),
        };
        let status = (!self.detail).then_some(TitleBarStatus::Stream { healthy: true });
        framed_screen(
            status,
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .child(work_items_panel(
                    WorkItems {
                        hints: Default::default(),
                        scroll: &items_list(rows.len()),
                        rows: Rc::new(rows),
                        selected: Some(if self.detail {
                            &verifying
                        } else {
                            &detail.item
                        }),
                        agent: None,
                        archived: None,
                        stage: "All stages",
                        sort: "stage",
                        blank: Blank::default(),
                        assigning: false,
                    },
                    "+ Assign",
                    Some(Rc::new(|_, _, _| {})),
                    &inert(),
                ))
                .child(
                    inspector(
                        &detail,
                        Some(&block),
                        None,
                        None,
                        None,
                        InspectorActions::default(),
                        &inert(),
                    )
                    .w(px(Panel::Inspector.width(FRAME_WIDTH))),
                ),
        )
    }
}

/// Snapshot subject: the conversation screen with the Terminal blocks
/// frame's cards.
pub struct ConversationPreview;

impl Render for ConversationPreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let card = |title: &str, meta: &str, tone, lines: &[(Tone, &str)]| Card {
            title: title.into(),
            meta: meta.into(),
            tone,
            lines: lines
                .iter()
                .map(|(tone, line)| (*tone, line.to_string()))
                .collect(),
            markdown: false,
        };
        let view = PaneView {
            found: Vec::new(),
            shown: None,
            pane: Pane::Conversation,
            title: "Fix CI gate failure".into(),
            subtitle: "building · 03:12".into(),
            cards: vec![
                card(
                    "cargo test -p spiral-core",
                    "2.4s · exit 0",
                    Tone::Good,
                    &[
                        (Tone::Plain, "running 148 tests"),
                        (Tone::Good, "test result: ok. 148 passed; 0 failed"),
                    ],
                ),
                card("git push origin master", "0.8s · exit 0", Tone::Good, &[]),
                card(
                    "make",
                    "0.2s · exit 2",
                    Tone::Bad,
                    &[(Tone::Plain, "No rule")],
                ),
                card(
                    "agent",
                    "building · 03:12",
                    Tone::Live,
                    &[
                        (Tone::Plain, "Reading release gate annotations…"),
                        (Tone::Plain, "Editing scripts/ci.sh"),
                    ],
                ),
            ],
            key: "preview".into(),
            dropped: 0,
            blank: Blank::default(),
            follow: None,
            picked: None,
        };
        let mut scroll = PaneScroll::default();
        scroll.sync(&view);
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .child(title_bar(
                Chrome::Drawn,
                None,
                &SearchText::default(),
                &inert(),
            ))
            .child(div().flex().flex_1().min_h(px(0.0)).child(pane_panel(
                Rc::new(view),
                &scroll,
                None,
                None,
                None,
                None,
            )))
    }
}

/// What a palette row does in the shell.
#[derive(Clone, PartialEq, Eq)]
pub enum PaletteAction {
    /// A menu line that has no key of its own.
    Menu(crate::menus::Command),
    /// Go to one of the window's own tabs.
    Tab {
        project: String,
        id: u64,
        terminal: bool,
    },
    /// Go to a work item's session.
    Goto(ItemRef),
    /// Put a command run before back on the line.
    Recall(String),
    /// Give the current tab the name typed.
    Rename,
    /// Put the caret on this line of the factory file, from 1.
    Line(usize),
    /// A work item the query names, with the status it reads as.
    OpenItem {
        item: ItemRef,
        state: Option<ItemState>,
        usage_limit: bool,
    },
    Fleet,
    Work,
    Inspector,
    /// Open the New agent conversation screen.
    NewConversation,
    /// Type into the work items search.
    Search,
    /// Open the Terminal screen.
    Terminal,
    /// Open the Fleet screen.
    Overview,
    Settings,
    Close,
    /// Put `agent-ready` on the Inspector's issue (issue #3783).
    Assign,
    /// Move the Inspector's queued issue to the front of the queue.
    RunNext,
    /// End the Inspector issue's live run (second click within the window).
    StopRun,
    /// The screen before this one.
    Back,
    /// Undo going back.
    Forward,
    /// Pick a folder to add as a project.
    AddProject,
    /// Take the project the window is in off the list.
    RemoveProject,
    /// A session screen's chip, by the keyboard.
    Session(crate::session::Act),
    /// What a click would ask for.
    Shell(ShellAction),
}

/// The palette's commands for the current shell state. The Inspector row is
/// omitted when no item is selected, so every listed row can run.
pub fn palette_entries(
    has_inspector: bool,
    queued: bool,
    live: bool,
) -> Vec<(&'static str, &'static str, PaletteAction)> {
    let mut entries = vec![
        ("Focus Projects", "⌘1", PaletteAction::Fleet),
        ("Focus Work items", "⌘2", PaletteAction::Work),
    ];
    if has_inspector {
        entries.push(("Focus Inspector", "⌘3", PaletteAction::Inspector));
        if !queued && !live {
            entries.push(("Assign to the issue agent", "⌘⏎", PaletteAction::Assign));
        }
        if queued {
            entries.push(("Run this issue next", "⌘⏎", PaletteAction::RunNext));
        }
        if live {
            entries.push(("Stop run", "⌘⏎", PaletteAction::StopRun));
        }
    }
    entries.push((
        "New agent conversation",
        "⌘N",
        PaletteAction::NewConversation,
    ));
    entries.push(("Terminal", "", PaletteAction::Terminal));
    entries.push(("Fleet overview", "", PaletteAction::Overview));
    entries.push(("Settings", "⌘,", PaletteAction::Settings));
    entries.push(("Search work items", "⌘F", PaletteAction::Search));
    entries.push(("Go back", "⌥⌘[", PaletteAction::Back));
    entries.push(("Go forward", "⌥⌘]", PaletteAction::Forward));
    entries.push(("Add project folder", "", PaletteAction::AddProject));
    entries.push(("Remove current project", "", PaletteAction::RemoveProject));
    entries.push(("Close palette", "esc", PaletteAction::Close));
    entries
}

/// The palette's commands for `query`. Filtering is case-insensitive;
/// `selected` is an index into the filtered list, clamped by the painter.
pub fn matching_commands<'a>(
    query: &str,
    entries: &'a [(SharedString, SharedString, PaletteAction)],
) -> Vec<&'a (SharedString, SharedString, PaletteAction)> {
    let needle = query.to_lowercase();
    entries
        .iter()
        .filter(|(label, _, action)| {
            // A work item row was matched when it was listed
            // ([`core_desk::search`]), on more than its label.
            matches!(action, PaletteAction::OpenItem { .. })
                || label.to_lowercase().contains(&needle)
        })
        .collect()
}

/// The palette's rows for the work items `query` names; none until it
/// says something.
pub fn palette_items(
    state: &AppState,
    query: &str,
) -> Vec<(SharedString, SharedString, PaletteAction)> {
    if query.trim().is_empty() {
        return Vec::new();
    }
    core_desk::search(state, query)
        .into_iter()
        .take(PALETTE_ITEMS)
        .map(|row| {
            let label = format!("{} · {}#{}", row.title, row.item.repo, row.item.issue);
            let (glyph, status, _) = state_parts(row.state, row.usage_limit);
            let action = PaletteAction::OpenItem {
                item: row.item,
                state: row.state,
                usage_limit: row.usage_limit,
            };
            (label.into(), format!("{glyph} {status}").into(), action)
        })
        .collect()
}

/// The palette lists this many work items at most.
const PALETTE_ITEMS: usize = 8;

/// Where a palette pick goes - a row's click as much as ⏎ (issue #3950).
pub type OnPick = Rc<dyn Fn(PaletteAction, &mut Window, &mut App)>;

pub fn command_palette(
    query: &SearchText,
    on: &OnAction,
    (selected, scroll): (usize, &gpui::ScrollHandle),
    entries: &[(SharedString, SharedString, PaletteAction)],
    placeholder: &'static str,
    none: &'static str,
    pick: &OnPick,
) -> impl IntoElement {
    let filtered = matching_commands(&query.text, entries);
    let selected = selected.min(filtered.len().saturating_sub(1));
    // Longer than the window, it scrolls; the panel takes no more than fits.
    let mut list = div()
        .id("palette-list")
        .flex()
        .flex_col()
        .min_h(px(0.0))
        .py(px(4.0))
        .overflow_y_scroll()
        .track_scroll(scroll);
    if filtered.is_empty() {
        list = list.child(
            div()
                .py(px(10.0))
                .px(px(14.0))
                .text_size(px(CODE_SIZE))
                .text_color(rgb(TEXT_MUTED))
                .debug_selector(move || format!("palette-none: {none}"))
                .child(none),
        );
    } else {
        for (index, (label, shortcut, action)) in filtered.iter().enumerate() {
            let on_pick = pick.clone();
            let action = action.clone();
            let color = match &action {
                PaletteAction::OpenItem {
                    state, usage_limit, ..
                } => state_parts(*state, *usage_limit).2,
                _ => TEXT_MUTED,
            };
            let row = div()
                .id(("palette-row", index))
                .flex()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(36.0))
                .px(px(14.0))
                .text_size(px(CODE_SIZE))
                .text_color(rgb(TEXT))
                .gap(px(SPACE_S4))
                .child(div().min_w(px(0.0)).truncate().child(label.clone()))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(FONT_MONO)
                        .text_size(px(CAPTION_SIZE))
                        .text_color(rgb(color))
                        .child(shortcut.clone()),
                );
            let row = if index == selected {
                row.bg(rgb(GOLD400).opacity(ALPHA_GOLD_WASH))
                    .border_l(px(2.0))
                    .border_color(rgb(GOLD400))
            } else {
                row
            };
            // A click runs the row under it, as ⏎ does (issue #3950).
            // The whole of a row the palette cuts short, and what ⏎ does.
            let tip: SharedString = match (&action, shortcut.is_empty()) {
                (PaletteAction::OpenItem { .. }, _) => format!("Open {label} ({shortcut})").into(),
                (_, true) => label.clone(),
                (_, false) => format!("{label} ({shortcut})").into(),
            };
            let row = row
                .debug_selector(move || format!("palette-row-{index}"))
                .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into());
            list = list.child(press(row, Feel::Fitted(0.0), move |_, window, cx| {
                on_pick(action.clone(), window, cx)
            }));
        }
    }
    div()
        .absolute()
        .inset_0()
        .flex()
        .flex_col()
        .items_center()
        .bg(rgb(GROUND).opacity(0.55))
        .block_mouse_except_scroll()
        // A click outside the palette closes it (issue #3950); the
        // panel's press is its own, so it never reaches the backdrop.
        .on_mouse_down(gpui::MouseButton::Left, {
            let close = pick.clone();
            move |_, window, cx| close(PaletteAction::Close, window, cx)
        })
        .child(
            div()
                .mt(px(96.0))
                .mb(px(24.0))
                .flex()
                .flex_col()
                .min_h(px(0.0))
                .w(px(560.0))
                .max_w_full()
                .rounded(px(crate::theme::RADIUS_LG))
                .border_1()
                .border_color(rgb(BORDER_STRONG))
                .bg(rgb(SURFACE2))
                .overflow_hidden()
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child({
                    let (query, measure) = query.measured(placeholder, true);
                    acts_clicked(
                        "palette-line",
                        on,
                        measure,
                        clicked_on(Field::Palette),
                        div()
                            .flex()
                            .flex_row()
                            .flex_shrink_0()
                            .items_center()
                            .h(px(44.0))
                            .px(px(14.0))
                            .border_b_1()
                            .border_color(rgb(BORDER))
                            .text_size(px(BODY_SIZE))
                            .text_color(rgb(TEXT))
                            .cursor_text()
                            .child(query),
                    )
                })
                .child(list),
        )
}

/// Snapshot subject: the palette overlay open over an empty shell.
pub struct PalettePreview;

impl Render for PalettePreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let entries: Vec<(SharedString, SharedString, PaletteAction)> =
            palette_entries(true, false, false)
                .into_iter()
                .map(|(label, shortcut, action)| (label.into(), shortcut.into(), action))
                .collect();
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .child(title_bar(
                Chrome::Drawn,
                None,
                &SearchText::default(),
                &inert(),
            ))
            .child(command_palette(
                &SearchText::default(),
                &inert(),
                (0, &gpui::ScrollHandle::new()),
                &entries,
                "Type a command…",
                "No commands",
                &inert_pick(),
            ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ligatures_are_turned_off_only_when_chosen() {
        assert_eq!(super::font_features(true), None);
        assert_eq!(
            super::font_features(false),
            Some(gpui::FontFeatures::disable_ligatures())
        );
    }

    use super::parse_numstat;
    use super::{age_words, block_of};

    #[test]
    fn a_dark_caret_is_clear() {
        let text = gpui::TextStyle::default();
        assert!(text.color.a > 0.0);
        assert_eq!(text.highlight(super::DARK).color.a, 0.0);
    }

    #[test]
    fn only_a_live_card_shows_the_loader() {
        use spiral_core::run_log::{Card, Tone};
        for tone in [Tone::Live, Tone::Bad, Tone::Good, Tone::Muted, Tone::Plain] {
            let card = Card {
                tone,
                title: String::new(),
                meta: String::new(),
                lines: Vec::new(),
                markdown: false,
            };
            assert_eq!(block_of(&card).busy, tone == Tone::Live, "{tone:?}");
        }
    }

    #[test]
    fn numstat_sums_text_and_ignores_binary_rows() {
        let text = "12\t3\tsrc/main.rs\n-\t-\tassets/logo.png\n4\t0\tREADME.md\n";
        assert_eq!(parse_numstat(text), (16, 3));
    }

    #[test]
    fn an_age_reads_in_two_units_not_bare_seconds() {
        // Issue #3951: "9519s ago" says nothing; "2h 38m ago" reads.
        assert_eq!(age_words(2), "2s");
        assert_eq!(age_words(59), "59s");
        assert_eq!(age_words(60), "1m");
        assert_eq!(age_words(61), "1m 1s");
        assert_eq!(age_words(183), "3m 3s");
        assert_eq!(age_words(3_600), "1h");
        assert_eq!(age_words(9_519), "2h 38m");
        assert_eq!(age_words(1_122_988), "12d 23h");
    }

    #[test]
    fn numstat_empty_is_zero() {
        assert_eq!(parse_numstat(""), (0, 0));
    }

    #[test]
    fn palette_filters_case_insensitively() {
        let entries = [(
            "Focus Projects".to_string().into(),
            "⌘1".to_string().into(),
            super::PaletteAction::Fleet,
        )];
        assert_eq!(super::matching_commands("", &entries).len(), 1);
        assert_eq!(super::matching_commands("PROJ", &entries).len(), 1);
        assert_eq!(super::matching_commands("zzz", &entries).len(), 0);
    }

    #[test]
    fn the_agents_reply_arrives_with_its_markdown_read() {
        use super::{Tone, TEXT_SOFT};
        let said = |text: &str| super::Card {
            title: "agent".into(),
            meta: String::new(),
            tone: Tone::Plain,
            lines: vec![(Tone::Plain, text.to_string())],
            markdown: true,
        };
        let block = super::block_of(&said("Done. **Bold** and `code`."));
        let crate::kit::BlockLine::Prose(runs) = &block.lines[0] else {
            panic!("the reply carries its emphasis");
        };
        let how: Vec<_> = runs.iter().map(|(_, emphasis)| *emphasis).collect();
        assert_eq!(
            how,
            [
                spiral_core::run_log::Emphasis::Plain,
                spiral_core::run_log::Emphasis::Bold,
                spiral_core::run_log::Emphasis::Plain,
                spiral_core::run_log::Emphasis::Code,
                spiral_core::run_log::Emphasis::Plain,
            ]
        );
        // The tool's lines stay the flat runs of color they always were.
        let ran = super::Card {
            markdown: false,
            ..said("No rule")
        };
        assert_eq!(
            super::block_of(&ran).lines,
            [super::BlockLine::Plain(vec![(
                "No rule".to_string().into(),
                TEXT_SOFT
            )])]
        );
    }

    #[test]
    fn a_read_change_fills_the_inspectors_dashes() -> Result<(), Box<dyn std::error::Error>> {
        use spiral_core::branch_status::BranchStatus;
        use spiral_core::desk::InspectorView;
        use spiral_core::run_diff::Change;
        let view = InspectorView {
            item: spiral_core::span::ItemRef::parse("o/r#11")?,
            title: "Fix".into(),
            state: None,
            usage_limit: false,
            elapsed: None,
            reached: Vec::new(),
            agent: None,
            details: vec![("Branch", None), ("Pull request", Some("#7".into()))],
        };
        let dashes = super::inspector_details(&view, None, None);
        assert_eq!(dashes[0], ("Branch", "-".to_string()));
        let change = Change {
            branch: Some("fix/gate".into()),
            ..Default::default()
        };
        let filled = super::inspector_details(&view, Some(&change), None);
        // A worktree's branch comes from the live read alone.
        assert_eq!(filled[0], ("Branch", "-".to_string()));
        assert_eq!(super::ownership(None), None);
        let held = Ok(BranchStatus::RebaseInProgress(Some("fix".into())));
        assert_eq!(super::ownership(Some(&held)), Some("reserved"));
        let bad = Err("bad config".to_string());
        assert_eq!(super::ownership(Some(&bad)), Some("unknown"));
        let detached = Ok(BranchStatus::Detached);
        let live = super::inspector_details(&view, Some(&change), Some(&detached));
        assert_eq!(live[0], ("Branch", "unknown (detached HEAD)".to_string()));
        let failed = Err("bad config".to_string());
        let live = super::inspector_details(&view, None, Some(&failed));
        assert_eq!(live[0], ("Branch", "unknown (Git failed)".to_string()));
        let pulled = Change {
            pull: Some(Default::default()),
            ..change
        };
        let filled = super::inspector_details(&view, Some(&pulled), None);
        assert_eq!(filled[0], ("Branch", "fix/gate (pull request)".to_string()));
        // The read change names no pull request here, so the trace's one stays.
        assert_eq!(live[1], ("Pull request", "#7".to_string()));
        Ok(())
    }

    /// The Fleet frames give parked and failed the same glyph; the color and
    /// the label tell them apart.
    #[test]
    fn parked_and_failed_paint_as_the_frame_draws_them() {
        use spiral_core::state::ItemState;
        assert_eq!(
            super::state_parts(Some(ItemState::Parked), false),
            ("⚡", "parked".to_string(), crate::theme::WARNING)
        );
        assert_eq!(
            super::state_parts(Some(ItemState::Failed), false),
            ("⚡", "failed".to_string(), crate::theme::ERROR)
        );
    }

    /// Pitfall 3 (issue #1545): the expander is a direct row
    /// affordance, never an overflow menu. The drill-down must resolve
    /// straight off the row - its children are derived from the span
    /// stream and painted under the row's own chevron - so an active
    /// run resolves to its named children with no menu hop and no
    /// indirection. The kit's `work_item_row` paints the chevron on the
    /// row itself (`kit.rs`); this test mirrors the ingest mapping and
    /// pins the row's own data: the children ride the row directly and
    /// the panel's `expandable` flag derives from exactly them.
    #[test]
    fn the_expander_is_a_direct_row_aff_not_an_overflow_menu() {
        use spiral_core::span::{span_id, ItemRef, Span, Stage};
        use spiral_core::state::{derive_children, fold};
        let Ok(item) = ItemRef::parse("masoudghanbarii/spiral#1545") else {
            return;
        };
        let sp = |ts: &str, kind: &str, run: u64| {
            Span::new(
                span_id("daemon", &format!("{ts}:{kind}:{run}")),
                ts.into(),
                Some(item.clone()),
                Some(run),
                Stage::Build,
                kind,
                "daemon",
                "3fa9c1e2b7d0",
                Default::default(),
            )
        };
        // A build phase with a model fallback step (pitfall 1) - the
        // run that must expand directly into named children.
        let spans = [
            sp("2026-12-10T21:00:00Z", "run_started", 11),
            sp("2026-12-10T21:01:00Z", "agent_exit", 11),
            sp("2026-12-10T21:02:00Z", "model_retry", 11),
        ];
        let view = fold(&spans);
        // The ingest mapping: children ride the row directly - no menu,
        // no hop - and the row starts collapsed.
        let children = derive_children(&spans);
        let mut row = super::DeskRow {
            item: item.clone(),
            title: "item 1545".into(),
            state: view.state,
            elapsed: None,
            children,
            expanded: false,
            indeterminate: view.indeterminate,
            usage_limit: false,
            wait: None,
        };
        assert_eq!(row.children.len(), 3, "{:?}", row.children);
        // Every child names the span that carries it - the traceable
        // anchor the direct affordance exposes.
        for (child, span) in row.children.iter().zip(&spans) {
            assert_eq!(child.id, span.id);
            assert_eq!(child.phase, "build");
        }
        assert_eq!(row.children[0].kind, "run_started");
        assert_eq!(row.children[1].kind, "agent_exit");
        assert_eq!(row.children[2].kind, "model_retry");
        // The child display line is derived from the child, not from a
        // menu: the kind's word, the attempt and the run it belongs to.
        let (line, meta) = super::child_line(&row.children[2]);
        assert!(line.contains("Model fallback"), "{line}");
        assert!(line.contains("attempt 3"), "{line}");
        assert!(meta.contains("run 11"), "{meta}");
        // The glyph color tracks the child's liveness: the open child
        // is the one live element (gold), a closed child settles to
        // soft text - never a decorative color.
        assert_eq!(
            super::child_glyph_color(&row.children[2]),
            crate::theme::GOLD400
        );
        assert_eq!(
            super::child_glyph_color(&row.children[0]),
            crate::theme::TEXT_SOFT
        );
        // The row starts collapsed: the chevron is painted, the
        // children are not until `expanded` flips.
        assert!(row.expandable());
        assert!(super::child_rows(&row).is_empty());
        row.expanded = true;
        assert_eq!(super::child_rows(&row).len(), 3);
        assert!(!view.indeterminate, "a resolved run is not indeterminate");
    }

    /// Issue #5279: a palette row for a work item carries the status the
    /// list row carries, and filtering keeps it however it was matched.
    #[test]
    fn the_palette_reads_an_item_as_the_list_does() -> Result<(), String> {
        use spiral_core::desk as core_desk;
        use spiral_core::state::ItemState;
        let mut state = spiral_core::app::AppState::default();
        state.items = vec![spiral_core::state::ItemView {
            item: spiral_core::span::ItemRef::parse("o/r#11").ok(),
            state: Some(ItemState::Failed),
            ..Default::default()
        }];
        assert!(super::palette_items(&state, "  ").is_empty());
        let row = core_desk::rows(&state).pop().ok_or("no list row")?;
        let (glyph, label, _) = super::state_parts(row.state, row.usage_limit);
        let entries = super::palette_items(&state, "failed");
        let shown = super::matching_commands("failed", &entries);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].1.as_ref(), format!("{glyph} {label}"));
        assert!(matches!(
            &shown[0].2,
            super::PaletteAction::OpenItem { item, state, usage_limit }
                if *item == row.item && *state == row.state && *usage_limit == row.usage_limit
        ));
        Ok(())
    }
}
