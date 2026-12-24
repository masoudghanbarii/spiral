//! The desk's actions on the issue agent: assign, run next and stop.
//!
//! Assigning uses the `agent-ready` label, the way a person does on GitHub.
//! Running next writes one file into the issue agent's control folder.
//! The control folder has no "stop", so stopping ends the run's own process
//! group, the way the issue agent itself ends an overdue run.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use spiral_core::desk::{DeskEffect, DeskMsg};
use spiral_core::serde_json::{json, Value};
use spiral_core::span::ItemRef;
use spiral_exec::github::GitHub;

use crate::feed::{daemon_dir, read_registry};

const READY: &str = "agent-ready";
/// How long a run gets to end by itself before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Run one desk effect to its end.
pub fn run(gh: &dyn GitHub, effect: DeskEffect) -> DeskMsg {
    let (item, result) = match effect {
        DeskEffect::Assign(item) => {
            let result = assign(gh, &item);
            (item, result)
        }
        DeskEffect::RunNext(item) => {
            let result = agent_dir().and_then(|dir| run_next(&dir, &item));
            (item, result)
        }
        DeskEffect::Stop { item, run } => {
            let result = agent_dir().and_then(|dir| stop(gh, &dir, &item, run));
            (item, result)
        }
        DeskEffect::ReadLog { item, file, next } => {
            let chunk = daemon_dir().and_then(|dir| crate::log::read(&dir, &item, &file, next));
            return DeskMsg::LogRead { item, chunk };
        }
        DeskEffect::ReadChange {
            item,
            worktree,
            pull,
        } => {
            let result = crate::change::read(&item, worktree.as_deref(), pull);
            return DeskMsg::ChangeRead { item, result };
        }
    };
    DeskMsg::ActionFinished { item, result }
}

fn agent_dir() -> Result<std::path::PathBuf, String> {
    daemon_dir().ok_or_else(|| "The issue agent's folder was not found".into())
}

fn repo(item: &ItemRef) -> String {
    format!("{}/{}", item.owner, item.repo)
}

fn assign(gh: &dyn GitHub, item: &ItemRef) -> Result<String, String> {
    let repo = repo(item);
    let labels = gh
        .issue_labels(&repo, item.issue)
        .map_err(|e| format!("Could not read {item}: {e}"))?;
    // Only a label that goes on is an event; one already there says nothing.
    if labels.iter().any(|label| label == READY) {
        gh.remove_label(&repo, item.issue, READY)
            .map_err(|e| format!("Could not relabel {item}: {e}"))?;
    }
    gh.add_label(&repo, item.issue, READY)
        .map_err(|e| format!("Could not assign {item}: {e}"))?;
    Ok(format!(
        "{item} is labelled {READY}; the issue agent will queue it"
    ))
}

fn run_next(dir: &Path, item: &ItemRef) -> Result<String, String> {
    let control = dir.join("state/control");
    let failed = |e: std::io::Error| format!("Could not reach the issue agent: {e}");
    std::fs::create_dir_all(&control).map_err(failed)?;
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let file = control.join(format!("{ms}-front.op.json"));
    // Renamed into place, so the issue agent never reads half a file.
    let half = control.join(format!("{ms}-front.op.json.tmp"));
    let op = json!({"op": "front", "repo": repo(item), "num": item.issue});
    std::fs::write(&half, op.to_string()).map_err(failed)?;
    std::fs::rename(&half, &file).map_err(failed)?;
    Ok(format!("{item} runs next"))
}

fn stop(gh: &dyn GitHub, dir: &Path, item: &ItemRef, run: u64) -> Result<String, String> {
    let pid = run_process(dir, item, run)?;
    // First, so nothing queues the issue again once the run is gone.
    let unlabelled = gh.remove_label(&repo(item), item.issue, READY);
    signal("-TERM", pid)?;
    let asked = Instant::now();
    while is_run(pid, item) && asked.elapsed() < STOP_GRACE {
        std::thread::sleep(Duration::from_millis(100));
    }
    if is_run(pid, item) {
        signal("-KILL", pid)?;
        std::thread::sleep(Duration::from_millis(300));
        if is_run(pid, item) {
            return Err(format!("Run {run} on {item} did not stop"));
        }
    }
    match unlabelled {
        Ok(()) => Ok(format!("Stopped run {run} on {item}")),
        Err(e) => Err(format!(
            "Stopped run {run}, but {item} still has {READY} and may be queued again: {e}"
        )),
    }
}

/// The process of this very run. The registry is read again here: the run
/// the click named may have ended, and its number may name a stranger now.
fn run_process(dir: &Path, item: &ItemRef, run: u64) -> Result<u32, String> {
    let gone = || format!("Run {run} on {item} has already ended");
    let registry = read_registry(dir).ok_or("The issue agent's runs could not be read")?;
    let entry = registry.get(run.to_string()).ok_or_else(gone)?;
    let same = entry.get("repo").and_then(Value::as_str) == Some(repo(item).as_str())
        && entry.get("issue").and_then(Value::as_u64) == Some(item.issue);
    let pid = entry
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 1 && same)
        .ok_or_else(gone)?;
    if is_run(pid, item) {
        Ok(pid)
    } else {
        Err(gone())
    }
}

/// Whether `pid` leads its own process group and works on this issue: the
/// issue agent names the worktree `issue-<number>-<time>` on its command.
fn is_run(pid: u32, item: &ItemRef) -> bool {
    let Ok(output) = Command::new("/bin/ps")
        .args(["-ww", "-o", "pgid=,stat=,command=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    let line = String::from_utf8_lossy(&output.stdout);
    let mut words = line.split_whitespace();
    words.next() == Some(pid.to_string().as_str())
        && words.next().is_some_and(|stat| !stat.starts_with('Z'))
        && line.contains(&format!("issue-{}-", item.issue))
}

fn signal(name: &str, group: u32) -> Result<(), String> {
    // A group that ended in between is what was asked for, so the exit code
    // says nothing; the caller looks again.
    Command::new("/bin/kill")
        .args([name, "--", &format!("-{group}")])
        .status()
        .map(drop)
        .map_err(|e| format!("could not run kill: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_exec::github::FakeGitHub;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    fn scratch(name: &str) -> std::io::Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("spiral-desk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state"))?;
        Ok(dir)
    }

    fn register(dir: &Path, pid: u32) -> std::io::Result<()> {
        let entry = json!({"7": {"pid": pid, "repo": "o/r", "issue": 3, "wall_start": 1.0}});
        std::fs::write(dir.join("state/run_registry.json"), entry.to_string())
    }

    #[test]
    fn run_next_leaves_one_whole_control_file() -> Tested {
        let dir = scratch("front")?;
        run_next(&dir, &ItemRef::parse("o/r#3")?)?;
        let files: Vec<_> =
            std::fs::read_dir(dir.join("state/control"))?.collect::<Result<_, _>>()?;
        assert_eq!(files.len(), 1);
        assert!(files[0]
            .file_name()
            .to_string_lossy()
            .ends_with("-front.op.json"));
        let op: Value = spiral_core::serde_json::from_slice(&std::fs::read(files[0].path())?)?;
        assert_eq!(op, json!({"op": "front", "repo": "o/r", "num": 3}));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn stop_ends_the_runs_group_and_nothing_else() -> Tested {
        let dir = scratch("stop")?;
        let item = ItemRef::parse("o/r#3")?;
        let gh = FakeGitHub::default();
        let start = |name: &str| {
            Command::new("/bin/sh")
                .args(["-c", "sleep 60 & wait", name])
                .process_group(0)
                .spawn()
        };
        // A process on another issue has the registered number: spared.
        let mut stranger = start("issue-33-1")?;
        register(&dir, stranger.id())?;
        assert!(stop(&gh, &dir, &item, 7).is_err());
        assert!(stranger.try_wait()?.is_none());
        assert!(gh.labels().is_empty());
        signal("-KILL", stranger.id())?;
        stranger.wait()?;

        let mut child = start("issue-3-1")?;
        register(&dir, child.id())?;
        assert!(stop(&gh, &dir, &item, 8).is_err());
        assert!(child.try_wait()?.is_none());
        stop(&gh, &dir, &item, 7)?;
        assert!(!child.wait()?.success());
        assert_eq!(gh.labels().len(), 1);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
