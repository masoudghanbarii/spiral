//! Shell chrome shared by every screen: the title bar (with its diff or
//! stream-health slot), the vertical tabs panel, the Fleet sidebar, the work
//! items and Inspector zones, and the command palette.

use std::collections::BTreeMap;
use std::process::Command;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{div, list, px, rgb, FollowMode, ListAlignment, ListState, SharedString};

use spiral_core::run_diff::Change;
use spiral_core::run_log::{Card, Tone};
use spiral_core::state::{ItemState, ItemView, RunChild};

use crate::kit::{
    block_card, compact_button, fleet_agent_row, mono_chip, session_tab, BlockCard, ButtonKind,
    FleetAgent, SessionTab,
};
use crate::theme::{
    ALPHA_GOLD_WASH, BADGE_FAMILY, BADGE_LINE, BADGE_SIZE, BADGE_WEIGHT, BODY_SIZE, BORDER,
    BORDER_STRONG, CAPTION_SIZE, CHROME_CLOSE, CHROME_MINIMIZE, CHROME_ZOOM, CODE_SIZE, ERROR,
    FONT_MONO, FONT_UI, GOLD400, GOLD600, GROUND, LABEL_SIZE, ON_GOLD, RADIUS_LG, RADIUS_MD,
    SIDEBAR_TITLE_SIZE, SPACE_S2, SPACE_S4, SUCCESS, SURFACE1, SURFACE2, SURFACE3, TEXT,
    TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

const MENUS: [&str; 9] = [
    "File", "Edit", "View", "Tab", "Blocks", "AI", "Drive", "Window", "Help",
];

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
pub fn title_bar(status: Option<TitleBarStatus>) -> impl IntoElement {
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
            div()
                .ml_auto()
                .mr_auto()
                .flex()
                .items_center()
                .justify_center()
                .w(px(340.0))
                .h(px(28.0))
                .flex_shrink_0()
                .rounded(px(RADIUS_MD))
                .border_1()
                .border_color(rgb(BORDER))
                .bg(rgb(SURFACE2))
                .text_size(px(LABEL_SIZE))
                .text_color(rgb(TEXT_MUTED))
                .child("Search sessions, agents, files…"),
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
                        .child(format!("· ingest {} ago", age_words(seconds))),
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

/// An age in words the way the feed line reads it: `45s`, `5m 3s`,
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

/// Fleet sidebar (SPR-2592): 260px, agent rows with glyph + label status,
/// and the two-line stream/stage footer from the Fleet frame.
pub fn fleet_sidebar(
    agents: &[FleetAgent],
    active: usize,
    building: u32,
    verifying: u32,
    queued: u32,
    healthy: Option<bool>,
    ingest_age: Option<u64>,
) -> impl IntoElement {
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
        .child(
            div()
                .mt(px(8.0))
                .py(px(9.0))
                .px(px(12.0))
                .rounded(px(RADIUS_MD))
                .border_1()
                .border_color(rgb(BORDER_STRONG))
                .bg(rgb(SURFACE2))
                .font_family(FONT_MONO)
                .text_size(px(LABEL_SIZE))
                .line_height(px(16.0))
                .text_color(rgb(TEXT_MUTED))
                .mb(px(8.0))
                .child("⌕ Search agents…"),
        );
    for (index, agent) in agents.iter().enumerate() {
        let mut row = agent.clone();
        row.active = index == active;
        list = list.child(fleet_agent_row(&row));
    }
    if !agents.is_empty() {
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
                            line.child(format!("· ingest {} ago", age_words(age)))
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
            .child(title_bar(Some(TitleBarStatus::Diff {
                added: 996,
                removed: 104,
            })))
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
            .child(title_bar(Some(TitleBarStatus::Stream {
                healthy: true,
                last_ingest: Some(2),
            })))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(fleet_sidebar(&agents, 0, 1, 1, 1, Some(true), Some(2))),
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
            .child(title_bar(self.status.clone()))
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

/// A screen over the selected item, in the Work items list's place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Conversation,
    Diff,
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
    /// arrive at the end.
    pub key: String,
    /// Cards that already left at the front.
    pub dropped: u64,
    /// Said in place of the cards while there are none.
    pub empty: &'static str,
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
pub fn pane_panel(
    view: Rc<PaneView>,
    scroll: &PaneScroll,
    on_close: Option<DeskAction>,
    on_open_github: Option<DeskAction>,
) -> impl IntoElement {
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
    let back = compact_button("‹ Work items".into(), ButtonKind::Secondary, 12.0, 4.0);
    let back = match on_close {
        Some(on_close) => div()
            .id("close-pane")
            .flex_shrink_0()
            .cursor_pointer()
            .on_click(move |event, window, cx| on_close(event, window, cx))
            .child(back)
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
                .children(on_open_github.map(|on_open| {
                    let button =
                        compact_button("Open on GitHub ↗".into(), ButtonKind::Secondary, 12.0, 4.0);
                    div()
                        .id("open-github")
                        .flex_shrink_0()
                        .cursor_pointer()
                        .on_click(move |event, window, cx| on_open(event, window, cx))
                        .child(button)
                })),
        )
        .child(body)
}

/// A work row: the core view plus the title the screen already has.
/// `children` and `expanded` carry the run drill-down (issue #1545):
/// the child entities the core derived from the span stream, and
/// whether the row's chevron currently shows them.
pub struct WorkItemRow {
    pub view: ItemView,
    pub title: SharedString,
    pub elapsed: Option<SharedString>,
    /// The newest command block; `None` until a source records one.
    pub latest_block: Option<LatestBlock>,
    /// The run's child entities (issue #1545): agent attempts, model
    /// fallback steps, verification stages. Painted under the row only
    /// while `expanded`; the row itself stays a direct affordance.
    pub children: Vec<RunChild>,
    /// Whether the row's drill-down is expanded.
    pub expanded: bool,
}

impl WorkItemRow {
    /// A row with the drill-down closed and no children painted — the
    /// shape every test and preview builds. The ingest replaces
    /// `children` with the derived ones.
    pub fn new(
        view: ItemView,
        title: SharedString,
        elapsed: Option<SharedString>,
        latest_block: Option<LatestBlock>,
    ) -> Self {
        Self {
            view,
            title,
            elapsed,
            latest_block,
            children: Vec::new(),
            expanded: false,
        }
    }
}

/// The child's display line: kind, phase and attempt. The indeterminate
/// marker (issue #1545, pitfall 2) is not a child — a run whose only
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

/// The shared drill-down toggle (issue #1545): one callback per row,
/// shared so every row's kit listener stays a plain `Fn`.
pub type DrilldownToggle = std::rc::Rc<dyn Fn(usize, &mut gpui::Window, &mut gpui::App)>;

/// The assign/stop actions (issue #3783): the shell builds each with
/// `cx.listener` and the kit paints them read-only-shaped. Rc-shared so the
/// kit's listeners stay plain `Fn`.
pub type DeskAction = std::rc::Rc<dyn Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App)>;

/// One row's paint callback for the kit's chevron (issue #1545).
type RowToggle = Box<dyn Fn(&mut gpui::Window, &mut gpui::App) + 'static>;

/// Work-items zone: header plus the kit row for each item. `on_toggle`
/// flips the row at `index`'s drill-down (issue #1545); `None` paints
/// the rows read-only (the gallery). The header's assign button (issue
/// #3783) reads its words and its click from the caller: `on_assign` of
/// `None` paints it dimmed and inert (a pending action, an offline agent).
/// The header's assign button (issue #3783): dynamic words, one click.
/// On `None` it paints dimmed and inert — a pending action never sends.
fn assign_button(label: &str, on_assign: Option<DeskAction>) -> gpui::Stateful<gpui::Div> {
    let base = div()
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
        .child(SharedString::from(label));
    let base = base.id("desk-assign");
    match on_assign {
        Some(on_assign) => base.on_click(move |event, window, cx| on_assign(event, window, cx)),
        None => base.opacity(0.4),
    }
}

pub fn work_items_panel(
    rows: &[WorkItemRow],
    active: usize,
    on_toggle: Option<DrilldownToggle>,
    assign_label: &str,
    on_assign: Option<DeskAction>,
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
                        .child(mono_chip("All stages ⌄".into()))
                        .child(mono_chip("Sort: stage ⌄".into()))
                        .child(assign_button(assign_label, on_assign)),
                ),
        );
    // The rows scroll on their own, so a long list never hides the footer.
    let mut list = div()
        .id("work-items-list")
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .overflow_y_scroll();
    for (index, row) in rows.iter().enumerate() {
        let (glyph, label, color, dim) = state_parts(row.view.state);
        let issue = row
            .view
            .item
            .as_ref()
            .map(|item| {
                format!(
                    "{}#{} · {}/{}",
                    item.repo, item.issue, item.owner, item.repo
                )
            })
            .unwrap_or_else(|| "—".into());
        // Issue #1545: the expander is a direct row affordance (pitfall
        // 3) — the chevron on the row itself, never an overflow menu.
        // An indeterminate run (pitfall 2) carries no child spans, so
        // the row resolves to one named marker row instead of a
        // falsely-busy aggregate.
        let expandable = !row.children.is_empty() || row.view.indeterminate;
        // Each row captures the shared toggle and its own index, so the
        // kit row's listener stays a plain `Fn` over a `'static` closure
        // (the listener is stored as an `Rc<dyn Fn>`).
        let on_toggle: RowToggle = match on_toggle.as_ref() {
            Some(on_toggle) => {
                let on_toggle = on_toggle.clone();
                Box::new(move |window: &mut gpui::Window, cx: &mut gpui::App| {
                    on_toggle(index, window, cx)
                })
            }
            None => Box::new(|_window: &mut gpui::Window, _cx: &mut gpui::App| {}),
        };
        list = list
            .child(crate::kit::work_item_row(
                glyph.into(),
                color,
                row.title.clone(),
                issue.into(),
                label.into(),
                row.elapsed.clone(),
                index == active,
                dim,
                expandable,
                row.expanded,
                move |window: &mut gpui::Window, cx: &mut gpui::App| (on_toggle)(window, cx),
            ))
            .when(row.expanded && expandable, |mut list| {
                if row.children.is_empty() && row.view.indeterminate {
                    // The indeterminate marker (pitfall 2): a run with
                    // no child spans still resolves to one named row,
                    // never to an empty or falsely-busy expansion.
                    let (_, state_label, _, _) = state_parts(row.view.state);
                    list = list.child(crate::kit::work_item_child_row(
                        "◌".into(),
                        TEXT_MUTED,
                        "Indeterminate · no child spans".into(),
                        format!("run — · {state_label}").into(),
                    ));
                }
                for child in &row.children {
                    let (line, meta) = child_line(child);
                    let glyph_color = child_glyph_color(child);
                    list = list.child(crate::kit::work_item_child_row(
                        "⌄".into(),
                        glyph_color,
                        line,
                        meta,
                    ));
                }
                list
            });
    }
    panel.child(list).child(
        div()
            .flex_shrink_0()
            .py(px(12.0))
            .px(px(18.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_size(px(CAPTION_SIZE))
            .text_color(rgb(TEXT_MUTED))
            .child(format!(
                "{} items · queue → building → verifying → review → merged → released · ⌘P command palette",
                rows.len()
            )),
    )
}

/// Inspector zone (340px): the selected item's lifecycle and real details.
/// It is only composed while an item is selected.
/// `stop` (issue #3783): the Inspector's stop affordance — `None` while
/// nothing runs on the shown issue. `conversation` opens the run-log pane
/// in the Work items list's place; `log_block` is the followed log's newest
/// card, shown in its place of the row's recorded block. `diff` opens the
/// change pane (issue #3787); `change` is what was last read of it.
pub fn inspector(
    row: &WorkItemRow,
    stop: Option<(gpui::SharedString, DeskAction)>,
    conversation: Option<(gpui::SharedString, DeskAction)>,
    diff: Option<(gpui::SharedString, DeskAction)>,
    change: Option<&Change>,
    log_block: Option<&Card>,
) -> impl IntoElement {
    let view = &row.view;
    let (glyph, label, color, _dim) = state_parts(view.state);
    let issue = view
        .item
        .as_ref()
        .map(|item| format!("{}#{}", item.repo, item.issue))
        .unwrap_or_else(|| "—".into());
    let repo = view
        .item
        .as_ref()
        .map(|item| format!("{}/{}", item.owner, item.repo))
        .unwrap_or_else(|| "—".into());
    // The frame's seven rows, `—` where the trace has no value yet. The real
    // facts the frame does not draw follow only when the trace carries them.
    let mut details: Vec<(&str, String)> = vec![
        ("Issue", issue),
        ("Agent", view.agent.clone().unwrap_or_else(|| "—".into())),
        (
            "Branch",
            change
                .and_then(|change| change.branch.clone())
                .unwrap_or_else(|| "—".into()),
        ),
        ("Worktree", "—".into()),
        (
            "Diff",
            change.map(Change::summary).unwrap_or_else(|| "—".into()),
        ),
        ("Stream", "—".into()),
        ("Tokens", "—".into()),
    ];
    details.extend(view.last_ts.clone().map(|ts| ("Last activity", ts)));
    let pull = change
        .and_then(|change| change.pull.as_ref())
        .map(|pull| pull.number)
        .or(view.pr);
    details.extend(pull.map(|pr| ("Pull request", format!("#{pr}"))));
    details.extend(view.head_sha.clone().map(|sha| ("Head", sha)));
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
                        row.elapsed.clone().filter(|_| index == rank),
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
                .child(
                    div()
                        .line_height(px(19.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child("✕"),
                ),
        )
        .child(
            div()
                .mt(px(12.0))
                .text_size(px(BODY_SIZE))
                .font_weight(gpui::FontWeight(crate::theme::HEADING_WEIGHT as f32))
                .line_height(px(20.0))
                .child(row.title.clone()),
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
                .child(
                    view.item
                        .as_ref()
                        .map(|item| format!("{repo}#{} · ", item.issue))
                        .unwrap_or_else(|| format!("{repo} · ")),
                )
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
                .child(div().font_family(FONT_MONO).child(value))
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
            None => latest_block(row.latest_block.as_ref()).into_any_element(),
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
                        base.on_click(move |event, window, cx| on_open(event, window, cx))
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
                        base.on_click(move |event, window, cx| on_open(event, window, cx))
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
                    base.on_click(move |event, window, cx| on_stop(event, window, cx))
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
pub struct ThreeZonePreview;

impl Render for ThreeZonePreview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        use spiral_core::span::ItemRef;
        let make = |issue: u64, state: ItemState| ItemView {
            item: ItemRef::parse(&format!("masoudghanbarii/spiral#{issue}")).ok(),
            state: Some(state),
            ..Default::default()
        };
        let row =
            |view: ItemView, title: &str, elapsed: Option<&str>, block: Option<LatestBlock>| {
                let mut row = WorkItemRow::new(view, title.into(), elapsed.map(Into::into), block);
                // Snapshot subject: show one expanded row with its derived
                // children (issue #1545 drill-down).
                if row.view.item.as_ref().is_some_and(|item| item.issue == 131) {
                    row.expanded = true;
                    row.children = vec![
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
                }
                row
            };
        let rows = vec![
            row(
                make(122, ItemState::Queued),
                "Fix release gate token validator",
                None,
                None,
            ),
            row(
                {
                    let mut view = make(131, ItemState::Building);
                    view.agent = Some("claude-opus".into());
                    view
                },
                "GPUI shell spike: window + tabs",
                Some("03:12"),
                Some(LatestBlock {
                    command: "cargo build -p spiral-gpui".into(),
                    output: vec![" Compiling gpui v0.3.0".into()],
                    result: Some(("Finished".into(), "dev profile in 41.2s".into())),
                }),
            ),
            row(
                make(140, ItemState::Verifying),
                "Design token codegen from tokens.json",
                Some("01:47"),
                None,
            ),
            row(
                make(141, ItemState::ReviewPending),
                "Component kit + gallery view",
                None,
                None,
            ),
            row(
                make(118, ItemState::Merged),
                "egui inspector parity checklist",
                None,
                None,
            ),
            row(
                make(115, ItemState::Parked),
                "SSH remote device-host transport",
                None,
                None,
            ),
            row(
                make(132, ItemState::Failed),
                "CI gate failure on pricing work",
                None,
                None,
            ),
            row(
                make(109, ItemState::Released),
                "Release v2026.12.21",
                None,
                None,
            ),
        ];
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
            .child(title_bar(Some(TitleBarStatus::Stream {
                healthy: true,
                last_ingest: Some(2),
            })))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(fleet_sidebar(&agents, 0, 1, 1, 1, Some(true), Some(2)))
                    .child(work_items_panel(&rows, 1, None, "+ Assign", None))
                    .child(inspector(&rows[1], None, None, None, None, None)),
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
            .child(title_bar(None))
            .child(div().flex().flex_1().min_h(px(0.0)).child(pane_panel(
                Rc::new(view),
                &scroll,
                None,
                None,
            )))
    }
}

/// What a palette row does in the shell.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PaletteAction {
    Fleet,
    Work,
    Inspector,
    Close,
    /// Put `agent-ready` on the Inspector's issue (issue #3783).
    Assign,
    /// Move the Inspector's queued issue to the front of the queue.
    RunNext,
    /// End the Inspector issue's live run (second click within the window).
    StopRun,
}

/// The palette's commands for the current shell state. The Inspector row is
/// omitted when no item is selected, so every listed row can run.
pub fn palette_entries(
    has_inspector: bool,
    queued: bool,
    live: bool,
) -> Vec<(&'static str, &'static str, PaletteAction)> {
    let mut entries = vec![
        ("Focus Fleet", "⌘1", PaletteAction::Fleet),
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
        let commands: Vec<PaletteCommand> = palette_entries(true, false, false)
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
            .child(title_bar(None))
            .child(command_palette("", 0, &commands))
    }
}

/// Fleet rows from the ingested work items, one per `ItemView.agent`. The
/// row shows that agent's newest item by trace timestamp; extra items are
/// counted in the detail. A missing agent stays "unassigned".
pub fn fleet_agents(rows: &[WorkItemRow]) -> Vec<FleetAgent> {
    fn agent_for(row: &WorkItemRow) -> FleetAgent {
        let (glyph, label, color, _dim) = state_parts(row.view.state);
        let issue = row
            .view
            .item
            .as_ref()
            .map(|item| format!("{}#{}", item.repo, item.issue))
            .unwrap_or_else(|| "—".into());
        FleetAgent {
            name: row
                .view
                .agent
                .clone()
                .unwrap_or_else(|| "unassigned".into())
                .into(),
            shortcut: "".into(),
            glyph: glyph.into(),
            glyph_color: color,
            detail: format!("{label} · {issue}").into(),
            active: false,
        }
    }

    type Key = Option<(u64, u64, u64, u64, u64, u64, u64)>;
    let mut by_agent: BTreeMap<String, (FleetAgent, usize, Key)> = BTreeMap::new();
    for row in rows {
        let name = row
            .view
            .agent
            .clone()
            .unwrap_or_else(|| "unassigned".into());
        let key = row
            .view
            .last_ts
            .as_deref()
            .and_then(spiral_core::span::ts_key);
        by_agent
            .entry(name)
            .and_modify(|(agent, count, newest)| {
                *count += 1;
                if key > *newest {
                    *agent = agent_for(row);
                    *newest = key;
                }
            })
            .or_insert_with(|| (agent_for(row), 1, key));
    }
    by_agent
        .into_values()
        .map(|(mut agent, count, _)| {
            if count > 1 {
                agent.detail = format!("{} · {count} items", agent.detail).into();
            }
            agent
        })
        .collect()
}

/// Building / verifying / queued counts for the Fleet footer.
pub fn fleet_counts(rows: &[WorkItemRow]) -> (u32, u32, u32) {
    let mut building = 0;
    let mut verifying = 0;
    let mut queued = 0;
    for row in rows {
        match row.view.state {
            Some(ItemState::Building) => building += 1,
            Some(ItemState::Verifying) => verifying += 1,
            Some(ItemState::Queued) => queued += 1,
            _ => {}
        }
    }
    (building, verifying, queued)
}

#[cfg(test)]
mod tests {
    use super::age_words;
    use super::parse_numstat;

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
    fn fleet_groups_by_agent_and_shows_the_newest_item() {
        use spiral_core::span::ItemRef;
        use spiral_core::state::{ItemState, ItemView};
        let row = |issue: u64, state: ItemState, ts: &str| super::WorkItemRow {
            view: ItemView {
                item: ItemRef::parse(&format!("o/r#{issue}")).ok(),
                state: Some(state),
                agent: Some("claude-opus".into()),
                last_ts: Some(ts.into()),
                ..Default::default()
            },
            title: format!("item {issue}").into(),
            elapsed: None,
            latest_block: None,
            children: Vec::new(),
            expanded: false,
        };
        let rows = [
            row(10, ItemState::Merged, "2026-12-23T01:00:00Z"),
            row(11, ItemState::Building, "2026-12-23T02:00:00Z"),
        ];
        let agents = super::fleet_agents(&rows);
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].glyph.as_ref(), "●");
        assert!(agents[0].detail.contains("building"));
        assert!(agents[0].detail.contains("2 items"));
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
        // A build phase with a model fallback step (pitfall 1) — the
        // run that must expand directly into named children.
        let spans = [
            sp("2026-12-10T21:00:00Z", "run_started", 11),
            sp("2026-12-10T21:01:00Z", "agent_exit", 11),
            sp("2026-12-10T21:02:00Z", "model_retry", 11),
        ];
        let view = fold(&spans);
        // The ingest mapping: children ride the row directly — no menu,
        // no hop — and the row starts collapsed.
        let children = derive_children(&spans);
        let row = super::WorkItemRow {
            children,
            expanded: false,
            ..super::WorkItemRow::new(view.clone(), "item 1545".into(), None, None)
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
        assert!(!row.children.is_empty() || row.view.indeterminate);
        assert!(!view.indeterminate, "a resolved run is not indeterminate");
    }
}
