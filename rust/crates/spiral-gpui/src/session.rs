//! What the session screen's chips read and do: the folder's branches, a
//! switch to one, and what is kept of the screen across a restart. A switch
//! is the only thing here that writes in a person's repository, and it runs
//! for a branch they picked, in a clean checkout.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use spiral_core::serde_json::{self, json, Value};

use crate::change::{self, git, text};

/// What a click or a key on the session screen asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// Open a chip's picker.
    Open(Menu),
    /// Close the picker.
    Close,
    /// Show or hide the changes panel.
    ToggleChanges,
    CloseChanges,
    /// Read the changes again after a read that failed; reads only.
    RetryChanges,
    /// Go to a project's folder.
    PickFolder(String),
    /// Add a folder as a project.
    AddFolder,
    /// Switch the listed folder to this branch.
    PickBranch(String),
    /// Go on with this agent; `None` is the Spiral Agent.
    PickAgent(Option<String>),
    /// Ask the agent for this thinking level.
    PickThinking(String),
    /// Fold or unfold the card of the project the window is in.
    FoldProject,
    /// Put away the conversation's notice.
    DismissNotice,
}

/// A chip that opens a picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Menu {
    Folder,
    Branch,
    Agent,
    Thinking,
}

/// A local branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub current: bool,
    /// The other worktree that has it checked out.
    pub elsewhere: Option<String>,
}

/// The local branches of the checkout `dir` is in, by name.
pub fn branches(dir: &Path) -> Result<Vec<Branch>, String> {
    let root = change::root(dir)?;
    let format = "--format=%(HEAD)%09%(refname:short)%09%(worktreepath)";
    let list = text(git(&root, &["for-each-ref", format, "refs/heads"]))?;
    Ok(list
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            let current = fields.next()? == "*";
            let name = fields.next()?.to_string();
            let elsewhere = fields
                .next()
                .filter(|path| !current && !path.is_empty())
                .map(str::to_string);
            Some(Branch {
                name,
                current,
                elsewhere,
            })
        })
        .collect())
}

/// Why the checkout cannot be switched; `None` when it is clean.
pub fn dirty(dir: &Path) -> Result<Option<String>, String> {
    // A commit made with no branch checked out is lost on the way out.
    if text(git(dir, &["symbolic-ref", "-q", "HEAD"])).is_err() {
        let refs = ["refs/heads", "refs/remotes", "refs/tags"];
        let mut holds = vec!["for-each-ref", "--contains", "HEAD"];
        holds.extend(refs);
        if text(git(dir, &holds))?.trim().is_empty() {
            return Ok(Some(
                "No branch holds the commit checked out here. Make one before you switch.".into(),
            ));
        }
    }
    let status = text(git(dir, &["status", "--porcelain"]))?;
    let files = status.lines().count();
    let noun = if files == 1 { "file" } else { "files" };
    Ok((files > 0).then(|| {
        format!("{files} uncommitted {noun}. Commit or stash before you switch branches.")
    }))
}

/// Switch the checkout `dir` is in to the local branch `name`. Refused while
/// anything in it is uncommitted; git refuses the rest itself.
pub fn switch(dir: &Path, name: &str) -> Result<(), String> {
    if let Some(why) = dirty(dir)? {
        return Err(why);
    }
    if !branches(dir)?.iter().any(|branch| branch.name == name) {
        return Err(format!("There is no branch `{name}` here any more."));
    }
    // No time limit: git killed half way through leaves a half switched tree.
    let done = git(
        dir,
        &["switch", "--no-guess", "--no-overwrite-ignore", name],
    )
    .output()
    .map_err(|error| error.to_string())?;
    if done.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&done.stderr);
    // Git names the files in the lines under its first.
    let lines = said.lines().map(str::trim).filter(|line| !line.is_empty());
    let why = lines.take(4).collect::<Vec<_>>().join(" ");
    Err(match why.is_empty() {
        true => "git did not switch".into(),
        false => why,
    })
}

/// The file in Spiral's home.
const KEPT: &str = "session_screen.json";

/// What of the session screen outlasts a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Kept {
    /// The project the window was in.
    pub project: Option<String>,
    /// The agent chosen in each project; none is the Spiral Agent.
    pub agents: BTreeMap<String, String>,
}

impl Kept {
    /// Nothing kept is no error.
    pub fn read(home: &Path) -> Result<Kept, String> {
        let file = home.join(KEPT);
        let said = |why: String| format!("{}: {why}", file.display());
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Kept::default())
            }
            Err(error) => return Err(said(error.to_string())),
        };
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| said(e.to_string()))?;
        let word = |value: &Value| value.as_str().map(str::to_string);
        let agents = value.get("agents").and_then(Value::as_object);
        Ok(Kept {
            project: value.get("project").and_then(word),
            agents: agents
                .into_iter()
                .flatten()
                .filter_map(|(project, agent)| Some((project.clone(), word(agent)?)))
                .collect(),
        })
    }

    /// Change what is kept. A file that does not read is left as it is.
    pub fn change(home: &Path, change: impl FnOnce(&mut Kept)) -> Result<(), String> {
        let mut kept = Kept::read(home)?;
        let before = kept.clone();
        change(&mut kept);
        if kept == before {
            return Ok(());
        }
        let said = |error: std::io::Error| error.to_string();
        let value = json!({ "project": kept.project, "agents": kept.agents });
        let bytes = serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(home).map_err(said)?;
        // Whole or not at all.
        let part: PathBuf = home.join(format!("{KEPT}.part"));
        std::fs::write(&part, bytes).map_err(said)?;
        std::fs::rename(&part, home.join(KEPT)).map_err(said)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    fn temp(name: &str) -> std::io::Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("spiral-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn a_switch_never_writes_over_an_ignored_file_or_drops_a_commit() -> Tested {
        let dir = temp("ignored")?;
        let run = |args: &[&str]| {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            let args: Vec<&str> = identity.iter().chain(args).copied().collect();
            text(git(&dir, &args))
        };
        run(&["init", "-q", "-b", "work"])?;
        std::fs::write(dir.join(".gitignore"), ".env\n")?;
        run(&["add", "."])?;
        run(&["commit", "-qm", "base"])?;
        run(&["switch", "-qc", "other"])?;
        std::fs::write(dir.join(".env"), "tracked\n")?;
        run(&["add", "-f", ".env"])?;
        run(&["commit", "-qm", "env"])?;
        run(&["switch", "-q", "work"])?;
        std::fs::write(dir.join(".env"), "mine\n")?;
        assert!(switch(&dir, "other").is_err_and(|why| why.contains(".env")));
        assert_eq!(std::fs::read_to_string(dir.join(".env"))?, "mine\n");

        run(&["switch", "-q", "--detach"])?;
        assert_eq!(dirty(&dir)?, None, "a branch still holds this commit");
        run(&["commit", "-qm", "loose", "--allow-empty"])?;
        assert!(dirty(&dir)?.is_some_and(|why| why.contains("No branch holds")));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn a_switch_takes_a_clean_checkout_and_says_why_it_does_not() -> Tested {
        let dir = temp("switch")?;
        let run = |args: &[&str]| {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            let args: Vec<&str> = identity.iter().chain(args).copied().collect();
            text(git(&dir, &args))
        };
        run(&["init", "-q", "-b", "work"])?;
        assert_eq!(branches(&dir)?, [], "nothing is committed yet");
        std::fs::write(dir.join("a.txt"), "one\n")?;
        assert_eq!(change::local_change(&dir)?.0.summary(), "+1 -0 · 1 file");
        run(&["add", "."])?;
        run(&["commit", "-qm", "base"])?;
        run(&["branch", "other"])?;
        let names = |all: Vec<Branch>| -> Vec<(String, bool)> {
            all.into_iter().map(|b| (b.name, b.current)).collect()
        };
        let before = [("other".to_string(), false), ("work".to_string(), true)];
        assert_eq!(names(branches(&dir)?), before);

        std::fs::write(dir.join("new.txt"), "two\nthree")?;
        let refused = switch(&dir, "other").err().unwrap_or_default();
        assert!(refused.contains("1 uncommitted file"), "{refused}");
        assert_eq!(names(branches(&dir)?), before, "nothing moved");
        assert_eq!(change::local_change(&dir)?.0.summary(), "+2 -0 · 1 file");

        std::fs::remove_file(dir.join("new.txt"))?;
        assert!(switch(&dir, "no-such").is_err());
        assert!(switch(&dir, "-c").is_err(), "a flag is no branch");
        switch(&dir, "other")?;
        assert!(branches(&dir)?
            .iter()
            .any(|b| b.current && b.name == "other"));
        assert_eq!(change::local_change(&dir)?.0.files, 0);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn what_is_kept_comes_back_and_a_broken_file_is_left() -> Tested {
        let home = temp("kept")?;
        assert_eq!(Kept::read(&home)?, Kept::default());
        Kept::change(&home, |kept| {
            kept.project = Some("o/a".into());
            kept.agents.insert("o/a".into(), "claude".into());
        })?;
        let kept = Kept::read(&home)?;
        assert_eq!(kept.project.as_deref(), Some("o/a"));
        assert_eq!(kept.agents.get("o/a").map(String::as_str), Some("claude"));
        std::fs::write(home.join(KEPT), "{")?;
        assert!(Kept::change(&home, |kept| kept.project = None).is_err());
        assert_eq!(std::fs::read_to_string(home.join(KEPT))?, "{");
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }
}
