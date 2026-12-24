//! The live feed: keeps the trace store fresh and reports what the issue
//! agent is doing now.
//!
//! The app never writes the trace store itself (ADR-0001 D15): each pass
//! runs the `spiral ingest` command. The issue agent's registry, queue and
//! run logs are only read.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use spiral_core::app::Msg;
use spiral_core::desk::{DaemonSnapshot, DeskMsg, IssueFacts, LiveRun};
use spiral_core::serde_json::{self, Value};
use spiral_core::span::ItemRef;
use spiral_store::trace::TraceStoreReader;

const INGEST_EVERY: Duration = Duration::from_secs(10);
const DAEMON_EVERY: Duration = Duration::from_secs(2);
/// A full title read is dozens of API pages, shared with the agents' quota.
const ISSUES_EVERY: Duration = Duration::from_secs(600);

/// Start the feed's threads. Each ends when the app drops its receiver.
pub fn spawn(home: PathBuf, out: Sender<Msg>) {
    let ingest = out.clone();
    std::thread::spawn(move || loop {
        let result = ingest_once();
        let msg = DeskMsg::IngestFinished {
            at: unix_now(),
            result,
        };
        if ingest.send(Msg::Desk(msg)).is_err() {
            return;
        }
        std::thread::sleep(INGEST_EVERY);
    });

    let daemon = out.clone();
    std::thread::spawn(move || {
        let mut queue = QueueCache::default();
        loop {
            let snapshot = daemon_dir().and_then(|dir| read_daemon(&dir, &mut queue));
            if daemon
                .send(Msg::Desk(DeskMsg::DaemonLoaded(snapshot)))
                .is_err()
            {
                return;
            }
            std::thread::sleep(DAEMON_EVERY);
        }
    });

    std::thread::spawn(move || loop {
        let repos = known_repos(&home);
        for repo in &repos {
            let msg = DeskMsg::IssuesLoaded {
                repo: repo.clone(),
                result: open_issues(repo),
            };
            if out.send(Msg::Desk(msg)).is_err() {
                return;
            }
        }
        // A brand-new store has no repositories until the first ingest.
        std::thread::sleep(if repos.is_empty() {
            INGEST_EVERY
        } else {
            ISSUES_EVERY
        });
    });
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// The issue agent's directory, found where `spiral ingest` finds it.
pub fn daemon_dir() -> Option<PathBuf> {
    let home = user_home();
    [
        std::env::var_os("ISSUE_AGENT_DIR").map(PathBuf::from),
        home.as_ref().map(|h| h.join("repositories/issue-agent")),
        home.as_ref().map(|h| h.join("issue-agent")),
    ]
    .into_iter()
    .flatten()
    .find(|dir| dir.is_dir())
}

/// The `spiral` command: `$SPIRAL_BIN`, the one shipped beside this app,
/// the installed one, then `PATH`.
fn spiral_bin() -> PathBuf {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("spiral-cli")));
    let installed = user_home().map(|h| h.join(".spiral/current/bin/spiral"));
    std::env::var_os("SPIRAL_BIN")
        .map(PathBuf::from)
        .into_iter()
        .chain([beside, installed].into_iter().flatten())
        .find(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("spiral"))
}

fn ingest_once() -> Result<(), String> {
    let dir = daemon_dir().ok_or("the issue agent's folder was not found")?;
    let bin = spiral_bin();
    let output = Command::new(&bin)
        .arg("ingest")
        .arg("--daemon-dir")
        .arg(&dir)
        .output()
        .map_err(|e| format!("could not run {}: {e}", bin.display()))?;
    if output.status.success() {
        return Ok(());
    }
    Err(last_line(&output.stderr).unwrap_or_else(|| "spiral ingest failed".into()))
}

fn last_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// `owner/repo` of every item in the store.
fn known_repos(home: &Path) -> BTreeSet<String> {
    TraceStoreReader::open(home)
        .list_items()
        .unwrap_or_default()
        .iter()
        .map(|item| format!("{}/{}", item.owner, item.repo))
        .collect()
}

fn open_issues(repo: &str) -> Result<Vec<IssueFacts>, String> {
    let output = Command::new("gh")
        .args(["issue", "list", "--repo", repo, "--state", "open"])
        .args(["--limit", "10000", "--json", "number,title,labels"])
        .output()
        .map_err(|e| format!("could not run gh: {e}"))?;
    if !output.status.success() {
        return Err(last_line(&output.stderr).unwrap_or_else(|| "gh failed".into()));
    }
    parse_issues(&output.stdout).ok_or_else(|| "gh answered in an unknown shape".into())
}

fn parse_issues(json: &[u8]) -> Option<Vec<IssueFacts>> {
    let list: Vec<Value> = serde_json::from_slice(json).ok()?;
    Some(
        list.iter()
            .filter_map(|issue| {
                Some(IssueFacts {
                    number: issue.get("number")?.as_u64()?,
                    title: issue.get("title")?.as_str()?.to_string(),
                    labels: issue
                        .get("labels")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|label| Some(label.get("name")?.as_str()?.to_string()))
                        .collect(),
                })
            })
            .collect(),
    )
}

/// The parsed queue, re-read only when the file changed: it carries every
/// webhook payload and runs to megabytes.
#[derive(Default)]
struct QueueCache {
    stamp: Option<(SystemTime, u64)>,
    items: Vec<ItemRef>,
}

/// The issue agent's runs in flight, by run number.
pub(crate) fn read_registry(dir: &Path) -> Option<Value> {
    let file = dir.join("state/run_registry.json");
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// One look at the issue agent's registry and queue. `None` when neither
/// file exists or one cannot be read: "unknown" is not "nothing runs".
fn read_daemon(dir: &Path, cache: &mut QueueCache) -> Option<DaemonSnapshot> {
    let state = dir.join("state");
    let registry = read_registry(dir)?;
    let live = registry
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
    let queue = state.join("queue.json");
    match std::fs::metadata(&queue) {
        Ok(meta) => {
            let stamp = Some((meta.modified().ok()?, meta.len()));
            if cache.stamp != stamp {
                let list: Vec<Value> = serde_json::from_slice(&std::fs::read(&queue).ok()?).ok()?;
                cache.items = list
                    .iter()
                    .filter_map(|job| {
                        item_ref(job.get("repo")?.as_str()?, job.get("num")?.as_u64()?)
                    })
                    .collect();
                cache.stamp = stamp;
            }
        }
        Err(_) => *cache = QueueCache::default(),
    }
    Some(DaemonSnapshot {
        live,
        queue: cache.items.clone(),
    })
}

fn item_ref(repo: &str, issue: u64) -> Option<ItemRef> {
    ItemRef::parse(&format!("{repo}#{issue}")).ok()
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

#[cfg(test)]
mod tests {
    use super::*;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    fn scratch(name: &str) -> std::io::Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("spiral-feed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state"))?;
        Ok(dir)
    }

    #[test]
    fn the_registry_and_queue_become_one_snapshot() -> Tested {
        let dir = scratch("snapshot")?;
        let log = dir.join("run.log");
        std::fs::write(&log, "# run 7 repo o/r issue #3 model llamacpp/qwen4\n{}\n")?;
        std::fs::write(
            dir.join("state/run_registry.json"),
            format!(
                r#"{{"7":{{"pid":1,"wall_start":100.5,"repo":"o/r","issue":3,"log":{:?}}}}}"#,
                log.display().to_string()
            ),
        )?;
        std::fs::write(
            dir.join("state/queue.json"),
            r#"[{"repo":"o/r","num":4},{"num":5}]"#,
        )?;
        let snapshot = read_daemon(&dir, &mut QueueCache::default()).ok_or("no snapshot")?;
        assert_eq!(snapshot.live.len(), 1);
        assert_eq!(snapshot.live[0].run, 7);
        assert_eq!(snapshot.live[0].started, 100);
        assert_eq!(snapshot.live[0].agent.as_deref(), Some("qwen4"));
        assert_eq!(Some(&snapshot.queue[0]), item_ref("o/r", 4).as_ref());
        assert_eq!(snapshot.queue.len(), 1);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn an_unreadable_registry_is_unknown_not_idle() -> Tested {
        let dir = scratch("unknown")?;
        assert!(read_daemon(&dir, &mut QueueCache::default()).is_none());
        std::fs::write(dir.join("state/run_registry.json"), "{half")?;
        assert!(read_daemon(&dir, &mut QueueCache::default()).is_none());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn issues_keep_their_title_and_labels() -> Tested {
        let issues = parse_issues(br#"[{"number":3,"title":"Fix","labels":[{"name":"P1"}]}]"#)
            .ok_or("no issues")?;
        assert_eq!(issues[0].title, "Fix");
        assert_eq!(issues[0].labels, vec!["P1".to_string()]);
        assert!(parse_issues(b"nope").is_none());
        Ok(())
    }
}
