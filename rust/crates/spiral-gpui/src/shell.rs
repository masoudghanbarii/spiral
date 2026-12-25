//! Shell chrome shared by every screen: the title bar (with its diff or
//! stream-health slot), the vertical tabs panel, the Fleet sidebar, the work
//! items and Inspector zones, and the command palette.

use std::process::Command;
use std::rc::Rc;

use spiral_core::desk::{DeskAgent, DeskRow, InspectorView, Pane, PaneView};
use spiral_core::run_log::{Card, Tone};
use spiral_core::span::ItemRef;
use spiral_core::state::{ItemState, RunChild};

use gpui::prelude::*;
use gpui::{
    div, list, px, rgb, uniform_list, App, FollowMode, ListAlignment, ListState, SharedString,
    UniformListScrollHandle, Window,
};

use crate::kit::{
    block_card, compact_button, fleet_agent_row, mono_chip, session_tab, BlockCard, ButtonKind,
    FleetAgent, SessionTab,
};
use crate::theme::{
    ALPHA_GOLD_WASH, BADGE_FAMILY, BADGE_LINE, BADGE_SIZE, BADGE_WEIGHT, BODY_SIZE, BORDER,
    BORDER_STRONG, CAPTION_SIZE, CHROME_CLOSE, CHROME_MINIMIZE, CHROME_ZOOM, CODE_SIZE, ERROR,
    FONT_MONO, FONT_UI, GOLD400, GOLD600, GROUND, LABEL_SIZE, RADIUS_LG, RADIUS_MD,
    SIDEBAR_TITLE_SIZE, SPACE_S2, SPACE_S4, SUCCESS, SURFACE1, SURFACE2, SURFACE3, TEXT,
    TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

const MENUS: [&str; 9] = [
    "File", "Edit", "View", "Tab", "Blocks", "AI", "Drive", "Window", "Help",
];

/// What a click in the shell asks for. The painters only report it; the
/// window turns it into a core message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellAction {
    /// Type into a search field.
    Edit(Field),
    ToggleAgent(String),
    Select(ItemRef),
    CycleStage,
    CycleSort,
    /// Flip the run drill-down of the row for this item (issue #1545).
    ToggleExpanded(ItemRef),
    CloseInspector,
    Assign,
    Stop,
    TogglePane(Pane),
    ClosePane,
    OpenOnGitHub,
}

/// The shell's text fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// The title bar's search, over the work items.
    Items,
    /// The Fleet sidebar's search, over the agents.
    Agents,
}

/// Where the painters send their [`ShellAction`]s.
pub type OnAction = Rc<dyn Fn(ShellAction, &mut Window, &mut App)>;

/// The snapshot subjects' handler: a picture does nothing.
fn inert() -> OnAction {
    Rc::new(|_, _, _| {})
}

/// Make an element send one action when clicked.
fn acts(
    id: impl Into<gpui::ElementId>,
    on: &OnAction,
    action: ShellAction,
    content: impl IntoElement,
) -> impl IntoElement {
    let on = on.clone();
    div()
        .id(id)
        .flex_shrink_0()
        .cursor_pointer()
        .on_click(move |_, window, cx| on(action.clone(), window, cx))
        .child(content)
}

/// A search field's text and whether the keyboard types into it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchText {
    pub text: String,
    pub active: bool,
}

impl SearchText {
    /// The text with a caret while typing, or the placeholder.
    fn shown(&self, placeholder: &str) -> (String, u32) {
        match (self.active, self.text.is_empty()) {
            (true, _) => (format!("{}▏", self.text), TEXT),
            (false, true) => (placeholder.to_string(), TEXT_MUTED),
            (false, false) => (self.text.clone(), TEXT),
        }
    }
}

/// What the title bar's right-hand slot reports for the current screen.
#[derive(Clone)]
pub enum TitleBarStatus {
    /// Working-tree changes: additions in success, deletions in error.
    Diff { added: u32, removed: u32 },
    /// Background ingest health and the age of the newest ingested span.
    Stream {
        healthy: bool,
        last_ingest: Option<u64>,
    },
}

/// Window title bar: traffic lights, menus, centered global search, status.
pub fn title_bar(
    status: Option<TitleBarStatus>,
    search: &SearchText,
    on: &OnAction,
) -> impl IntoElement {
    let (search_text, search_color) = search.shown("Search sessions, agents, files…");
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S4))
        .h(px(44.0))
        .px(px(SPACE_S4))
        .flex_shrink_0()
        .border_b_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .font_family(FONT_UI)
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(SPACE_S2))
                .child(div().size(px(12.0)).rounded_full().bg(rgb(CHROME_CLOSE)))
                .child(div().size(px(12.0)).rounded_full().bg(rgb(CHROME_MINIMIZE)))
                .child(div().size(px(12.0)).rounded_full().bg(rgb(CHROME_ZOOM))),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(18.0))
                .text_size(px(CODE_SIZE))
                .text_color(rgb(TEXT_SOFT))
                .child(
                    div()
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_color(rgb(TEXT))
                        .child("Spiral"),
                )
                .children(MENUS.into_iter().map(|menu| div().child(menu))),
        )
        .child(
            div().ml_auto().mr_auto().child(acts(
                "search-items",
                on,
                ShellAction::Edit(Field::Items),
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(340.0))
                    .h(px(28.0))
                    .flex_shrink_0()
                    .rounded(px(RADIUS_MD))
                    .border_1()
                    .border_color(rgb(if search.active { GOLD400 } else { BORDER }))
                    .bg(rgb(SURFACE2))
                    .text_size(px(LABEL_SIZE))
                    .text_color(rgb(search_color))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(search_text),
            )),
        )
        .when_some(status, |bar, status| bar.child(status_slot(status)))
}

fn status_slot(status: TitleBarStatus) -> impl IntoElement {
    let slot = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S2))
        .flex_shrink_0()
        .whitespace_nowrap()
        .text_size(px(LABEL_SIZE));
    match status {
        TitleBarStatus::Diff { added, removed } => slot
            .text_color(rgb(TEXT_SOFT))
            .child(div().text_color(rgb(SUCCESS)).child(format!("+{added}")))
            .child(div().text_color(rgb(ERROR)).child(format!("-{removed}"))),
        TitleBarStatus::Stream {
            healthy,
            last_ingest,
        } => {
            let (label, color) = if healthy {
                ("● stream healthy", SUCCESS)
            } else {
                ("● stream offline", ERROR)
            };
            let slot = slot.text_color(rgb(color)).child(label);
            match last_ingest {
                Some(seconds) => slot.child(
                    div()
                        .text_color(rgb(TEXT_SOFT))
                        .child(format!("· ingest {seconds}s ago")),
                ),
                None => slot,
            }
        }
    }
}

/// The current repository's working-tree diff, read once at startup with
/// `git diff --numstat HEAD`. Returns `None` outside a repository or when
/// git cannot report; the bar then leaves the slot empty rather than invent
/// a count.
pub fn working_tree_diff() -> Option<TitleBarStatus> {
    let output = Command::new("git")
        .args(["diff", "--numstat", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let (added, removed) = parse_numstat(&String::from_utf8_lossy(&output.stdout));
    Some(TitleBarStatus::Diff { added, removed })
}

/// The current branch, shown under the active session tab.
pub fn current_branch() -> Option<SharedString> {
    let output = Command::new("git")
        .args(["branch", "--show-current"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!branch.is_empty()).then(|| branch.into())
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

/// Vertical session tabs panel (SPR-2592): 240px, 12px padding, 8px gap.
/// `session` is the active conversation; `settings` is the Settings card
/// under its own quiet group label.
pub fn tabs_panel(session: &SessionTab, settings: &SessionTab) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S2))
        .w(px(240.0))
        .h_full()
        .p(px(12.0))
        .flex_shrink_0()
        .border_r_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(
            div()
                .py(px(4.0))
                .px(px(2.0))
                .text_size(px(LABEL_SIZE))
                .text_color(rgb(TEXT_MUTED))
                .child("Search tabs… ＋"),
        )
        .child(session_tab(session))
        .child(
            div()
                .mt(px(8.0))
                .text_size(px(CAPTION_SIZE))
                .line_height(px(14.0))
                .text_color(rgb(TEXT_MUTED))
                .child("Settings"),
        )
        .child(session_tab(settings))
}

/// Fleet sidebar (SPR-2592): 260px, agent rows with glyph + label status,
/// and the two-line stream/stage footer from the Fleet frame.
pub fn fleet_sidebar(
    agents: &[FleetAgent],
    (building, verifying, queued): (u32, u32, u32),
    healthy: Option<bool>,
    ingest_age: Option<u64>,
    search: &SearchText,
    on: &OnAction,
) -> impl IntoElement {
    let (search_text, search_color) = search.shown("⌕ Search agents…");
    let mut list = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .w(px(260.0))
        .h_full()
        .py(px(14.0))
        .px(px(12.0))
        .flex_shrink_0()
        .border_r_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .items_center()
                .pt(px(2.0))
                .pb(px(8.0))
                .px(px(4.0))
                .child(
                    div()
                        .font_family(crate::theme::FONT_DISPLAY)
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(SIDEBAR_TITLE_SIZE))
                        .line_height(px(19.0))
                        .text_color(rgb(TEXT))
                        .child("Fleet"),
                )
                .child(
                    div()
                        .py(px(2.0))
                        .px(px(6.0))
                        .rounded(px(4.0))
                        .bg(rgb(SURFACE3))
                        .font_family(BADGE_FAMILY)
                        .text_size(px(BADGE_SIZE))
                        .line_height(px(BADGE_LINE))
                        .font_weight(gpui::FontWeight(BADGE_WEIGHT as f32))
                        .text_color(rgb(TEXT_SOFT))
                        .child(format!("{} agents", agents.len())),
                ),
        )
        .child(acts(
            "search-agents",
            on,
            ShellAction::Edit(Field::Agents),
            div()
                .mt(px(8.0))
                .py(px(9.0))
                .px(px(12.0))
                .rounded(px(RADIUS_MD))
                .border_1()
                .border_color(rgb(if search.active {
                    GOLD400
                } else {
                    BORDER_STRONG
                }))
                .bg(rgb(SURFACE2))
                .font_family(FONT_MONO)
                .text_size(px(LABEL_SIZE))
                .line_height(px(16.0))
                .text_color(rgb(search_color))
                .mb(px(8.0))
                .child(search_text),
        ));
    for (index, agent) in agents.iter().enumerate() {
        list = list.child(acts(
            ("agent", index),
            on,
            ShellAction::ToggleAgent(agent.name.to_string()),
            fleet_agent_row(agent),
        ));
    }
    if healthy.is_some() || !agents.is_empty() {
        list = list.child(
            div()
                .flex()
                .flex_col()
                .mt_auto()
                .pt(px(10.0))
                .border_t_1()
                .border_color(rgb(BORDER))
                .text_size(px(CAPTION_SIZE))
                .text_color(rgb(TEXT_SOFT))
                .line_height(px(19.0))
                .child({
                    let (label, color) = match healthy {
                        Some(true) => ("● stream healthy", SUCCESS),
                        Some(false) => ("● stream offline", ERROR),
                        None => ("○ stream unknown", TEXT_MUTED),
                    };
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(4.0))
                        .child(div().text_color(rgb(color)).child(label))
                        .when_some(ingest_age, |line, age| {
                            line.child(format!("· ingest {age}s ago"))
                        })
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .child(div().text_color(rgb(crate::theme::GOLD400)).child("●"))
                        .child(format!(" {building} building · "))
                        .child(div().text_color(rgb(crate::theme::INFO)).child("●"))
                        .child(format!(" {verifying} verifying · ○ {queued} queued")),
                ),
        );
    }
    list
}

/// Snapshot subjects for the two panels (evidence against their frames).
pub struct TabsPanelPreview;

impl Render for TabsPanelPreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let session = SessionTab {
            title: "● New agent conversation".into(),
            shortcut: "⌘1".into(),
            detail: Some("⎇ master".into()),
        };
        let settings = SessionTab {
            title: "⚙ Settings".into(),
            shortcut: "⌘2".into(),
            detail: None,
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .child(title_bar(
                Some(TitleBarStatus::Diff {
                    added: 996,
                    removed: 104,
                }),
                &SearchText::default(),
                &inert(),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(tabs_panel(&session, &settings)),
            )
    }
}

pub struct FleetSidebarPreview;

impl Render for FleetSidebarPreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let agents = vec![
            FleetAgent {
                name: "claude-opus".into(),
                shortcut: "⌘1".into(),
                glyph: "●".into(),
                glyph_color: crate::theme::GOLD400,
                detail: "building · spiral#131".into(),
                active: true,
            },
            FleetAgent {
                name: "codex".into(),
                shortcut: "⌘2".into(),
                glyph: "●".into(),
                glyph_color: crate::theme::INFO,
                detail: "verifying · spiral#140".into(),
                active: false,
            },
            FleetAgent {
                name: "opencode-glm".into(),
                shortcut: "⌘3".into(),
                glyph: "○".into(),
                glyph_color: TEXT_MUTED,
                detail: "queued · spiral#122".into(),
                active: false,
            },
            FleetAgent {
                name: "deepseek-flash".into(),
                shortcut: "⌘4".into(),
                glyph: "✓".into(),
                glyph_color: SUCCESS,
                detail: "merged · spiral#118".into(),
                active: false,
            },
            FleetAgent {
                name: "claude-sonnet".into(),
                shortcut: "⌘5".into(),
                // Parked sleeps (issue #1579): the moon glyph, never ⚡.
                glyph: "🌙".into(),
                glyph_color: crate::theme::WARNING,
                detail: "parked · spiral#115".into(),
                active: false,
            },
        ];
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .child(title_bar(
                Some(TitleBarStatus::Stream {
                    healthy: true,
                    last_ingest: Some(2),
                }),
                &SearchText::default(),
                &inert(),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(fleet_sidebar(
                        &agents,
                        (1, 1, 1),
                        Some(true),
                        Some(2),
                        &SearchText::default(),
                        &inert(),
                    )),
            )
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
                self.status.clone(),
                &SearchText::default(),
                &inert(),
            ))
    }
}

/// The state's paint triple, plus whether the row sleeps (issue #1579):
/// glyph, label and dim all come from the same fold, so a state flip
/// turns all three in one render pass. The dim flag is `true` only for
/// the parked state — the moon paints a parked item asleep.
fn state_parts(state: Option<ItemState>) -> (&'static str, String, u32, bool) {
    let Some(state) = state else {
        return ("○", "—".to_string(), TEXT_MUTED, false);
    };
    let color = match state {
        ItemState::Planning | ItemState::Building => crate::theme::GOLD400,
        ItemState::Verifying => crate::theme::INFO,
        ItemState::Seen
        | ItemState::Queued
        | ItemState::ReviewPending
        | ItemState::Partial
        | ItemState::AwaitingInput => TEXT_MUTED,
        ItemState::Merged
        | ItemState::Released
        | ItemState::Live
        | ItemState::Closed
        | ItemState::Answered
        | ItemState::Archived => SUCCESS,
        ItemState::Failed | ItemState::RolledBack => ERROR,
        ItemState::Parked | ItemState::Interrupted => crate::theme::WARNING,
    };
    // A parked item sleeps (issue #1579): moon glyph + dimmed row. The
    // dim is applied exactly once, on the row itself — never compounded
    // down the children.
    let dim = matches!(state, ItemState::Parked);
    (
        spiral_core::app::glyph(state),
        state.as_name().replace('_', " "),
        color,
        dim,
    )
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

/// A core card as the kit paints it.
fn block_of(card: &Card) -> BlockCard {
    let (glyph, title_color, meta_color, border) = match card.tone {
        Tone::Live => ("●", GOLD400, WARNING, GOLD600),
        Tone::Bad => ("⚡", ERROR, ERROR, BORDER),
        Tone::Good => ("✓", TEXT, TEXT_MUTED, BORDER),
        Tone::Muted => ("○", TEXT_MUTED, TEXT_MUTED, BORDER),
        Tone::Plain => ("●", TEXT, TEXT_MUTED, BORDER),
    };
    BlockCard {
        glyph: glyph.into(),
        title: card.title.clone().into(),
        title_color,
        meta: card.meta.clone().into(),
        meta_color,
        border,
        lines: card
            .lines
            .iter()
            .map(|(tone, line)| (line.clone().into(), line_color(*tone)))
            .collect(),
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
    list: ListState,
}

impl Default for PaneScroll {
    fn default() -> Self {
        Self {
            key: String::new(),
            dropped: 0,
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
            self.list.reset(count);
            self.list.set_follow_mode(match view.pane {
                Pane::Conversation => FollowMode::Tail,
                Pane::Diff => FollowMode::Normal,
            });
        } else {
            self.list.splice(0..gone, 0);
            let kept = known - gone;
            // The last card may have gained lines.
            self.list.remeasure_items(kept.saturating_sub(1)..kept);
            self.list.splice(kept..kept, count - kept);
        }
        self.key.clone_from(&view.key);
        self.dropped = view.dropped;
    }

    pub fn scroll_by(&self, distance: f32) {
        self.list.scroll_by(px(distance));
    }
}

/// The conversation or the diff in the Work items list's place: a header that leads
/// back, then the Terminal blocks frame's cards.
pub fn pane_panel(view: Rc<PaneView>, scroll: &PaneScroll, on: &OnAction) -> impl IntoElement {
    let body = if view.cards.is_empty() {
        div()
            .flex_1()
            .py(px(24.0))
            .px(px(32.0))
            .text_size(px(LABEL_SIZE))
            .text_color(rgb(TEXT_MUTED))
            .child(view.empty)
            .into_any_element()
    } else {
        let cards = view.clone();
        list(scroll.list.clone(), move |index, _, _| {
            // The list can ask for a row that has just left.
            match cards.cards.get(index) {
                Some(card) => div()
                    .w_full()
                    .px(px(32.0))
                    .pt(px(if index == 0 { 24.0 } else { 0.0 }))
                    .pb(px(14.0))
                    .child(block_card(block_of(card)))
                    .into_any_element(),
                None => div().into_any_element(),
            }
        })
        .flex_1()
        .min_h(px(0.0))
        .into_any_element()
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
                .child(acts(
                    "close-pane",
                    on,
                    ShellAction::ClosePane,
                    compact_button("‹ Work items".into(), ButtonKind::Secondary, 12.0, 4.0),
                ))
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
                .child(acts(
                    "open-github",
                    on,
                    ShellAction::OpenOnGitHub,
                    compact_button("Open on GitHub ↗".into(), ButtonKind::Secondary, 12.0, 4.0),
                )),
        )
        .child(body)
}

/// The run drill-down's child line (issue #1545): kind, phase and attempt.
/// The indeterminate marker (issue #1545, pitfall 2) is not a child — a
/// run whose only trace is the parent's active state, with no child span
/// to resolve it to, reads indeterminate rather than falsely busy; it is
/// painted as a single named marker row by the panel.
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

/// The Work items zone's inputs: rows and words, already decided.
pub struct WorkItems<'a> {
    pub rows: Rc<Vec<DeskRow>>,
    pub selected: Option<&'a ItemRef>,
    pub stage: &'a str,
    pub sort: &'a str,
    /// The gold button's words for the selection.
    pub assign: &'static str,
    /// Said in place of the rows while there are none.
    pub empty: &'a str,
    /// The newest outcome, shown in the footer: whether it went well, and
    /// its words.
    pub notice: Option<(bool, String)>,
    pub scroll: UniformListScrollHandle,
}

/// Work-items zone: header plus the kit row for each item. Only the rows in
/// view are built, so the list can hold thousands.
pub fn work_items_panel(view: WorkItems, on: &OnAction) -> impl IntoElement {
    let count = view.rows.len();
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
                        .child(acts(
                            "stage",
                            on,
                            ShellAction::CycleStage,
                            mono_chip(format!("{} ⌄", view.stage).into()),
                        ))
                        .child(acts(
                            "sort",
                            on,
                            ShellAction::CycleSort,
                            mono_chip(format!("Sort: {} ⌄", view.sort).into()),
                        ))
                        .child(acts(
                            "assign",
                            on,
                            ShellAction::Assign,
                            compact_button(view.assign.into(), ButtonKind::Primary, 12.0, 5.0),
                        )),
                ),
        );
    // The rows scroll on their own, so a long list never hides the footer.
    let list = if count == 0 {
        div()
            .flex_1()
            .py(px(14.0))
            .px(px(18.0))
            .text_size(px(LABEL_SIZE))
            .text_color(rgb(TEXT_MUTED))
            .child(view.empty.to_string())
            .into_any_element()
    } else if view.rows.iter().any(|row| row.expanded && row.expandable()) {
        // A drill-down row is taller than its neighbours (issue #1545),
        // and a uniform list paints every item at the first item's
        // height. While any row is open the list scrolls as a plain
        // column so the child rows are never clipped; the closed list
        // keeps the branch's virtualized uniform rows.
        let mut column = div()
            .id("work-items-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll();
        for (index, row) in view.rows.iter().enumerate() {
            let on_row = on.clone();
            let item = row.item.clone();
            column = column.child(
                div()
                    .id(("work-item", index))
                    .w_full()
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        on_row(ShellAction::Select(item.clone()), window, cx)
                    })
                    .child(work_row(row, view.selected == Some(&row.item), on)),
            );
        }
        column.into_any_element()
    } else {
        let rows = view.rows.clone();
        let selected = view.selected.cloned();
        let on = on.clone();
        uniform_list("work-items-list", count, move |range, _, _| {
            range
                .map(|index| {
                    let row = &rows[index];
                    let click_on = on.clone();
                    let item = row.item.clone();
                    div()
                        .id(("work-item", index))
                        .w_full()
                        .cursor_pointer()
                        .on_click(move |_, window, cx| {
                            click_on(ShellAction::Select(item.clone()), window, cx)
                        })
                        .child(work_row(row, selected.as_ref() == Some(&row.item), &on))
                })
                .collect()
        })
        .track_scroll(&view.scroll)
        .flex_1()
        .min_h(px(0.0))
        .into_any_element()
    };
    let (footer, color) = match view.notice {
        Some((true, text)) => (format!("✓ {text}"), SUCCESS),
        Some((false, text)) => (format!("⚡ {text}"), ERROR),
        None => (
            format!(
                "{count} {} · queue → building → verifying → review → merged → released · ⌘P command palette",
                if count == 1 { "item" } else { "items" }
            ),
            TEXT_MUTED,
        ),
    };
    panel.child(list).child(
        div()
            .flex_shrink_0()
            .py(px(12.0))
            .px(px(18.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_size(px(CAPTION_SIZE))
            .text_color(rgb(color))
            .child(footer),
    )
}

fn work_row(row: &DeskRow, selected: bool, on: &OnAction) -> impl IntoElement {
    let (glyph, label, color, dim) = state_parts(row.state);
    let item = &row.item;
    // Issue #1545: the expander is a direct row affordance (pitfall 3) —
    // the chevron on the row itself, never an overflow menu. An
    // indeterminate run (pitfall 2) carries no child spans, so the row
    // resolves to one named marker row instead of a falsely-busy
    // aggregate.
    let expandable = row.expandable();
    let toggle_on = on.clone();
    let toggle_item = item.clone();
    let mut column = div()
        .flex()
        .flex_col()
        .w_full()
        .child(crate::kit::work_item_row(
            glyph.into(),
            color,
            row.title.clone().into(),
            format!(
                "{}#{} · {}/{}",
                item.repo, item.issue, item.owner, item.repo
            )
            .into(),
            label.clone().into(),
            row.elapsed.clone().map(Into::into),
            selected,
            dim,
            expandable,
            row.expanded,
            move |window: &mut Window, cx: &mut App| {
                toggle_on(ShellAction::ToggleExpanded(toggle_item.clone()), window, cx)
            },
        ));
    if row.expanded && expandable {
        if row.children.is_empty() && row.indeterminate {
            // The indeterminate marker (pitfall 2): a run with no child
            // spans still resolves to one named row, never to an empty
            // or falsely-busy expansion.
            column = column.child(crate::kit::work_item_child_row(
                "◌".into(),
                TEXT_MUTED,
                "Indeterminate · no child spans".into(),
                format!("run — · {label}").into(),
            ));
        }
        for child in &row.children {
            let (line, meta) = child_line(child);
            column = column.child(crate::kit::work_item_child_row(
                "⌄".into(),
                child_glyph_color(child),
                line,
                meta,
            ));
        }
    }
    column
}

/// Inspector zone (340px): the selected item's lifecycle and real details.
/// It is only composed while an item is selected.
pub fn inspector(view: &InspectorView, open: Option<Pane>, on: &OnAction) -> impl IntoElement {
    let (glyph, label, color, _dim) = state_parts(view.state);
    let item = &view.item;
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
                        view.elapsed.clone().filter(|_| index == rank),
                        |line, elapsed| {
                            line.child(
                                div()
                                    .font_family(FONT_MONO)
                                    .text_size(px(CAPTION_SIZE))
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(format!("{elapsed} elapsed")),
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
        .w(px(340.0))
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
                .child(acts(
                    "close-inspector",
                    on,
                    ShellAction::CloseInspector,
                    div()
                        .line_height(px(19.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child("✕"),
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
        .child(
            div()
                .flex()
                .flex_row()
                .mt(px(4.0))
                .font_family(FONT_MONO)
                .text_size(px(CAPTION_SIZE))
                .line_height(px(15.0))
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
        .children(view.details.iter().map(|(name, value)| {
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
                .child(div().text_color(rgb(TEXT_MUTED)).child(*name))
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .child(value.clone().unwrap_or_else(|| "—".into())),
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
        .child(latest_block(view.block.as_ref()))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .flex_shrink_0()
                .gap(px(SPACE_S2))
                .mt(px(16.0))
                .child(acts(
                    "conversation",
                    on,
                    ShellAction::TogglePane(Pane::Conversation),
                    compact_button(
                        if open == Some(Pane::Conversation) {
                            "Close conversation".into()
                        } else {
                            "Open conversation".into()
                        },
                        ButtonKind::Primary,
                        14.0,
                        8.0,
                    ),
                ))
                .child(acts(
                    "diff",
                    on,
                    ShellAction::TogglePane(Pane::Diff),
                    compact_button(
                        if open == Some(Pane::Diff) {
                            "Close diff".into()
                        } else {
                            "View diff".into()
                        },
                        ButtonKind::Secondary,
                        14.0,
                        7.0,
                    ),
                ))
                .when_some(view.stop, |row, words| {
                    row.child(acts(
                        "stop",
                        on,
                        ShellAction::Stop,
                        compact_button(words.into(), ButtonKind::Secondary, 14.0, 7.0),
                    ))
                }),
        )
}

/// The Inspector's block card. Without a recorded block it says so; it never
/// shows invented output.
fn latest_block(block: Option<&Card>) -> impl IntoElement {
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
    let color = match block.tone {
        Tone::Bad => ERROR,
        _ => GOLD400,
    };
    let glyph = if block.tone == Tone::Bad {
        "⚡"
    } else {
        "●"
    };
    card.overflow_hidden()
        .child(
            div()
                .truncate()
                .text_color(rgb(color))
                .child(format!("{glyph} {}", block.title)),
        )
        .children(block.lines.iter().map(|(tone, line)| {
            div()
                .truncate()
                .text_color(rgb(line_color(*tone)))
                .child(line.clone())
        }))
        .when(!block.meta.is_empty(), |card| {
            card.child(
                div()
                    .truncate()
                    .text_color(rgb(TEXT_MUTED))
                    .child(block.meta.clone()),
            )
        })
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
        };
        let view = PaneView {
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
            empty: "",
        };
        let mut scroll = PaneScroll::default();
        scroll.sync(&view);
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .child(title_bar(None, &SearchText::default(), &inert()))
            .child(div().flex().flex_1().min_h(px(0.0)).child(pane_panel(
                Rc::new(view),
                &scroll,
                &inert(),
            )))
    }
}

/// Snapshot subject: the Fleet / Work items / Inspector layout with the
/// frame's eight work items and five agents.
pub struct ThreeZonePreview;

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
        // Snapshot subject: show one expanded row with its derived
        // children (issue #1545 drill-down).
        rows[1].expanded = true;
        rows[1].children = vec![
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
        let selected = rows[1].clone();
        let agent = Some("claude-opus".to_string());
        let detail = InspectorView {
            item: selected.item.clone(),
            title: selected.title.clone(),
            state: selected.state,
            elapsed: selected.elapsed.clone(),
            agent: agent.clone(),
            details: vec![
                ("Issue", Some("spiral#131".into())),
                ("Agent", agent),
                ("Branch", None),
                ("Worktree", None),
                ("Diff", None),
                ("Stream", None),
                ("Tokens", None),
            ],
            stop: None,
            block: Some(Card {
                title: "cargo build -p spiral-gpui".into(),
                meta: String::new(),
                tone: Tone::Live,
                lines: vec![
                    (Tone::Plain, " Compiling gpui v0.3.0".into()),
                    (Tone::Good, "Finished dev profile in 41.2s".into()),
                ],
            }),
        };
        let agents = vec![
            FleetAgent {
                name: "claude-opus".into(),
                shortcut: "⌘1".into(),
                glyph: "●".into(),
                glyph_color: crate::theme::GOLD400,
                detail: "building · spiral#131".into(),
                active: true,
            },
            FleetAgent {
                name: "codex".into(),
                shortcut: "⌘2".into(),
                glyph: "●".into(),
                glyph_color: crate::theme::INFO,
                detail: "verifying · spiral#140".into(),
                active: false,
            },
            FleetAgent {
                name: "opencode-glm".into(),
                shortcut: "⌘3".into(),
                glyph: "○".into(),
                glyph_color: TEXT_MUTED,
                detail: "queued · spiral#122".into(),
                active: false,
            },
            FleetAgent {
                name: "deepseek-flash".into(),
                shortcut: "⌘4".into(),
                glyph: "✓".into(),
                glyph_color: SUCCESS,
                detail: "merged · spiral#118".into(),
                active: false,
            },
            FleetAgent {
                name: "claude-sonnet".into(),
                shortcut: "⌘5".into(),
                // Parked sleeps (issue #1579): the moon glyph, never ⚡.
                glyph: "🌙".into(),
                glyph_color: crate::theme::WARNING,
                detail: "parked · spiral#115".into(),
                active: false,
            },
        ];
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .child(title_bar(
                Some(TitleBarStatus::Stream {
                    healthy: true,
                    last_ingest: Some(2),
                }),
                &SearchText::default(),
                &inert(),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(fleet_sidebar(
                        &agents,
                        (1, 1, 1),
                        Some(true),
                        Some(2),
                        &SearchText::default(),
                        &inert(),
                    ))
                    .child(work_items_panel(
                        WorkItems {
                            rows: Rc::new(rows),
                            selected: Some(&selected.item),
                            stage: "All stages",
                            sort: "stage",
                            assign: "+ Assign",
                            empty: "",
                            notice: None,
                            scroll: UniformListScrollHandle::new(),
                        },
                        &inert(),
                    ))
                    .child(inspector(&detail, None, &inert())),
            )
    }
}
/// What a palette row does in the shell.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PaletteAction {
    Fleet,
    Work,
    Inspector,
    Search,
    Close,
}

/// The palette's commands for the current shell state. The Inspector row is
/// omitted when no item is selected, so every listed row can run.
pub fn palette_entries(has_inspector: bool) -> Vec<(&'static str, &'static str, PaletteAction)> {
    let mut entries = vec![
        ("Focus Fleet", "⌘1", PaletteAction::Fleet),
        ("Focus Work items", "⌘2", PaletteAction::Work),
    ];
    if has_inspector {
        entries.push(("Focus Inspector", "⌘3", PaletteAction::Inspector));
    }
    entries.push(("Search work items", "⌘F", PaletteAction::Search));
    entries.push(("Close palette", "esc", PaletteAction::Close));
    entries
}

/// A palette command (SPR-2594). The stub ships only commands the shell can
/// actually perform; more arrive with their screens.
pub struct PaletteCommand {
    pub label: SharedString,
    pub shortcut: SharedString,
}

/// Command palette overlay: scrim, query row, filtered command list.
/// Filtering is case-insensitive; `selected` is an index into the filtered
/// list, clamped here.
pub fn matching_commands<'a>(
    commands: &'a [PaletteCommand],
    query: &str,
) -> Vec<&'a PaletteCommand> {
    let needle = query.to_lowercase();
    commands
        .iter()
        .filter(|command| command.label.to_lowercase().contains(&needle))
        .collect()
}

pub fn command_palette(
    query: &str,
    selected: usize,
    commands: &[PaletteCommand],
) -> impl IntoElement {
    let filtered = matching_commands(commands, query);
    let selected = selected.min(filtered.len().saturating_sub(1));
    let mut list = div().flex().flex_col().py(px(4.0));
    if filtered.is_empty() {
        list = list.child(
            div()
                .py(px(10.0))
                .px(px(14.0))
                .text_size(px(CODE_SIZE))
                .text_color(rgb(TEXT_MUTED))
                .child("No commands"),
        );
    } else {
        for (index, command) in filtered.iter().enumerate() {
            let row = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(36.0))
                .px(px(14.0))
                .text_size(px(CODE_SIZE))
                .text_color(rgb(TEXT))
                .child(command.label.clone())
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .text_size(px(CAPTION_SIZE))
                        .text_color(rgb(TEXT_MUTED))
                        .child(command.shortcut.clone()),
                );
            list = list.child(if index == selected {
                row.bg(rgb(GOLD400).opacity(ALPHA_GOLD_WASH))
                    .border_l(px(2.0))
                    .border_color(rgb(GOLD400))
            } else {
                row
            });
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
        .child(
            div()
                .mt(px(96.0))
                .w(px(560.0))
                .rounded(px(crate::theme::RADIUS_LG))
                .border_1()
                .border_color(rgb(BORDER_STRONG))
                .bg(rgb(SURFACE2))
                .overflow_hidden()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .h(px(44.0))
                        .px(px(14.0))
                        .border_b_1()
                        .border_color(rgb(BORDER))
                        .text_size(px(BODY_SIZE))
                        .text_color(rgb(if query.is_empty() { TEXT_MUTED } else { TEXT }))
                        .child(if query.is_empty() {
                            "Type a command…".to_string()
                        } else {
                            query.to_string()
                        }),
                )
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
        let commands: Vec<PaletteCommand> = palette_entries(true)
            .into_iter()
            .map(|(label, shortcut, _)| PaletteCommand {
                label: label.into(),
                shortcut: shortcut.into(),
            })
            .collect();
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .child(title_bar(None, &SearchText::default(), &inert()))
            .child(command_palette("", 0, &commands))
    }
}

/// The kit's sidebar rows for the core's agents. `active` is the agent the
/// Work items are filtered to.
pub fn fleet_agents(agents: &[DeskAgent], active: Option<&str>) -> Vec<FleetAgent> {
    agents
        .iter()
        .map(|agent| {
            let (glyph, label, color, _dim) = state_parts(agent.state);
            let issue = agent
                .item
                .as_ref()
                .map(|item| format!("{}#{}", item.repo, item.issue))
                .unwrap_or_else(|| "—".into());
            let mut detail = format!("{label} · {issue}");
            if agent.count > 1 {
                detail.push_str(&format!(" · {} items", agent.count));
            }
            FleetAgent {
                name: agent.name.clone().into(),
                shortcut: "".into(),
                glyph: glyph.into(),
                glyph_color: color,
                detail: detail.into(),
                active: active == Some(agent.name.as_str()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_numstat;

    #[test]
    fn numstat_sums_text_and_ignores_binary_rows() {
        let text = "12\t3\tsrc/main.rs\n-\t-\tassets/logo.png\n4\t0\tREADME.md\n";
        assert_eq!(parse_numstat(text), (16, 3));
    }

    #[test]
    fn numstat_empty_is_zero() {
        assert_eq!(parse_numstat(""), (0, 0));
    }

    #[test]
    fn palette_filters_case_insensitively() {
        let commands = [
            super::PaletteCommand {
                label: "Focus Fleet".into(),
                shortcut: "⌘1".into(),
            },
            super::PaletteCommand {
                label: "Close palette".into(),
                shortcut: "esc".into(),
            },
        ];
        assert_eq!(super::matching_commands(&commands, "").len(), 2);
        assert_eq!(super::matching_commands(&commands, "FLEET").len(), 1);
        assert_eq!(super::matching_commands(&commands, "zzz").len(), 0);
    }

    #[test]
    fn fleet_rows_name_the_stage_the_issue_and_the_count() {
        use spiral_core::desk::DeskAgent;
        use spiral_core::span::ItemRef;
        let agents = [DeskAgent {
            name: "claude-opus".into(),
            state: Some(spiral_core::state::ItemState::Building),
            item: ItemRef::parse("o/r#11").ok(),
            count: 2,
        }];
        let rows = super::fleet_agents(&agents, Some("claude-opus"));
        assert_eq!(rows[0].glyph.as_ref(), "●");
        assert_eq!(rows[0].detail.as_ref(), "building · r#11 · 2 items");
        assert!(rows[0].active);
        assert!(!super::fleet_agents(&agents, None)[0].active);
    }

    // ---- Issue #1579: sleep-state visuals for parked workspaces. ----

    /// A parked state paints the moon glyph and a dim, never ⚡ and a
    /// bright row; a failed state stays bright (the attention glyph).
    #[test]
    fn state_parts_fold_the_sleep_and_attention_paints() {
        use spiral_core::state::ItemState;

        // Parked: moon + dim, one flat layer.
        let (glyph, label, color, dim) = super::state_parts(Some(ItemState::Parked));
        assert_eq!(glyph, "🌙", "a parked item sleeps under the moon");
        assert_eq!(label, "parked");
        assert_eq!(color, crate::theme::WARNING, "the WARNING token");
        assert!(dim, "the parked row dims");

        // Failed: bright attention, no dim.
        let (glyph, _label, color, dim) = super::state_parts(Some(ItemState::Failed));
        assert_eq!(glyph, "⚡", "failed keeps the bright attention glyph");
        assert_eq!(color, crate::theme::ERROR);
        assert!(!dim, "failed is not sleep");

        // Interrupted: WARNING but awake.
        let (glyph, _label, color, dim) = super::state_parts(Some(ItemState::Interrupted));
        assert_eq!(glyph, "⚡");
        assert_eq!(color, crate::theme::WARNING);
        assert!(!dim, "interrupted is not sleep");

        // Live states never sleep.
        for state in [
            ItemState::Building,
            ItemState::Verifying,
            ItemState::Merged,
            ItemState::Queued,
        ] {
            let (_glyph, _label, _color, dim) = super::state_parts(Some(state));
            assert!(!dim, "{state:?} does not sleep");
        }
    }

    /// The glyph, label and dim all derive from the same state, so a
    /// parked fold turns all three in one render pass — no stale
    /// sleeping indicator can outlive the fold.
    #[test]
    fn sleep_paint_flips_with_the_fold_in_one_pass() {
        use spiral_core::state::ItemState;
        let (glyph, label, _color, dim) = super::state_parts(Some(ItemState::Parked));
        assert_eq!(glyph, "🌙");
        assert_eq!(label, "parked");
        assert!(dim);
        let (glyph, label, _color, dim) = super::state_parts(Some(ItemState::Building));
        assert_eq!(glyph, "●");
        assert_eq!(label, "building");
        assert!(!dim);
    }

    /// Pitfall 3 (issue #1545): the expander is a direct row
    /// affordance, never an overflow menu. The drill-down must resolve
    /// straight off the row — its children are derived from the span
    /// stream and painted under the row's own chevron — so an active
    /// run resolves to its named children with no menu hop and no
    /// indirection. The kit's `work_item_row` paints the chevron on the
    /// row itself (`kit.rs`); this test mirrors the desk mapping and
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
        // A build phase with a model fallback step (pitfall 1) — the
        // run that must expand directly into named children.
        let spans = [
            sp("2026-12-10T21:00:00Z", "run_started", 11),
            sp("2026-12-10T21:01:00Z", "agent_exit", 11),
            sp("2026-12-10T21:02:00Z", "model_retry", 11),
        ];
        let view = fold(&spans);
        // The desk mapping: children ride the row directly — no menu,
        // no hop — and the row starts collapsed.
        let children = derive_children(&spans);
        let row = super::DeskRow {
            item: item.clone(),
            title: "item 1545".into(),
            state: view.state,
            elapsed: None,
            children,
            expanded: false,
            indeterminate: view.indeterminate,
        };
        assert_eq!(row.children.len(), 3, "{:?}", row.children);
        // Every child names the span that carries it — the traceable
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
        // soft text — never a decorative color.
        assert_eq!(
            super::child_glyph_color(&row.children[2]),
            crate::theme::GOLD400
        );
        assert_eq!(
            super::child_glyph_color(&row.children[0]),
            crate::theme::TEXT_SOFT
        );
        // The row starts collapsed: the chevron is painted, the
        // children are not (the toggle flips `expanded` on the row).
        assert!(!row.expanded);
        // The panel's `expandable` flag derives from exactly the row's
        // own fields — a direct affordance needs no other input.
        assert!(row.expandable());
        assert!(!view.indeterminate, "a resolved run is not indeterminate");
    }
}
