//! The projects' folders on this machine: where each is, the branch it is on
//! and how many skills it holds.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use spiral_core::factory_line::work;
use spiral_core::projects::ProjectFolder;
use spiral_core::serde_json;

/// Where a project keeps its skills, each in a folder of its own.
const SKILLS: [&str; 2] = [".claude/skills", ".agents/skills"];

/// The folders found, by project, and the first one added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Folders {
    pub found: BTreeMap<String, ProjectFolder>,
    pub home: Option<String>,
}

/// The list of the folders a person added, in Spiral's home.
const ADDED: &str = "projects.json";

/// A folder a person added, and the project it was then: what it goes by
/// while it cannot be read.
pub type Added = (PathBuf, String);

/// The folders added, oldest first. Nothing added is no error.
pub fn added(spiral_home: &Path) -> Result<Vec<Added>, String> {
    let file = spiral_home.join(ADDED);
    let text = match std::fs::read(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", file.display())),
    };
    serde_json::from_slice(&text).map_err(|error| format!("{}: {error}", file.display()))
}

/// Add `folder` to the list, once. Two folders of one project cannot both
/// stand in it, or work meant for one could run in the other. A list that
/// does not read is left as it is.
pub fn add(spiral_home: &Path, folder: &Path, known: &[String]) -> Result<(), String> {
    let mut all = added(spiral_home)?;
    if all.iter().any(|(path, _)| path == folder) {
        return Ok(());
    }
    let key =
        key_of(folder, known).ok_or_else(|| format!("{} is not a folder", folder.display()))?;
    let taken = all.iter().find(|(path, kept)| {
        key_of(path, known)
            .as_deref()
            .unwrap_or(kept)
            .eq_ignore_ascii_case(&key)
    });
    if let Some((path, _)) = taken {
        return Err(format!("{key} is already added, from {}", path.display()));
    }
    all.push((folder.to_path_buf(), key));
    keep(spiral_home, &all)
}

/// Take `folder` off the list. The folder itself is not touched.
pub fn remove(spiral_home: &Path, folder: &Path) -> Result<(), String> {
    let mut all = added(spiral_home)?;
    all.retain(|(path, _)| path != folder);
    keep(spiral_home, &all)
}

fn keep(spiral_home: &Path, all: &[Added]) -> Result<(), String> {
    let said = |error: std::io::Error| error.to_string();
    let text = serde_json::to_vec_pretty(all).map_err(|error| error.to_string())?;
    std::fs::create_dir_all(spiral_home).map_err(said)?;
    // Whole or not at all.
    let part = spiral_home.join(format!("{ADDED}.part"));
    std::fs::write(&part, text).map_err(said)?;
    std::fs::rename(&part, spiral_home.join(ADDED)).map_err(said)
}

/// The project a folder is: its repository, or its name without one. The work
/// items' spelling of a repository is its key; GitHub's names ignore case.
fn key_of(dir: &Path, known: &[String]) -> Option<String> {
    let key = found_at(dir)?.0;
    let same = known.iter().find(|known| known.eq_ignore_ascii_case(&key));
    Some(same.cloned().unwrap_or(key))
}

fn found_at(dir: &Path) -> Option<(String, ProjectFolder)> {
    if !dir.is_dir() {
        return None;
    }
    project_of(dir).or_else(|| Some((name_of(dir)?, folder_at(dir, None))))
}

/// Read each added folder. One that is gone keeps its row, so that it can be
/// removed; nothing runs in it.
pub fn read(added: &[Added], known: &[String]) -> Folders {
    let mut folders = Folders::default();
    for (dir, kept) in added {
        let (mut key, folder) = match found_at(dir) {
            Some((found, folder)) => (key_of(dir, known).unwrap_or(found), folder),
            None => (
                kept.clone(),
                ProjectFolder {
                    path: dir.to_string_lossy().into_owned(),
                    branch: Some("folder not found".into()),
                    skills: 0,
                    missing: true,
                },
            ),
        };
        // Two folders came to be one project since they were added: the
        // later one goes by its path rather than standing in for the other.
        if folders.found.contains_key(&key) {
            key = folder.path.clone();
        }
        folders.home.get_or_insert_with(|| key.clone());
        folders.found.insert(key, folder);
    }
    folders
}

fn project_of(dir: &Path) -> Option<(String, ProjectFolder)> {
    if !dir.join(".git").exists() {
        return None;
    }
    let key = remote_of(dir).or_else(|| name_of(dir))?;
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
        missing: false,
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

/// The project `origin` names: as it is written, else as git reads the
/// person's own short names for hosts.
fn remote_of(dir: &Path) -> Option<String> {
    let written = git(dir, &["config", "--get", "remote.origin.url"])?;
    let key = repo_of(&written, ssh_host);
    let github = |key: &String| key.matches('/').count() == 1;
    if key.as_ref().is_some_and(github) {
        return key;
    }
    let read = git(dir, &["remote", "get-url", "origin"]);
    read.and_then(|url| repo_of(&url, ssh_host)).or(key)
}

/// `owner/repo` for a repository at GitHub, which is where the work items
/// are. One elsewhere keeps its host (`host/owner/repo`), so it is never
/// taken for GitHub's project of that name. `None` for an address with no
/// host, such as a path on this machine. `ssh` says which host a name in
/// the person's ssh settings stands for.
fn repo_of(url: &str, ssh: impl Fn(&str) -> Option<String>) -> Option<String> {
    let (host, path) = work::remote(url)?;
    // As written: ssh's `Host` names mind the case.
    let host = host.split(':').next()?;
    // Nothing from `file:///path`, one letter from `C:/path`.
    if host.len() < 2 {
        return None;
    }
    let github = |host: &str| {
        ["github.com", "ssh.github.com", "www.github.com"]
            .iter()
            .any(|one| host.eq_ignore_ascii_case(one))
    };
    let over_ssh = url.starts_with("ssh://") || !url.contains("://");
    let at_github = github(host) || (over_ssh && ssh(host).is_some_and(|real| github(&real)));
    match at_github && path.matches('/').count() == 1 {
        true => Some(path),
        false => Some(format!("{}/{path}", host.to_ascii_lowercase())),
    }
}

/// The host ssh would connect to for `name`. It only reads the settings.
fn ssh_host(name: &str) -> Option<String> {
    if name.starts_with('-') {
        return None;
    }
    let said = Command::new("ssh").args(["-G", "--", name]).output().ok()?;
    let text = String::from_utf8_lossy(&said.stdout).into_owned();
    let host = text.lines().find_map(|line| line.strip_prefix("hostname "));
    host.filter(|_| said.status.success()).map(str::to_string)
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
    use super::*;

    #[test]
    fn only_a_github_remote_is_an_owner_and_a_repository() {
        let ssh = |name: &str| {
            ["work", "GitHubWork"]
                .contains(&name)
                .then(|| "github.com".to_string())
        };
        for url in [
            "git@github.com:o/spiral.git",
            "https://github.com/o/spiral",
            "https://token@GitHub.com/o/spiral.git",
            "ssh://git@github.com/o/spiral.git/",
            "ssh://git@ssh.github.com:443/o/spiral.git",
            "git@work:o/spiral.git",
            "git@GitHubWork:o/spiral.git",
        ] {
            assert_eq!(repo_of(url, ssh).as_deref(), Some("o/spiral"), "{url}");
        }
        for (url, key) in [
            ("git@GitLab.com:o/spiral.git", "gitlab.com/o/spiral"),
            ("https://mirror.example/o/spiral", "mirror.example/o/spiral"),
            (
                "https://proxy.example/github.com/o/spiral",
                "proxy.example/github.com/o/spiral",
            ),
            // Over https the ssh settings say nothing.
            ("https://work/o/spiral", "work/o/spiral"),
        ] {
            assert_eq!(repo_of(url, ssh).as_deref(), Some(key), "{url}");
        }
        for url in [
            "spiral",
            "/srv/git/o/spiral.git",
            "../o/spiral",
            "file:///srv/o/spiral",
            "C:/git/o/spiral",
            "https://proxy.example/https://github.com/o/spiral",
        ] {
            assert_eq!(repo_of(url, ssh), None, "{url}");
        }
    }

    #[test]
    fn gits_short_name_for_an_owner_is_read_out() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(format!("spiral-short-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        git(&dir, &["init"]);
        git(&dir, &["config", "url.git@github.com:o/.insteadOf", "gh:"]);
        git(&dir, &["remote", "add", "origin", "gh:spiral"]);
        let key = remote_of(&dir);
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(key.as_deref(), Some("o/spiral"));
        Ok(())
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
        assert_eq!(
            read(&[], &["o/spiral".into()]),
            Folders::default(),
            "nothing added, nothing found"
        );
        let list = work.join("home");
        let known = ["o/spiral".to_string(), "o/nyx".to_string()];
        let entry = |dir: &str| (work.join(dir), format!("o/{dir}"));
        let folders = read(&[entry("spiral"), entry("nyx"), entry("gone")], &known);
        assert_eq!(added(&list), Ok(Vec::new()));
        let spiral = work.join("spiral");
        assert_eq!(add(&list, &spiral, &known), Ok(()));
        assert_eq!(add(&list, &spiral, &known), Ok(()));
        let one = vec![(spiral.clone(), "o/spiral".to_string())];
        assert_eq!(added(&list), Ok(one), "kept, once");
        assert_eq!(add(&list, &work.join("nyx"), &known), Ok(()));
        let clash = work.join("twin/nyx");
        std::fs::create_dir_all(&clash)?;
        git(&clash, &["init"]);
        git(
            &clash,
            &["remote", "add", "origin", "git@github.com:O/Spiral.git"],
        );
        assert!(add(&list, &clash, &known).is_err(), "one folder a project");
        assert_eq!(remove(&list, &spiral), Ok(()));
        assert_eq!(remove(&list, &work.join("nyx")), Ok(()));
        assert_eq!(added(&list), Ok(Vec::new()), "taken off");
        assert!(spiral.is_dir(), "the folder stays");
        std::fs::write(list.join(ADDED), "nonsense")?;
        assert!(added(&list).is_err() && add(&list, &work, &known).is_err());
        git(&work, &["init", "-b", "main"]);
        git(
            &work,
            &["remote", "add", "origin", "git@github.com:O/Seven.git"],
        );
        let seven = read(&[(work.clone(), "w".into())], &["o/seven".into()]);
        std::fs::remove_dir_all(&work)?;
        assert_eq!(folders.home.as_deref(), Some("o/spiral"), "the first added");
        assert_eq!(folders.found.len(), 3);
        assert!(folders.found["o/gone"].missing, "kept, to be removed");
        assert_eq!(seven.home.as_deref(), Some("o/seven"), "one project");
        assert_eq!(seven.found.len(), 1);
        let spiral = &folders.found["o/spiral"];
        assert_eq!((spiral.branch.as_deref(), spiral.skills), (Some("main"), 2));
        Ok(())
    }
}
