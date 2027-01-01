//! The tabs that show what is on this computer (#4959, S3): the project's
//! rule files, the MCP servers of `mcp.toml`, the agent profiles of
//! `agents.toml`, and what leaves the computer. The frames draw samples of
//! the first three; the app lists what is there and opens the file to change
//! it.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use gpui::prelude::*;
use gpui::{div, rgb, AnyElement, SharedString};
use spiral_core::harness::Program;
use spiral_core::settings_tabs::SettingsTab;
use spiral_exec::{harness, mcp};

use super::Cursor;
use crate::kit::press::Feel;
use crate::kit::{compact_button, text_box, ButtonKind, Tip};
use crate::look::px;
use crate::shell::{acts, OnAction, SearchText, ShellAction};
use crate::theme::{
    BORDER, CONTROL_LINE, CONTROL_SIZE, ERROR, FONT_DISPLAY, LABEL_SIZE, PAGE_TITLE_LINE,
    PAGE_TITLE_SIZE, RADIUS_LG, RADIUS_MD, SPACE_S2, SPACE_S4, SURFACE1, TEXT, TEXT_MUTED,
    TEXT_SOFT, TITLE_WEIGHT,
};

/// The rule files agents read in a project's folder.
const RULES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

const SERVERS_FILE: &str =
    "# MCP servers the factory lines can call. Remove the leading # to use one.
# [servers.docs]
# command = [\"npx\", \"-y\", \"some-docs-server\"]
# key-env = \"DOCS_KEY\"   # the key itself is kept by `spiral connect mcp-key docs`
";

const PROFILES_FILE: &str = "# Agent profiles. Remove the leading # to use one.
# default = \"reviewer\"
# [agents.reviewer]
# program = \"claude\"    # claude, codex, opencode or custom
# model = \"sonnet\"
";

/// Which file a button opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum File {
    /// One of [`RULES`].
    Rule(usize),
    Servers,
    Profiles,
}

/// What a click on one of these pages asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// Type into the MCP servers' search.
    Search,
    /// Open the file, making it first where there is none.
    Open(File),
}

/// One thing that is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub detail: String,
    pub file: File,
}

/// What the open tab has to show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    pub rows: Vec<Row>,
    /// Why the file does not read.
    pub error: Option<String>,
    /// There is no project folder to hold rules.
    pub no_project: bool,
    /// The MCP servers' search.
    pub search: SearchText,
}

/// The tabs drawn here.
pub(super) fn is(tab: SettingsTab) -> bool {
    matches!(
        tab,
        SettingsTab::Knowledge
            | SettingsTab::McpServers
            | SettingsTab::Profiles
            | SettingsTab::Privacy
    )
}

/// Read what `tab` lists, as it is on disk now.
pub fn read(tab: SettingsTab, home: &Path, folder: Option<&Path>) -> View {
    let mut view = View::default();
    let read = match tab {
        SettingsTab::Knowledge => {
            view.no_project = folder.is_none();
            Ok(rules(folder))
        }
        SettingsTab::McpServers => servers(home),
        SettingsTab::Profiles => profiles(home),
        _ => Ok(Vec::new()),
    };
    match read {
        Ok(rows) => view.rows = rows,
        Err(why) => view.error = Some(why),
    }
    view
}

fn rules(folder: Option<&Path>) -> Vec<Row> {
    let Some(folder) = folder else {
        return Vec::new();
    };
    RULES
        .iter()
        .enumerate()
        .filter(|(_, name)| folder.join(name).is_file())
        .map(|(at, name)| Row {
            name: (*name).to_string(),
            detail: folder.display().to_string(),
            file: File::Rule(at),
        })
        .collect()
}

fn servers(home: &Path) -> Result<Vec<Row>, String> {
    Ok(mcp::servers(home)?
        .into_iter()
        .map(|(name, server)| Row {
            name,
            detail: server.url.unwrap_or_else(|| server.command.join(" ")),
            file: File::Servers,
        })
        .collect())
}

fn profiles(home: &Path) -> Result<Vec<Row>, String> {
    let roster = harness::roster(home)?;
    let here = harness::installed();
    let mut rows = Vec::new();
    for name in roster.names("", &here) {
        let (name, agent) = roster.agent(Some(&name), "", &here)?;
        let model = agent.model.as_deref().unwrap_or("its own model");
        let default = match roster.default.as_deref() {
            Some(chosen) if chosen == name => " · default",
            _ => "",
        };
        let title = match agent.program {
            Program::Custom => agent.command.join(" "),
            program => format!("{} · {model}", program.title()),
        };
        rows.push(Row {
            name,
            detail: format!("{title}{default}"),
            file: File::Profiles,
        });
    }
    Ok(rows)
}

/// The path `file` stands at, made with a word on how to fill it where there
/// is none. A file that is there is never written.
pub fn prepare(file: File, home: &Path, folder: Option<&Path>) -> Result<PathBuf, String> {
    let (path, words) = match file {
        File::Servers => (home.join("mcp.toml"), SERVERS_FILE),
        File::Profiles => (home.join("agents.toml"), PROFILES_FILE),
        File::Rule(at) => {
            let folder = folder.ok_or("Open a project first: its rules live in its folder.")?;
            let name = RULES.get(at).unwrap_or(&RULES[0]);
            (folder.join(name), "")
        }
    };
    let made = path
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
        });
    match made {
        Ok(mut new) => new
            .write_all(words.as_bytes())
            .map_err(|error| error.to_string())?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("{}: {error}", path.display())),
    }
    // A folder or a pipe has nothing to edit, and a link to nothing no end.
    if !fs::metadata(&path).is_ok_and(|found| found.is_file()) {
        return Err(format!("{}: not a file", path.display()));
    }
    Ok(path)
}

/// The command that shows `path` in the text editor. Never the system's
/// "open", which runs what a link leads to when that is a program.
pub fn editor(path: &Path) -> Command {
    let mut command = Command::new("/usr/bin/open");
    command.arg("-t").arg(path);
    command
}

/// The page's name, `side` at its right where the frame has a button there,
/// and what the page is.
fn title(words: &'static str, about: &'static str, side: Option<gpui::Div>) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S2))
        .pb(px(SPACE_S4))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font_family(FONT_DISPLAY)
                        .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(PAGE_TITLE_SIZE))
                        .line_height(px(PAGE_TITLE_LINE))
                        .child(words),
                )
                .children(side),
        )
        .child(
            div()
                .max_w(px(760.0))
                .text_size(px(CONTROL_SIZE))
                .line_height(px(19.0))
                .text_color(rgb(TEXT_SOFT))
                .child(about),
        )
}

/// Say what a button does while the pointer rests on it.
pub(super) fn hint(
    id: (&'static str, usize),
    words: impl Into<SharedString>,
    content: impl IntoElement,
) -> gpui::Stateful<gpui::Div> {
    let words: SharedString = words.into();
    div()
        .id(id)
        .debug_selector(move || format!("{}-{}", id.0, id.1))
        .tooltip(move |_, cx| cx.new(|_| Tip(words.clone())).into())
        .child(content)
}

fn button(
    id: (&'static str, usize),
    label: &'static str,
    tip: &'static str,
    act: Act,
    cursor: &Cursor,
    on: &OnAction,
) -> gpui::Div {
    let press = acts(
        id,
        on,
        ShellAction::Listed(act),
        Feel::Fitted(RADIUS_MD),
        compact_button(label.into(), ButtonKind::Secondary, 14.0, 7.0),
    );
    // Rows that open one file are one stop, ringed on the first.
    let first = id.1 == 0 || matches!(act, Act::Open(File::Rule(_))) || id.0 == "listed-add";
    let press = match first {
        true => cursor.ring(ShellAction::Listed(act), press),
        false => div().child(press),
    };
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .child(hint(id, tip, press))
}

fn said(words: impl Into<SharedString>, color: u32) -> gpui::Div {
    let words: SharedString = words.into();
    let read = words.clone();
    div()
        .debug_selector(move || format!("listed: {read}"))
        .py(px(SPACE_S2))
        .text_size(px(LABEL_SIZE))
        .line_height(px(16.0))
        .text_color(rgb(color))
        .child(words)
}

fn card(
    row: &Row,
    at: usize,
    tip: &'static str,
    cursor: &Cursor,
    on: &OnAction,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(SPACE_S4))
        .mb(px(SPACE_S2))
        .py(px(14.0))
        .px(px(SPACE_S4))
        .rounded(px(RADIUS_LG))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(
            div()
                .flex()
                .flex_col()
                .min_w(px(0.0))
                .text_size(px(CONTROL_SIZE))
                .line_height(px(CONTROL_LINE))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(rgb(TEXT))
                        .child(row.name.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_color(rgb(TEXT_SOFT))
                        .child(row.detail.clone()),
                ),
        )
        .child(button(
            ("listed-edit", at),
            "✎ Edit",
            tip,
            Act::Open(row.file),
            cursor,
            on,
        ))
}

/// The rows the MCP servers' search leaves; every row of another tab.
fn shown(tab: SettingsTab, view: &View) -> Vec<&Row> {
    let needle = view.search.text.trim().to_lowercase();
    view.rows
        .iter()
        .filter(|row| {
            tab != SettingsTab::McpServers
                || row.name.to_lowercase().contains(&needle)
                || row.detail.to_lowercase().contains(&needle)
        })
        .collect()
}

/// The file the tab's "+ Add" button makes or opens, and its words.
fn adds(tab: SettingsTab, view: &View) -> Option<(&'static str, &'static str, File)> {
    match tab {
        SettingsTab::Knowledge => (!view.no_project
            && !view.rows.iter().any(|row| row.file == File::Rule(0)))
        .then_some((
            "+ Add AGENTS.md",
            "Make AGENTS.md in the project's folder",
            File::Rule(0),
        )),
        SettingsTab::McpServers => Some(("+ Add", "Open mcp.toml to name a server", File::Servers)),
        SettingsTab::Profiles => Some((
            "+ Add Profile",
            "Open agents.toml to add a profile",
            File::Profiles,
        )),
        _ => None,
    }
}

/// The stops Tab makes on the page, top down.
pub fn stops(tab: SettingsTab, view: &View) -> Vec<Act> {
    let mut stops = Vec::new();
    if tab == SettingsTab::McpServers {
        stops.push(Act::Search);
    }
    stops.extend(adds(tab, view).map(|(_, _, file)| Act::Open(file)));
    for row in shown(tab, view) {
        let open = Act::Open(row.file);
        if !stops.contains(&open) {
            stops.push(open);
        }
    }
    stops
}

/// The open tab's page.
pub(super) fn page(tab: SettingsTab, view: &View, cursor: &Cursor, on: &OnAction) -> AnyElement {
    let (heading, about, edit_tip, empty) = match tab {
        SettingsTab::Knowledge => (
            "Knowledge",
            "Rules are the files your coding agents read in the project's folder. Claude Code reads CLAUDE.md; Codex and OpenCode read AGENTS.md.",
            "Open this file in your editor",
            "This project has no rule file yet.",
        ),
        SettingsTab::McpServers => (
            "MCP Servers",
            "The servers your factory lines can call, as mcp.toml in Spiral's home names them.",
            "Open mcp.toml in your editor",
            "No server is named yet.",
        ),
        SettingsTab::Profiles => (
            "Profiles",
            "The agents you can choose for a conversation or a factory line, as agents.toml in Spiral's home names them, and those installed here.",
            "Open agents.toml in your editor",
            "No coding agent is on this Mac. Install one, or add a profile.",
        ),
        _ => {
            return title(
                "Privacy",
                "Spiral sends no analytics and no crash reports. Your prompts go to the model provider of the coding agent you use, and the connectors talk to the services you connect.",
                None,
            )
            .child(said("A crash writes a report to the crashes folder in Spiral's home, on this computer only.", TEXT_SOFT))
            .child(said("Text that looks like a key is struck out of the sessions Spiral keeps.", TEXT_SOFT))
            .into_any_element();
        }
    };
    let add = adds(tab, view);
    let needle = view.search.text.trim().to_lowercase();
    let rows = shown(tab, view);
    let empty = if view.no_project {
        "Open a project first: its rules live in its folder."
    } else if !needle.is_empty() && !view.rows.is_empty() {
        "No server matches."
    } else {
        empty
    };
    let mut add = add.map(|(label, tip, file)| {
        button(("listed-add", 1), label, tip, Act::Open(file), cursor, on)
    });
    // The frames have the button beside the title or the search.
    let beside_title = (tab == SettingsTab::Profiles).then(|| add.take()).flatten();
    let beside_search = (tab == SettingsTab::McpServers)
        .then(|| add.take())
        .flatten();
    title(heading, about, beside_title)
        .when(tab == SettingsTab::McpServers, |page| {
            let search = hint(
                ("listed-search-tip", 0),
                "Narrow the servers by name or command (⌘F)",
                cursor.ring(
                    ShellAction::Listed(Act::Search),
                    acts(
                        "listed-search",
                        on,
                        ShellAction::Listed(Act::Search),
                        Feel::Field,
                        text_box("".into()).child(
                            div()
                                .line_height(px(16.0))
                                .text_color(rgb(TEXT))
                                .child(view.search.element("⌕ Search MCP Servers", true)),
                        ),
                    ),
                ),
            );
            page.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(SPACE_S2))
                    .child(div().flex_1().min_w(px(0.0)).child(search))
                    .children(beside_search),
            )
        })
        .children(add)
        .children(view.error.clone().map(|why| said(why, ERROR)))
        .when(view.error.is_none() && rows.is_empty(), |page| {
            // Wrapped, so the words keep their own selector.
            page.child(
                div()
                    .debug_selector(|| "listed-none".into())
                    .child(said(empty, TEXT_MUTED)),
            )
        })
        .child(
            div().flex().flex_col().children(
                rows.iter()
                    .enumerate()
                    .map(|(at, row)| card(row, at, edit_tip, cursor, on))
                    .collect::<Vec<_>>(),
            ),
        )
        .into_any_element()
}

/// The sample the snapshot of the Profiles tab draws: a picture must not
/// follow what this computer has installed.
pub fn drawn() -> View {
    let row = |name: &str, detail: &str| Row {
        name: name.into(),
        detail: detail.into(),
        file: File::Profiles,
    };
    View {
        rows: vec![
            row("claude", "Claude Code · its own model · default"),
            row("codex", "Codex · its own model"),
        ],
        ..View::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_listed_is_what_the_files_say() {
        let dir = tempfile_dir("listed");
        let (home, project) = (dir.join("home"), dir.join("project"));
        assert!(fs::create_dir_all(&project).is_ok());
        for tab in [SettingsTab::Knowledge, SettingsTab::McpServers] {
            assert!(read(tab, &home, Some(&project)).rows.is_empty());
        }
        // A new file only explains itself, and still reads.
        for file in [File::Servers, File::Profiles, File::Rule(0)] {
            assert!(prepare(file, &home, Some(&project)).is_ok());
        }
        assert_eq!(read(SettingsTab::McpServers, &home, None).error, None);
        assert_eq!(read(SettingsTab::Profiles, &home, None).error, None);
        assert!(fs::write(home.join("mcp.toml"), "[servers.docs]\ncommand = [\"d\"]\n").is_ok());
        assert!(fs::write(
            home.join("agents.toml"),
            "default = \"mine\"\n[agents.mine]\nprogram = \"custom\"\ncommand = [\"my-agent\"]\n",
        )
        .is_ok());
        // A file that is there is left as it is.
        assert!(prepare(File::Servers, &home, None).is_ok());
        let servers = read(SettingsTab::McpServers, &home, None).rows;
        assert_eq!(
            (servers[0].name.as_str(), servers[0].detail.as_str()),
            ("docs", "d")
        );
        let profiles = read(SettingsTab::Profiles, &home, None).rows;
        assert!(profiles
            .iter()
            .any(|row| row.name == "mine" && row.detail == "my-agent · default"));
        let rules = read(SettingsTab::Knowledge, &home, Some(&project)).rows;
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "AGENTS.md");
        assert!(read(SettingsTab::Knowledge, &home, None).no_project);
        assert!(prepare(File::Rule(0), &home, None).is_err());
        assert!(fs::create_dir_all(project.join("CLAUDE.md")).is_ok());
        assert!(prepare(File::Rule(1), &home, Some(&project)).is_err());
        // A rule that links to a program is read in the editor, not run.
        let link = project.join("AGENTS.md");
        assert!(fs::remove_file(&link).is_ok());
        assert!(std::os::unix::fs::symlink("/bin/ls", &link).is_ok());
        let shown = editor(&link);
        let args: Vec<_> = shown.get_args().collect();
        assert_eq!(args, [std::ffi::OsStr::new("-t"), link.as_os_str()]);
        assert!(fs::write(home.join("mcp.toml"), "nonsense").is_ok());
        assert!(read(SettingsTab::McpServers, &home, None).error.is_some());
        let _ = fs::remove_dir_all(dir);
    }

    fn tempfile_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("spiral-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }
}
