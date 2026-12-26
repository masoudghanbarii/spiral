//! The projects' folders on this machine: where each is, the branch it is on
//! and how many skills it holds.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use spiral_core::projects::ProjectFolder;

/// Where a project keeps its skills, each in a folder of its own.
const SKILLS: [&str; 2] = [".claude/skills", ".agents/skills"];

/// The folders found, by project, and the project `work` itself is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Folders {
    pub found: BTreeMap<String, ProjectFolder>,
    pub home: Option<String>,
}

/// Look for each project of `known` in the folder of its name under `work`,
/// the folder Spiral works in. `work` is a project too, a repository or not.
pub fn read(work: &Path, known: &[String]) -> Folders {
    let mut folders = Folders::default();
    let home = project_of(work).or_else(|| Some((name_of(work)?, folder_at(work, None))));
    if let Some((key, folder)) = home {
        // GitHub's names ignore case; the work items' spelling is the key.
        let same = known.iter().find(|known| known.eq_ignore_ascii_case(&key));
        let key = same.cloned().unwrap_or(key);
        folders.home = Some(key.clone());
        folders.found.insert(key, folder);
    }
    for key in known {
        let Some(name) = key.rsplit('/').next() else {
            continue;
        };
        // Another repository can sit in a folder of that name.
        match project_of(&work.join(name)) {
            Some((found, folder)) if found.eq_ignore_ascii_case(key) => {
                folders.found.insert(key.clone(), folder);
            }
            _ => {}
        }
    }
    folders
}

/// The project whose top folder `dir` is: `owner/repo` as its remote says,
/// or the folder's own name without one.
fn project_of(dir: &Path) -> Option<(String, ProjectFolder)> {
    if !dir.join(".git").exists() {
        return None;
    }
    let key = git(dir, &["config", "--get", "remote.origin.url"])
        .and_then(|url| repo_of(&url))
        .or_else(|| name_of(dir))?;
    Some((key, folder_at(dir, git(dir, &["branch", "--show-current"]))))
}

fn name_of(dir: &Path) -> Option<String> {
    Some(dir.file_name()?.to_string_lossy().into_owned())
}

fn folder_at(dir: &Path, branch: Option<String>) -> ProjectFolder {
    ProjectFolder {
        path: dir.to_string_lossy().into_owned(),
        branch,
        skills: skills_in(dir),
    }
}

/// What git prints, or `None` when it fails or prints nothing.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// `owner/repo` of a remote's address, over https or ssh.
fn repo_of(url: &str) -> Option<String> {
    let url = url.trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let mut parts = url.rsplit(['/', ':']);
    let (repo, owner) = (parts.next()?, parts.next()?);
    (!repo.is_empty() && !owner.is_empty()).then(|| format!("{owner}/{repo}"))
}

/// A skill in both places is one skill.
fn skills_in(dir: &Path) -> usize {
    let mut names = BTreeSet::new();
    for place in SKILLS {
        let Ok(entries) = std::fs::read_dir(dir.join(place)) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.path().join("SKILL.md").is_file() {
                names.insert(entry.file_name());
            }
        }
    }
    names.len()
}

#[cfg(test)]
mod tests {
    use super::{git, read, repo_of};

    #[test]
    fn a_remote_names_its_repository() {
        for url in [
            "git@github.com:o/spiral.git",
            "https://github.com/o/spiral",
            "ssh://git@github.com/o/spiral.git/",
        ] {
            assert_eq!(repo_of(url).as_deref(), Some("o/spiral"), "{url}");
        }
        assert_eq!(repo_of("spiral"), None);
    }

    #[test]
    fn a_project_is_found_by_its_remote_not_by_its_folders_name() -> std::io::Result<()> {
        let work = std::env::temp_dir().join(format!("spiral-folders-{}", std::process::id()));
        for (name, remote) in [
            ("spiral", "git@github.com:o/spiral.git"),
            ("nyx", "x/other"),
        ] {
            let dir = work.join(name);
            std::fs::create_dir_all(&dir)?;
            git(&dir, &["init", "-b", "main"]);
            git(&dir, &["remote", "add", "origin", remote]);
        }
        for place in [
            ".claude/skills/ship",
            ".agents/skills/ship",
            ".agents/skills/plan",
        ] {
            let skill = work.join("spiral").join(place);
            std::fs::create_dir_all(&skill)?;
            std::fs::write(skill.join("SKILL.md"), "")?;
        }
        let folders = read(&work, &["o/spiral".into(), "o/nyx".into(), "o/gone".into()]);
        git(&work, &["init", "-b", "main"]);
        git(
            &work,
            &["remote", "add", "origin", "git@github.com:O/Seven.git"],
        );
        let seven = read(&work, &["o/seven".into()]);
        std::fs::remove_dir_all(&work)?;
        let name = work
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        assert_eq!(folders.home, name, "no repository, and yet a place");
        assert_eq!(folders.found.len(), 2);
        assert_eq!(seven.home.as_deref(), Some("o/seven"), "one project");
        assert_eq!(seven.found.len(), 1);
        let spiral = &folders.found["o/spiral"];
        assert_eq!((spiral.branch.as_deref(), spiral.skills), (Some("main"), 2));
        Ok(())
    }
}
