//! The Projects sidebar at the left of every screen: each project with its
//! sessions, agents, skills and factory, and what all projects share.
//!
//! What it shows is [`spiral_core::projects`]; this paints it.

use gpui::prelude::*;
use gpui::{div, rgb, SharedString};
use spiral_core::projects::{agent_name, OwnKind, Project, Session};
use spiral_core::span::ItemRef;
use spiral_core::state::ItemState;

use crate::kit::press::press;
use crate::kit::press::Feel;
use crate::kit::sidebar::{
    link_row, new_session, project_card, project_header, project_line, session_row, spaced_label,
    SessionRow, Trail, CARD_RADIUS,
};
use crate::kit::{line_of, Tip};
use crate::library::Kind;

use crate::look::px;
use crate::menus::Command;
use crate::shell::{
    acts, acts_clicked, clicked_on, state_parts, Field, OnAction, SearchText, ShellAction,
};
use crate::theme::{
    BORDER, CAPTION_SIZE, CONTROL_SIZE, FONT_DISPLAY, FONT_UI, GOLD400, GOLD500, LABEL_SIZE,
    RADIUS_CONTROL, RADIUS_MD, SIDEBAR_TITLE_SIZE, SURFACE1, SURFACE2, TEXT, TEXT_MUTED, TEXT_SOFT,
    TITLE_WEIGHT,
};

/// What the sidebar shows.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub projects: Vec<Project>,
    pub search: SearchText,
    /// The work items show, so the selected one's session is the active one.
    pub items_show: bool,
}

pub fn projects_sidebar(view: &View, width: f32, on: &OnAction) -> impl IntoElement {
    let rule = |top, bottom| {
        div()
            .flex_shrink_0()
            .mt(px(top))
            .mb(px(bottom))
            .mx(px(4.0))
            .border_t_1()
            .border_color(rgb(BORDER))
    };
    let shared = |id: &'static str, label: &'static str| {
        let (act, tip) = match id {
            "shared-agents" => (
                ShellAction::OpenLibrary(Kind::SharedAgents),
                "The agents of every project",
            ),
            "shared-skills" => (
                ShellAction::OpenLibrary(Kind::SharedSkills),
                "Your own skills, and each project's",
            ),
            _ => (ShellAction::OpenTemplates, "Lines a project can start from"),
        };
        said(
            id,
            tip,
            acts(
                id,
                on,
                act,
                Feel::Fitted(RADIUS_CONTROL),
                link_row(label, Trail::Onward, 10.0),
            ),
        )
    };
    let mut after_open = false;
    let projects: Vec<_> = view
        .projects
        .iter()
        .enumerate()
        .map(|(at, project)| {
            // The frame leaves an open project's card a little more room.
            let apart = std::mem::replace(&mut after_open, project.open) && !project.open;
            div()
                .flex_shrink_0()
                .when(apart, |row| row.mt(px(4.0)))
                .child(if project.open {
                    open_project(at, project, view, on).into_any_element()
                } else {
                    said(
                        ("project-tip", at),
                        format!("Unfold {}", project.name),
                        acts(
                            ("project", at),
                            on,
                            ShellAction::ToggleProject(project.key.clone()),
                            Feel::Fitted(RADIUS_MD),
                            project_line(project.name.clone().into(), sessions_of(project)),
                        ),
                    )
                    .into_any_element()
                })
        })
        .collect();
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .w(px(width))
        .h_full()
        .py(px(14.0))
        .px(px(12.0))
        .flex_shrink_0()
        .border_r_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .font_family(FONT_UI)
        .child(header(on))
        .child(search(&view.search, on))
        .child(
            // A long list scrolls; what is shared stays in sight.
            div()
                .id("projects")
                .flex()
                .flex_col()
                .min_h(px(0.0))
                .gap(px(4.0))
                .overflow_y_scroll()
                .children(projects)
                .when(view.projects.is_empty(), |list| {
                    let words = if view.search.text.is_empty() {
                        "No projects yet. Press + to add a folder."
                    } else {
                        "No projects match"
                    };
                    list.child(
                        div()
                            .debug_selector(|| "no-projects".into())
                            .px(px(10.0))
                            .text_size(px(LABEL_SIZE))
                            .text_color(rgb(TEXT_MUTED))
                            .child(words),
                    )
                }),
        )
        .child(rule(14.0, 0.0))
        .child(
            div()
                .flex_shrink_0()
                .mt(px(10.0))
                .mb(px(2.0))
                .px(px(10.0))
                .child(spaced_label("SHARED · CROSS-PROJECT")),
        )
        .child(shared("shared-agents", "Shared agents"))
        .child(shared("shared-skills", "Shared skills"))
        .child(shared("factory-templates", "Factory templates"))
        .child(
            div()
                .flex_shrink_0()
                .mt_auto()
                .py(px(10.0))
                .pl(px(10.0))
                // The frame's 10px, less what macOS draws these words wider.
                .pr(px(6.0))
                .text_size(px(CAPTION_SIZE))
                .line_height(px(16.0))
                .text_color(rgb(TEXT_MUTED))
                .child("Sessions stay inside their project. Agents and skills can be shared."),
        )
}

/// The hover group an open project's card makes.
const OPEN_PROJECT: &str = "open-project";

fn header(on: &OnAction) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .pt(px(2.0))
        .px(px(4.0))
        .pb(px(8.0))
        .child(
            div()
                .font_family(FONT_DISPLAY)
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(SIDEBAR_TITLE_SIZE))
                .line_height(px(19.0))
                // Where the frame has the words, a pixel lower than macOS.
                .relative()
                .top(px(1.0))
                .text_color(rgb(TEXT))
                .child("Projects"),
        )
        .child(press(
            div()
                .id("new-project")
                .flex_shrink_0()
                .debug_selector(|| "said: Add a project folder".into())
                .tooltip(|_, cx| cx.new(|_| Tip("Add a project folder".into())).into())
                .child(
                    div()
                        .py(px(1.0))
                        .px(px(8.0))
                        .rounded(px(RADIUS_CONTROL))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .bg(rgb(SURFACE2))
                        .text_size(px(CONTROL_SIZE))
                        .line_height(px(line_of(CONTROL_SIZE, 16.0, "＋")))
                        .text_color(rgb(TEXT_SOFT))
                        .child("＋"),
                ),
            Feel::Fitted(RADIUS_CONTROL),
            {
                let on = on.clone();
                move |_, window, cx| on(ShellAction::AddProject, window, cx)
            },
        ))
}

/// `content` with what it does said under the pointer.
fn said(
    id: impl Into<gpui::ElementId>,
    tip: impl Into<SharedString>,
    content: impl IntoElement,
) -> impl IntoElement {
    let tip = tip.into();
    let part = tip.clone();
    div()
        .id(id)
        .debug_selector(move || format!("said: {part}"))
        .flex_shrink_0()
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
        .child(content)
}

/// Takes the project off the list. Its folder stays as it is. The frame draws
/// no such row, so it shows only while the pointer is on the open project.
fn remove_press(at: usize, key: String, on: &OnAction) -> impl IntoElement {
    let on = on.clone();
    div()
        .flex_shrink_0()
        .opacity(0.0)
        .group_hover(OPEN_PROJECT, |press| press.opacity(1.0))
        .child(press(
            div()
                .id(("project-remove", at))
                .debug_selector(move || format!("project-remove-{at}"))
                .tooltip(|_, cx| {
                    cx.new(|_| Tip("Takes it off this list. No files are deleted.".into()))
                        .into()
                })
                .px(px(8.0))
                .py(px(2.0))
                .text_size(px(LABEL_SIZE))
                .line_height(px(15.0))
                .text_color(rgb(TEXT_MUTED))
                .child("Remove"),
            Feel::Fitted(RADIUS_CONTROL),
            move |_, window, cx| on(ShellAction::RemoveProject(key.clone()), window, cx),
        ))
}

fn search(search: &SearchText, on: &OnAction) -> impl IntoElement {
    let (words, measure) = search.measured("⌕ Search projects", true);
    div().flex_shrink_0().mb(px(8.0)).child(said(
        "search-projects-tip",
        "Filter the projects by name (Esc clears it)",
        acts_clicked(
            "search-projects",
            on,
            measure,
            clicked_on(Field::Projects),
            div()
                .py(px(6.0))
                .px(px(10.0))
                .rounded(px(RADIUS_MD))
                .border_1()
                .border_color(rgb(if search.active { GOLD400 } else { BORDER }))
                .bg(rgb(SURFACE2))
                .text_size(px(LABEL_SIZE))
                .line_height(px(15.0))
                .text_color(rgb(TEXT))
                .overflow_hidden()
                .whitespace_nowrap()
                .child(words),
        ),
    ))
}

fn sessions_of(project: &Project) -> usize {
    project.sessions.len() + project.own.len()
}

fn open_project(at: usize, project: &Project, view: &View, on: &OnAction) -> impl IntoElement {
    let own = project.own.iter().map(|session| {
        let row = SessionRow {
            glyph: "○".into(),
            color: TEXT_MUTED,
            name: session.name.clone().into(),
            status: if session.busy { "working" } else { "idle" }.into(),
            item: "".into(),
            busy: session.busy,
            active: session.active,
        };
        let project = session.project.clone();
        let opens = match session.kind {
            OwnKind::Conversation => ShellAction::OpenSession(project, session.id),
            OwnKind::Terminal => ShellAction::OpenOwn(project, Command::FocusTerminal),
        };
        (opens, row)
    });
    let items = project.sessions.iter().map(|session| {
        let open = ShellAction::OpenItem(session.item.clone());
        (open, row_of(session, view.items_show))
    });
    let sessions = own
        .chain(items)
        .enumerate()
        .map(|(row, (action, session))| {
            said(
                SharedString::from(format!("session-tip-{at}-{row}")),
                format!("Open the session: {}", session.name),
                acts(
                    SharedString::from(format!("session-{at}-{row}")),
                    on,
                    action,
                    Feel::Fitted(RADIUS_CONTROL),
                    session_row(&session),
                ),
            )
        });
    let link = |id: &'static str, action, label, trail, tip: &'static str| {
        said(
            (label, at),
            tip,
            acts(
                (id, at),
                on,
                action,
                Feel::Fitted(RADIUS_CONTROL),
                link_row(label, trail, 8.0),
            ),
        )
    };
    let rows = div()
        .child(
            div()
                .my(px(2.0))
                .px(px(6.0))
                .child(spaced_label("SESSIONS")),
        )
        .children(sessions)
        .when(
            project.sessions.is_empty() && project.own.is_empty(),
            |rows| {
                rows.child(
                    div()
                        .px(px(26.0))
                        .py(px(4.0))
                        .text_size(px(LABEL_SIZE))
                        .text_color(rgb(TEXT_MUTED))
                        .debug_selector(|| "no-sessions".into())
                        .child("No sessions yet"),
                )
            },
        )
        .child(
            // Side by side: a press that lay over New session would take the
            // project off with the same click.
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(div().flex_1().min_w(px(0.0)).child(said(
                    ("new-session-tip", at),
                    "Start a blank session; the others stay",
                    acts(
                        ("new-session", at),
                        on,
                        ShellAction::NewSession(project.key.clone()),
                        Feel::Fitted(RADIUS_CONTROL),
                        new_session(),
                    ),
                )))
                .child(remove_press(at, project.key.clone(), on)),
        )
        .child(
            div()
                .mx(px(6.0))
                .mb(px(4.0))
                .border_t_1()
                .border_color(rgb(BORDER)),
        )
        .child(link(
            "project-agents",
            ShellAction::OpenLibrary(Kind::Agents(project.key.clone())),
            "Agents",
            Trail::Count(project.agents),
            "The agents of this project",
        ))
        .child(link(
            "project-skills",
            ShellAction::OpenLibrary(Kind::Skills(project.key.clone())),
            "Skills",
            project.skills.map_or(Trail::Bare, Trail::Count),
            "The skills in this project's folder",
        ))
        .child(link(
            "project-factory",
            ShellAction::OpenFactory(project.key.clone()),
            "Factory",
            Trail::Onward,
            "This project's factory line",
        ));
    let card = project_card(
        said(
            ("project-tip", at),
            format!("Fold {}", project.name),
            acts(
                ("project", at),
                on,
                ShellAction::ToggleProject(project.key.clone()),
                Feel::Fitted(CARD_RADIUS - 6.0),
                project_header(
                    project.name.clone().into(),
                    project.branch.clone().map(Into::into),
                ),
            ),
        ),
        rows,
    );
    div().flex_shrink_0().group(OPEN_PROJECT).child(card)
}

fn row_of(session: &Session, items_show: bool) -> SessionRow {
    let (glyph, status, color) = state_parts(session.state, session.usage_limit);
    SessionRow {
        glyph: glyph.into(),
        // The sidebar's live dot is one gold darker than the lists'.
        color: if color == GOLD400 { GOLD500 } else { color },
        name: agent_name(&session.agent).to_string().into(),
        status: status.into(),
        item: format!("#{}", session.item.issue).into(),
        // The states in which a worker is executing: the loader takes the glyph's place.
        busy: matches!(
            session.state,
            Some(ItemState::Building | ItemState::Verifying)
        ),
        active: session.selected && items_show,
    }
}

/// The frames' three projects.
pub(crate) fn preview() -> View {
    let session = |repo: &str, issue, agent: &str, state| Session {
        agent: agent.into(),
        item: ItemRef {
            owner: "masoudghanbarii".into(),
            repo: repo.into(),
            issue,
        },
        state: Some(state),
        usage_limit: false,
        selected: issue == 131,
    };
    let closed = |name: &str, sessions: Vec<Session>| Project {
        key: name.into(),
        name: name.into(),
        branch: None,
        open: false,
        sessions,
        own: Vec::new(),
        agents: 0,
        skills: None,
    };
    let queued = |repo: &str, issue| session(repo, issue, "codex", ItemState::Queued);
    View {
        projects: vec![
            Project {
                branch: Some("master".into()),
                open: true,
                agents: 5,
                skills: Some(12),
                ..closed(
                    "spiral",
                    vec![
                        session("spiral", 131, "claude-opus", ItemState::Building),
                        session("spiral", 140, "codex", ItemState::Verifying),
                        session("spiral", 122, "opencode-glm", ItemState::Queued),
                        session("spiral", 118, "deepseek-flash", ItemState::Merged),
                    ],
                )
            },
            closed(
                "nyx-protocol",
                (1..=3).map(|at| queued("nyx-protocol", at)).collect(),
            ),
            closed("website", vec![queued("website", 1)]),
        ],
        items_show: true,
        ..View::default()
    }
}

/// Snapshot subject: the sidebar under the title bar.
pub struct Preview;

impl Render for Preview {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        crate::shell::framed_screen(None, div())
    }
}

#[cfg(test)]
mod tests {
    use super::{preview, row_of};
    use spiral_core::state::ItemState;

    #[test]
    fn a_session_is_active_only_while_the_work_items_show() {
        let view = preview();
        let session = &view.projects[0].sessions[0];
        assert!(row_of(session, true).active);
        assert!(!row_of(session, false).active);
    }

    #[test]
    fn a_work_item_row_is_busy_only_while_a_worker_executes() {
        let mut session = preview().projects[0].sessions[0].clone();
        for state in [ItemState::Building, ItemState::Verifying] {
            session.state = Some(state);
            assert!(row_of(&session, true).busy, "{state:?}");
        }
        for state in [
            None,
            Some(ItemState::Planning),
            Some(ItemState::Queued),
            Some(ItemState::ReviewPending),
            Some(ItemState::AwaitingInput),
            Some(ItemState::Interrupted),
            Some(ItemState::Stopped),
            Some(ItemState::Merged),
        ] {
            session.state = state;
            assert!(!row_of(&session, true).busy, "{state:?}");
        }
    }
}
