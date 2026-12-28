//! spiral_exec::worktree_status — the live Git branch state of an agent
//! worktree (issue #4687). Consumers read whatever branch was recorded
//! when a worktree was created; the moment a rebase starts, a checkout
//! detaches HEAD, or the directory is removed and recreated, that
//! recorded name goes stale — silently, because it still looks plausible.
//!
//! This module reads Git HEAD at query time and answers what is actually
//! there, never a remembered value:
//!
//!   * [`WorktreeBranch::OnBranch`] — HEAD points at a branch; the name
//!     is the live one;
//!   * [`WorktreeBranch::Unborn`] — the branch exists but has no commits
//!     yet (a fresh `git init` worktree);
//!   * [`WorktreeBranch::Detached`] — HEAD points at a commit directly;
//!   * [`WorktreeBranch::RebaseInProgress`] /
//!     [`WorktreeBranch::MergeInProgress`] — the repository's in-progress
//!     markers are live; these and Detached are the null-family: **no
//!     branch identity**, each with its reason;
//!   * [`WorktreeBranch::NotARepository`] — the resolved path is not
//!     inside any repository (distinct from the null-family: a leftover
//!     directory from a removed worktree is not a detached HEAD);
//!   * [`WorktreeBranch::MissingPath`] — the path does not exist at all;
//!   * [`WorktreeBranch::GitError`] — Git itself failed (a missing
//!     binary, an unreadable repository): propagated to the caller,
//!     never masked with a recorded answer.
//!
//! Every path resolves to its real path before anything runs
//! ([`std::path::Path::canonicalize`] — a symlinked worktree path
//! compares against the repository's real root and runs Git there), and
//! the resolved path is what every Git invocation and membership check
//! uses.
//!
//! Git runs without its optional locks (the change reads' rule): a run
//! at work in the same folder is never in the reader's way.

use std::path::{Path, PathBuf};

/// The live branch state of a worktree path, read at query time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeBranch {
    /// HEAD points at a branch: the live name.
    OnBranch {
        /// The branch HEAD is on, right now.
        name: String,
    },
    /// The branch HEAD is on exists but has no commits yet — it carries a
    /// name but no commit to diff against.
    Unborn {
        /// The (not-yet-born) branch's name.
        name: String,
    },
    /// HEAD points at a commit directly: no branch identity.
    Detached,
    /// A rebase is in progress (the repository's `rebase-merge` or
    /// `rebase-apply` markers are live).
    RebaseInProgress,
    /// A merge is in progress (`MERGE_HEAD` present).
    MergeInProgress,
    /// The resolved path is not inside any Git repository.
    NotARepository {
        /// The resolved path that was checked.
        path: String,
    },
    /// The path does not exist (a removed worktree directory).
    MissingPath {
        /// The path the caller asked about.
        path: String,
    },
    /// Git itself failed (a missing binary, an unreadable repository).
    GitError {
        /// The resolved path Git refused.
        path: String,
        /// Git's own words (the first non-empty stderr line).
        reason: String,
    },
}

impl WorktreeBranch {
    /// The branch name a caller may act on: `Some` only for
    /// [`WorktreeBranch::OnBranch`]. Every other state — the null-family,
    /// the not-a-repository and missing-path outcomes, and Git errors —
    /// is `None`, with [`WorktreeBranch::reason`] saying why.
    pub fn branch(&self) -> Option<&str> {
        match self {
            Self::OnBranch { name } => Some(name),
            _ => None,
        }
    }

    /// The human-readable reason the state is what it is (the branch's
    /// own name on [`WorktreeBranch::OnBranch`]).
    pub fn reason(&self) -> &str {
        match self {
            Self::OnBranch { name } => name,
            Self::Unborn { .. } => "the branch has no commits yet",
            Self::Detached => "HEAD is detached",
            Self::RebaseInProgress => "a rebase is in progress",
            Self::MergeInProgress => "a merge is in progress",
            Self::NotARepository { .. } => "the path is not inside a Git repository",
            Self::MissingPath { .. } => "the path does not exist",
            Self::GitError { reason, .. } => reason,
        }
    }

    /// The live branch with the JSON answer's null-wording:
    /// `Some("fix/x")`, or `Some("unknown (<reason>)")` for the
    /// null-family, the not-a-repository and Git-error outcomes, and
    /// `Some("missing")` for a path that no longer exists.
    pub fn display(&self) -> &str {
        match self {
            Self::OnBranch { name } => name,
            Self::Unborn { name } => name,
            Self::Detached => "unknown (detached)",
            Self::RebaseInProgress => "unknown (rebase in progress)",
            Self::MergeInProgress => "unknown (merge in progress)",
            Self::NotARepository { .. } => "unknown (not a repository)",
            Self::MissingPath { .. } => "missing",
            Self::GitError { .. } => "unknown (git failed)",
        }
    }
}

/// The worktree path's real root: the resolved path every later Git
/// invocation runs against, symlinks gone. `None` when the path does not
/// exist at all (a removed worktree).
fn resolve(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok()
}

/// Git, without its optional locks, over the resolved path.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|_| "git could not be run (the binary is missing?)".to_string())?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    Err(stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(&stderr)
        .to_string())
}

/// The live branch state of `path`, read at query time. The caller
/// passes any path — an absolute worktree path, a symlinked alias, a
/// directory somebody already removed — and every answer is the current
/// truth; [`WorktreeBranch::branch`] is `None` whenever the state
/// carries no identity.
pub fn branch_status(path: &Path) -> WorktreeBranch {
    // The real path first (issue #4687): a symlinked worktree must
    // resolve before any membership check, or a valid worktree looks
    // foreign and a foreign path looks like this worktree's.
    let Some(resolved) = resolve(path) else {
        return WorktreeBranch::MissingPath {
            path: path.to_string_lossy().into_owned(),
        };
    };
    // The repository membership through the plumbing, never a parsed
    // saved field: `rev-parse --git-dir` answers both "inside a
    // repository" and where the metadata directory lives (a relative
    // answer resolves against the resolved path). A plumbing failure is
    // not-a-repository only when no `.git` marker exists either — a
    // repository whose Git breaks is [`WorktreeBranch::GitError`], never
    // a silent "outside".
    match git(&resolved, &["rev-parse", "--git-dir"]) {
        Ok(dir) => {
            let git_dir = PathBuf::from(dir.trim());
            let git_dir = if git_dir.is_absolute() {
                git_dir
            } else {
                resolved.join(git_dir)
            };
            self_finish(git_dir, &resolved)
        }
        Err(reason) => {
            if resolved.join(".git").exists() {
                WorktreeBranch::GitError {
                    path: resolved.to_string_lossy().into_owned(),
                    reason,
                }
            } else {
                WorktreeBranch::NotARepository {
                    path: resolved.to_string_lossy().into_owned(),
                }
            }
        }
    }
}

/// The state of the repository `git-dir` resolved: the in-progress
/// markers first, then HEAD's identity.
fn self_finish(git_dir: PathBuf, resolved: &Path) -> WorktreeBranch {
    // The in-progress markers (inside the git dir): checked first, so a
    // mid-rebase detached HEAD answers as null-with-reason, never as the
    // rebase's temporary state name.
    if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
        return WorktreeBranch::RebaseInProgress;
    }
    if git_dir.join("MERGE_HEAD").exists() {
        return WorktreeBranch::MergeInProgress;
    }
    // The live branch name: `symbolic-ref --short HEAD` succeeds only
    // when a branch is checked out; its own failure text distinguishes
    // detached from unborn.
    match git(resolved, &["symbolic-ref", "--short", "HEAD"]) {
        Ok(name) => {
            let name = name.trim().to_string();
            // The branch is checked out; is it born? `rev-parse --verify
            // HEAD` fails with the unborn branch's own words ("Needed a
            // single revision" is git's spelling for an unresolved HEAD
            // on an unborn branch).
            match git(resolved, &["rev-parse", "--verify", "HEAD"]) {
                Ok(_) => WorktreeBranch::OnBranch { name },
                Err(reason) => {
                    // The unborn branch's own words, case as git writes
                    // them ("Needed a single revision", "unknown
                    // revision", "unborn branch").
                    let lowered = reason.to_lowercase();
                    if lowered.contains("unborn")
                        || lowered.contains("no such branch")
                        || lowered.contains("unknown revision")
                        || lowered.contains("needed a single revision")
                    {
                        WorktreeBranch::Unborn { name }
                    } else {
                        WorktreeBranch::GitError {
                            path: resolved.to_string_lossy().into_owned(),
                            reason,
                        }
                    }
                }
            }
        }
        Err(reason) if reason.contains("not a symbolic ref") => WorktreeBranch::Detached,
        Err(reason) => WorktreeBranch::GitError {
            path: resolved.to_string_lossy().into_owned(),
            reason,
        },
    }
}
