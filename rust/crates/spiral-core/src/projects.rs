//! The Projects sidebar's view model: every project the desk knows, its
//! sessions and what its folder holds.
//!
//! A project is one repository. A session is an agent on one of its work
//! items, so it belongs to that project and to no other. Only agents,
//! skills and factory templates are shared between projects.

use std::collections::{BTreeMap, BTreeSet};

use crate::app::AppState;
use crate::desk::{agent_of, live_run, repo_of, state_now};
use crate::span::{ts_key, ItemRef};
use crate::state::ItemState;

/// What the folder of a project on this machine holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectFolder {
    pub path: String,
    /// `None` on a detached head.
    pub branch: Option<String>,
    pub skills: usize,
}

/// One session, ready to paint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub agent: String,
    pub item: ItemRef,
    pub state: Option<ItemState>,
    /// The item the window has selected.
    pub selected: bool,
}

/// One project, ready to paint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// `owner/repo`, or the folder's name when it has no remote.
    pub key: String,
    pub name: String,
    pub branch: Option<String>,
    pub open: bool,
    /// Live sessions first, then the newest.
    pub sessions: Vec<Session>,
    pub agents: usize,
    /// `None` when the project has no folder on this machine.
    pub skills: Option<usize>,
}

/// The name a session goes by: the agent's maker, not its model.
pub fn agent_name(agent: &str) -> &str {
    const MAKERS: [(&str, &str); 5] = [
        ("claude", "Claude"),
        ("codex", "Codex"),
        ("gpt", "Codex"),
        ("opencode", "OpenCode"),
        ("deepseek", "DeepSeek"),
    ];
    let lowered = agent.to_ascii_lowercase();
    MAKERS
        .iter()
        .find(|(prefix, _)| lowered.starts_with(prefix))
        .map_or(agent, |(_, name)| name)
}

/// Every project whose name holds the sidebar's search, by name. One whose
/// row was not clicked is open while it holds the selected item, or, with
/// nothing selected, while new sessions start in it.
pub fn projects(state: &AppState) -> Vec<Project> {
    /// Live, then its last word.
    type Rank = (bool, Option<(u64, u64, u64, u64, u64, u64, u64)>);
    let mut found: BTreeMap<String, Vec<(Rank, Session)>> = BTreeMap::new();
    for key in state.desk.folders.keys() {
        found.entry(key.clone()).or_default();
    }
    for view in &state.items {
        let Some(item) = &view.item else { continue };
        let sessions = found.entry(repo_of(item)).or_default();
        let live = live_run(state, item).is_some();
        let agent = match agent_of(state, view) {
            Some(agent) => agent,
            None if live => "agent".to_string(),
            None => continue,
        };
        let session = Session {
            agent,
            item: item.clone(),
            state: state_now(state, view),
            selected: state.selected.as_ref() == Some(item),
        };
        let last = view.last_ts.as_deref().and_then(ts_key);
        sessions.push(((live, last), session));
    }
    let needle = state.desk.project_query.trim().to_lowercase();
    let mut projects: Vec<_> = found
        .into_iter()
        .filter(|(key, _)| name_of(key).to_lowercase().contains(&needle))
        .map(|(key, mut ranked)| {
            ranked.sort_by(|(a, _), (b, _)| b.cmp(a));
            // Every live run is a session; of an agent's settled items only
            // the newest is one, or a year of history would fill the list.
            let mut seen = BTreeSet::new();
            let sessions: Vec<_> = ranked
                .into_iter()
                .filter(|((live, _), session)| seen.insert(session.agent.clone()) || *live)
                .map(|(_, session)| session)
                .collect();
            let folder = state.desk.folders.get(&key);
            let in_use = match &state.selected {
                Some(item) => repo_of(item) == key,
                None => state.desk.place.as_ref() == Some(&key),
            };
            Project {
                name: name_of(&key).to_string(),
                branch: folder.and_then(|folder| folder.branch.clone()),
                open: state
                    .desk
                    .open_projects
                    .get(&key)
                    .copied()
                    .unwrap_or(in_use),
                agents: seen.len(),
                skills: folder.map(|folder| folder.skills),
                sessions,
                key,
            }
        })
        .collect();
    projects.sort_by_key(|project| project.name.to_lowercase());
    projects
}

/// The repositories of the work items, by name: the projects to look for on
/// this machine.
pub fn known(state: &AppState) -> Vec<String> {
    let items = state.items.iter().filter_map(|view| view.item.as_ref());
    let keys: BTreeSet<_> = items.map(repo_of).collect();
    keys.into_iter().collect()
}

fn name_of(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{update, Msg};
    use crate::desk::{DaemonSnapshot, DeskMsg, LiveRun};
    use crate::state::ItemView;

    fn item(repo: &str, issue: u64) -> ItemRef {
        ItemRef {
            owner: "o".into(),
            repo: repo.into(),
            issue,
        }
    }

    fn view(item: ItemRef, agent: &str, state: ItemState, ts: &str) -> ItemView {
        ItemView {
            item: Some(item),
            state: Some(state),
            agent: (!agent.is_empty()).then(|| agent.to_string()),
            last_ts: Some(ts.into()),
            ..Default::default()
        }
    }

    fn state() -> AppState {
        let mut state = AppState {
            now: 1_798_113_600,
            items: vec![
                view(
                    item("spiral", 1),
                    "codex",
                    ItemState::Merged,
                    "2026-12-20T09:00:00Z",
                ),
                view(
                    item("spiral", 2),
                    "codex",
                    ItemState::Merged,
                    "2026-12-22T09:00:00Z",
                ),
                view(
                    item("spiral", 3),
                    "claude-opus",
                    ItemState::Building,
                    "2026-12-21T09:00:00Z",
                ),
                view(
                    item("spiral", 4),
                    "claude-opus",
                    ItemState::Building,
                    "2026-12-19T09:00:00Z",
                ),
                view(
                    item("spiral", 5),
                    "",
                    ItemState::Seen,
                    "2026-12-23T09:00:00Z",
                ),
                view(
                    item("Nyx", 6),
                    "codex",
                    ItemState::Queued,
                    "2026-12-23T09:00:00Z",
                ),
            ],
            ..Default::default()
        };
        state.desk.daemon = Some(DaemonSnapshot {
            live: [3, 4]
                .map(|issue| LiveRun {
                    item: item("spiral", issue),
                    run: issue,
                    started: 1_798_113_000,
                    agent: None,
                })
                .to_vec(),
            queue: vec![],
        });
        state
    }

    #[test]
    fn a_session_belongs_to_one_project() {
        let found = projects(&state());
        let names: Vec<_> = found.iter().map(|project| project.name.as_str()).collect();
        assert_eq!(names, ["Nyx", "spiral"]);
        for project in &found {
            assert!(project
                .sessions
                .iter()
                .all(|session| project.key == format!("o/{}", session.item.repo)));
        }
    }

    #[test]
    fn every_live_run_shows_and_of_the_rest_an_agents_newest() {
        let found = projects(&state());
        let issues: Vec<_> = found[1].sessions.iter().map(|s| s.item.issue).collect();
        assert_eq!(issues, [3, 4, 2]);
        assert_eq!(found[1].agents, 2);
    }

    #[test]
    fn the_selected_items_project_is_open_until_a_click_says_otherwise() {
        let mut state = state();
        state.selected = Some(item("spiral", 3));
        let open = |state: &AppState| projects(state).iter().map(|p| p.open).collect::<Vec<_>>();
        assert_eq!(open(&state), [false, true]);
        let toggle = |key: &str| Msg::Desk(DeskMsg::ToggleProject(key.into()));
        drop(update(&mut state, toggle("o/spiral")));
        drop(update(&mut state, toggle("o/Nyx")));
        assert_eq!(open(&state), [true, false]);
        drop(update(&mut state, toggle("o/Nyx")));
        assert_eq!(open(&state), [false, false]);
    }

    #[test]
    fn a_folder_gives_its_project_a_branch_and_skills() {
        let mut state = state();
        let folder = ProjectFolder {
            path: "/work/website".into(),
            branch: Some("main".into()),
            skills: 12,
        };
        state.desk.folders = [("o/website".to_string(), folder)].into();
        state.desk.project_query = " WEB".into();
        let found = projects(&state);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].branch.as_deref(), Some("main"));
        assert_eq!((found[0].skills, found[0].agents), (Some(12), 0));
        assert!(!found[0].open);
        state.desk.place = Some("o/website".into());
        assert!(projects(&state)[0].open, "new sessions start here");
    }

    #[test]
    fn a_session_goes_by_its_agents_maker() {
        assert_eq!(agent_name("claude-opus-5-5"), "Claude");
        assert_eq!(agent_name("opencode-glm"), "OpenCode");
        assert_eq!(agent_name("home-made"), "home-made");
    }
}
