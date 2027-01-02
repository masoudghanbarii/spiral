//! The desk's actions on the issue agent (issue #3783, PR #3785, ported to
//! the drill-down shell): assign, run next and stop.
//!
//! Assigning uses the `agent-ready` label, the way a person does on GitHub.
//! Running next writes one file into the issue agent's control folder.
//! The control folder has no "stop", so stopping ends the run's own process
//! group, the way the issue agent itself ends an overdue run.
//!
//! What runs *now* and what waits *now* lives in the issue agent's own
//! registry and queue ([`DeskFacts`]), read beside every trace ingest - a run
//! the trace never saw finish does not read as "building" forever.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::change::Reading;
use spiral_core::desk::{DaemonSnapshot, LiveRun};
use spiral_core::run_log::LogChunk;
use spiral_core::serde_json::{json, Value};
use spiral_core::span::ItemRef;
use spiral_exec::github::GitHub;

const READY: &str = "agent-ready";
/// How long the first click on "Stop run" waits for the second.
pub const STOP_CONFIRM_SECONDS: u64 = 5;
/// How long a run gets to end by itself before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// An action on the issue agent, sent to the background executor.
#[derive(Debug, Clone, PartialEq)]
pub enum DeskEffect {
    /// Put the `agent-ready` label on the issue: the issue agent queues it.
    Assign(ItemRef),
    /// Move a queued issue to the front of the issue agent's queue.
    RunNext(ItemRef),
    /// End this run, and take `agent-ready` off so it does not come back.
    Stop { item: ItemRef, run: u64 },
}

/// One answer back from the executor.
#[derive(Debug, Clone, PartialEq)]
pub enum DeskMsg {
    ActionFinished {
        item: ItemRef,
        result: Result<String, String>,
    },
}

/// What runs now and what waits now, read from the issue agent's folder.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeskFacts {
    /// Runs in flight, in registry order.
    pub live: Vec<LiveRun>,
    /// The queue, front first.
    pub queue: Vec<ItemRef>,
}

impl DeskFacts {
    /// The run number of this item's live run, if any.
    pub fn live_run(&self, item: &ItemRef) -> Option<u64> {
        self.live
            .iter()
            .find(|live| live.item == *item)
            .map(|live| live.run)
    }

    /// The same facts as the core's desk reads them.
    pub fn snapshot(&self) -> DaemonSnapshot {
        DaemonSnapshot {
            live: self.live.clone(),
            queue: self.queue.clone(),
        }
    }

    /// The item's one-based place in the queue.
    pub fn queue_position(&self, item: &ItemRef) -> Option<usize> {
        self.queue.iter().position(|q| q == item).map(|at| at + 1)
    }
}

/// Work a refusal can name. Refusals are the UI gate: nothing is sent when
/// one hits.
/// What stops this action, or `""` when nothing does. Pure so the label and
/// the gate agree by construction.
pub fn refusal_for(item: &ItemRef, facts: &DeskFacts) -> Option<&'static str> {
    if facts.live_run(item).is_some() {
        Some("is already running")
    } else if facts.queue_position(item) == Some(1) {
        Some("is already next in the queue")
    } else {
        None
    }
}

/// The Work items action button's label for the current selection.
pub fn assign_label(
    item: Option<&ItemRef>,
    facts: &DeskFacts,
    pending: &BTreeSet<ItemRef>,
) -> &'static str {
    match item {
        Some(item) if pending.contains(item) => "Working…",
        Some(item) if facts.queue_position(item).is_some_and(|at| at > 1) => "Run next",
        Some(_) => "+ Assign",
        None => "Select a work item",
    }
}

/// One read of the issue agent's own folder. A missing or half-written file
/// means unknown, not empty: `None` keeps the last facts rather than claiming
/// "nothing runs".
pub fn read_facts() -> Option<DeskFacts> {
    read_facts_from(&daemon_dir()?)
}

/// Read on in the item's newest run log: what it gained after `next` in
/// `file` (issue #3783). `None` when the item has no log; a chunk without
/// lines when nothing is new.
pub fn read_log(
    item: &ItemRef,
    file: &str,
    next: u64,
) -> Result<Option<LogChunk>, crate::log::Unreadable> {
    let Some(dir) = daemon_dir() else {
        return Ok(None);
    };
    crate::log::read(&dir, item, file, next)
}

/// Read what the item changed (issue #3787): in `worktree` while its run
/// works there, else in its pull request, with the worktree's live branch.
pub fn read_change(
    item: &ItemRef,
    worktree: Option<&str>,
    pull: Option<u64>,
    frozen: Option<Vec<String>>,
) -> Reading {
    crate::change::read(item, worktree, pull, frozen)
}

pub fn read_facts_from(dir: &Path) -> Option<DeskFacts> {
    let live = read_registry(dir)?
        .as_object()?
        .iter()
        .filter_map(|(run, entry)| {
            Some(LiveRun {
                item: item_ref(entry.get("repo")?.as_str()?, entry.get("issue")?.as_u64()?)?,
                run: run.parse().ok()?,
                started: entry.get("wall_start")?.as_f64()? as u64,
                agent: entry
                    .get("log")
                    .and_then(Value::as_str)
                    .and_then(|log| model_of(Path::new(log))),
            })
        })
        .collect();
    let queue = match std::fs::read(dir.join("state/queue.json")) {
        Ok(bytes) => spiral_core::serde_json::from_slice::<Vec<Value>>(&bytes)
            .ok()?
            .iter()
            .filter_map(|job| item_ref(job.get("repo")?.as_str()?, job.get("num")?.as_u64()?))
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return None,
    };
    Some(DeskFacts { live, queue })
}

/// The model the run log's first line names, without its provider:
/// `# run 12 repo o/r issue #3 … model llamacpp/qwen4` → `qwen4`.
fn model_of(log: &Path) -> Option<String> {
    let mut head = Vec::new();
    std::fs::File::open(log)
        .ok()?
        .take(1024)
        .read_to_end(&mut head)
        .ok()?;
    let head = String::from_utf8_lossy(&head);
    let (_, model) = head.lines().next()?.rsplit_once(" model ")?;
    let model = model.trim().rsplit('/').next()?;
    (!model.is_empty() && model != "None").then(|| model.to_string())
}

/// The issue agent's control folder: `$ISSUE_AGENT_DIR`, then the
/// conventional homes, first match wins. `None` when nothing exists.
pub fn daemon_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    [
        std::env::var_os("ISSUE_AGENT_DIR").map(PathBuf::from),
        home.as_ref().map(|h| h.join("repositories/issue-agent")),
        home.as_ref().map(|h| h.join("issue-agent")),
    ]
    .into_iter()
    .flatten()
    .find(|dir| dir.is_dir())
}

fn item_ref(repo: &str, issue: u64) -> Option<ItemRef> {
    ItemRef::parse(&format!("{repo}#{issue}")).ok()
}

/// The registry the issue agent maintains: run number → repo/issue/pid/log.
pub(crate) fn read_registry(dir: &Path) -> Option<Value> {
    let file = dir.join("state/run_registry.json");
    spiral_core::serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Run one desk effect to its end, in the issue agent's folder `dir` or,
/// when `None` is left, the folder the machine names. Each effect answers
/// with one [`DeskMsg::ActionFinished`]; a refusal that belongs to the
/// executor (a run that ended, an unreadable folder) rides the result like
/// any error.
pub fn run(gh: &dyn GitHub, dir: Option<&Path>, effect: DeskEffect) -> DeskMsg {
    let agent_home = |dir: Option<&Path>| match dir {
        Some(dir) => Ok(dir.to_path_buf()),
        None => require_agent_dir(),
    };
    let (item, result) = match effect {
        DeskEffect::Assign(item) => {
            let result = assign(gh, &item);
            (item, result)
        }
        DeskEffect::RunNext(item) => {
            let result = match agent_home(dir) {
                Ok(agent_home) => run_next(&agent_home, &item),
                Err(text) => Err(text),
            };
            (item, result)
        }
        DeskEffect::Stop { item, run } => {
            let result = match agent_home(dir) {
                Ok(agent_home) => stop(gh, &agent_home, &item, run),
                Err(text) => Err(text),
            };
            (item, result)
        }
    };
    DeskMsg::ActionFinished { item, result }
}

fn repo(item: &ItemRef) -> String {
    format!("{}/{}", item.owner, item.repo)
}

fn assign(gh: &dyn GitHub, item: &ItemRef) -> Result<String, String> {
    // A closed issue accepts a label but is nothing to queue: fail loudly
    // rather than silently. The best-effort read answers "not closed" on any
    // error (a venue outage may not 500 a rare create).
    if issue_state(item).as_deref() == Some("closed") {
        return Err(format!("{item} is closed on GitHub"));
    }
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

/// The issue's GitHub state, best effort: `None` when gh fails for any
/// reason (no gh, no token, network) - the caller treats that as unknown.
fn issue_state(item: &ItemRef) -> Option<String> {
    let output = Command::new("gh")
        .args([
            "issue",
            "view",
            &item.issue.to_string(),
            "-R",
            &repo(item),
            "--json",
            "state",
            "-q",
            ".state",
        ])
        .output()
        .ok()?;
    let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!state.is_empty()).then_some(state)
}

fn require_agent_dir() -> Result<PathBuf, String> {
    daemon_dir().ok_or_else(|| "The issue agent's folder was not found".into())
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

pub(crate) fn signal(name: &str, group: u32) -> Result<(), String> {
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

    type Tested = Result<(), Box<dyn std::error::Error>>;

    fn scratch(name: &str) -> Result<PathBuf, std::io::Error> {
        let dir = std::env::temp_dir().join(format!("desk-actions-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state"))?;
        Ok(dir)
    }

    fn register(dir: &Path, run: &str, pid: u32) -> Result<(), std::io::Error> {
        let entry = json!({"repo": "o/r", "issue": 3, "pid": pid, "wall_start": 0.0,
                           "log": "/dev/null"});
        std::fs::write(
            dir.join("state/run_registry.json"),
            spiral_core::serde_json::to_vec(&json!({run: entry}))?,
        )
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
    fn facts_read_the_registry_and_queue() -> Tested {
        let dir = scratch("facts")?;
        register(&dir, "7", 4242)?;
        let queue = vec![json!({"repo": "o/r", "num": 5})];
        std::fs::create_dir_all(dir.join("state"))?;
        std::fs::write(
            dir.join("state/queue.json"),
            spiral_core::serde_json::to_vec(&queue)?,
        )?;
        let facts = read_facts_from(&dir).ok_or("no facts")?;
        let three = ItemRef::parse("o/r#3")?;
        assert_eq!(facts.live_run(&three), Some(7));
        let five = ItemRef::parse("o/r#5")?;
        assert_eq!(facts.queue_position(&five), Some(1));
        assert_eq!(facts.queue_position(&three), None);
        // Refusals agree with the facts: running refuses, and the item
        // already next in the queue refuses (nothing to do for it).
        assert_eq!(refusal_for(&three, &facts), Some("is already running"));
        assert_eq!(
            refusal_for(&five, &facts),
            Some("is already next in the queue")
        );
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn a_live_run_carries_its_start_and_model() -> Tested {
        let dir = scratch("live")?;
        let log = dir.join("run.log");
        std::fs::write(&log, "# run 7 repo o/r issue #3 model llamacpp/qwen4\n{}\n")?;
        let entry = json!({"repo": "o/r", "issue": 3, "pid": 1, "wall_start": 100.5,
                           "log": log.display().to_string()});
        std::fs::write(
            dir.join("state/run_registry.json"),
            spiral_core::serde_json::to_vec(&json!({"7": entry}))?,
        )?;
        let snapshot = read_facts_from(&dir).ok_or("no facts")?.snapshot();
        assert_eq!(snapshot.live[0].started, 100);
        assert_eq!(snapshot.live[0].agent.as_deref(), Some("qwen4"));
        assert!(snapshot.queue.is_empty());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn unreadable_facts_are_unknown_not_idle() -> Tested {
        let dir = scratch("unknown")?;
        assert!(read_facts_from(&dir).is_none());
        std::fs::write(dir.join("state/run_registry.json"), "{half")?;
        assert!(read_facts_from(&dir).is_none());
        std::fs::write(dir.join("state/run_registry.json"), "{}")?;
        std::fs::write(dir.join("state/queue.json"), "[{half")?;
        assert!(read_facts_from(&dir).is_none());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn labels_read_the_selection_and_the_queue() -> Tested {
        let mut facts = DeskFacts::default();
        let three = ItemRef::parse("o/r#3")?;
        let five = ItemRef::parse("o/r#5")?;
        facts.queue = vec![five.clone(), three.clone()];
        let pending: BTreeSet<ItemRef> = BTreeSet::new();
        // Off-queue selection: plain assign.
        assert_eq!(assign_label(Some(&three), &facts, &pending), "Run next");
        // Next in the queue already: plain assign (refused on click).
        assert_eq!(assign_label(Some(&five), &facts, &pending), "+ Assign");
        // While an action is on its way: working, not a second send.
        let mut working = pending.clone();
        working.insert(three.clone());
        assert_eq!(assign_label(Some(&three), &facts, &working), "Working…");
        // Nothing selected: no action exists.
        assert_eq!(assign_label(None, &facts, &pending), "Select a work item");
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
        register(&dir, "7", stranger.id())?;
        assert!(stop(&gh, &dir, &item, 7).is_err());
        assert!(stranger.try_wait()?.is_none());
        assert!(gh.labels().is_empty());
        signal("-KILL", stranger.id())?;
        stranger.wait()?;

        let mut child = start("issue-3-1")?;
        register(&dir, "7", child.id())?;
        assert!(stop(&gh, &dir, &item, 8).is_err());
        assert!(child.try_wait()?.is_none());
        stop(&gh, &dir, &item, 7)?;
        assert!(!child.wait()?.success());
        assert_eq!(gh.labels().len(), 1);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
