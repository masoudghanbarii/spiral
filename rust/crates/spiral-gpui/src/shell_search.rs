//! The title bar's search box (matrix W1): sessions, agents and files of the
//! project the window is in, and the work items.

use std::path::PathBuf;

use spiral_gpui::library::{self, Act};
use spiral_gpui::shell::{palette_items, PaletteAction, ShellAction};

use super::{Context, PaletteMode, SharedString, Shell, Window};

const SESSIONS: usize = 4;
const AGENTS: usize = 3;
const ITEMS: usize = 3;
/// The palette does not scroll.
const ROWS: usize = 12;

type Row = (SharedString, SharedString, PaletteAction);

/// What was read for the search that is open.
#[derive(Default)]
pub(super) struct Found {
    dir: PathBuf,
    files: Vec<String>,
    /// The folder has been read, or could not be.
    pub(super) read: bool,
    agents: Vec<String>,
}

impl Shell {
    /// Open the search, on the words the work items are filtered by.
    pub(super) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.state.filter.query.clone();
        self.state.desk.own = self.own_sessions();
        self.open_palette(window, cx);
        self.palette_mode = PaletteMode::Search;
        self.palette_query = query;
        self.read_found(cx);
    }

    /// Open the project's files, or close them if they are open.
    pub(super) fn toggle_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette_open && self.palette_mode == PaletteMode::Files {
            self.close_palette();
            return cx.notify();
        }
        if self.work_dir().is_none() {
            self.toast = Some((
                "No project folder".into(),
                "Add or pick a project in the sidebar.",
            ));
            return cx.notify();
        }
        self.open_palette(window, cx);
        self.palette_mode = PaletteMode::Files;
        self.read_found(cx);
    }

    pub(super) fn file_rows(&self) -> Vec<Row> {
        let needle = self.palette_query.to_lowercase();
        self.found
            .files
            .iter()
            .filter(|path| path.to_lowercase().contains(&needle))
            .take(ROWS)
            .map(|path| {
                let show = Act::Reveal(self.found.dir.join(path));
                let show = PaletteAction::Shell(ShellAction::Library(show));
                (path.clone().into(), "show in Finder".into(), show)
            })
            .collect()
    }

    /// Read the project's files and agents, off the thread that paints.
    fn read_found(&mut self, cx: &mut Context<Self>) {
        self.found = Found::default();
        let (Some(key), Some(dir)) = (self.state.desk.place.clone(), self.work_dir()) else {
            return;
        };
        self.found.dir = dir.clone();
        let home = self.home.clone();
        cx.spawn(async move |this, cx| {
            let at = dir.clone();
            let (files, agents) = cx
                .background_executor()
                .spawn(async move { (library::files(&at), library::agents(&home, &key, &at)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let open = matches!(this.palette_mode, PaletteMode::Search | PaletteMode::Files);
                if !open || this.found.dir != dir {
                    return;
                }
                this.found.read = true;
                match (files, agents) {
                    (files, Ok(agents)) => {
                        this.found.agents = agents.into_iter().map(|one| one.name).collect();
                        match files {
                            Ok(files) => this.found.files = files,
                            Err(why) => {
                                this.toast = Some((why, "Files are searched in a git folder."));
                            }
                        }
                    }
                    (files, Err(why)) => {
                        this.found.files = files.unwrap_or_default();
                        this.toast = Some((why, "The agents are not in the search."));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn search_rows(&self) -> Vec<Row> {
        let query = self.palette_query.as_str();
        let needle = query.to_lowercase();
        let has = |words: &str| words.to_lowercase().contains(&needle);
        let act = |act| PaletteAction::Shell(ShellAction::Library(act));
        let mut rows: Vec<Row> = self
            .navigation_rows()
            .into_iter()
            .filter(|(label, _, _)| has(label))
            .take(SESSIONS)
            .map(|(label, _, action)| (label, "session".into(), action))
            .collect();
        rows.extend(
            self.found
                .agents
                .iter()
                .filter(|name| has(name))
                .take(AGENTS)
                .map(|name| {
                    let use_it = act(Act::UseAgent(None, name.clone()));
                    (name.clone().into(), "agent".into(), use_it)
                }),
        );
        let items = palette_items(&self.state, query).into_iter().take(ITEMS);
        let items: Vec<Row> = items.collect();
        // Filtering is offered beside what was found, and undoing it always:
        // words that match nothing are said to match nothing.
        let found = !rows.is_empty() || !items.is_empty();
        let found = found || self.found.files.iter().any(|path| has(path));
        let offered = match needle.is_empty() {
            true => !self.state.filter.query.is_empty(),
            false => found,
        };
        let last = usize::from(offered);
        let room = ROWS.saturating_sub(rows.len() + items.len() + last);
        rows.extend(
            self.found
                .files
                .iter()
                .filter(|path| has(path))
                .take(room)
                .map(|path| {
                    let show = act(Act::Reveal(self.found.dir.join(path)));
                    (path.clone().into(), "file".into(), show)
                }),
        );
        rows.extend(items);
        if last == 1 {
            let label = match needle.is_empty() {
                true => "Clear the work item filter".to_string(),
                false => format!("Filter work items by “{query}”"),
            };
            let filter = PaletteAction::Shell(ShellAction::FilterItems(query.to_string()));
            rows.push((label.into(), "".into(), filter));
        }
        rows
    }
}
