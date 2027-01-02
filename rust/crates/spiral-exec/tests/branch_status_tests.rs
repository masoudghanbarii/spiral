//! The live branch state of a worktree (issue #4687), against real Git.

use std::path::{Path, PathBuf};
use std::process::Command;

use spiral_core::branch_status::BranchStatus;
use spiral_exec::branch_status::{find_worktree, output_within, read};

type Tested = Result<(), Box<dyn std::error::Error>>;

/// A scratch folder that goes with its test.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> std::io::Result<Scratch> {
        let dir = std::env::temp_dir().join(format!("spiral-branch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(Scratch(dir.canonicalize()?))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> Tested {
    let done = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
        .arg("commit.gpgsign=false")
        .args(args)
        .output()?;
    if !done.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&done.stderr)).into());
    }
    Ok(())
}

fn commit(dir: &Path, file: &str, text: &str) -> Tested {
    std::fs::write(dir.join(file), text)?;
    git(dir, &["add", file])?;
    git(dir, &["commit", "-qm", text])
}

/// A repository on `main` with one commit.
fn repo(dir: &Path) -> Tested {
    std::fs::create_dir_all(dir)?;
    git(dir, &["init", "-q", "-b", "main"])?;
    commit(dir, "a", "one")
}

fn on(name: &str) -> BranchStatus {
    BranchStatus::OnBranch(name.into())
}

#[test]
fn a_switched_branch_is_read_live_and_a_detached_head_names_none() -> Tested {
    let scratch = Scratch::new("detached")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    assert_eq!(read(&dir)?, on("main"));
    git(&dir, &["switch", "-qc", "other"])?;
    assert_eq!(read(&dir)?, on("other"));
    git(&dir, &["switch", "-q", "--detach"])?;
    assert_eq!(read(&dir)?, BranchStatus::Detached);
    Ok(())
}

#[test]
fn a_stopped_rebase_reserves_its_branch_and_a_merge_names_none() -> Tested {
    let scratch = Scratch::new("midway")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    git(&dir, &["switch", "-qc", "side"])?;
    commit(&dir, "a", "side")?;
    git(&dir, &["switch", "-q", "main"])?;
    commit(&dir, "a", "main")?;
    assert!(git(&dir, &["merge", "side"]).is_err(), "it conflicts");
    assert_eq!(read(&dir)?, BranchStatus::MergeInProgress);
    git(&dir, &["merge", "--abort"])?;
    for backend in ["--merge", "--apply"] {
        assert!(git(&dir, &["rebase", backend, "side"]).is_err());
        let held = BranchStatus::RebaseInProgress(Some("main".into()));
        assert_eq!(read(&dir)?, held, "{backend}");
        git(&dir, &["rebase", "--abort"])?;
        // Started on a detached HEAD, it returns to no branch.
        git(&dir, &["switch", "-q", "--detach"])?;
        assert!(git(&dir, &["rebase", backend, "side"]).is_err());
        assert_eq!(read(&dir)?, BranchStatus::RebaseInProgress(None));
        git(&dir, &["rebase", "--abort"])?;
        git(&dir, &["switch", "-q", "main"])?;
    }
    assert_eq!(read(&dir)?, on("main"));
    Ok(())
}

#[test]
fn a_bisect_reserves_the_branch_it_started_on() -> Tested {
    let scratch = Scratch::new("bisect")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    commit(&dir, "a", "two")?;
    commit(&dir, "a", "three")?;
    let tree = scratch.0.join("tree");
    add(&dir, &tree)?;
    git(&tree, &["bisect", "start", "HEAD", "HEAD~2"])?;
    let held = BranchStatus::BisectInProgress(Some("opencode/tree".into()));
    assert_eq!(read(&tree)?, held);
    // The other worktree's bisect is not this one's.
    assert_eq!(read(&dir)?, on("main"));
    git(&tree, &["bisect", "reset"])?;
    git(&tree, &["switch", "-q", "--detach"])?;
    git(&tree, &["bisect", "start", "HEAD", "HEAD~2"])?;
    assert_eq!(read(&tree)?, BranchStatus::BisectInProgress(None));
    Ok(())
}

#[test]
fn unicode_whitespace_in_a_branch_name_survives_every_read() -> Tested {
    use spiral_exec::runner::checkout_base_branch;
    let scratch = Scratch::new("spaces")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    for name in ["a\u{a0}b\u{a0}", "a\u{3000}b\u{3000}"] {
        git(&dir, &["switch", "-qc", name, "main"])?;
        assert_eq!(read(&dir)?, on(name));
        let base = checkout_base_branch(&dir.to_string_lossy());
        assert_eq!(base.as_deref(), Some(name));
        git(&dir, &["bisect", "start"])?;
        let held = BranchStatus::BisectInProgress(Some(name.into()));
        assert_eq!(read(&dir)?, held);
        git(&dir, &["bisect", "reset"])?;
        commit(&dir, "a", name)?;
        git(&dir, &["switch", "-q", "main"])?;
        commit(&dir, "a", &format!("main past {name}"))?;
        git(&dir, &["switch", "-q", name])?;
        assert!(git(&dir, &["rebase", "main"]).is_err(), "it conflicts");
        let held = BranchStatus::RebaseInProgress(Some(name.into()));
        assert_eq!(read(&dir)?, held);
        git(&dir, &["rebase", "--abort"])?;
        git(&dir, &["switch", "-q", "main"])?;
    }
    Ok(())
}

#[test]
fn a_branch_without_a_commit_is_unborn() -> Tested {
    let scratch = Scratch::new("unborn")?;
    git(&scratch.0, &["init", "-q", "-b", "fresh"])?;
    assert_eq!(read(&scratch.0)?, BranchStatus::Unborn("fresh".into()));
    Ok(())
}

#[test]
fn no_folder_and_no_repository_are_not_a_detached_head() -> Tested {
    let scratch = Scratch::new("absent")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    assert_eq!(read(&scratch.0.join("gone"))?, BranchStatus::MissingPath);
    assert_eq!(read(&dir.join("a"))?, BranchStatus::MissingPath, "a file");
    assert_eq!(read(&dir.join("a/deeper"))?, BranchStatus::MissingPath);
    assert_eq!(read(&scratch.0)?, BranchStatus::NotRepository);
    // Left behind inside a checkout: its branch is not this folder's.
    let left = dir.join("wt/issue-1-260101000000");
    std::fs::create_dir_all(&left)?;
    assert_eq!(read(&left)?, BranchStatus::NotRepository);
    // Left behind by a pruned worktree: its `.git` names nothing.
    std::fs::write(left.join(".git"), "gitdir: /nowhere/at/all\n")?;
    assert_eq!(read(&left)?, BranchStatus::NotRepository);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_symlinked_worktree_resolves_to_its_own_root() -> Tested {
    let scratch = Scratch::new("symlink")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    let link = scratch.0.join("link");
    std::os::unix::fs::symlink(&dir, &link)?;
    assert_eq!(read(&link)?, on("main"));
    // A link to a folder inside the checkout is still not its root.
    std::fs::create_dir(dir.join("sub"))?;
    let inner = scratch.0.join("inner");
    std::os::unix::fs::symlink(dir.join("sub"), &inner)?;
    assert_eq!(read(&inner)?, BranchStatus::NotRepository);
    Ok(())
}

#[test]
fn a_git_that_fails_is_an_error() -> Tested {
    let scratch = Scratch::new("broken")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    std::fs::write(dir.join(".git/refs/heads/main"), "garbage\n")?;
    assert!(read(&dir).is_err(), "a broken ref");
    std::fs::write(dir.join(".git/config"), "[\n")?;
    let said = read(&dir).err().unwrap_or_default();
    assert!(said.contains("config"), "{said}");
    assert!(find_worktree(&dir, 1, &[]).is_err());
    Ok(())
}

fn add(repo: &Path, path: &Path) -> Tested {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let branch = format!("opencode/{name}");
    git(
        repo,
        &["worktree", "add", "-qb", &branch, &path.to_string_lossy()],
    )
}

#[test]
fn the_newest_worktree_of_an_issue_is_found_whatever_its_branch() -> Tested {
    let scratch = Scratch::new("find")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    let find = |issue, recorded: &[&str]| find_worktree(&dir, issue, recorded);
    assert_eq!(find(7, &[])?, None);
    let old = scratch.0.join("trees/issue-7-260101000000");
    let new = scratch.0.join("trees/issue-7-260102000000");
    add(&dir, &old)?;
    add(&dir, &new)?;
    // Names that are no run's sort after every stamp and count for nothing.
    for other in ["issue-7-review", "issue-7-2601030000001", "issue-7-zz"] {
        std::fs::create_dir_all(dir.join("wt").join(other))?;
    }
    git(&new, &["switch", "-qc", "moved"])?;
    assert_eq!(find(7, &[])?, Some(new.clone()));
    assert_eq!(read(&new)?, on("moved"));
    assert_eq!(find(70, &[])?, None);
    // An older recorded name does not beat a newer folder.
    let recorded = ["issue-7-260101000000"];
    assert_eq!(find(7, &recorded)?, Some(new.clone()));
    // Removed from disk, still listed by Git.
    std::fs::remove_dir_all(&new)?;
    assert_eq!(find(7, &[])?, Some(new.clone()));
    assert_eq!(read(&new)?, BranchStatus::MissingPath);
    // Gone from Git too: the older run's worktree does not stand in.
    git(&dir, &["worktree", "prune"])?;
    assert_eq!(find(7, &[])?, None, "its branch is still there");
    assert_eq!(find(7, &["issue-7-260102000000"])?, None);
    Ok(())
}

#[test]
fn a_collision_variant_answers_for_the_recorded_name() -> Tested {
    let scratch = Scratch::new("variant")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    let variant = scratch.0.join("trees/issue-7-260101000000-b1af3e");
    add(&dir, &variant)?;
    let recorded = ["issue-7-260101000000"];
    assert_eq!(find_worktree(&dir, 7, &recorded)?, Some(variant.clone()));
    assert_eq!(find_worktree(&dir, 7, &[])?, Some(variant));
    // A newer recorded name with no folder and no branch.
    let newer = ["issue-7-260101000000", "issue-7-260102000000"];
    assert_eq!(find_worktree(&dir, 7, &newer)?, None);
    Ok(())
}

#[test]
fn a_rerun_of_a_taken_name_answers_for_the_latest_attempt() -> Tested {
    let scratch = Scratch::new("rerun")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    let recorded = ["issue-7-260101000000"];
    let mut latest = scratch.0.join("trees/issue-7-260101000000");
    add(&dir, &latest)?;
    for number in [2, 10] {
        latest = scratch
            .0
            .join(format!("trees/issue-7-260101000000-{number}"));
        add(&dir, &latest)?;
        assert_eq!(find_worktree(&dir, 7, &recorded)?, Some(latest.clone()));
    }
    Ok(())
}

#[test]
fn a_checkout_that_is_gone_has_no_worktree() -> Tested {
    let scratch = Scratch::new("nocheckout")?;
    assert_eq!(find_worktree(&scratch.0.join("gone"), 1, &[])?, None);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_call_that_hangs_is_an_error_after_its_limit() -> Tested {
    use std::time::{Duration, Instant};
    let started = Instant::now();
    let limit = Duration::from_millis(200);
    let hung = output_within(Command::new("sleep").arg("30"), limit);
    assert!(hung.is_err(), "{hung:?}");
    // A helper that outlives the call keeps the pipes open.
    let held = output_within(Command::new("sh").args(["-c", "sleep 30 &"]), limit);
    assert!(held.is_err(), "{held:?}");
    // The helper ends with its group.
    let scratch = Scratch::new("group")?;
    let pid = scratch.0.join("pid");
    let script = format!("sleep 30 & echo $! > {}", pid.display());
    assert!(output_within(Command::new("sh").args(["-c", &script]), limit).is_err());
    let helper = std::fs::read_to_string(&pid)?;
    let alive = || {
        Command::new("kill")
            .args(["-0", helper.trim()])
            .output()
            .is_ok_and(|done| done.status.success())
    };
    while alive() && started.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(), "the helper outlived the call");
    assert!(started.elapsed() < Duration::from_secs(10));
    let said = output_within(Command::new("echo").arg("hi"), Duration::from_secs(10))?;
    assert_eq!(said.stdout, b"hi\n");
    Ok(())
}

#[test]
fn the_dispatch_read_records_no_branch_on_a_detached_checkout() -> Tested {
    use spiral_exec::runner::checkout_base_branch;
    let scratch = Scratch::new("dispatch")?;
    let dir = scratch.0.join("r");
    repo(&dir)?;
    let path = dir.to_string_lossy();
    assert_eq!(checkout_base_branch(&path).as_deref(), Some("main"));
    git(&dir, &["switch", "-q", "--detach"])?;
    assert_eq!(checkout_base_branch(&path), None, "not the word HEAD");
    Ok(())
}
