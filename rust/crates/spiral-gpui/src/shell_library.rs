//! The window's side of the sidebar's lists (matrix W15, W16, W18, W19).

use std::path::PathBuf;

use spiral_core::projects;
use spiral_gpui::library::{self, Act, Entry, Kind, Listing};
use spiral_gpui::screens::library::View;
use spiral_gpui::session::Act as SessionAct;
use spiral_gpui::shell::ShellAction;

use super::{Context, KeyDownEvent, Screen, Shell, Window};

#[derive(Default)]
pub(super) struct Shown {
    kind: Option<Kind>,
    pub view: View,
    pub scroll: gpui::ScrollHandle,
}

impl Shown {
    /// The list last opened.
    pub(super) fn kind(&self) -> Option<&Kind> {
        self.kind.as_ref()
    }
}

impl Shell {
    fn added_folders(&self) -> Vec<(String, PathBuf)> {
        self.state
            .desk
            .folders
            .iter()
            .filter(|(_, folder)| !folder.missing)
            .map(|(key, folder)| (key.clone(), PathBuf::from(&folder.path)))
            .collect()
    }

    /// Read a list from disk and show it.
    pub(super) fn open_library(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
        self.library.view = self.read_library(&kind);
        self.library.kind = Some(kind);
        self.library.scroll = Default::default();
        self.show(Screen::Library, window, cx);
    }

    fn read_library(&self, kind: &Kind) -> View {
        let folder = |key: &str| {
            let folders = self.added_folders().into_iter();
            folders
                .into_iter()
                .find(|(one, _)| one == key)
                .map(|one| one.1)
                .ok_or_else(|| format!("There is no folder for {key} on this Mac."))
        };
        let missing = |why| Listing {
            rows: Vec::new(),
            problems: vec![why],
        };
        match kind {
            Kind::Agents(key) => {
                let read = folder(key).and_then(|dir| library::agents(&self.home, key, &dir));
                let mut list = match read {
                    Ok(rows) => Listing {
                        rows,
                        problems: Vec::new(),
                    },
                    Err(why) => missing(why),
                };
                list.rows.extend(self.at_work(key));
                View {
                    title: format!("Agents of {key}"),
                    about: "Who can be asked here, and who has worked on its items.".into(),
                    empty: "No agent yet. Install Claude Code, Codex or OpenCode, or name one \
                            in agents.toml."
                        .into(),
                    list,
                    selected: 0,
                }
            }
            Kind::Skills(key) => View {
                title: format!("Skills of {key}"),
                about: "Read from .claude, .agents and .opencode in the project's folder.".into(),
                empty: "No skills here. A skill is a folder with a SKILL.md, for example \
                        .claude/skills/ship/SKILL.md."
                    .into(),
                list: match folder(key) {
                    Ok(dir) => library::project_skills(key, &dir),
                    Err(why) => missing(why),
                },
                selected: 0,
            },
            Kind::SharedAgents => View {
                title: "Shared agents".into(),
                about: "The agents every project has, and each project's own.".into(),
                empty: "No agent yet. Install Claude Code, Codex or OpenCode, or name one in \
                        agents.toml."
                    .into(),
                list: library::shared_agents(&self.home, &self.added_folders()),
                selected: 0,
            },
            Kind::SharedSkills => View {
                title: "Shared skills".into(),
                about: "Your own skills, and each project's.".into(),
                empty: "No skills yet. A skill is a folder with a SKILL.md, for example \
                        ~/.claude/skills/ship/SKILL.md."
                    .into(),
                list: library::shared_skills(self.user_home.as_deref(), &self.added_folders()),
                selected: 0,
            },
        }
    }

    /// The agents on the project's work items.
    fn at_work(&self, key: &str) -> Vec<Entry> {
        let found = projects::projects(&self.state).into_iter();
        let sessions = found
            .filter(|project| project.key == key)
            .flat_map(|project| project.sessions);
        let mut names: Vec<String> = sessions.map(|session| session.agent).collect();
        names.sort();
        names.dedup();
        names
            .into_iter()
            .map(|name| Entry {
                section: "On work items".into(),
                detail: "Has a session on a work item".into(),
                act: Act::WorkOf(name.clone()),
                name,
            })
            .collect()
    }

    /// What a row, or a search's pick, does.
    pub(super) fn library_act(&mut self, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        match act {
            Act::UseAgent(project, name) => {
                let Some(project) = project.or_else(|| self.state.desk.place.clone()) else {
                    self.toast = Some((
                        "Open a project first".into(),
                        "An agent talks in one project.",
                    ));
                    return;
                };
                if self.enter(&project, true, cx) {
                    self.show(Screen::NewConversation, window, cx);
                    self.session_act(SessionAct::PickAgent(Some(name)), window, cx);
                }
            }
            Act::Reveal(path) => match path.exists() {
                true => cx.reveal_path(&path),
                false => {
                    self.toast = Some((
                        format!("{} is not there any more", path.display()),
                        "Open the list again.",
                    ))
                }
            },
            Act::WorkOf(name) => self.act(ShellAction::OpenAgent(name), window, cx),
        }
    }

    /// ↑ and ↓ choose a row, ⏎ presses its button, esc goes back.
    pub(super) fn library_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if event.keystroke.modifiers.modified() {
            return false;
        }
        let view = &mut self.library.view;
        let last = view.list.rows.len().saturating_sub(1);
        match event.keystroke.key.as_str() {
            "up" => view.selected = view.selected.saturating_sub(1),
            "down" => view.selected = (view.selected + 1).min(last),
            "enter" => {
                if let Some(act) = view.list.rows.get(view.selected).map(|row| row.act.clone()) {
                    self.library_act(act, window, cx);
                }
            }
            "escape" => self.show(self.session, window, cx),
            _ => return false,
        }
        // The rows stand after the title and what did not read.
        let view = &self.library.view;
        let before = 1 + view.list.problems.len();
        self.library.scroll.scroll_to_item(before + view.selected);
        cx.notify();
        true
    }
}
