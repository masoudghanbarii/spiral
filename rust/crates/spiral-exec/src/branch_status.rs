//! Reads a worktree's branch at the moment of asking (issue #4687). Every
//! answer comes from the folder and its Git directory; a Git that fails is an
//! error, never an earlier answer. Nothing here writes.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use spiral_core::branch_status::BranchStatus;

/// How long one plumbing call may take.
const LIMIT: Duration = Duration::from_secs(10);

/// `command`'s output, or an error once `limit` has passed: the process is
/// killed, so a hung one holds no thread of the caller's. A helper that keeps
/// its pipes open past it is not waited for.
pub fn output_within(command: &mut Command, limit: Duration) -> Result<Output, String> {
    fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                if pipe.read_to_end(&mut bytes).is_ok() {
                    // Nobody listens once the limit has passed.
                    let _ = send.send(bytes);
                }
            }
        });
        receive
    }
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run {program}: {e}"))?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let end = Instant::now() + limit;
    let left = || end.saturating_duration_since(Instant::now());
    let read = out
        .recv_timeout(left())
        .and_then(|out| Ok((out, err.recv_timeout(left())?)));
    if let Ok((stdout, stderr)) = read {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Ok(Output {
                        status,
                        stdout,
                        stderr,
                    })
                }
                Ok(None) if !left().is_zero() => std::thread::sleep(Duration::from_millis(1)),
                Ok(None) => break,
                Err(e) => return Err(format!("could not wait for {program}: {e}")),
            }
        }
    }
    // Already gone is as good as killed; the reap must not block either.
    let _ = child.kill();
    std::thread::spawn(move || child.wait());
    Err(format!(
        "{program} did not finish within {} seconds",
        limit.as_secs()
    ))
}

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
        .args(args);
    output_within(&mut command, LIMIT)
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

/// The `yymmddHHMMSS` of a run's worktree name, `issue-<n>-<stamp>` with or
/// without a collision suffix; `None` for any other name.
fn stamp(name: &str, issue: u64) -> Option<&str> {
    let rest = name.strip_prefix(&format!("issue-{issue}-"))?;
    let (stamp, suffix) = rest.split_at_checked(12)?;
    (stamp.bytes().all(|b| b.is_ascii_digit()) && (suffix.is_empty() || suffix.starts_with('-')))
        .then_some(stamp)
}

/// The worktree of the newest run of `issue` under the checkout at `repo`,
/// among those Git lists and the folders in `wt/`. `recorded` is the name the
/// newest run recorded; without one, the newest name wins, and an
/// `opencode/` branch newer than every folder means that run's worktree is
/// gone. `None` when it is gone: an older run's never stands in. Its folder
/// may be gone, or no longer a worktree; [`read`] says so.
pub fn find_worktree(
    repo: &Path,
    issue: u64,
    recorded: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    if real_dir(repo)?.is_none() {
        return Ok(None);
    }
    let output = git(repo, &["worktree", "list", "--porcelain"])?;
    if !output.status.success() {
        return Err(failed("worktree list", &output));
    }
    let mut paths: Vec<PathBuf> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .collect();
    let folder = repo.join("wt");
    let unread = |e: std::io::Error| format!("could not read {}: {e}", folder.display());
    match std::fs::read_dir(&folder) {
        Ok(entries) => {
            for entry in entries {
                paths.push(entry.map_err(unread)?.path());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(unread(e)),
    }
    let found = paths.into_iter().filter_map(|path| {
        let name = path.file_name()?.to_string_lossy().into_owned();
        stamp(&name, issue).is_some().then_some((name, path))
    });
    if let Some(recorded) = recorded {
        let variant = format!("{recorded}-");
        return Ok(found
            .filter(|(name, _)| name == recorded || name.starts_with(&variant))
            .max_by_key(|(name, _)| (name == recorded, name.clone()))
            .map(|(_, path)| path));
    }
    let Some((name, path)) = found.max() else {
        return Ok(None);
    };
    let branches = format!("refs/heads/opencode/issue-{issue}-*");
    let output = git(repo, &["for-each-ref", "--format=%(refname)", &branches])?;
    if !output.status.success() {
        return Err(failed("for-each-ref", &output));
    }
    let gone = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| stamp(line.strip_prefix("refs/heads/opencode/")?, issue))
        .any(|branch| Some(branch) > stamp(&name, issue));
    Ok((!gone).then_some(path))
}
