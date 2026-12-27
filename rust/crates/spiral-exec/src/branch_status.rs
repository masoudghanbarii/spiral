//! Reads a worktree's branch at the moment of asking (issue #4687). Every
//! answer comes from the folder and its Git directory; a Git that fails is an
//! error, never an earlier answer. Nothing here writes.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use spiral_core::branch_status::BranchStatus;

/// Git on `dir` itself: an inherited `GIT_DIR` would answer for another
/// repository.
fn git(dir: &Path, args: &[&str]) -> Result<Output, String> {
    let mut command = Command::new("git");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(name);
    }
    command
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("could not run git: {e}"))
}

fn failed(args: &str, output: &Output) -> String {
    format!(
        "git {args} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

fn exists(path: &Path) -> Result<bool, String> {
    path.try_exists()
        .map_err(|e| format!("could not look at {}: {e}", path.display()))
}

/// The real path of the folder at `path`; `None` when no folder is there.
fn real_dir(path: &Path) -> Result<Option<PathBuf>, String> {
    match std::fs::canonicalize(path) {
        Ok(real) => Ok(real.is_dir().then_some(real)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(format!("could not resolve {}: {e}", path.display())),
    }
}

/// The live branch state of the worktree at `path`. At most three Git calls.
pub fn read(path: &Path) -> Result<BranchStatus, String> {
    let Some(dir) = real_dir(path)? else {
        return Ok(BranchStatus::MissingPath);
    };
    // A folder left behind inside another checkout has no `.git` of its own:
    // Git would walk up and answer with that checkout's branch.
    if !exists(&dir.join(".git"))? {
        return Ok(BranchStatus::NotRepository);
    }
    let output = git(
        &dir,
        &["rev-parse", "--show-toplevel", "--absolute-git-dir"],
    )?;
    if !output.status.success() {
        if String::from_utf8_lossy(&output.stderr).contains("not a git repository") {
            return Ok(BranchStatus::NotRepository);
        }
        return Err(failed("rev-parse", &output));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let (Some(top), Some(git_dir)) = (lines.next(), lines.next()) else {
        return Err("git rev-parse named no worktree".into());
    };
    if real_dir(Path::new(top))?.as_ref() != Some(&dir) {
        return Ok(BranchStatus::NotRepository);
    }
    let git_dir = Path::new(git_dir);
    if exists(&git_dir.join("rebase-merge"))? || exists(&git_dir.join("rebase-apply"))? {
        return Ok(BranchStatus::RebaseInProgress);
    }
    if exists(&git_dir.join("MERGE_HEAD"))? {
        return Ok(BranchStatus::MergeInProgress);
    }
    let output = git(&dir, &["symbolic-ref", "-q", "HEAD"])?;
    // Quietly exiting 1 is how Git says HEAD names no branch.
    if output.status.code() == Some(1) {
        return Ok(BranchStatus::Detached);
    }
    if !output.status.success() {
        return Err(failed("symbolic-ref", &output));
    }
    let head = String::from_utf8_lossy(&output.stdout);
    let Some(name) = head.trim().strip_prefix("refs/heads/") else {
        return Ok(BranchStatus::Detached);
    };
    let output = git(&dir, &["show-ref", "--verify", "-q", head.trim()])?;
    match output.status.code() {
        Some(0) => Ok(BranchStatus::OnBranch(name.to_string())),
        Some(1) if output.stderr.is_empty() => Ok(BranchStatus::Unborn(name.to_string())),
        _ => Err(failed("show-ref", &output)),
    }
}

/// The newest worktree of `issue` under the checkout at `repo`, by name:
/// those Git lists and the folders in `wt/`. Its folder may be gone, or no
/// longer a worktree; [`read`] says so. Branches play no part, so a worktree
/// that switched branch is still found.
pub fn find_worktree(repo: &Path, issue: u64) -> Result<Option<PathBuf>, String> {
    let output = git(repo, &["worktree", "list", "--porcelain"])?;
    if !output.status.success() {
        return Err(failed("worktree list", &output));
    }
    let mut found: Vec<PathBuf> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .collect();
    let folder = repo.join("wt");
    let unread = |e: std::io::Error| format!("could not read {}: {e}", folder.display());
    match std::fs::read_dir(&folder) {
        Ok(entries) => {
            for entry in entries {
                found.push(entry.map_err(unread)?.path());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(unread(e)),
    }
    let prefix = format!("issue-{issue}-");
    Ok(found
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            name.starts_with(&prefix).then_some((name, path))
        })
        .max()
        .map(|(_, path)| path))
}
