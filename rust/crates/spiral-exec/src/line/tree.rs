//! The run's own worktree, and git as a run needs it: without a prompt,
//! without the project's hooks, and with a key only for the one call that
//! needs it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use spiral_core::factory_line::work;
use spiral_core::redact::redact;
use spiral_store::connections;

/// The word for a project's code home and its name there. Both are empty
/// where the project has none.
pub fn home(project: &Path, spiral: &Path) -> (String, String) {
    // As it is written; else as the person's own short names for hosts read.
    let written = git(project, &["config", "--get", "remote.origin.url"]);
    let read = |url: Result<String, String>| url.ok().and_then(|url| work::remote(&url));
    let full = || read(git(project, &["remote", "get-url", "origin"]));
    let known = |found: &(String, String)| found.0.contains('.');
    let Some((host, repo)) = read(written).filter(known).or_else(full) else {
        return Default::default();
    };
    let all = connections::read(spiral).unwrap_or_default();
    let own = all.get("gitlab").and_then(|one| one.host.as_deref());
    let code = match host.as_str() {
        "github.com" | "ssh.github.com" => "github",
        "gitlab.com" => "gitlab",
        host if own == Some(host) => "gitlab",
        _ => return Default::default(),
    };
    (code.into(), repo)
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_with(dir, args, &[])
}

/// `config` goes by the environment: an argument shows in the list of
/// processes.
pub fn git_with(dir: &Path, args: &[&str], config: &[(String, String)]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        // The project's hooks are for the person's own commits.
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", config.len().to_string())
        .stdin(Stdio::null());
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_TRACE",
        "GIT_CURL_VERBOSE",
    ] {
        command.env_remove(name);
    }
    for (at, (key, value)) in config.iter().enumerate() {
        command.env(format!("GIT_CONFIG_KEY_{at}"), key);
        command.env(format!("GIT_CONFIG_VALUE_{at}"), value);
    }
    let out = command
        .output()
        .map_err(|error| format!("git did not start: {error}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string());
    }
    let errors = String::from_utf8_lossy(&out.stderr);
    let last = errors.lines().rev().find(|line| !line.trim().is_empty());
    Err(format!(
        "git {}: {}",
        args.first().unwrap_or(&""),
        redact(last.unwrap_or("it failed"))
    ))
}

/// A run's worktree, and what it stands on.
#[derive(Debug, Clone)]
pub struct Tree {
    pub dir: PathBuf,
    /// The branch the work goes to, such as `main`.
    pub onto: String,
    /// The commit the work began at.
    pub base: String,
    pub branch: String,
}

impl Tree {
    /// The run's worktree, made when it is not there yet.
    pub fn of(folder: &Path, project: &Path, line: &str, id: &str) -> Result<Tree, String> {
        let short: String = id.chars().take(8).collect();
        let branch = format!("spiral/{line}-{short}");
        Tree::named(folder, project, "tree", branch, None)
    }

    /// A second worktree for what comes after the merge, from `base`.
    pub fn after(folder: &Path, project: &Path, first: &Tree, base: &str) -> Result<Tree, String> {
        let branch = format!("{}-docs", first.branch);
        let from = Some((first.onto.clone(), base.to_string()));
        Tree::named(folder, project, "docs", branch, from)
    }

    fn named(
        folder: &Path,
        project: &Path,
        name: &str,
        branch: String,
        from: Option<(String, String)>,
    ) -> Result<Tree, String> {
        let dir = folder.join(name);
        let note = folder.join(format!("{name}.base"));
        let known = std::fs::read_to_string(&note).unwrap_or_default();
        let (onto, base) = match (known.split_once('\n'), from) {
            (Some((onto, base)), _) => (onto.to_string(), base.trim().to_string()),
            (None, Some(from)) => from,
            (None, None) => start(project)?,
        };
        let text = format!("{onto}\n{base}\n");
        std::fs::write(&note, text).map_err(|error| error.to_string())?;
        if !dir.join(".git").exists() {
            let path = dir.display().to_string();
            // What a stop halfway left behind.
            let _ = git(project, &["worktree", "prune"]);
            let had = git(
                project,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/{branch}"),
                ],
            );
            match had {
                Ok(_) => git(project, &["worktree", "add", &path, &branch])?,
                Err(_) => git(
                    project,
                    &["worktree", "add", "--no-track", "-b", &branch, &path, &base],
                )?,
            };
        }
        Ok(Tree {
            dir,
            onto,
            base,
            branch,
        })
    }

    pub fn head(&self) -> Result<String, String> {
        git(&self.dir, &["rev-parse", "HEAD"])
    }

    /// Commit what an agent left lying, as the person git is set to.
    pub fn keep(&self, message: &str) -> Result<(), String> {
        git(&self.dir, &["add", "-A"])?;
        if git(&self.dir, &["diff", "--cached", "--quiet"]).is_ok() {
            return Ok(());
        }
        git(&self.dir, &["commit", "-q", "-m", message]).map(|_| ())
    }

    /// Take back what is not committed. What git ignores stays, such as a
    /// build's own store.
    pub fn drop_changes(&self) -> Result<(), String> {
        git(&self.dir, &["reset", "-q", "--hard"])?;
        git(&self.dir, &["clean", "-fdq"]).map(|_| ())
    }

    pub fn diff(&self) -> Result<String, String> {
        git(&self.dir, &["diff", &format!("{}...HEAD", self.base)])
    }

    pub fn files(&self) -> Result<Vec<String>, String> {
        let names = git(
            &self.dir,
            &["diff", "--name-only", &format!("{}...HEAD", self.base)],
        )?;
        Ok(names.lines().map(str::to_string).collect())
    }

    pub fn subjects(&self) -> Result<Vec<String>, String> {
        let range = format!("{}..HEAD", self.base);
        let log = git(&self.dir, &["log", "--reverse", "--format=%s", &range])?;
        Ok(log.lines().map(str::to_string).collect())
    }
}

/// The branch new work goes to and its newest commit, as the person's own
/// git finds them. Without a remote it is where the project stands.
fn start(project: &Path) -> Result<(String, String), String> {
    let here = |name: &str| git(project, &["rev-parse", "--verify", "-q", name]);
    if git(project, &["remote", "get-url", "origin"]).is_err() {
        let branch = git(project, &["symbolic-ref", "--short", "HEAD"])
            .map_err(|_| "The project stands on no branch.".to_string())?;
        let commit = here("HEAD").map_err(|_| "The project has no commit yet.".to_string())?;
        return Ok((branch, commit));
    }
    // Offline, the last known state must do.
    let _ = git(project, &["fetch", "-q", "origin"]);
    let named = git(
        project,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    );
    let named = named
        .ok()
        .and_then(|name| Some(name.strip_prefix("origin/")?.to_string()));
    let mut names = named
        .into_iter()
        .chain(["main".to_string(), "master".to_string()]);
    let found = names.find_map(|name| {
        let commit = here(&format!("refs/remotes/origin/{name}")).ok()?;
        Some((name, commit))
    });
    found.ok_or_else(|| "The project's main branch was not found.".into())
}

/// Put the run's worktrees away. The branches stay.
pub fn put_away(folder: &Path, project: &Path) {
    for name in ["tree", "docs"] {
        let dir = folder.join(name);
        if dir.exists() {
            // Without `--force`, git keeps one with changes in it.
            let _ = git(project, &["worktree", "remove", &dir.display().to_string()]);
        }
    }
}
