//! The window's side of the project's tabs and Dashboard (matrix W59, W78 to
//! W87). The trace store is read off the UI thread, and only read.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use gpui::{div, AnyElement, Task};
use spiral_core::dashboard::{report, FilterAct, History};
use spiral_gpui::library::Kind;
use spiral_gpui::look::px;
use spiral_gpui::screens::dashboard::{project_tabs, Tab, View};
use spiral_gpui::shell::OnAction;
use spiral_store::trace::TraceStoreReader;

use super::{Context, KeyDownEvent, Screen, Shell, Window};

/// How often a shown Dashboard reads the store again.
const EVERY: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct Shown {
    pub view: View,
    history: Option<Arc<History>>,
    pub scroll: gpui::ScrollHandle,
    /// The project the filter was chosen in.
    project: Option<String>,
    /// The project's repository, until the filter is narrowed to it.
    own: Option<String>,
    _task: Option<Task<()>>,
}

fn today() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| (since.as_secs() / 86_400) as i64)
}

/// Everything the store under `home` holds. A home with no traces yet is
/// empty, not an error.
fn read(home: &Path) -> Result<History, String> {
    let reader = TraceStoreReader::open(home);
    let batch = reader.read_all_items().map_err(|error| error.to_string())?;
    let (items, mut unreadable) = batch.into_spans();
    let mut fleet = Vec::new();
    for date in reader.fleet_dates() {
        let day = reader
            .read_fleet_strict(&date)
            .map_err(|error| error.to_string())?;
        unreadable += day.parse_errors;
        fleet.extend(day.spans);
    }
    Ok(History {
        items,
        fleet,
        unreadable,
    })
}

/// The `owner/repo` a project's folder pushes to.
fn repo_of(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()
        .filter(|out| out.status.success())?;
    slug_of(&String::from_utf8_lossy(&out.stdout))
}

fn slug_of(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let mut parts = url.rsplit(['/', ':']);
    let (repo, owner) = (parts.next()?, parts.next()?);
    (!repo.is_empty() && !owner.is_empty()).then(|| format!("{owner}/{repo}"))
}

impl Shell {
    /// A project's screen under its tab strip; any other as it is.
    pub(super) fn under_tabs(&self, on: &OnAction, screen: AnyElement) -> AnyElement {
        let Some((_, tab)) = self.tabbed() else {
            return screen;
        };
        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .flex()
            .flex_col()
            .child(project_tabs(tab, on))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_row()
                    .child(screen),
            )
            .into_any_element()
    }

    /// The project the tabs stand over, and the tab that shows.
    pub(super) fn tabbed(&self) -> Option<(String, Tab)> {
        let place = || self.state.desk.place.clone();
        let tab = match self.screen {
            Screen::NewConversation | Screen::Terminal => Tab::Sessions,
            Screen::Factory | Screen::FactoryFile => Tab::Factory,
            Screen::Dashboard => Tab::Dashboard,
            Screen::Library => {
                return match self.library.kind()? {
                    Kind::Agents(key) => Some((key.clone(), Tab::Agents)),
                    Kind::Skills(key) => Some((key.clone(), Tab::Skills)),
                    Kind::SharedAgents | Kind::SharedSkills => None,
                };
            }
            Screen::Overview | Screen::Templates | Screen::Fleet => return None,
        };
        Some((place()?, tab))
    }

    pub(super) fn open_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.tabbed().map(|(project, _)| project);
        let Some(project) = shown.or_else(|| self.state.desk.place.clone()) else {
            self.toast = Some((
                "Open a project first".into(),
                "The tabs belong to a project.",
            ));
            return;
        };
        match tab {
            Tab::Agents => self.open_library(Kind::Agents(project), window, cx),
            Tab::Skills => self.open_library(Kind::Skills(project), window, cx),
            Tab::Sessions if self.enter(&project, false, cx) => self.show(self.session, window, cx),
            Tab::Factory if self.enter(&project, true, cx) => self.open_factory(window, cx),
            Tab::Dashboard if self.enter(&project, true, cx) => self.open_dashboard(window, cx),
            Tab::Sessions | Tab::Factory | Tab::Dashboard => {}
        }
    }

    /// Show the project's Dashboard, and keep it in step with the store.
    pub(super) fn open_dashboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(place) = self.state.desk.place.clone() else {
            return;
        };
        let other = self.dashboard.project.as_ref() != Some(&place);
        if other {
            self.dashboard.view.filtering = Default::default();
            self.dashboard.project = Some(place.clone());
            // Nothing of the project before shows under this one's name.
            self.dashboard.view.report = None;
        }
        let name = place.rsplit('/').next().unwrap_or(&place).to_string();
        self.dashboard.view.project = name.into();
        self.dashboard.view.today = today();
        self.show(Screen::Dashboard, window, cx);
        self.read_dashboard(other, cx);
    }

    /// Read now, then again while the screen shows. `choose` narrows to the
    /// project's own repository once, when the store has runs of it.
    pub(super) fn read_dashboard(&mut self, mut choose: bool, cx: &mut Context<Self>) {
        let home = self.home.clone();
        let dir = self.work_dir();
        let place = self.state.desk.place.clone();
        self.dashboard._task = Some(cx.spawn(async move |this, cx| loop {
            let from = home.clone();
            let ask = dir.clone().filter(|_| choose);
            let named = place.clone().filter(|_| choose);
            let (read, repo) = cx
                .background_executor()
                .spawn(async move {
                    // A folder that names no repository goes by the project's
                    // own name: never by every repository's figures.
                    (read(&from), ask.and_then(|dir| repo_of(&dir)).or(named))
                })
                .await;
            let shown = this.update(cx, |this, cx| {
                this.take_dashboard(read, repo);
                cx.notify();
                this.screen == Screen::Dashboard
            });
            choose = false;
            if !matches!(shown, Ok(true)) {
                return;
            }
            cx.background_executor().timer(EVERY).await;
        }));
    }

    fn take_dashboard(&mut self, read: Result<History, String>, repo: Option<String>) {
        self.dashboard.view.today = today();
        if repo.is_some() {
            self.dashboard.own = repo;
        }
        match read {
            Ok(history) => {
                self.dashboard.view.error = None;
                self.dashboard.history = Some(Arc::new(history));
                self.fold_dashboard();
                if let Some(own) = self.dashboard.own.take() {
                    let known = self.dashboard.view.report.iter();
                    let mut known = known.flat_map(|one| one.repos.iter());
                    // GitHub reads a name in any case.
                    let same = known.find(|repo| repo.eq_ignore_ascii_case(&own));
                    let own = same.cloned().unwrap_or(own);
                    self.dashboard.view.filtering.filter.repo = Some(own);
                    self.fold_dashboard();
                }
            }
            // What was read before stays on show.
            Err(why) => self.dashboard.view.error = Some(why),
        }
    }

    fn fold_dashboard(&mut self) {
        let Some(history) = &self.dashboard.history else {
            return;
        };
        let fold = report(history, &self.dashboard.view.filtering.filter);
        self.dashboard.view.report = Some(std::rc::Rc::new(fold));
    }

    pub(super) fn dashboard_act(&mut self, act: FilterAct, cx: &mut Context<Self>) {
        let view = &mut self.dashboard.view;
        let Some(report) = view.report.clone() else {
            return;
        };
        let before = view.filtering.filter.clone();
        view.filtering.act(act, &report, view.today);
        if view.filtering.filter != before {
            self.fold_dashboard();
        }
        cx.notify();
    }

    /// R and V step through the chips, D opens the days, F reads again; in
    /// the calendar the arrows move, ⏎ picks, A applies and esc closes.
    pub(super) fn dashboard_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if event.keystroke.modifiers.modified() {
            return false;
        }
        let open = self.dashboard.view.filtering.calendar.is_some();
        let act = match (event.keystroke.key.as_str(), open) {
            ("left", true) => FilterAct::Step(-1),
            ("right", true) => FilterAct::Step(1),
            ("up", true) => FilterAct::Step(-7),
            ("down", true) => FilterAct::Step(7),
            ("[", true) => FilterAct::Month(-1),
            ("]", true) => FilterAct::Month(1),
            ("enter", true) => FilterAct::PickCursor,
            ("a", true) => FilterAct::Apply,
            ("escape", true) => FilterAct::Cancel,
            ("1", true) => FilterAct::Preset(Some(1)),
            ("7", true) => FilterAct::Preset(Some(7)),
            ("3", true) => FilterAct::Preset(Some(30)),
            ("0", true) => FilterAct::Preset(None),
            ("c", true) => FilterAct::Custom,
            ("d", _) => FilterAct::ToggleCalendar,
            ("r", false) => FilterAct::NextRepo,
            ("v", false) => FilterAct::NextVersion,
            ("f", false) => {
                self.read_dashboard(false, cx);
                return true;
            }
            ("escape", false) => {
                self.show(self.session, window, cx);
                return true;
            }
            ("up" | "down", false) => {
                let by = if event.keystroke.key == "up" {
                    80.0
                } else {
                    -80.0
                };
                let mut at = self.dashboard.scroll.offset();
                let most = self.dashboard.scroll.max_offset().y;
                at.y = (at.y + px(by)).clamp(-most, gpui::px(0.0));
                self.dashboard.scroll.set_offset(at);
                cx.notify();
                return true;
            }
            _ => return false,
        };
        self.dashboard_act(act, cx);
        true
    }
}

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod tests;
