//! The window's side of [`history`]: what is on screen goes to disk a moment
//! after it changed and at the end, and comes back when the window opens.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use spiral_core::projects::ProjectFolder;

use spiral_gpui::history::{self, Project, Projects};
use spiral_gpui::prefs::{self, Choice, Switch};

use super::{Away, Context, Parked, Shell, Task, TERMINAL_TAB};

/// How long changes gather before they are written.
const GATHER: Duration = Duration::from_millis(700);

#[derive(Default)]
pub(super) struct Keeper {
    /// The file was read, so it may be written.
    open: bool,
    /// The person chose not to have the sessions put back at the start.
    skip: bool,
    /// Projects read whose folder is not there; they are kept as they were.
    unplaced: Projects,
    last: Projects,
    task: Option<Task<()>>,
}

/// The project here now that a kept entry belongs to: the one of its folder,
/// else the one of its name.
fn home_of(folders: &BTreeMap<String, ProjectFolder>, old: &str, kept: &Project) -> Option<String> {
    let same = folders.iter().find(|(_, new)| new.path == kept.folder);
    same.map(|(key, _)| key.clone())
        .or_else(|| folders.contains_key(old).then(|| old.to_string()))
}

/// `new` after `old`: every conversation, block and command of both. Of what
/// was typed and not sent, the newer words hold.
fn joined(mut old: Project, new: Project) -> Project {
    let before = old.conversations.len();
    old.conversations.extend(new.conversations);
    old.current = new.current.map(|at| at + before).or(old.current);
    if new.order.contains(&None) {
        old.order.retain(Option::is_some);
    }
    let moved = new.order.into_iter().map(|at| at.map(|at| at + before));
    old.order.extend(moved);
    old.folder = new.folder;
    if !new.prompt.is_empty() {
        old.prompt = new.prompt;
    }
    if !new.command_line.is_empty() {
        old.command_line = new.command_line;
    }
    old.terminal.followed_by(new.terminal);
    old.commands.extend(new.commands);
    old
}

impl Shell {
    /// Read what was kept. A file that does not read is left as it is.
    pub(super) fn read_history(&mut self) {
        match history::read(&self.home) {
            Ok(kept) => {
                self.keeper.skip = !prefs::on(Switch::Restore);
                self.keeper.last = kept.clone();
                self.keeper.unplaced = kept;
                self.keeper.open = true;
            }
            Err(why) => {
                self.toast = Some((
                    why,
                    "It is left as it is. Sessions are not kept until it reads.",
                ));
            }
        }
    }

    /// Put back what was kept for each project whose folder is here now.
    pub(super) fn place_history(&mut self) {
        // What was kept stays in the file until new work replaces it.
        if self.keeper.skip {
            return;
        }
        let folders = &self.state.desk.folders;
        let found: Vec<(String, String)> = self
            .keeper
            .unplaced
            .iter()
            .filter_map(|(old, kept)| Some((old.clone(), home_of(folders, old, kept)?)))
            .collect();
        for (old, key) in found {
            if let Some(kept) = self.keeper.unplaced.remove(&old) {
                self.place_project(&old, key, kept);
            }
        }
    }

    fn place_project(&mut self, old: &str, key: String, mut kept: Project) {
        match prefs::picked(Choice::Folder) {
            "previous" => {}
            _ => kept.terminal.forget_folder(),
        }
        // The drafts say what is unsent: they are kept whether or not sessions
        // are restored, and a sent prompt leaves them.
        if let Some(drafts) = &self.drafts {
            // A renamed project's draft still stands under its old name.
            let draft = drafts.get(&key).or_else(|| drafts.get(old));
            kept.prompt = draft.cloned().unwrap_or_default();
        }
        let here = self.state.desk.place.as_ref() == Some(&key);
        let mut current = None;
        let mut ids = Vec::new();
        for (at, talk) in kept.conversations.into_iter().enumerate() {
            self.talks += 1;
            ids.push(self.talks);
            if kept.current == Some(at) {
                current = Some((talk, self.talks));
            } else {
                let (project, id) = (key.clone(), self.talks);
                self.parked.push(Parked { project, id, talk });
            }
        }
        let order: Vec<u64> = kept
            .order
            .iter()
            .filter_map(|at| match at {
                Some(at) => ids.get(*at).copied(),
                None => Some(TERMINAL_TAB),
            })
            .collect();
        if !order.is_empty() {
            self.tab_order.set(&key, order);
        }
        // A blank talk that gets its first words is the newest one.
        self.talks += 1;
        let blank = self.talks;
        if here {
            if self.talk.is_empty() {
                match current {
                    Some((talk, id)) => (self.talk, self.talk_id) = (talk, id),
                    None => self.talk_id = blank,
                }
            } else if let Some((talk, id)) = current {
                let project = key;
                self.parked.push(Parked { project, id, talk });
            }
            if self.blocks.is_empty() && self.history.is_empty() {
                self.blocks = kept.terminal;
                self.history = kept.commands;
            }
            if self.prompt.is_empty() {
                self.prompt = kept.prompt;
            }
            if self.command_line.is_empty() {
                self.command_line = kept.command_line;
            }
            return;
        }
        let (talk, talk_id) = match current {
            Some(current) => current,
            None => (Default::default(), blank),
        };
        let away = Away {
            talk,
            talk_id,
            blocks: kept.terminal,
            folder_tree: None,
            prompt: kept.prompt,
            command_line: kept.command_line,
            history: kept.commands,
        };
        self.away.insert(key, away);
    }

    /// What is on screen and behind it, as it goes to disk.
    fn history_now(&self) -> Projects {
        let mut live = Projects::new();
        for (key, folder) in &self.state.desk.folders {
            let here = self.state.desk.place.as_ref() == Some(key);
            let away = self.away.get(key);
            let mut talks: Vec<_> = self
                .parked
                .iter()
                .filter(|one| one.project == *key)
                .map(|one| (one.id, &one.talk))
                .collect();
            let mut current = None;
            let on_screen = if here {
                Some((self.talk_id, &self.talk))
            } else {
                away.map(|away| (away.talk_id, &away.talk))
            };
            if let Some((id, talk)) = on_screen.filter(|(_, talk)| !talk.is_empty()) {
                talks.push((id, talk));
                current = Some(id);
            }
            talks.sort_by_key(|(id, _)| *id);
            let current = current.and_then(|id| talks.iter().position(|one| one.0 == id));
            let moved = self.tab_order.of(key).unwrap_or_default();
            let order = moved
                .iter()
                .filter_map(|id| match *id == TERMINAL_TAB {
                    true => Some(None),
                    false => talks.iter().position(|one| one.0 == *id).map(Some),
                })
                .collect();
            let mut kept = Project {
                order,
                folder: folder.path.clone(),
                conversations: talks.into_iter().map(|(_, talk)| talk.clone()).collect(),
                current,
                ..Project::default()
            };
            if here {
                kept.prompt = self.prompt.clone();
                kept.command_line = self.command_line.clone();
                kept.terminal = self.blocks.clone();
                kept.commands = self.history.clone();
            } else if let Some(away) = away {
                kept.prompt = away.prompt.clone();
                kept.command_line = away.command_line.clone();
                kept.terminal = away.blocks.clone();
                kept.commands = away.history.clone();
            }
            if !kept.is_empty() {
                live.insert(key.clone(), kept);
            }
        }
        self.over_unplaced(live)
    }

    /// The new work beside what was kept and not put back. Where both are of
    /// one project the new follows the old, so nothing kept is written over.
    fn over_unplaced(&self, live: Projects) -> Projects {
        let folders = &self.state.desk.folders;
        let mut all = self.keeper.unplaced.clone();
        let mut older: Projects = Projects::new();
        for (old, kept) in &self.keeper.unplaced {
            let Some(key) = home_of(folders, old, kept).filter(|key| live.contains_key(key)) else {
                continue;
            };
            all.remove(old);
            let joined = match older.remove(&key) {
                Some(first) => joined(first, kept.clone()),
                None => kept.clone(),
            };
            older.insert(key, joined);
        }
        for (key, new) in live {
            let new = match older.remove(&key) {
                Some(old) => joined(old, new),
                None => new,
            };
            all.insert(key, new);
        }
        all
    }

    /// Something that is kept may have changed: write it in a moment.
    pub(super) fn keep_history(&mut self, cx: &mut Context<Self>) {
        if !self.keeper.open || self.keeper.task.is_some() {
            return;
        }
        self.keeper.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(GATHER).await;
            let Ok(Some((home, now))) = this.update(cx, |this, _| this.history_due()) else {
                return;
            };
            let (written, now) = cx
                .background_executor()
                .spawn(async move { (history::write(&home, &now), now) })
                .await;
            let _ = this.update(cx, |this, cx| this.history_written(written, now, cx));
        }));
    }

    /// What to write, when it differs from what was written last.
    fn history_due(&mut self) -> Option<(PathBuf, Projects)> {
        let now = self.history_now();
        if now == self.keeper.last {
            self.keeper.task = None;
            return None;
        }
        Some((self.home.clone(), now))
    }

    fn history_written(
        &mut self,
        written: Result<(), String>,
        now: Projects,
        cx: &mut Context<Self>,
    ) {
        self.keeper.task = None;
        match written {
            Ok(()) => {
                self.keeper.last = now;
                // What changed while it was written.
                if self.history_now() != self.keeper.last {
                    self.keep_history(cx);
                }
            }
            // The next change tries again.
            Err(why) => {
                self.toast = Some((why, "The sessions were not kept."));
                cx.notify();
            }
        }
    }

    /// Write now: the app is about to end.
    pub(super) fn flush_history(&mut self) {
        if !self.keeper.open {
            return;
        }
        self.keeper.task = None;
        let now = self.history_now();
        if now != self.keeper.last && history::write(&self.home, &now).is_ok() {
            self.keeper.last = now;
        }
    }
}
