//! The Projects sidebar's view model: every project the desk knows, its
//! sessions and what its folder holds.
//!
//! A project is one repository. A session is an agent on one of its work
//! items, so it belongs to that project and to no other. Only agents,
//! skills and factory templates are shared between projects.

use std::collections::{BTreeMap, BTreeSet};

use crate::app::AppState;
use crate::desk::{agent_of, live_run, repo_of, shelved, state_now, usage_limited, Desk};
use crate::span::{ts_key, ItemRef};
use crate::state::ItemState;

/// What the folder of a project on this machine holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectFolder {
    pub path: String,
    /// `None` on a detached head.
    pub branch: Option<String>,
    pub skills: usize,
    /// The folder is not there any more; nothing can run in it.
    pub missing: bool,
}

/// One session, ready to paint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub agent: String,
    pub item: ItemRef,
    pub state: Option<ItemState>,
    pub usage_limit: bool,
    /// The item the window has selected.
    pub selected: bool,
}

/// What a session without a work item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnKind {
    Conversation,
    Terminal,
}

/// A conversation or Terminal of the window, once it has something in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnSession {
    /// The project it belongs to.
    pub project: String,
    /// Which of the window's conversations it is.
    pub id: u64,
    pub kind: OwnKind,
    pub name: String,
    pub busy: bool,
    /// Its screen shows.
    pub active: bool,
}

/// Why no session can start in a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoStart {
    /// The folders are still being read.
    Looking,
    /// The project has no folder on this machine.
    NoFolder,
    /// A session of the project the window is in is still at work.
    Busy,
}

/// Whether the window may go to `project`: not while a session is at work in
/// the one it is in.
pub fn may_enter(desk: &Desk, project: &str) -> Result<(), NoStart> {
    let elsewhere = desk.place.as_deref() != Some(project);
    if elsewhere && desk.own.iter().any(|session| session.busy) {
        return Err(NoStart::Busy);
    }
    Ok(())
}

/// Whether a session can start in `project`.
pub fn may_start(desk: &Desk, project: &str) -> Result<(), NoStart> {
    match desk
        .folders
        .get(project)
        .is_some_and(|folder| !folder.missing)
    {
        true => may_enter(desk, project),
        false if desk.folders_read => Err(NoStart::NoFolder),
        false => Err(NoStart::Looking),
    }
}

/// Move what is kept under each old key to its new one, all at once, so that
/// two keys that changed places do not write over each other.
pub fn rekey<T>(kept: &mut BTreeMap<String, T>, renamed: &[(String, String)]) {
    let moved: Vec<_> = renamed
        .iter()
        .filter_map(|(old, new)| Some((new.clone(), kept.remove(old)?)))
        .collect();
    kept.extend(moved);
}

/// Take in the folders found. `home`, the project of the first folder added,
/// is the place until another is entered. A folder can get another key, when
/// its remote changes or the work items spell it otherwise: the old and new
/// keys then come back, for what is kept under them.
pub fn take_folders(
    desk: &mut Desk,
    found: BTreeMap<String, ProjectFolder>,
    home: Option<String>,
) -> Vec<(String, String)> {
    // By folder: a key can pass from one folder to another.
    let renamed: Vec<(String, String)> = desk
        .folders
        .iter()
        .filter_map(|(old, folder)| {
            let same = found.iter().find(|(_, new)| new.path == folder.path)?;
            (same.0 != old).then(|| (old.clone(), same.0.clone()))
        })
        .collect();
    desk.folders = found;
    desk.folders_read = true;
    if let Some((_, new)) = renamed
        .iter()
        .find(|(old, _)| desk.place.as_ref() == Some(old))
    {
        desk.place = Some(new.clone());
    }
    rekey(&mut desk.open_projects, &renamed);
    desk.home = home.or_else(|| desk.home.take());
    if desk.place.is_none() {
        desk.place = desk.home.clone();
    }
    renamed
}

/// The folder new sessions work in: the one of the project the window is in.
/// `None` when that project has none any more; work meant for it must not run
/// anywhere else. `work`, the folder Spiral works in, stands in only while the
/// window is in no project.
pub fn work_folder(desk: &Desk, work: Option<String>) -> Option<String> {
    match &desk.place {
        Some(place) => desk
            .folders
            .get(place)
            .filter(|folder| !folder.missing)
            .map(|folder| folder.path.clone()),
        None => work,
    }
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
    /// The window's own, which stand before them.
    pub own: Vec<OwnSession>,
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
    // A project whose folder went away keeps its row while the window has a
    // session there.
    let own = state.desk.own.iter().map(|session| &session.project);
    for key in state.desk.folders.keys().chain(own) {
        found.entry(key.clone()).or_default();
    }
    for view in state.items.iter().filter(|view| !shelved(state, view)) {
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
            usage_limit: usage_limited(state_now(state, view), view),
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
                own: state
                    .desk
                    .own
                    .iter()
                    .filter(|session| session.project == key)
                    .cloned()
                    .collect(),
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

/// The work items of the projects a person added. A project nobody added does
/// not show, whatever the store holds.
pub fn only_added(
    items: &[crate::state::ItemView],
    folders: &BTreeMap<String, ProjectFolder>,
) -> Vec<crate::state::ItemView> {
    let added = |item: &ItemRef| {
        let repo = repo_of(item);
        folders.keys().any(|key| key.eq_ignore_ascii_case(&repo))
    };
    let kept = items
        .iter()
        .filter(|view| view.item.as_ref().is_some_and(added));
    kept.cloned().collect()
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
            missing: false,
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

    fn terminal(project: &str, busy: bool) -> OwnSession {
        OwnSession {
            id: 0,
            project: project.into(),
            kind: OwnKind::Terminal,
            name: "Terminal".into(),
            busy,
            active: false,
        }
    }

    #[test]
    fn a_project_keeps_its_row_and_own_sessions_without_a_folder() {
        let mut state = state();
        state.desk.own = vec![terminal("o/gone", false), terminal("o/spiral", false)];
        let own: Vec<_> = projects(&state)
            .iter()
            .map(|project| (project.name.clone(), project.own.len()))
            .collect();
        let row = |name: &str, own| (name.to_string(), own);
        assert_eq!(own, [row("gone", 1), row("Nyx", 0), row("spiral", 1)]);
    }

    #[test]
    fn the_place_follows_its_folder_to_another_key() {
        let mut desk = Desk::default();
        let found = |key: &str| {
            let folder = ProjectFolder {
                path: "/w".into(),
                ..Default::default()
            };
            BTreeMap::from([(key.to_string(), folder)])
        };
        let home = |key: &str| Some(key.to_string());
        let moved = |from: &str, to: &str| vec![(from.to_string(), to.to_string())];
        assert!(take_folders(&mut desk, found("O/Eight"), home("O/Eight")).is_empty());
        let renamed = take_folders(&mut desk, found("o/eight"), home("o/eight"));
        assert_eq!(renamed, moved("O/Eight", "o/eight"));
        assert_eq!(work_folder(&desk, None), Some("/w".into()));
        desk.place = home("o/other");
        assert!(!take_folders(&mut desk, found("w"), home("w")).is_empty());
        assert_eq!(desk.place, home("o/other"), "entered, so it stays");
        desk.place = home("w");
        let other = ProjectFolder {
            path: "/x".into(),
            missing: true,
            ..Default::default()
        };
        let next = BTreeMap::from([("x".to_string(), other)]);
        assert!(take_folders(&mut desk, next, home("x")).is_empty());
        assert_eq!(desk.place, home("w"), "another folder is not a rename");
        desk.place = home("x");
        assert_eq!(
            work_folder(&desk, None),
            None,
            "nothing runs in a lost folder"
        );
        assert_eq!(may_start(&desk, "x"), Err(NoStart::NoFolder));
    }

    #[test]
    fn keys_that_change_places_take_their_folders_work_with_them() {
        let mut desk = Desk::default();
        let at = |path: &str| ProjectFolder {
            path: path.into(),
            ..Default::default()
        };
        let found = |one: &str, two: &str| {
            BTreeMap::from([(one.to_string(), at("/a")), (two.to_string(), at("/b"))])
        };
        take_folders(&mut desk, found("a", "b"), None);
        desk.place = Some("b".into());
        let renamed = take_folders(&mut desk, found("b", "/b"), None);
        assert_eq!(desk.place.as_deref(), Some("/b"), "still in its folder");
        let mut kept = BTreeMap::from([("a".to_string(), 1), ("b".to_string(), 2)]);
        rekey(&mut kept, &renamed);
        assert_eq!(
            kept,
            BTreeMap::from([("b".to_string(), 1), ("/b".to_string(), 2)])
        );
    }

    #[test]
    fn a_session_starts_only_where_there_is_a_folder() {
        let mut desk = Desk::default();
        assert_eq!(may_start(&desk, "o/a"), Err(NoStart::Looking));
        assert_eq!(work_folder(&desk, Some("/w".into())), Some("/w".into()));
        desk.folders_read = true;
        assert_eq!(may_start(&desk, "o/a"), Err(NoStart::NoFolder));
        let folder = ProjectFolder {
            path: "/w/a".into(),
            ..Default::default()
        };
        desk.folders.insert("o/a".into(), folder);
        assert_eq!(may_start(&desk, "o/a"), Ok(()));
        desk.place = Some("o/b".into());
        assert_eq!(
            work_folder(&desk, Some("/w".into())),
            None,
            "never the folder around it"
        );
        desk.own = vec![terminal("o/b", true)];
        assert_eq!(may_start(&desk, "o/a"), Err(NoStart::Busy));
        assert_eq!(may_enter(&desk, "o/b"), Ok(()));
    }

    #[test]
    fn a_session_goes_by_its_agents_maker() {
        assert_eq!(agent_name("claude-opus-5-5"), "Claude");
        assert_eq!(agent_name("opencode-glm"), "OpenCode");
        assert_eq!(agent_name("home-made"), "home-made");
    }
}
