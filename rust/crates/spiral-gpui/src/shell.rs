//! Shell chrome shared by every screen (SPR-2591).
//!
//! The title bar is the only copy of the window chrome in the app; screens
//! choose what the right-hand status slot shows. Main frames show the
//! working-tree diff (`+996 -104`); Fleet frames show stream health. The
//! Fleet footer carries the "ingest 2s ago" line (SPR-2592); the title bar
//! only carries the frame's `● stream healthy`.

use std::process::Command;

use spiral_core::state::{ItemState, ItemView};

use gpui::prelude::*;
use gpui::{div, px, rgb, SharedString};

use crate::kit::{fleet_agent_row, session_tab, FleetAgent, SessionTab};
use crate::theme::{
    ALPHA_GOLD_WASH, BADGE_FAMILY, BADGE_LINE, BADGE_SIZE, BADGE_WEIGHT, BODY_SIZE, BORDER,
    BORDER_STRONG, CAPTION_SIZE, CHROME_CLOSE, CHROME_MINIMIZE, CHROME_ZOOM, CODE_SIZE, ERROR,
    FONT_MONO, FONT_UI, GOLD400, GROUND, LABEL_SIZE, RADIUS_MD, SIDEBAR_TITLE_SIZE, SPACE_S2,
    SPACE_S4, SUCCESS, SURFACE1, SURFACE2, SURFACE3, TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT,
};

const MENUS: [&str; 9] = [
    "File", "Edit", "View", "Tab", "Blocks", "AI", "Drive", "Window", "Help",
];

/// What the title bar's right-hand slot reports for the current screen.
#[derive(Clone)]
pub enum TitleBarStatus {
    /// Working-tree changes: additions in success, deletions in error.
    Diff { added: u32, removed: u32 },
    /// Background ingest health, exactly as the Fleet frame draws it.
    Stream,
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
        TitleBarStatus::Stream => slot.text_color(rgb(SUCCESS)).child("● stream healthy"),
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
    active: usize,
    building: u32,
    verifying: u32,
    queued: u32,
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
                .text_color(rgb(TEXT_MUTED))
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
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(4.0))
                        .child(div().text_color(rgb(SUCCESS)).child("●"))
                        .child("stream healthy · ingest 2s ago"),
                )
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
                glyph: "⚡".into(),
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
            .child(title_bar(Some(TitleBarStatus::Stream)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(fleet_sidebar(&agents, 0, 1, 1, 1)),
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

fn state_parts(state: Option<ItemState>) -> (&'static str, String, u32) {
    let Some(state) = state else {
        return ("○", "—".to_string(), TEXT_MUTED);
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
    (
        spiral_core::app::glyph(state),
        state.as_name().replace('_', " "),
        color,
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

/// A work row: the core view plus the title the screen already has.
pub struct WorkItemRow {
    pub view: ItemView,
    pub title: SharedString,
    pub elapsed: Option<SharedString>,
}

/// Work-items zone: header plus the kit row for each item.
pub fn work_items_panel(rows: &[WorkItemRow], active: usize) -> impl IntoElement {
    let mut panel = div()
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
                .child(div().flex().flex_row().gap(px(8.0)).children(
                    ["All stages ⌄", "Sort: stage ⌄", "+ Assign"].map(|label| {
                        div()
                            .py(px(4.0))
                            .px(px(8.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .font_family(FONT_MONO)
                            .text_size(px(CAPTION_SIZE))
                            .text_color(rgb(TEXT_SOFT))
                            .child(label)
                    }),
                )),
        );
    for (index, row) in rows.iter().enumerate() {
        let (glyph, label, color) = state_parts(row.view.state);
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
        panel = panel.child(crate::kit::work_item_row(
            glyph.into(),
            color,
            row.title.clone(),
            issue.into(),
            label.into(),
            row.elapsed.clone(),
            index == active,
        ));
    }
    panel.child(
        div()
            .mt_auto()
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
pub fn inspector(row: &WorkItemRow) -> impl IntoElement {
    let view = &row.view;
    let (glyph, label, color) = state_parts(view.state);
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
                    .text_size(px(LABEL_SIZE))
                    .child(
                        div()
                            .w(px(14.0))
                            .text_center()
                            .text_color(rgb(stage_color))
                            .child(stage_glyph),
                    )
                    .child(div().flex_1().child(stage.clone())),
            );
        }
    } else {
        lifecycle = lifecycle.child(
            div()
                .flex()
                .flex_row()
                .gap(px(10.0))
                .py(px(5.0))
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
        .flex()
        .flex_col()
        .w(px(340.0))
        .h_full()
        .p(px(16.0))
        .flex_shrink_0()
        .overflow_hidden()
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
                        .child("Inspector"),
                )
                .child(div().text_color(rgb(TEXT_MUTED)).child("✕")),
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
                .child("Details"),
        )
        .children(
            [
                ("Issue", issue),
                ("Agent", view.agent.clone().unwrap_or_else(|| "—".into())),
                ("State", label.to_string()),
                ("Branch", "—".to_string()),
                ("Worktree", "—".to_string()),
                ("Diff", "—".to_string()),
                ("Stream", "—".to_string()),
                ("Tokens", "—".to_string()),
                (
                    "Last activity",
                    view.last_ts.clone().unwrap_or_else(|| "—".into()),
                ),
                (
                    "Pull request",
                    view.pr
                        .map(|pr| format!("#{pr}"))
                        .unwrap_or_else(|| "—".into()),
                ),
                ("Head", view.head_sha.clone().unwrap_or_else(|| "—".into())),
            ]
            .into_iter()
            .map(|(name, value)| {
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .py(px(7.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .text_size(px(LABEL_SIZE))
                    .child(div().text_color(rgb(TEXT_MUTED)).child(name))
                    .child(div().font_family(FONT_MONO).child(value))
            }),
        )
}

/// Snapshot subject: the Fleet / Work items / Inspector layout with the
/// frame's eight work items and five agents. This mirrors the running shell;
/// the app fills both lists from state once ingest lands (SPR-2595).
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
        let rows = vec![
            WorkItemRow {
                view: make(122, ItemState::Queued),
                title: "Fix release gate token validator".into(),
                elapsed: None,
            },
            WorkItemRow {
                view: {
                    let mut view = make(131, ItemState::Building);
                    view.agent = Some("claude-opus".into());
                    view
                },
                title: "GPUI shell spike: window + tabs".into(),
                elapsed: Some("03:12".into()),
            },
            WorkItemRow {
                view: make(140, ItemState::Verifying),
                title: "Design token codegen from tokens.json".into(),
                elapsed: Some("01:47".into()),
            },
            WorkItemRow {
                view: make(141, ItemState::ReviewPending),
                title: "Component kit + gallery view".into(),
                elapsed: None,
            },
            WorkItemRow {
                view: make(118, ItemState::Merged),
                title: "egui inspector parity checklist".into(),
                elapsed: None,
            },
            WorkItemRow {
                view: make(115, ItemState::Parked),
                title: "SSH remote device-host transport".into(),
                elapsed: None,
            },
            WorkItemRow {
                view: make(132, ItemState::Failed),
                title: "CI gate failure on pricing work".into(),
                elapsed: None,
            },
            WorkItemRow {
                view: make(109, ItemState::Released),
                title: "Release v2026.12.21".into(),
                elapsed: None,
            },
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
                glyph: "⚡".into(),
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
            .child(title_bar(Some(TitleBarStatus::Stream)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(fleet_sidebar(&agents, 0, 1, 1, 1))
                    .child(work_items_panel(&rows, 1))
                    .child(inspector(&rows[1])),
            )
    }
}
/// What a palette row does in the shell.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PaletteAction {
    Fleet,
    Work,
    Inspector,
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
            .child(title_bar(None))
            .child(command_palette("", 0, &commands))
    }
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
}
