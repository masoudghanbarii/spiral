//! What the sidebar's lists read from disk (matrix W15, W16, W18, W19):
//! the agents of `agents.toml` and those installed, and the skills in the
//! folders the agent programs read them from. Nothing here writes.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use spiral_exec::connect::project_of;
use spiral_exec::harness;

use crate::change::{git, text};

/// Where a project keeps its skills, each in a folder of its own.
pub const SKILL_DIRS: [&str; 4] = [
    ".claude/skills",
    ".agents/skills",
    ".opencode/skills",
    ".opencode/skill",
];
/// Where a person keeps theirs, under their home folder.
const OWN_SKILL_DIRS: [&str; 4] = [
    ".claude/skills",
    ".agents/skills",
    ".config/opencode/skills",
    ".config/opencode/skill",
];
/// How much of a skill's file is read for its line.
const HEAD: u64 = 64 * 1024;
/// How many files a search looks through.
const FILES: usize = 20_000;

/// Which list shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// The agents of one project.
    Agents(String),
    /// The skills of one project.
    Skills(String),
    SharedAgents,
    SharedSkills,
}

/// What a row's button does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// Talk with this agent in this project; with none, the one the window
    /// is in.
    UseAgent(Option<String>, String),
    /// Show a file in Finder.
    Reveal(PathBuf),
    /// Show an agent's work items.
    WorkOf(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub section: String,
    pub name: String,
    pub detail: String,
    pub act: Act,
}

impl Entry {
    /// The button's words and what its tooltip says.
    pub fn button(&self) -> (&'static str, String) {
        match &self.act {
            Act::UseAgent(..) => ("Use", format!("Talk with {}", self.name)),
            Act::Reveal(path) => ("Show file", format!("Show {} in Finder", path.display())),
            Act::WorkOf(name) => ("Work items", format!("Show the work items of {name}")),
        }
    }
}

/// A list as read: its rows, and what did not read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    pub rows: Vec<Entry>,
    pub problems: Vec<String>,
}

/// The agents a talk in `dir` can have, for the project called `key`.
pub fn agents(home: &Path, key: &str, dir: &Path) -> Result<Vec<Entry>, String> {
    let roster = harness::roster(home)?;
    let (project, installed) = (project_of(dir)?, harness::installed());
    let own = roster.projects.get(&project);
    roster
        .names(&project, &installed)
        .into_iter()
        .map(|name| {
            let (name, agent) = roster.agent(Some(&name), &project, &installed)?;
            let from = if own.is_some_and(|own| own.agents.contains_key(&name)) {
                "this project's own, in agents.toml"
            } else if roster.agents.contains_key(&name) {
                "for every project, in agents.toml"
            } else {
                "installed on this Mac"
            };
            Ok(Entry {
                section: "Agents".into(),
                detail: detail(agent.program.title(), agent.model.as_deref(), from),
                act: Act::UseAgent(Some(key.to_string()), name.clone()),
                name,
            })
        })
        .collect()
}

fn detail(program: &str, model: Option<&str>, from: &str) -> String {
    match model {
        Some(model) => format!("{program} · {model} · {from}"),
        None => format!("{program} · {from}"),
    }
}

/// The agents every project has, then each project's own. `projects` are
/// their keys and folders.
pub fn shared_agents(home: &Path, projects: &[(String, PathBuf)]) -> Listing {
    let roster = match harness::roster(home) {
        Ok(roster) => roster,
        Err(why) => {
            return Listing {
                rows: Vec::new(),
                problems: vec![why],
            }
        }
    };
    let installed = harness::installed();
    let mut list = Listing::default();
    let mut push = |section: &str, key: Option<&str>, path: &str, names: Vec<String>| {
        for name in names {
            match roster.agent(Some(&name), path, &installed) {
                Ok((name, agent)) => list.rows.push(Entry {
                    section: section.into(),
                    detail: detail(
                        agent.program.title(),
                        agent.model.as_deref(),
                        if roster.agents.contains_key(&name) || key.is_some() {
                            "agents.toml"
                        } else {
                            "installed on this Mac"
                        },
                    ),
                    act: Act::UseAgent(key.map(str::to_string), name.clone()),
                    name,
                }),
                Err(why) => list.problems.push(why),
            }
        }
    };
    // No project is called ``, so these are the machine's alone.
    push("Every project", None, "", roster.names("", &installed));
    for (key, dir) in projects {
        let Ok(path) = project_of(dir) else {
            continue;
        };
        let own = roster.projects.get(&path);
        let names = own.map(|own| own.agents.keys().cloned().collect());
        push(key, Some(key), &path, names.unwrap_or_default());
    }
    list
}

/// The skills under `dir`, in `places`; a name in two places is one skill.
fn skills_in(section: &str, dir: &Path, places: &[&str], list: &mut Listing) {
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for place in places {
        let at = dir.join(place);
        let entries = match std::fs::read_dir(&at) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                list.problems.push(format!("{}: {error}", at.display()));
                continue;
            }
        };
        let mut names: Vec<_> = entries.flatten().map(|one| one.file_name()).collect();
        names.sort();
        for name in names {
            let file = at.join(&name).join("SKILL.md");
            let name = name.to_string_lossy().into_owned();
            if !file.is_file() || !seen.insert(name.clone()) {
                continue;
            }
            match head(&file) {
                Ok(text) => found.push(Entry {
                    section: section.into(),
                    detail: description(&text),
                    act: Act::Reveal(file),
                    name,
                }),
                Err(error) => list.problems.push(format!("{}: {error}", file.display())),
            }
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    list.rows.extend(found);
}

/// The files git knows of or would add.
pub fn files(dir: &Path) -> Result<Vec<String>, String> {
    let args = [
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ];
    let listed = text(git(dir, &args))?;
    Ok(listed
        .split('\0')
        .filter(|path| !path.is_empty())
        .take(FILES)
        .map(str::to_string)
        .collect())
}

pub fn project_skills(key: &str, dir: &Path) -> Listing {
    let mut list = Listing::default();
    if dir.is_dir() {
        skills_in(key, dir, &SKILL_DIRS, &mut list);
    } else {
        list.problems
            .push(format!("The folder {} is not there.", dir.display()));
    }
    list
}

/// The person's own skills, then each project's.
pub fn shared_skills(user: Option<&Path>, projects: &[(String, PathBuf)]) -> Listing {
    let mut list = Listing::default();
    if let Some(user) = user {
        skills_in("Every project", user, &OWN_SKILL_DIRS, &mut list);
    }
    for (key, dir) in projects {
        skills_in(key, dir, &SKILL_DIRS, &mut list);
    }
    list
}

fn head(file: &Path) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(file)?
        .take(HEAD)
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The `description` of a skill's front matter, on one line.
fn description(text: &str) -> String {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return String::new();
    }
    let mut lines = lines.take_while(|line| line.trim() != "---");
    let Some(first) = lines.find_map(|line| line.strip_prefix("description:")) else {
        return String::new();
    };
    let first = first.trim();
    // A folded or a literal block stands in the indented lines below.
    if first.starts_with(['>', '|']) || first.is_empty() {
        let below = lines.take_while(|line| line.starts_with([' ', '\t']));
        return below.map(str::trim).collect::<Vec<_>>().join(" ");
    }
    first.trim_matches(['"', '\'']).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn skills_and_agents_are_read_from_disk_with_their_problems() -> Tested {
        let dir = std::env::temp_dir().join(format!("spiral-library-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project = dir.join("p");
        std::fs::create_dir_all(&project)?;
        assert_eq!(project_skills("o/a", &project), Listing::default());
        for (place, about) in [
            (".claude/skills/ship", "description: \"Ship it\""),
            (".agents/skills/ship", "description: twice"),
            (
                ".opencode/skills/plan",
                "description: >\n  Plan\n  first.\nname: plan",
            ),
        ] {
            std::fs::create_dir_all(project.join(place))?;
            let text = format!("---\n{about}\n---\nbody\n");
            std::fs::write(project.join(place).join("SKILL.md"), text)?;
        }
        let list = project_skills("o/a", &project);
        let found: Vec<_> = list
            .rows
            .iter()
            .map(|row| (row.name.as_str(), row.detail.as_str()))
            .collect();
        assert_eq!(found, [("plan", "Plan first."), ("ship", "Ship it")]);
        assert!(list.problems.is_empty());
        let shared = shared_skills(Some(&project), &[("o/a".into(), project.clone())]);
        assert!(shared.rows.iter().any(|row| row.section == "Every project"));
        assert!(shared.rows.iter().any(|row| row.section == "o/a"));
        assert!(!project_skills("o/a", &dir.join("gone")).problems.is_empty());

        let toml = "[agents.helper]\nprogram = \"custom\"\ncommand = [\"/bin/cat\"]\n";
        std::fs::write(dir.join("agents.toml"), toml)?;
        assert!(agents(&dir, "o/a", &project)?
            .iter()
            .any(|row| row.name == "helper"));
        std::fs::write(dir.join("agents.toml"), "[")?;
        assert!(agents(&dir, "o/a", &project).is_err());
        assert!(!shared_agents(&dir, &[]).problems.is_empty());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
