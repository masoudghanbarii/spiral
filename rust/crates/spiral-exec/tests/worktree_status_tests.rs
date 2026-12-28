//! worktree status tests (issue #4687): one regression per pitfall — a
//! live branch reads, a detached HEAD says so, a rebase nulls with its
//! reason, a removed folder is missing, an unborn branch is named, a
//! symlink resolves, a foreign directory is not-a-repository, and Git
//! failures propagate. Real git repositories in tempdirs by hand.

use spiral_exec::worktree_status::{branch_status, WorktreeBranch};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-wt-status-{}-{label}",
        std::process::id() as u64 + id * 1_000_000
    ))
}

fn run(dir: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "git {args:?} failed in {:?}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    )
    .into())
}

fn fresh_repo(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let dir = temp_dir(label);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    run(&dir, &["init", "-q", "-b", "work"])?;
    run(
        &dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.com",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ],
    )?;
    Ok(dir)
}

/// (handoff 3) A live worktree: the branch it is on, read now; a
/// checkout flip changes the answer at query time.
#[test]
fn a_branch_head_reads_the_live_name() -> Result<(), Box<dyn std::error::Error>> {
    let dir = fresh_repo("on-branch")?;
    match branch_status(&dir) {
        WorktreeBranch::OnBranch { name } => assert_eq!(name, "work"),
        other => panic!("on-branch: {other:?}"),
    }
    run(
        &dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.com",
            "checkout",
            "-qb",
            "other",
        ],
    )?;
    match branch_status(&dir) {
        WorktreeBranch::OnBranch { name } => assert_eq!(name, "other"),
        other => panic!("on-branch-flip: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// (pitfall one) A detached HEAD nulls with its reason — the recorded
/// branch name must not come back through it.
#[test]
fn a_detached_head_nulls_and_never_names_a_branch() -> Result<(), Box<dyn std::error::Error>> {
    let dir = fresh_repo("detached")?;
    run(
        &dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.com",
            "commit",
            "--allow-empty",
            "-qm",
            "second",
        ],
    )?;
    run(&dir, &["checkout", "-q", "--detach", "HEAD~1"])?;
    let status = branch_status(&dir);
    match &status {
        WorktreeBranch::Detached => {}
        other => panic!("detached: {other:?}"),
    }
    assert_eq!(status.branch(), None, "no recorded name may leak through");
    assert_eq!(status.reason(), "HEAD is detached");
    assert_eq!(status.display(), "unknown (detached)");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// (the rebase shape) A rebase in progress nulls with its own reason,
/// even though HEAD is also detached mid-rebase.
#[test]
fn a_rebase_in_progress_nulls_with_its_reason() -> Result<(), Box<dyn std::error::Error>> {
    let dir = fresh_repo("rebase")?;
    run(&dir, &["checkout", "-q", "-b", "side"])?;
    std::fs::write(dir.join("conflict.txt"), "theirs\n")?;
    run(&dir, &["add", "."])?;
    run(
        &dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.com",
            "commit",
            "-qm",
            "theirs",
        ],
    )?;
    run(&dir, &["checkout", "-q", "work"])?;
    std::fs::write(dir.join("conflict.txt"), "mine\n")?;
    run(&dir, &["add", "."])?;
    run(
        &dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.com",
            "commit",
            "-qm",
            "mine",
        ],
    )?;
    let _ = Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["rebase", "side"])
        .output()?;
    // The rebase is stopped on the conflict; the marker directory lives.
    if !dir.join(".git/rebase-merge").exists() {
        panic!("rebase: the fixture's rebase did not stop (no marker)");
    }
    match branch_status(&dir) {
        WorktreeBranch::RebaseInProgress => {}
        other => panic!("rebase: {other:?}"),
    }
    run(&dir, &["rebase", "--abort"])?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// (pitfall two) Not-a-repository and missing-path are distinct states,
/// each its own reason: a leftover directory that was never a repo, and
/// a path that does not exist at all.
#[test]
fn not_a_repo_and_missing_path_are_their_own_states() -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("not-a-repo");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("leftover.txt"), "x")?;
    match branch_status(&dir) {
        WorktreeBranch::NotARepository { .. } => {}
        other => panic!("not-a-repo: {other:?}"),
    }
    assert_eq!(
        branch_status(&dir).reason(),
        "the path is not inside a Git repository"
    );
    let gone = temp_dir("missing");
    let _ = std::fs::remove_dir_all(&gone);
    match branch_status(&gone) {
        WorktreeBranch::MissingPath { .. } => {}
        other => panic!("missing: {other:?}"),
    }
    assert_eq!(branch_status(&gone).reason(), "the path does not exist");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// (pitfall three) A symlinked worktree path resolves to its real root
/// and reads the branch as the real directory's.
#[test]
fn a_symlinked_path_resolves_and_reads_the_real_branch() -> Result<(), Box<dyn std::error::Error>> {
    let dir = fresh_repo("symlink")?;
    run(
        &dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.com",
            "checkout",
            "-qb",
            "aliased",
        ],
    )?;
    #[cfg(unix)]
    {
        let alias = temp_dir("symlink-alias");
        let _ = std::fs::remove_file(&alias);
        std::os::unix::fs::symlink(&dir, &alias)?;
        match branch_status(&alias) {
            WorktreeBranch::OnBranch { name } => assert_eq!(name, "aliased"),
            other => panic!("symlink: {other:?}"),
        }
        let _ = std::fs::remove_file(&alias);
    }
    #[cfg(not(unix))]
    panic!("the symlink fixture needs unix");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// (pitfall five) An unborn branch reads as such: the branch name
/// exists, HEAD does not, and the state says both.
#[test]
fn an_unborn_branch_reads_as_unborn() -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("unborn");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    run(&dir, &["init", "-q", "-b", "fresh"])?;
    match branch_status(&dir) {
        WorktreeBranch::Unborn { name } => assert_eq!(name, "fresh"),
        other => panic!("unborn: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// (pitfall four) A Git failure surfaces as the error state and never
/// substitutes a recorded branch: the repository's refs are hidden from
/// the plumbing, so the branch read cannot answer honestly.
#[test]
fn a_git_failure_propagates_instead_of_masking() -> Result<(), Box<dyn std::error::Error>> {
    let dir = fresh_repo("git-broken")?;
    let refs = dir.join(".git/refs");
    std::fs::rename(&refs, dir.join(".git/refs-hidden"))?;
    match branch_status(&dir) {
        WorktreeBranch::GitError { reason, .. } => {
            assert!(!reason.is_empty(), "the reason names git's words");
        }
        other => panic!("git-broken: {other:?}"),
    }
    let _ = std::fs::rename(dir.join(".git/refs-hidden"), &refs);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A linked worktree (the shape the runs create through `git worktree
/// add`): its branch reads without the parent's.
#[test]
fn a_linked_worktree_reads_its_own_branch() -> Result<(), Box<dyn std::error::Error>> {
    let parent = fresh_repo("linked-parent")?;
    run(
        &parent,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.com",
            "commit",
            "--allow-empty",
            "-qm",
            "seed",
        ],
    )?;
    let worktree = temp_dir("linked-worktree");
    run(
        &parent,
        &[
            "worktree",
            "add",
            "-b",
            "run-branch",
            worktree.to_string_lossy().as_ref(),
        ],
    )?;
    match branch_status(&worktree) {
        WorktreeBranch::OnBranch { name } => assert_eq!(name, "run-branch"),
        other => panic!("linked-worktree: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&worktree);
    let _ = std::fs::remove_dir_all(&parent);
    Ok(())
}
