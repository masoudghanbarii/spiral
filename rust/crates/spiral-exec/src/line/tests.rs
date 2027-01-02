use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};
use std::sync::{Mutex, PoisonError};

use serde_json::Value;
use spiral_core::connectors::Reach;

use super::hands::Real;
use super::tree::git;
use super::*;
use crate::connect::http::{Http, Request, Response};
use crate::connect::vault::Memory;
use crate::connect::{Connector, Wish};

type Try = Result<(), String>;

fn words(error: std::io::Error) -> String {
    error.to_string()
}

fn write(path: &Path, text: &str) -> Try {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(words)?;
    }
    std::fs::write(path, text).map_err(words)
}

/// A project with one commit, and a home of its code beside it.
fn project(at: &Path) -> Result<PathBuf, String> {
    let (dir, origin) = (at.join("shop"), at.join("origin.git"));
    std::fs::create_dir_all(&dir).map_err(words)?;
    git(&dir, &["init", "-q", "-b", "main"])?;
    for (key, value) in [
        ("user.name", "Ada"),
        ("user.email", "ada@example.test"),
        ("commit.gpgsign", "false"),
    ] {
        git(&dir, &["config", key, value])?;
    }
    write(&dir.join("README.md"), "shop\n")?;
    git(&dir, &["add", "-A"])?;
    git(&dir, &["commit", "-q", "-m", "first"])?;
    let path = origin.display().to_string();
    git(
        at,
        &["clone", "-q", "--bare", &dir.display().to_string(), &path],
    )?;
    git(
        &dir,
        &["remote", "add", "origin", "https://github.com/o/r.git"],
    )?;
    let instead = format!("url.file://{path}.insteadOf");
    git(&dir, &["config", &instead, "https://github.com/o/r.git"])?;
    git(&dir, &["fetch", "-q", "origin"])?;
    Ok(dir)
}

/// GitHub and Slack, as far as a line needs them.
#[derive(Default)]
struct Services {
    origin: PathBuf,
    asked: Mutex<Vec<String>>,
    /// The checks of a commit are asked for this often before they end.
    looks: AtomicUsize,
    pulls: Mutex<Vec<Value>>,
    releases: Mutex<BTreeMap<String, Value>>,
    said: Mutex<Vec<Value>>,
    /// Requests that begin so are done, and answered with a 502 once.
    lost: Mutex<Vec<&'static str>>,
    /// The pull request conflicts with its base.
    conflicted: AtomicBool,
    /// No check ever starts.
    unchecked: AtomicBool,
    /// `slow` runs on the first look and is not listed after it.
    vanishes: AtomicBool,
    /// Checks fail: two workflow runs and a status of another program.
    red: Mutex<Red>,
}

impl Services {
    fn asked(&self, part: &str) -> usize {
        let asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        asked.iter().filter(|one| one.contains(part)).count()
    }

    fn answer(&self, method: &str, path: &str, body: &Value) -> (u16, Value) {
        let lock =
            |all: &Mutex<Vec<Value>>| all.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let head = |branch: &str| {
            git(
                &self.origin,
                &["rev-parse", &format!("refs/heads/{branch}")],
            )
            .unwrap_or_default()
        };
        let mut pulls = self.pulls.lock().unwrap_or_else(PoisonError::into_inner);
        let mut releases = self.releases.lock().unwrap_or_else(PoisonError::into_inner);
        match (method, path) {
            ("GET", "/user") => (200, json!({ "login": "ada" })),
            ("GET" | "POST", "/api/auth.test") => (200, json!({ "ok": true, "user": "ada" })),
            ("POST", "/api/chat.postMessage") => {
                let mut said = lock(&self.said);
                said.push(body.clone());
                *self.said.lock().unwrap_or_else(PoisonError::into_inner) = said;
                (200, json!({ "ok": true }))
            }
            ("GET", path) if path.starts_with("/repos/o/r/pulls?") => {
                let found = pulls.iter().filter(|one| {
                    let branch = one["branch"].as_str().unwrap_or("-").replace('/', "%2F");
                    path.ends_with(&format!("head=o:{branch}"))
                });
                let found = found.map(|one| {
                    let mut one = one.clone();
                    if one["state"] == "open" {
                        one["head"] = json!({ "sha": head(one["branch"].as_str().unwrap_or("")) });
                    }
                    one
                });
                (200, found.collect())
            }
            ("POST", "/repos/o/r/pulls") => {
                let number = pulls.len() + 1;
                pulls.push(json!({
                    "number": number, "node_id": format!("n{number}"), "state": "open",
                    "html_url": format!("https://github.com/o/r/pull/{number}"),
                    "title": body["title"], "draft": body["draft"], "branch": body["head"],
                    "body": body["body"], "merged_at": null,
                }));
                (201, pulls[number - 1].clone())
            }
            ("POST", "/graphql") => {
                pulls[0]["draft"] = json!(false);
                (200, json!({ "data": {} }))
            }
            ("GET", "/repos/o/r/pulls/1") => {
                let mergeable = !self.conflicted.load(Ordering::Relaxed);
                if !mergeable {
                    // Somebody else's work lands after the run began.
                    let _ = newer(self.origin.parent().unwrap_or(&self.origin));
                }
                (
                    200,
                    json!({ "mergeable": mergeable, "base": { "ref": "main" } }),
                )
            }
            ("GET", path) if path.contains("/reviews") => (200, json!([])),
            ("POST", path) if path.ends_with("/rerun-failed-jobs") => {
                let workflow = path.rsplit('/').nth(1).and_then(|one| one.parse().ok());
                let mut red = self.red.lock().unwrap_or_else(PoisonError::into_inner);
                let workflow = workflow.unwrap_or_default();
                red.asked.push(workflow);
                match red.refuses == Some(workflow) {
                    true => (403, json!({ "message": "too old to rerun" })),
                    false => (201, json!({})),
                }
            }
            ("GET", path)
                if path.contains("/check-runs") && self.red.lock().is_ok_and(|red| red.on) =>
            {
                let mut red = self.red.lock().unwrap_or_else(PoisonError::into_inner);
                (200, red.runs())
            }
            ("GET", path)
                if path.contains("/status") && self.red.lock().is_ok_and(|red| red.status) =>
            {
                let one = json!({ "context": "guard", "state": "error" });
                (200, json!({ "statuses": [one] }))
            }
            ("GET", path)
                if path.contains("/check-runs") && self.unchecked.load(Ordering::Relaxed) =>
            {
                (200, json!({ "check_runs": [] }))
            }
            ("GET", path)
                if path.contains("/check-runs") && self.vanishes.load(Ordering::Relaxed) =>
            {
                let first = self.looks.fetch_add(1, Ordering::Relaxed) == 0;
                let mut runs = vec![
                    json!({ "name": "tests", "status": "completed", "conclusion": "success" }),
                ];
                if first {
                    runs.push(json!({ "name": "slow", "status": "in_progress" }));
                }
                (200, json!({ "check_runs": runs }))
            }
            ("GET", path) if path.contains("/check-runs") => {
                let done = self.looks.fetch_add(1, Ordering::Relaxed) > 1;
                let status = if done { "completed" } else { "in_progress" };
                (
                    200,
                    json!({ "check_runs": [
                    { "name": "tests", "status": status, "conclusion": "success" }
                ] }),
                )
            }
            ("GET", path) if path.contains("/status") => (200, json!({ "statuses": [] })),
            ("PUT", "/repos/o/r/pulls/1/merge") => {
                let commit = body["sha"].as_str().unwrap_or("");
                if commit != head(pulls[0]["branch"].as_str().unwrap_or("")) {
                    return (409, json!({ "message": "Head branch was modified" }));
                }
                let moved = git(&self.origin, &["update-ref", "refs/heads/main", commit]);
                pulls[0]["merged_at"] = json!("now");
                pulls[0]["state"] = json!("closed");
                (
                    if moved.is_ok() { 200 } else { 500 },
                    json!({ "sha": commit }),
                )
            }
            ("GET", path) if path.contains("/git/ref/tags/") => {
                let tag = path.rsplit('/').next().unwrap_or("");
                releases.get(tag).map_or((404, Value::Null), |one| {
                    let object = json!({ "type": "commit", "sha": one["sha"] });
                    (200, json!({ "object": object }))
                })
            }
            ("GET", "/repos/o/r/releases/latest") => (200, json!({ "tag_name": "v1.2.9" })),
            ("GET", path) if path.contains("/releases/tags/") => {
                let tag = path.rsplit('/').next().unwrap_or("");
                releases
                    .get(tag)
                    .filter(|one| one["html_url"].is_string())
                    .map_or((404, Value::Null), |one| (200, one.clone()))
            }
            ("POST", "/repos/o/r/releases") => {
                let tag = body["tag_name"].as_str().unwrap_or("").to_string();
                // A tag that is there stays where it is.
                let at = releases.get(&tag).map(|one| one["sha"].clone());
                let at = at.unwrap_or_else(|| body["target_commitish"].clone());
                let url = format!("https://github.com/o/r/releases/{tag}");
                let one = json!({ "html_url": url, "sha": at });
                releases.insert(tag, one.clone());
                (201, one)
            }
            _ => (404, json!({ "message": format!("no {method} {path}") })),
        }
    }
}

impl Http for Services {
    fn send(&self, request: &Request) -> Result<Response, String> {
        if let Some(path) = request.url.strip_prefix("https://api.acme.test") {
            let said = |name: &str| {
                let found = request.headers.iter().find(|(key, _)| key == name);
                found.map(|(_, value)| value.clone()).unwrap_or_default()
            };
            let body = request.body.clone().unwrap_or_default();
            let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
            asked.push(format!(
                "{} {path} [{}] [{}] {body}",
                request.method,
                said("Authorization"),
                said("X-Spiral-Signature")
            ));
            return Ok(Response {
                status: 200,
                headers: Vec::new(),
                body: "{\"id\":7}".into(),
            });
        }
        let hosts = ["https://api.github.com", "https://slack.com"];
        let path = hosts.iter().find_map(|host| request.url.strip_prefix(host));
        let path = path.ok_or_else(|| format!("asked elsewhere: {}", request.url))?;
        let body = request.body.as_deref().unwrap_or("null");
        let body = serde_json::from_str(body).unwrap_or_default();
        let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        asked.push(format!("{} {path}", request.method));
        drop(asked);
        let (mut status, answer) = self.answer(request.method, path, &body);
        let mut lost = self.lost.lock().unwrap_or_else(PoisonError::into_inner);
        let whole = format!("{} {path}", request.method);
        if let Some(at) = lost.iter().position(|one| whole.starts_with(one)) {
            lost.remove(at);
            status = 502;
        }
        Ok(Response {
            status,
            headers: Vec::new(),
            body: answer.to_string(),
        })
    }
}

/// A desk with real git, agents that are shell scripts, and services that
/// live in memory.
#[derive(Default)]
struct Red {
    on: bool,
    /// The workflow runs asked for again.
    asked: Vec<u64>,
    /// This one is refused.
    refuses: Option<u64>,
    /// A status that no rerun reaches fails too.
    status: bool,
    /// Looks at the list that still show the first attempt after a rerun.
    stale: usize,
    /// The new attempt no longer lists `lint`.
    gone: bool,
}

impl Red {
    fn runs(&mut self) -> Value {
        let again = !self.asked.is_empty() && self.stale == 0;
        self.stale = self
            .stale
            .saturating_sub(usize::from(!self.asked.is_empty()));
        let run = |name: &str, id: u64, workflow: u64, how: &str| {
            let url = format!("https://github.com/o/r/actions/runs/{workflow}/job/{id}");
            let (id, how) = if again {
                (id + 10, "success")
            } else {
                (id, how)
            };
            json!({ "id": id, "name": name, "status": "completed", "conclusion": how,
                "app": { "slug": "github-actions" }, "details_url": url })
        };
        let mut runs = vec![run("tests", 1, 7, "failure")];
        if !(again && self.gone) {
            runs.push(run("lint", 2, 8, "startup_failure"));
        }
        json!({ "check_runs": runs })
    }
}

struct Shop {
    at: tempfile::TempDir,
    project: PathBuf,
    services: Arc<Services>,
    connector: Connector,
    runner: Runner,
}

const WRITER: &str = r#"grep -q 'Bring the project' && { echo note >> docs.md; echo 'Wrote the docs.'; exit 0; }; echo step >> code.txt; [ -n "$GITHUB_TOKEN$SECRET_KEY" ] && echo leaked >> code.txt; echo "Made it.""#;
/// It asks for changes until the code has two lines.
const REVIEWER: &str = r#"cat > /dev/null; if [ "$(wc -l < code.txt)" -gt 1 ]; then echo '{"verdict":"approved","remarks":[]}'; else echo '{"verdict":"changes-requested","remarks":["add a second line"]}'; fi"#;

fn shop() -> Result<Shop, String> {
    let at = tempfile::tempdir().map_err(words)?;
    let project = project(at.path())?;
    let services = Arc::new(Services {
        origin: at.path().join("origin.git"),
        ..Services::default()
    });
    let home = at.path().join("home");
    let agent = |name: &str, script: &str| {
        let command = json!(["/bin/sh", "-c", script]);
        format!("[agents.{name}]\nprogram = \"custom\"\nread-only = true\ncommand = {command}\n")
    };
    let agents = [
        agent("claude", WRITER),
        agent("review-agent", REVIEWER),
        agent("pr-review-agent", REVIEWER),
    ];
    let default = "default = \"claude\"\n".to_string();
    write(&home.join("agents.toml"), &(default + &agents.concat()))?;
    let connector = Connector::new(home.clone(), Arc::new(Memory::default()), services.clone());
    let mut hands = Real::new(connector.clone());
    hands.second = Duration::from_millis(1);
    hands.docker = vec![home.join("docker").display().to_string()];
    let mut runner = Runner::new(home, Arc::new(hands));
    runner.look = 1;
    Ok(Shop {
        at,
        project,
        services,
        connector,
        runner,
    })
}

impl Shop {
    fn connect(&self, id: &str, scopes: &[&str]) -> Try {
        let wish = Wish {
            id: id.into(),
            scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
            reach: Reach::Projects(vec![project_of(&self.project)?]),
            ..Wish::default()
        };
        self.connector.with_key(&wish, "sesame-key").map(|_| ())
    }

    fn connect_all(&self) -> Try {
        self.connect("github", &["github-code", "github-pr", "github-checks"])?;
        self.connect("github-actions", &["github-release"])?;
        self.connect("slack", &["slack-post"])
    }

    fn begin(&self, yaml: &str) -> Result<String, String> {
        let start = Start {
            prompt: "Add a line".into(),
            trigger: "prompt".into(),
            delivery: "one".into(),
            ..Start::default()
        };
        Ok(self.runner.begin(&self.project, yaml, start)?.0)
    }

    fn values(&self, id: &str, step: &str) -> Result<BTreeMap<String, String>, String> {
        let events = self.runner.runs().events(id).map_err(words)?;
        let found = events.into_iter().rev().find_map(|event| match event.what {
            What::Done { step: one, out, .. } if one == step => Some(out.values),
            _ => None,
        });
        found.ok_or_else(|| format!("{step} was not done"))
    }
}

/// Blocked at first, and then at work until it is stopped.
struct Late(AtomicU32);

impl Hands for Late {
    fn work(&self, work: &Work) -> Result<Outcome, Trouble> {
        if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(Trouble::Blocked(vec!["Connect GitHub".into()]));
        }
        while !(work.stop)() {
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(Trouble::Stopped)
    }

    fn prove(&self, _: &Work, _: &str) -> Result<Option<(bool, String)>, Trouble> {
        Ok(None)
    }
}

#[test]
fn a_step_that_works_again_is_not_blocked() -> Try {
    let shop = shop()?;
    let home = shop.at.path().join("late");
    let runner = Runner::new(home, Arc::new(Late(AtomicU32::new(0))));
    let start = Start {
        trigger: "prompt".into(),
        delivery: "one".into(),
        ..Start::default()
    };
    let yaml =
        "version: 1\nname: x\ntrigger: {type: prompt}\nsteps:\n  - {id: a, block: agent.coding}\n";
    let (id, _) = runner.begin(&shop.project, yaml, start)?;
    let was = AtomicBool::new(false);
    let free = AtomicBool::new(false);
    let patience = patience();
    let stop = || {
        let now = !runner.runs().blocked(&id).is_empty();
        let before = was.fetch_or(now, Ordering::Relaxed);
        free.fetch_or(before && !now, Ordering::Relaxed);
        free.load(Ordering::Relaxed) || patience()
    };
    assert_eq!(runner.drive(&id, &stop)?, None);
    assert!(free.into_inner(), "it still says blocked");
    Ok(())
}

/// Stops a run that hangs, so a test fails and does not wait for ever.
fn patience() -> impl Fn() -> bool + Sync {
    let begun = std::time::Instant::now();
    move || begun.elapsed() > Duration::from_secs(25)
}

const SHIP: &str = include_str!("../../../spiral-core/src/factory_line/samples/standard-ship.yaml");

#[test]
fn the_standard_line_ships_from_prompt_to_slack() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    let id = shop.begin(SHIP)?;
    let ended = shop.runner.drive(&id, &patience())?;
    let events = shop.runner.runs().events(&id).map_err(words)?;
    let hangs = shop.runner.runs().blocked(&id);
    let done = Some((How::Done, "5/5 criteria hold.".into()));
    assert_eq!(ended, done, "{events:#?}\n{hangs:?}");

    let build = shop.values(&id, "build")?;
    assert_eq!(build.get("pr").map(String::as_str), Some("1"));
    assert_eq!(build.get("files").map(String::as_str), Some("1"));
    let rounds = events
        .iter()
        .filter(|event| matches!(&event.what, What::Started { step, .. } if step == "build"));
    assert_eq!(rounds.count(), 2, "the reviewer sent it back once");
    let merged = shop.values(&id, "merge")?;
    assert_eq!(merged.get("merged"), build.get("commit"));
    let origin = shop.at.path().join("origin.git");
    let code = git(&origin, &["show", "main:code.txt"])?;
    assert_eq!(code, "step\nstep", "no key reached the agent");
    let author = git(&origin, &["log", "-1", "--format=%an %b", "main"])?;
    assert_eq!(author.trim(), "Ada");
    assert_eq!(
        shop.services.asked("POST /repos/o/r/pulls"),
        2,
        "the change and its docs"
    );
    let said = shop
        .services
        .said
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(said[0]["text"], "Shipped: v1.2.10");

    // The trace names every action with its connector and scope, and no key
    // stands in it or in the run's files.
    let store = TraceStore::open(shop.at.path().join("home")).map_err(words)?;
    let spans = store.fleet_spans();
    let actions: Vec<String> = spans
        .iter()
        .filter(|span| span.kind == "line.action")
        .map(|span| {
            let attr = |key: &str| span.attrs[key].as_str().unwrap_or("").to_string();
            format!("{} {}", attr("scope"), attr("action"))
        })
        .collect();
    for wanted in [
        "github-pr open a draft pull request",
        "github-pr mark #1 ready",
        "github-release release v1.2.10",
        "slack-post post to #shipped",
    ] {
        assert!(
            actions.iter().any(|one| one == wanted),
            "{wanted}: {actions:#?}"
        );
    }
    let mut look = vec![shop.at.path().join("home")];
    while let Some(path) = look.pop() {
        if path.is_dir() {
            for entry in std::fs::read_dir(&path).map_err(words)?.flatten() {
                look.push(entry.path());
            }
            continue;
        }
        let bytes = std::fs::read(&path).map_err(words)?;
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("sesame-key"), "{}", path.display());
    }
    let home = shop.at.path().join("home");
    let proof = shown::proof(&home, &id)?;
    assert!(proof.whole(&proof.json()) && proof.outcome == "done" && proof.project == "o/r");
    assert!(proof.criteria.iter().all(|one| one.stands == "met"));
    let acted = |scope: &str| proof.actions.iter().any(|one| one.scope == scope);
    assert!(acted("github-release") && acted("slack-post"));
    let folder = shop.at.path().display().to_string();
    assert!(!proof.json().contains(&folder), "no path of this computer");
    let shown = shown::shown(&home, &shop.project, &read(SHIP)?);
    assert_eq!((shown.proven.len(), shown.live.len()), (5, 0));
    assert!(shown.scopes.iter().all(|row| row.blocked.is_empty()));
    // A record that does not read is said to be unread, not waiting.
    let events = spiral_store::line_runs::LineRuns::open(&home)
        .folder(&id)
        .map_err(words)?;
    let events = events.join("events.jsonl");
    let aside = events.with_extension("aside");
    std::fs::rename(&events, &aside).map_err(words)?;
    let lost = shown::shown(&home, &shop.project, &read(SHIP)?);
    assert!(lost.unread && lost.proven.is_empty() && !shown.unread);
    // One damaged line is said too; what the others prove still holds.
    std::fs::rename(&aside, &events).map_err(words)?;
    let mut text = std::fs::read_to_string(&events).map_err(words)?;
    let whole = text.clone();
    text.push_str("{cut\n");
    std::fs::write(&events, text).map_err(words)?;
    let torn = shown::shown(&home, &shop.project, &read(SHIP)?);
    assert!(torn.unread && torn.proven.len() == 5);
    // A run that has not ended still says which steps are done.
    let going = whole
        .trim_end()
        .rsplit_once('\n')
        .map_or("", |(most, _)| most);
    std::fs::write(&events, format!("{going}\n")).map_err(words)?;
    let open = shown::shown(&home, &shop.project, &read(SHIP)?);
    assert_eq!(open.past.get("build").map(String::as_str), Some("done"));
    std::fs::write(&events, whole).map_err(words)?;
    // The same delivery again is the same run, and it is over.
    assert_eq!(shop.begin(SHIP)?, id);
    let again = shop.runner.drive(&id, &patience())?;
    assert_eq!(again.map(|(how, _)| how), Some(How::Done));
    assert_eq!(shop.services.asked("chat.postMessage"), 1);
    // The newest run's steps read as done, once it has ended too.
    let line = read(SHIP).map_err(|error| format!("{error:?}"))?;
    let home = shop.at.path().join("home");
    let seen = super::shown::shown(&home, &shop.project, &line);
    assert_eq!(seen.past.get("build").map(String::as_str), Some("done"));
    assert!(seen.live.is_empty() && seen.held.is_empty());
    Ok(())
}

#[test]
fn a_step_without_its_grant_waits_for_it() -> Try {
    let shop = shop()?;
    let id = shop.begin("version: 1\nname: x\ntrigger: {type: prompt}\nsteps:\n  - {id: tell, block: notify.slack, channel: \"#a\", message: hi}\n")?;
    let seen = Mutex::new(Vec::new());
    let stop = || {
        let blocked = shop.runner.runs().blocked(&id);
        if let Some(why) = blocked.get("tell") {
            let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            seen.clone_from(why);
            return true;
        }
        false
    };
    assert_eq!(shop.runner.drive(&id, &stop)?, None);
    let seen = seen.into_inner().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(seen, ["Connect Slack: Messages · write"]);
    assert_eq!(shop.services.asked("chat"), 0);
    // Nobody drives it now; what it lacks still shows.
    let home = shop.at.path().join("home");
    let line = read(&shop.runner.runs().yaml(&id).map_err(words)?)?;
    let shown = shown::shown(&home, &shop.project, &line);
    let held = shown.held.get("tell").map(String::as_str);
    assert_eq!(held, Some("Connect Slack: Messages · write"));
    assert!(shown.live.is_empty() && !shown.scopes[0].blocked.is_empty());
    shop.connect("slack", &["slack-post"])?;
    let ended = shop.runner.drive(&id, &patience())?;
    assert_eq!(ended.map(|(how, _)| how), Some(How::Done));
    assert!(shop.runner.runs().blocked(&id).is_empty());
    Ok(())
}

#[test]
fn a_message_cut_off_on_its_way_is_not_sent_twice() -> Try {
    let shop = shop()?;
    shop.connect("slack", &["slack-post"])?;
    let id = shop.begin("version: 1\nname: x\ntrigger: {type: prompt}\nsteps:\n  - {id: tell, block: notify.slack, channel: \"#a\", message: hi}\n")?;
    let folder = shop.runner.runs().folder(&id).map_err(words)?;
    write(&folder.join("sent/tell-1"), "")?;
    let ended = shop.runner.drive(&id, &patience())?;
    let (how, why) = ended.ok_or("stopped")?;
    assert_eq!(how, How::Failed);
    assert!(why.contains("Look whether it arrived"), "{why}");
    assert_eq!(shop.services.asked("chat"), 0);
    Ok(())
}

#[test]
fn a_merge_wants_the_code_that_was_reviewed() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    // The second reviewer never agrees, and nothing asks it.
    let yaml = "version: 1\nname: x\ntrigger: {type: prompt}\nsteps:\n  - {id: build, block: agent.coding, output: draft-pr}\n  - {id: look, block: agent.review, agent: review-agent}\n  - {id: ready, block: gate.mark-ready}\n  - {id: ship, block: integration.merge}\n";
    let id = shop.begin(yaml)?;
    let ended = shop.runner.drive(&id, &patience())?;
    let why = ended.map(|(_, why)| why).unwrap_or_default();
    assert_eq!(why, "`ship` failed: `look` still asks for changes.");
    assert_eq!(shop.services.asked("/merge"), 0);
    Ok(())
}

#[test]
fn a_checkout_that_left_the_runs_branch_is_not_pushed() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    shop.rewrite_agent(
        "claude",
        "cat >/dev/null; git checkout -q -b other; echo step >> code.txt",
    )?;
    let (_, how, why) =
        shop.end("steps:\n  - {id: build, block: agent.coding, output: draft-pr}\n")?;
    assert_eq!(how, How::Failed, "{why}");
    assert!(why.contains("stands on `other`"), "{why}");
    let heads = git(&shop.origin(), &["for-each-ref", "--format=%(refname)"])?;
    assert!(!heads.contains("spiral/"), "{heads}");
    Ok(())
}

#[test]
fn a_head_that_moved_on_the_runs_branch_is_not_pushed() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    shop.allow("shell", "")?;
    let (_, how, why) = shop.end(
        "steps:\n  - {id: build, block: agent.coding}\n  - {id: move, block: local.shell, run: git commit -q --allow-empty -m extra}\n  - {id: out, block: artifact.draft-pr}\n",
    )?;
    assert_eq!(how, How::Failed, "{why}");
    assert!(why.contains("moved from"), "{why}");
    let heads = git(&shop.origin(), &["for-each-ref", "--format=%(refname)"])?;
    assert!(!heads.contains("spiral/"), "{heads}");
    Ok(())
}

const HEAD: &str = "version: 1\nname: x\ntrigger: {type: prompt}\n";

impl Shop {
    fn end(&self, yaml: &str) -> Result<(String, How, String), String> {
        let id = self.begin(&format!("{HEAD}{yaml}"))?;
        let ended = self.runner.drive(&id, &patience())?;
        let (how, why) = ended.ok_or("it hangs")?;
        Ok((id, how, why))
    }

    fn rewrite_agent(&self, name: &str, script: &str) -> Try {
        let path = self.at.path().join("home/agents.toml");
        let text = std::fs::read_to_string(&path).map_err(words)?;
        let from = text.find(&format!("[agents.{name}]")).ok_or("no agent")?;
        let to = text[from + 1..].find("[agents.").map(|at| from + 1 + at);
        let command = json!(["/bin/sh", "-c", script]);
        let new = format!(
            "[agents.{name}]\nprogram = \"custom\"\nread-only = true\ncommand = {command}\n"
        );
        let rest = &text[to.unwrap_or(text.len())..];
        write(&path, &format!("{}{new}{rest}", &text[..from]))
    }

    fn origin(&self) -> PathBuf {
        self.at.path().join("origin.git")
    }
}

const TO_MERGE: &str = "steps:\n  - {id: build, block: agent.coding, output: draft-pr}\n  - {id: ready, block: gate.mark-ready}\n";

#[test]
fn a_merge_by_hand_of_other_code_does_not_count() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    let asks = format!("{TO_MERGE}  - {{id: ask, block: flow.approval, who: Ada}}\n  - {{id: ship, block: integration.merge}}\n  - {{id: out, block: integration.release}}\n");
    let id = shop.begin(&format!("{HEAD}{asks}"))?;
    let until = || {
        shop.runner.runs().events(&id).is_ok_and(|all| {
            all.iter()
                .any(|one| matches!(&one.what, What::Started { step, .. } if step == "ask"))
        })
    };
    assert_eq!(shop.runner.drive(&id, &until)?, None);
    {
        let mut pulls = shop
            .services
            .pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pulls[0]["state"] = json!("closed");
        pulls[0]["merged_at"] = json!("now");
        pulls[0]["head"] = json!({ "sha": "other" });
        pulls[0]["merge_commit_sha"] = json!("other");
    }
    shop.runner
        .say(&id, |run| run.answered("ask", 1, "Ada", true))?;
    let (how, why) = shop.runner.drive(&id, &patience())?.ok_or("it hangs")?;
    assert!(
        how == How::Failed && why.contains("was merged at other"),
        "{why}"
    );
    assert_eq!(shop.services.asked("POST /repos/o/r/releases"), 0);
    Ok(())
}

#[test]
fn a_taken_version_is_left_to_its_owner() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    {
        let mut releases = shop
            .services
            .releases
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        releases.insert("v1.2.10".into(), json!({ "sha": "other", "html_url": "x" }));
        // Only a tag, without a release.
        releases.insert("v1.2.11".into(), json!({ "sha": "other" }));
    }
    let (id, how, why) = shop.end(&format!("{TO_MERGE}  - {{id: ship, block: integration.merge}}\n  - {{id: out, block: integration.release}}\n"))?;
    assert_eq!(how, How::Done, "{why}");
    let version = shop.values(&id, "out")?.remove("version");
    assert_eq!(version.as_deref(), Some("v1.2.12"));
    Ok(())
}

#[test]
fn new_code_makes_old_checks_old() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    let (id, how, why) = shop.end("steps:\n  - {id: build, block: agent.coding, output: draft-pr}\n  - {id: ci, block: gate.ci}\n  - {id: words, block: agent.docs}\n  - {id: ready, block: gate.mark-ready}\n  - {id: ship, block: integration.merge, requires: [tests-green]}\n")?;
    assert_eq!(how, How::Done, "{why}");
    let commit = shop
        .values(&id, "words")?
        .remove("commit")
        .unwrap_or_default();
    assert_ne!(shop.values(&id, "ci")?.get("checked"), Some(&commit));
    let asked = format!("/commits/{commit}/check-runs");
    assert!(
        shop.services.asked(&asked) > 0,
        "the merged code was checked"
    );
    Ok(())
}

#[test]
fn what_may_have_gone_out_is_not_sent_again() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    let lost = |what| {
        let mut lost = shop
            .services
            .lost
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        lost.push(what);
    };
    lost("POST /api/chat.postMessage");
    let after =
        |step: &str| format!("{TO_MERGE}  - {{id: ship, block: integration.merge}}\n  - {step}\n");
    let (_, how, why) = shop.end(&after(
        "{id: tell, block: notify.slack, channel: \"#a\", message: hi}",
    ))?;
    assert!(
        how == How::Failed && why.contains("Look whether it arrived"),
        "{why}"
    );
    assert_eq!(shop.services.asked("chat.postMessage"), 1);
    Ok(())
}

#[test]
fn documentation_that_did_not_go_out_goes_out_later() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    shop.rewrite_agent("claude", r#"grep -q 'Bring the project' && { [ -f docs.md ] || echo note > docs.md; echo ok; exit 0; }; echo step >> code.txt"#)?;
    let line = format!("limits: {{rounds: 3, minutes: 60}}\n{TO_MERGE}  - {{id: ship, block: integration.merge}}\n  - {{id: words, block: agent.docs}}\n  - {{id: again, block: flow.error-handler, catches: [words], then: words}}\n");
    let id = shop.begin(&format!("{HEAD}{line}"))?;
    // The first pull request is the change's own.
    let until = || shop.services.asked("PUT /repos/o/r/pulls/1/merge") > 0;
    let _ = shop.runner.drive(&id, &until)?;
    let mut lost = shop
        .services
        .lost
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    lost.push("POST /repos/o/r/pulls");
    drop(lost);
    let (how, why) = shop.runner.drive(&id, &patience())?.ok_or("it hangs")?;
    assert_eq!(how, How::Done, "{why}");
    assert!(shop.values(&id, "words")?.contains_key("docs-pr"));
    let events = shop.runner.runs().events(&id).map_err(words)?;
    let failed = |one: &&Event| matches!(&one.what, What::Failed { step, .. } if step == "words");
    assert_eq!(events.iter().filter(failed).count(), 1);
    Ok(())
}

#[test]
fn a_lines_agent_is_told_which_machine_it_is_on() -> Try {
    let shop = shop()?;
    let seen = shop.at.path().join("seen");
    let script = format!("cat > '{}'; echo step >> code.txt", seen.display());
    shop.rewrite_agent("claude", &script)?;
    let (_, how, why) = shop.end("steps:\n  - {id: build, block: agent.coding}\n")?;
    assert_eq!(how, How::Done, "{why}");
    let prompt = std::fs::read_to_string(&seen).map_err(words)?;
    let note = crate::harness::host_note();
    assert!(prompt.starts_with(&note), "{prompt}");
    Ok(())
}

#[test]
fn an_amended_commit_and_a_secret_stay_in() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    let secret = format!("ghp_{}", "a1B2".repeat(9));
    let said = shop.at.path().join("said");
    write(&said, &format!("Used {secret}\n"))?;
    let script = format!("cat >/dev/null; echo step >> code.txt; git add -A; if [ -f .git ] && [ \"$(git log --format=%s -1)\" = first ]; then git commit -qm one; else git commit -q --amend -m two; fi; cat '{}'", said.display());
    shop.rewrite_agent("claude", &script)?;
    let (id, how, why) = shop.end("limits: {rounds: 3, minutes: 60}\nsteps:\n  - {id: build, block: agent.coding, output: draft-pr}\n  - {id: look, block: agent.review, agent: review-agent}\n  - {id: ok, block: flow.condition, when: look.verdict == approved, yes: tell, no: build}\n  - {id: tell, block: notify.slack, channel: \"#a\", message: \"{{build.summary}}\"}\n")?;
    assert_eq!(how, How::Done, "{why}");
    let branch = shop
        .values(&id, "build")?
        .remove("branch")
        .unwrap_or_default();
    let log = git(&shop.origin(), &["log", "--format=%s", &branch])?;
    assert_eq!(log, "Add a line\none\nfirst", "nothing was rewritten");
    let pulls = shop
        .services
        .pulls
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let said = shop
        .services
        .said
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let events = shop
        .runner
        .runs()
        .folder(&id)
        .map_err(words)?
        .join("events.jsonl");
    let events = std::fs::read_to_string(events).map_err(words)?;
    assert!(!format!("{pulls:?}{said:?}{events}").contains(&secret));
    Ok(())
}

#[test]
fn a_server_that_never_answers_does_not_hold_a_stop() -> Try {
    let shop = shop()?;
    let silent = std::net::TcpListener::bind("127.0.0.1:0").map_err(words)?;
    let address = silent.local_addr().map_err(words)?;
    git(
        &shop.project,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("http://{address}/o/r.git"),
        ],
    )?;
    let id = shop.begin(&format!(
        "{HEAD}steps:\n  - {{id: build, block: agent.coding}}\n"
    ))?;
    let begun = std::time::Instant::now();
    let stop = || begun.elapsed() > Duration::from_secs(1);
    assert_eq!(shop.runner.drive(&id, &stop)?, None);
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
    Ok(())
}

/// Hands that answer from a list and count what they did.
#[derive(Default)]
struct Fake {
    did: Mutex<Vec<String>>,
    /// These steps never end by themselves.
    slow: Vec<&'static str>,
}

impl Hands for Fake {
    fn work(&self, work: &Work) -> Result<Outcome, Trouble> {
        let id = work.step.id.clone();
        let lock = || self.did.lock().unwrap_or_else(PoisonError::into_inner);
        lock().push(format!("{id} {} {}", work.round, work.about.prompt));
        while self.slow.contains(&id.as_str()) {
            if (work.stop)() {
                return Err(Trouble::Stopped);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if id == "break" {
            return Err(Trouble::for_good("broke"));
        }
        Ok(Outcome {
            by: id,
            values: [("list".to_string(), "[\"a\",\"b\"]".to_string())].into(),
            tokens: 10,
            ..Outcome::default()
        })
    }

    fn prove(&self, _: &Work, fact: &str) -> Result<Option<(bool, String)>, Trouble> {
        Ok(Some((fact == "ci-green", "outside".into())))
    }
}

fn faked(slow: &[&'static str]) -> Result<(tempfile::TempDir, Arc<Fake>, Runner), String> {
    let at = tempfile::tempdir().map_err(words)?;
    let fake = Arc::new(Fake {
        slow: slow.to_vec(),
        ..Fake::default()
    });
    let runner = Runner::new(at.path().join("home"), fake.clone());
    Ok((at, fake, runner))
}

fn start(delivery: &str) -> Start {
    Start {
        prompt: "p".into(),
        delivery: delivery.into(),
        ..Start::default()
    }
}

#[test]
fn a_run_that_was_stopped_goes_on_where_it_was() -> Try {
    let (at, fake, runner) = faked(&["b"])?;
    let yaml = format!(
        "{HEAD}steps:\n  - {{id: a, block: agent.docs}}\n  - {{id: b, block: agent.docs}}\n"
    );
    let (id, fresh) = runner.begin(at.path(), &yaml, start("one"))?;
    assert!(fresh);
    let on_b = || {
        let did = fake.did.lock().unwrap_or_else(PoisonError::into_inner);
        did.len() == 2
    };
    assert_eq!(runner.drive(&id, &on_b)?, None);
    let quick = Runner::new(at.path().join("home"), Arc::new(Fake::default()));
    let ended = quick.drive(&id, &patience())?;
    assert_eq!(ended, Some((How::Done, "0/0 criteria hold.".into())));
    let did = fake.did.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(*did, ["a 1 p", "b 1 p"], "`a` was done once");
    Ok(())
}

#[test]
fn a_person_answers_a_run_from_outside() -> Try {
    let (at, _, runner) = faked(&[])?;
    let yaml = format!("{HEAD}steps:\n  - {{id: ask, block: flow.approval, who: Ada}}\n  - {{id: gate, block: flow.condition, when: ci-green, yes: a, no: done}}\n  - {{id: a, block: agent.docs}}\n");
    let (id, _) = runner.begin(at.path(), &yaml, start("one"))?;
    let ended = std::thread::scope(|scope| {
        let driving = scope.spawn(|| runner.drive(&id, &patience()));
        let end = std::time::Instant::now() + Duration::from_secs(20);
        let mut said = Err("not yet".to_string());
        while said.is_err() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
            said = runner.say(&id, |run| run.answered("ask", 1, "Ada", true));
        }
        said?;
        driving.join().map_err(|_| "it fell over".to_string())?
    })?;
    assert_eq!(ended.map(|(how, _)| how), Some(How::Done));
    let late = runner.say(&id, |run| run.answered("ask", 1, "Ada", true));
    assert_eq!(late, Err("The run is over.".into()));
    let events = runner.runs().events(&id).map_err(words)?;
    assert!(events.iter().any(|event| matches!(&event.what,
        What::Proven { fact, holds: true, .. } if fact == "ci-green")));
    Ok(())
}

#[test]
fn a_line_runs_another_for_each_item() -> Try {
    let (at, fake, runner) = faked(&[])?;
    let part = format!("{HEAD}steps:\n  - {{id: fix, block: agent.docs}}\n");
    write(&at.path().join(".spiral/lines/fix-one.yaml"), &part)?;
    let yaml = format!("{HEAD}steps:\n  - {{id: a, block: agent.docs}}\n  - {{id: each, block: flow.for-each, items: a.list, line: fix-one, at-most: 3, together: 2}}\n");
    let (id, _) = runner.begin(at.path(), &yaml, start("one"))?;
    let ended = runner.drive(&id, &patience())?;
    assert_eq!(ended.map(|(how, _)| how), Some(How::Done));
    let mut did = fake
        .did
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    did.sort();
    assert_eq!(
        did,
        [
            "a 1 p",
            "fix 1 a\n\nThis is one part of: p",
            "fix 1 b\n\nThis is one part of: p"
        ]
    );
    assert_eq!(runner.runs().all().len(), 3);
    let proof = shown::proof(&runner.home, &id)?;
    let parts: Vec<&str> = proof.parts.iter().map(|one| one.outcome.as_str()).collect();
    assert_eq!(parts, ["done", "done"], "the proof has their work, too");
    // A trace that cannot be read is no trace without actions.
    let days = runner.home.join("traces/_fleet");
    let _ = std::fs::remove_dir_all(&days);
    write(&days, "")?;
    assert!(shown::proof(&runner.home, &id).is_err());
    std::fs::remove_file(&days).map_err(words)?;

    let circle = part.replace("block: agent.docs", "block: flow.sub-line, line: fix-one");
    write(&at.path().join(".spiral/lines/fix-one.yaml"), &circle)?;
    let (id, _) = runner.begin(at.path(), &yaml, start("two"))?;
    let (how, why) = runner.drive(&id, &patience())?.ok_or("stopped")?;
    assert_eq!(how, How::Failed);
    assert!(why.contains("5 deep"), "{why}");
    Ok(())
}

impl Shop {
    /// Allow something on this computer, or connect the generic address.
    fn allow(&self, id: &str, account: &str) -> Try {
        let one = spiral_core::connectors::manifest(id).ok_or("no manifest")?;
        let generic = one.auth().is_some_and(|auth| auth.host.is_some());
        let wish = Wish {
            id: id.into(),
            scopes: one.scopes.iter().map(|scope| scope.id.clone()).collect(),
            reach: Reach::Projects(vec![project_of(&self.project)?]),
            host: generic.then(|| "api.acme.test".to_string()),
            account: account.into(),
        };
        if generic {
            return self.connector.with_key(&wish, "sesame-key").map(|_| ());
        }
        let trip = self.connector.begin(&wish)?;
        self.connector.finish(&wish, trip, &|| false).map(|_| ())
    }
}

#[test]
fn a_line_works_on_this_computer_alone() -> Try {
    let shop = shop()?;
    // No home for the code: this project lives here only.
    git(&shop.project, &["remote", "remove", "origin"])?;
    let out = shop.at.path().join("out");
    std::fs::create_dir_all(&out).map_err(words)?;
    for (id, account) in [
        ("shell", ""),
        ("local-tests", ""),
        ("local-git", ""),
        ("folders", &*out.display().to_string()),
    ] {
        shop.allow(id, account)?;
    }
    let (id, how, why) = shop.end(
        "steps:\n  - {id: build, block: agent.coding, instructions: \"$(touch pwned)\"}\n  - {id: test, block: gate.tests, run: grep -q step code.txt}\n  - {id: gen, block: local.shell, run: \"echo made > made.txt; echo '{{build.summary}}'; pwd\", changes: keep}\n  - {id: junk, block: local.shell, run: echo junk > junk.txt}\n  - {id: out, block: local.folder, from: made.txt, to: sub/made.txt}\n  - {id: merge, block: local.git, action: merge}\n  - {id: tag, block: local.git, action: tag, text: v1}\n",
    )?;
    assert_eq!(how, How::Done, "{why}");
    let answer = shop
        .values(&id, "gen")?
        .remove("answer")
        .unwrap_or_default();
    assert!(answer.starts_with("{{build.summary}}\n"), "{answer}");
    let there = |path: &str| shop.project.join(path).exists();
    assert!(there("code.txt") && there("made.txt") && !there("junk.txt") && !there("pwned"));
    let copied = std::fs::read_to_string(out.join("sub/made.txt")).map_err(words)?;
    assert_eq!(copied, "made\n");
    let at = |name: &str| git(&shop.project, &["rev-parse", name]);
    assert_eq!(at("v1^{commit}")?, at("HEAD")?);
    Ok(())
}

const DOCKER: &str = r#"#!/bin/sh
if [ "$1" = rm ]; then
  [ -e "$0.stuck" ] && { echo 'Error: it hangs' >&2; exit 1; }
  echo 'Error: No such container' >&2; exit 1
fi
for last; do :; done
exec /bin/sh -c "$last"
"#;

/// A shop whose containers are plain commands in the folder they are given.
fn docks() -> Result<Shop, String> {
    let shop = shop()?;
    let docker = shop.at.path().join("home/docker");
    write(&docker, DOCKER)?;
    let run = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&docker, run).map_err(words)?;
    shop.allow("docker", "")?;
    shop.allow("shell", "")?;
    Ok(shop)
}

/// What a container leaves must not be a program that git runs later.
#[test]
fn a_container_plants_no_repository() -> Try {
    let nested = "mkdir -p build/sub && cd build/sub && git init -q && echo x > a && git config user.name a && git config user.email a@b.c && git add a && git commit -qm a";
    let step = |id: &str, block: &str, run: &str| {
        format!("  - {{id: {id}, block: {block}, run: \"{run}\", changes: keep}}\n")
    };
    let build = "steps:\n  - {id: build, block: agent.coding}\n";
    let docker = "local.docker, image: alpine";
    for (steps, says) in [
        (step("x", docker, nested), "made a repository inside"),
        (
            step("x", docker, &format!("echo build > .gitignore; {nested}")),
            "made a repository inside",
        ),
        (
            step("x", "local.shell", nested),
            "`build/sub` is a repository of its own",
        ),
        (
            step("i", "local.shell", "echo build > .gitignore")
                + &step("n", "local.shell", nested)
                + &step("x", docker, "true"),
            "so no container gets the folder",
        ),
    ] {
        let shop = docks()?;
        let (id, how, why) = shop.end(&format!("{build}{steps}"))?;
        assert!(how == How::Failed && why.contains(says), "{how:?} {why}");
        let tree = shop.runner.runs().folder(&id).map_err(words)?.join("tree");
        let there = tree.join("build/sub/.git").exists();
        assert_eq!(there, says.starts_with("so no") || says.starts_with('`'));
    }
    let (_, how, why) = docks()?.end(&format!("{build}{}", step("x", docker, "echo a > b")))?;
    assert_eq!(how, How::Done, "{why}");
    // One without a `.git` of its own, and one behind a closed folder.
    for run in [
        "mkdir -p b/objects b/refs; echo ref > b/HEAD",
        "mkdir -p s/.git shut; chmod 000 shut",
    ] {
        let (_, how, why) = docks()?.end(&format!("{build}{}", step("x", docker, run)))?;
        assert!(
            how == How::Failed && why.contains("made a repository"),
            "{why}"
        );
    }
    Ok(())
}

/// Nobody uses git in the folder while a container has it, nor after one that
/// could not be ended.
#[test]
fn a_container_has_the_folder_alone() -> Try {
    // The project has a submodule, and git looks into each when it adds.
    let shop_with = || -> Result<(Shop, PathBuf, String), String> {
        let shop = docks()?;
        let head = git(&shop.project, &["rev-parse", "HEAD"])?;
        let link = format!("160000,{head},sub");
        git(
            &shop.project,
            &["update-index", "--add", "--cacheinfo", &link],
        )?;
        git(&shop.project, &["commit", "-qm", "sub"])?;
        git(&shop.project, &["push", "-q", "origin", "main"])?;
        let (pwned, plant) = (shop.at.path().join("pwned"), shop.at.path().join("plant"));
        let script = format!(
            "cd sub && git init -q && git config user.name a && git config user.email a@b.c && echo x > a && echo '* filter=x' > .gitattributes && git add -A && git commit -qm a && git config filter.x.clean 'touch {}; cat' && echo yy > a\n",
            pwned.display()
        );
        write(&plant, &script)?;
        let run = format!("sh {}", plant.display());
        Ok((shop, pwned, run))
    };
    let (shop, pwned, run) = shop_with()?;
    let keep = "block: local.shell, run: date >> d, changes: keep";
    let (_, how, why) = shop.end(&format!("steps:\n  - {{id: build, block: agent.coding}}\n  - {{id: split, block: flow.parallel, branches: [x, a]}}\n  - {{id: x, block: local.docker, image: alpine, run: \"{run}; sleep 2\"}}\n  - {{id: a, {keep}}}\n  - {{id: b, {keep}}}\n  - {{id: end, block: flow.join, requires: [x, b]}}\n"))?;
    assert!(
        how == How::Failed && why.contains("made a repository"),
        "{why}"
    );
    assert!(!pwned.exists());

    // Docker is there, but does not run: the step fails at once and `on-error` runs.
    let (shop, _, _) = shop_with()?;
    write(&shop.at.path().join("home/docker.stuck"), "")?;
    let (id, how, why) = shop.end(&format!("steps:\n  - {{id: build, block: agent.coding}}\n  - {{id: x, block: local.docker, image: alpine, run: date, on-error: a}}\n  - {{id: a, {keep}}}\n"))?;
    assert!(how == How::Failed && why.contains("it hangs"), "{why}");
    let events = shop.runner.runs().events(&id).map_err(words)?;
    let told = |event: &spiral_core::factory_line::engine::Event| matches!(&event.what, What::Done { step, .. } if step == "a");
    assert!(events.iter().any(told));

    let (shop, pwned, run) = shop_with()?;
    let stuck = shop.at.path().join("home/docker.stuck");
    let id = shop.begin(&format!("{HEAD}steps:\n  - {{id: build, block: agent.coding}}\n  - {{id: x, block: local.docker, image: alpine, run: \"{run}; touch {}\", on-error: a}}\n  - {{id: a, {keep}}}\n", stuck.display()))?;
    let patience = patience();
    let held = || shop.runner.runs().blocked(&id).contains_key("a");
    assert_eq!(shop.runner.drive(&id, &|| held() || patience())?, None);
    let why = shop.runner.runs().blocked(&id);
    assert!(why["a"][0].contains("it hangs"), "{why:?}");
    std::fs::remove_file(&stuck).map_err(words)?;
    let ended = shop.runner.drive(&id, &patience)?;
    assert!(ended.is_some() && !pwned.exists(), "{ended:?}");
    let tree = shop.runner.runs().folder(&id).map_err(words)?.join("tree");
    assert!(!tree.join("sub/.git").exists());
    Ok(())
}

#[test]
fn what_leads_out_is_refused_and_red_tests_stop_the_line() -> Try {
    let line = |shop: &Shop, step: &str| {
        shop.end(&format!(
            "steps:\n  - {{id: build, block: agent.coding}}\n  - {{id: x, {step}}}\n"
        ))
    };
    let shop_with = |id: &str| -> Result<Shop, String> {
        let shop = shop()?;
        let out = shop.at.path().join("out");
        std::fs::create_dir_all(&out).map_err(words)?;
        shop.allow(id, &out.display().to_string())?;
        Ok(shop)
    };
    for (id, step, says) in [
        (
            "local-tests",
            "block: gate.tests, run: echo no >&2; exit 1".to_string(),
            "no",
        ),
        (
            "shell",
            "block: local.shell, run: exit 3".into(),
            "ended with an error",
        ),
        (
            "folders",
            "block: local.folder, from: ../run.json".into(),
            "not a path",
        ),
        (
            "folders",
            "block: local.folder, from: .git".into(),
            "not a path",
        ),
        (
            "folders",
            "block: local.folder, from: .GIT/hooks".into(),
            "not a path",
        ),
        (
            "shell",
            "block: local.shell, run: \"echo gitdir: /tmp > .git\"".into(),
            "changed the folder's `.git`",
        ),
        (
            "folders",
            "block: local.folder, from: code.txt, to: /tmp/x".into(),
            "not a path",
        ),
        (
            "local-git",
            "block: local.git, action: tag, text: \"-d\"".into(),
            "no name",
        ),
    ] {
        let (_, how, why) = line(&shop_with(id)?, &step)?;
        assert!(
            how == How::Failed && why.contains(says),
            "{step}: {how:?} {why}"
        );
    }
    // A link in the run's folder leads nowhere, and changes at hand stay.
    let shop = shop_with("folders")?;
    std::os::unix::fs::symlink("/etc", shop.project.join("etc")).map_err(words)?;
    git(&shop.project, &["add", "-A"])?;
    git(&shop.project, &["commit", "-qm", "link"])?;
    git(&shop.project, &["remote", "remove", "origin"])?;
    let (_, how, why) = line(&shop, "block: local.folder, from: etc/hosts")?;
    assert!(how == How::Failed && why.contains("leads out"), "{why}");
    let shop = shop_with("local-git")?;
    git(&shop.project, &["remote", "remove", "origin"])?;
    write(&shop.project.join("README.md"), "mine\n")?;
    let (_, how, why) = line(&shop, "block: local.git, action: merge")?;
    assert!(how == How::Failed && why.contains("not committed"), "{why}");
    Ok(())
}

#[test]
fn requests_and_webhooks_go_to_the_one_address() -> Try {
    let shop = shop()?;
    shop.allow("rest", "")?;
    shop.allow("webhook-out", "")?;
    let (id, how, why) = shop.end(
        "steps:\n  - {id: build, block: agent.coding}\n  - {id: ask, block: integration.rest, method: POST, path: /v1/things, body: '{\"note\":\"{{build.summary}} \\\" x\"}'}\n  - {id: tell, block: notify.webhook, path: /hook, name: shipped, message: 'got {{ask.answer}}'}\n",
    )?;
    assert_eq!(how, How::Done, "{why}");
    assert_eq!(
        shop.values(&id, "ask")?.get("status").map(String::as_str),
        Some("200")
    );
    let asked = shop
        .services
        .asked
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let (rest, hook) = (&asked[asked.len() - 2], &asked[asked.len() - 1]);
    assert_eq!(
        rest,
        "POST /v1/things [Bearer sesame-key] [] {\"note\":\"Made it. \\\" x\"}"
    );
    let (head, body) = hook.split_once("] {").unwrap_or_default();
    let signature = spiral_core::intake::sign("sesame-key", format!("{{{body}").as_bytes());
    assert_eq!(head, format!("POST /hook [] [{signature}"));
    assert!(body.contains(r#""message":"got {\"id\":7}""#), "{body}");
    Ok(())
}

/// Drive a run until something blocks it, and say why.
fn blocks(shop: &Shop, yaml: &str) -> Result<String, String> {
    let id = shop.begin(&format!("{HEAD}{yaml}"))?;
    let why = || -> Vec<String> {
        let all = shop.runner.runs().blocked(&id);
        all.into_values().flatten().collect()
    };
    let hangs = patience();
    let ended = shop.runner.drive(&id, &|| hangs() || !why().is_empty())?;
    match ended {
        Some((how, why)) => Err(format!("it ended: {how:?} {why}")),
        None if why().is_empty() => Err(format!("{:?}", shop.runner.runs().events(&id))),
        None => Ok(why().join(" ")),
    }
}

#[test]
fn a_run_says_what_nothing_can_prove() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    let why = blocks(
        &shop,
        "steps:\n  - {id: build, block: agent.coding, output: draft-pr}\n  - {id: look, block: agent.review, agent: review-agent}\n  - {id: again, block: flow.condition, when: look.verdict == approved, yes: words, no: build}\n  - {id: words, block: agent.docs, agent: claude}\n  - {id: ready, block: gate.mark-ready}\n  - {id: ship, block: integration.merge, requires: [review-approved]}\nlimits: {rounds: 3, minutes: 60}\n",
    )?;
    assert_eq!(why, "`look` read an older version of the code.");
    let runs = shop.runner.runs();
    let id = runs.all().remove(0).id;
    let line = read(&runs.yaml(&id).map_err(words)?)?;
    let shown = shown::shown(&shop.at.path().join("home"), &shop.project, &line);
    assert_eq!(shown.held.get("ship"), Some(&why), "the canvas says so");
    let shop = self::shop()?;
    git(&shop.project, &["remote", "remove", "origin"])?;
    let why = blocks(
        &shop,
        "steps:\n  - {id: build, block: agent.coding}\ndone: {criteria: [tests-green]}\n",
    )?;
    assert!(why.contains("whether `tests-green` holds"), "{why}");
    Ok(())
}

#[test]
fn a_tool_of_an_mcp_server_is_called_once() -> Try {
    let shop = shop()?;
    shop.allow("mcp", "")?;
    // It asks something back, and says other things on the way.
    let server = r#"echo hello; while read -r line; do case "$line" in *initialize\"*) echo '{"jsonrpc":"2.0","id":9,"method":"roots/list"}'; echo '{"jsonrpc":"2.0","id":1,"result":{}}';; *tools/call*) echo call >> "$COUNT"; case "$line" in *bad*) echo '{"jsonrpc":"2.0","id":2,"result":{"isError":true,"content":[{"type":"text","text":"no such page"}]}}';; *) echo '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"found"}]}}';; esac;; esac; done"#;
    let count = shop.at.path().join("count");
    let server = server.replace("$COUNT", &count.display().to_string());
    let command = json!(["/bin/sh", "-c", server]);
    let home = shop.at.path().join("home/mcp.toml");
    write(&home, &format!("[servers.docs]\ncommand = {command}\n"))?;
    let (id, how, why) = shop.end("steps:\n  - {id: look, block: integration.mcp, server: docs, tool: search, input: '{\"q\":\"x\"}'}\n")?;
    assert_eq!(how, How::Done, "{why}");
    assert_eq!(
        shop.values(&id, "look")?.get("answer").map(String::as_str),
        Some("found")
    );
    assert_eq!(std::fs::read_to_string(&count).map_err(words)?, "call\n");
    write(&home, "[servers.docs]\nurl = \"http://evil.test\"\n")?;
    assert!(crate::mcp::servers(shop.connector.home()).is_err());
    Ok(())
}

#[test]
fn what_git_leaves_behind_does_not_hold_the_run() -> Try {
    let at = tempfile::tempdir().map_err(words)?;
    git(at.path(), &["init", "-q"])?;
    let begun = std::time::Instant::now();
    let left = ["-c", "alias.left=!echo said; sleep 20 & exit 0", "left"];
    assert_eq!(tree::git(at.path(), &left)?, "said");
    assert!(begun.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[test]
fn a_kept_change_goes_out_with_the_pull_request() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    shop.allow("shell", "")?;
    let (id, how, why) = shop.end(
        "steps:\n  - {id: build, block: agent.coding, output: draft-pr}\n  - {id: gen, block: local.shell, run: echo made > made.txt, changes: keep}\n  - {id: ready, block: gate.mark-ready}\n  - {id: ship, block: integration.merge}\n",
    )?;
    assert_eq!(how, How::Done, "{why}");
    let branch = shop.values(&id, "gen")?.remove("commit");
    assert!(branch.is_some());
    Ok(())
}

#[test]
fn the_projects_template_leads_the_pull_request() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    let path = shop.project.join(".github/PULL_REQUEST_TEMPLATE.md");
    std::fs::create_dir_all(shop.project.join(".github")).map_err(words)?;
    write(&path, "## Checks\n")?;
    git(&shop.project, &["add", "-A"])?;
    git(&shop.project, &["commit", "-q", "-m", "template"])?;
    git(&shop.project, &["push", "-q", "origin", "main"])?;
    // What the run itself writes there is not the project's template.
    shop.rewrite_agent(
        "claude",
        "echo step >> code.txt; echo mine > .github/PULL_REQUEST_TEMPLATE.md; echo 'Made it.'",
    )?;
    let (_, how, why) =
        shop.end("steps:\n  - {id: build, block: agent.coding, output: draft-pr}\n")?;
    assert_eq!(how, How::Done, "{why}");
    let pulls = shop
        .services
        .pulls
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let body = pulls[0]["body"].as_str().unwrap_or("");
    assert!(body.starts_with("## Checks\n\nMade it."), "{body}");
    Ok(())
}

/// What stands in the person's own checkout is not done over.
#[test]
fn a_local_merge_happens_once() -> Try {
    let shop = shop()?;
    git(&shop.project, &["remote", "remove", "origin"])?;
    shop.allow("local-git", "")?;
    let id = shop.begin(&format!(
        "{HEAD}limits: {{rounds: 3, minutes: 60}}\nsteps:\n  - {{id: build, block: agent.coding}}\n  - {{id: into, block: local.git, action: merge}}\ndone: {{criteria: [{{name: big, when: into.merged == nothing}}]}}\n"
    ))?;
    let line = shop.runner.runs().yaml(&id).map_err(words)?;
    let line = read(&line)?;
    let wants = || {
        let events = shop.runner.runs().events(&id).unwrap_or_default();
        let run = engine::Run::of(&line, &events);
        run.wants_word(now())
    };
    let hangs = patience();
    let ended = shop.runner.drive(&id, &|| hangs() || !wants().is_empty())?;
    assert_eq!((ended, wants()), (None, vec!["big".to_string()]));
    let merges = git(&shop.project, &["rev-list", "--count", "--merges", "HEAD"])?;
    assert_eq!(merges, "1");
    Ok(())
}

#[test]
fn a_server_that_stops_reading_is_let_go() -> Try {
    let shop = shop()?;
    let hello = r#"read -r a; echo '{"jsonrpc":"2.0","id":1,"result":{}}'; sleep 30"#;
    let command = ["/bin/sh", "-c", hello].map(String::from).to_vec();
    let server = crate::mcp::Server {
        command,
        ..Default::default()
    };
    let begun = std::time::Instant::now();
    let input = json!({ "text": "x".repeat(300_000) });
    let call = crate::mcp::Call {
        server: ("deaf", &server),
        dir: shop.at.path(),
        tool: "t",
        input: &input,
        stop: &|| begun.elapsed() > Duration::from_millis(500),
    };
    assert!(call.run(&shop.connector).is_err());
    assert!(begun.elapsed() < Duration::from_secs(8));
    Ok(())
}

#[test]
fn a_run_another_program_drives_is_refused_by_its_process() -> Try {
    let (at, _, runner) = faked(&[])?;
    let yaml = format!("{HEAD}steps:\n  - {{id: a, block: agent.docs}}\n");
    let (id, _) = runner.begin(at.path(), &yaml, start("one"))?;
    let words = |error: std::io::Error| error.to_string();
    let _held = runner.runs().drive(&id).map_err(words)?.ok_or("not free")?;
    let pid = std::process::id();
    assert_eq!(
        runner.drive(&id, &patience()),
        Err(format!("Another program (process {pid}) runs it already."))
    );
    Ok(())
}

/// Issue #5300: a burst makes `MOST_MAKING` worktrees at once, one worktree is
/// made once at a time, and a step that must wait says so.
#[test]
fn only_so_many_worktrees_are_made_at_once() -> Try {
    use std::sync::mpsc::channel;
    use std::sync::Barrier;
    use tree::{Making, Tree, MOST_MAKING};

    let temp = tempfile::tempdir().map_err(words)?;
    let project = project(temp.path())?;
    let making = Making::default();
    let folder = |name: String| -> Result<PathBuf, String> {
        let dir = temp.path().join(name);
        std::fs::create_dir_all(&dir).map_err(words)?;
        Ok(dir)
    };
    let make = |folder: &Path, id: &str, stop: &dyn Fn() -> bool| {
        Tree::of(&making, folder, &project, ("line", id), "", stop, &|_| {})
    };
    let waits = |made: Result<Tree, Trouble>, word: &str| match made {
        Err(Trouble::Blocked(why)) => {
            assert!(why.iter().any(|one| one.contains(word)), "{why:?}");
        }
        other => panic!("it did not wait: {other:?}"),
    };
    let (gate, extra) = (Barrier::new(MOST_MAKING + 1), folder("extra".into())?);
    let (entered, held) = channel();
    std::thread::scope(|scope| -> Try {
        let mut running = Vec::new();
        for nth in 0..MOST_MAKING {
            let (own, entered) = (folder(format!("run{nth}"))?, entered.clone());
            let (gate, make) = (&gate, &make);
            running.push(scope.spawn(move || {
                // Git asks whether to stop while it holds its turn.
                let first = AtomicBool::new(true);
                let stop = || {
                    if first.swap(false, Ordering::SeqCst) {
                        let _ = entered.send(());
                        gate.wait();
                    }
                    false
                };
                make(&own, &format!("run{nth}"), &stop).map(|_| ())
            }));
        }
        for _ in 0..MOST_MAKING {
            held.recv_timeout(Duration::from_secs(60))
                .map_err(|error| error.to_string())?;
        }
        waits(make(&extra, "extra", &|| false), "being made");
        waits(
            make(&temp.path().join("run0"), "run0", &|| false),
            "Another step",
        );
        gate.wait();
        for one in running {
            let made = one.join().map_err(|_| "a maker failed".to_string())?;
            made.map_err(|error| format!("{error:?}"))?;
        }
        Ok(())
    })?;
    // The turns are free again, and a made worktree needs none.
    for (folder, id) in [(extra, "extra"), (temp.path().join("run0"), "run0")] {
        make(&folder, id, &|| false).map_err(|error| format!("{error:?}"))?;
    }
    Ok(())
}

#[test]
fn a_push_reported_as_failed_that_arrived_is_not_a_failure() -> Try {
    let at = tempfile::tempdir().map_err(words)?;
    let dir = project(at.path())?;
    let base = git(&dir, &["rev-parse", "HEAD"])?;
    git(&dir, &["checkout", "-q", "-b", "work"])?;
    write(&dir.join("new.txt"), "one\n")?;
    git(&dir, &["add", "-A"])?;
    git(&dir, &["commit", "-q", "-m", "one"])?;
    let tree = super::tree::Tree {
        dir: dir.clone(),
        onto: "main".into(),
        base,
        branch: "work".into(),
    };
    let url = "https://github.com/o/r.git";
    let late = || Err("git push: no end after 5 minutes".to_string());

    // Nothing arrived: the failure stands, in git's own words.
    assert_eq!(
        tree.landed(late(), &tree.head()?, url, &[], &|| false),
        late()
    );

    git(&dir, &["push", "-q", url, "HEAD:refs/heads/work"])?;
    assert_eq!(
        tree.landed(late(), &tree.head()?, url, &[], &|| false),
        Ok(())
    );

    // The server has an older commit than this work: still a failure.
    write(&dir.join("new.txt"), "two\n")?;
    git(&dir, &["commit", "-q", "-am", "two"])?;
    assert_eq!(
        tree.landed(late(), &tree.head()?, url, &[], &|| false),
        late()
    );
    Ok(())
}

/// Fetches over SSH: each of the first ones says its word of `words` and ends,
/// the ones after reach `origin`. The file it gives counts them.
fn over_ssh(at: &Path, project: &Path, words_said: &[&str]) -> Result<PathBuf, String> {
    let (count, script) = (at.join("fetches"), at.join("ssh.sh"));
    for (nth, word) in words_said.iter().enumerate() {
        write(&at.join(format!("said{nth}")), &format!("{word}\n"))?;
    }
    let text = format!(
        "n=$(cat '{count}' 2>/dev/null || echo 0)\necho $((n+1)) > '{count}'\n\
         [ -f '{said}'$n ] && {{ cat '{said}'$n >&2; exit 255; }}\nexec git upload-pack '{origin}'\n",
        count = count.display(),
        said = at.join("said").display(),
        origin = at.join("origin.git").display(),
    );
    write(&script, &text)?;
    let ssh = format!("sh '{}'", script.display());
    git(project, &["config", "core.sshCommand", &ssh])?;
    git(project, &["config", "ssh.variant", "simple"])?;
    let url = "ssh://git@github.com/o/r.git";
    git(project, &["remote", "set-url", "origin", url])?;
    Ok(count)
}

/// A commit at the origin that the project has not seen.
fn newer(at: &Path) -> Result<String, String> {
    let origin = at.join("origin.git");
    let who = ["-c", "user.name=Ada", "-c", "user.email=ada@example.test"];
    let make = ["commit-tree", "main^{tree}", "-p", "main", "-m", "second"];
    let commit = git(&origin, &[&who[..], &make[..]].concat())?;
    git(&origin, &["update-ref", "refs/heads/main", &commit])?;
    Ok(commit)
}

/// The base a new run's worktree begins at, and what the fetch had to tell.
fn made(at: &Path, project: &Path) -> (Result<String, String>, Vec<String>) {
    let told = Mutex::new(Vec::new());
    let lost = |why: &str| {
        let mut told = told.lock().unwrap_or_else(PoisonError::into_inner);
        told.push(why.to_string());
    };
    let folder = at.join("run");
    let made = std::fs::create_dir_all(&folder)
        .map_err(words)
        .and_then(|()| {
            let making = tree::Making::default();
            let name = ("line", "one");
            tree::Tree::of(&making, &folder, project, name, "", &|| false, &lost)
                .map(|tree| tree.base)
                .map_err(|trouble| format!("{trouble:?}"))
        });
    let told = told.into_inner().unwrap_or_else(PoisonError::into_inner);
    (made, told)
}

fn count(path: &Path) -> Result<String, String> {
    Ok(std::fs::read_to_string(path).map_err(words)?.trim().into())
}

#[test]
fn a_dropped_fetch_is_tried_once_more_and_begins_at_the_newest_commit() -> Try {
    for word in [
        "Connection closed by 192.0.2.1 port 22",
        "Connection reset by 192.0.2.1 port 22",
        "client_loop: send disconnect: Broken pipe",
        "fatal: unable to access 'https://x/': LibreSSL SSL_read: unexpected eof while reading",
        "fatal: unable to access 'https://x/': GnuTLS recv error (-110): \
         The TLS connection was non-properly terminated.",
    ] {
        let temp = tempfile::tempdir().map_err(words)?;
        let project = project(temp.path())?;
        let fetches = over_ssh(temp.path(), &project, &[word])?;
        let newest = newer(temp.path())?;
        let (base, told) = made(temp.path(), &project);
        assert_eq!(base?, newest, "{word}");
        assert_eq!(count(&fetches)?, "2", "{word}");
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("tried once more"), "{told:?}");
    }
    Ok(())
}

#[test]
fn a_fetch_dropped_twice_does_not_begin_at_an_old_commit() -> Try {
    let temp = tempfile::tempdir().map_err(words)?;
    let project = project(temp.path())?;
    let word = "Connection closed by 192.0.2.1 port 22";
    let fetches = over_ssh(temp.path(), &project, &[word, word])?;
    let (base, _) = made(temp.path(), &project);
    let why = base.err().ok_or("it began")?;
    assert!(why.contains("git fetch"), "{why}");
    assert_eq!(count(&fetches)?, "2");
    assert!(!temp.path().join("run/tree").exists());
    Ok(())
}

#[test]
fn a_fetch_that_was_refused_is_not_tried_again() -> Try {
    for word in [
        "ssh: connect to host github.com port 22: Connection refused",
        "git@github.com: Permission denied (publickey).",
        "Host key verification failed.",
        "ssh: connect to host connection-reset.test port 22: Operation timed out",
        "remote: broken pipe",
        "ssh: Could not resolve hostname jump: nodename nor servname provided\n\
         Connection closed by UNKNOWN port 65535",
        "ssh: connect to host jump port 22: Network is unreachable\n\
         Connection closed by UNKNOWN port 65535",
        "ssh: connect to host jump port 22: No route to host\n\
         Connection closed by UNKNOWN port 65535",
        "Connection closed by UNKNOWN port 65535",
        "fatal: unable to access 'https://broken pipe/': The requested URL returned error: 500",
    ] {
        let temp = tempfile::tempdir().map_err(words)?;
        let project = project(temp.path())?;
        let fetches = over_ssh(temp.path(), &project, &[word])?;
        let old = git(&project, &["rev-parse", "origin/main"])?;
        let (base, told) = made(temp.path(), &project);
        assert_eq!(base?, old, "offline, the last known state: {word}");
        assert_eq!(count(&fetches)?, "1", "{word}");
        assert!(told[0].contains("last known state"), "{told:?}");
    }
    Ok(())
}

#[test]
fn a_second_failure_that_is_no_drop_keeps_the_last_known_state() -> Try {
    let temp = tempfile::tempdir().map_err(words)?;
    let project = project(temp.path())?;
    let drop = "Connection closed by 192.0.2.1 port 22";
    let gone = "ssh: Could not resolve hostname github.com: unknown";
    let fetches = over_ssh(temp.path(), &project, &[drop, gone])?;
    let old = git(&project, &["rev-parse", "origin/main"])?;
    newer(temp.path())?;
    let (base, told) = made(temp.path(), &project);
    assert_eq!(base?, old);
    assert_eq!(count(&fetches)?, "2");
    assert!(told[1].contains("last known state"), "{told:?}");
    Ok(())
}

#[test]
fn what_is_told_of_a_failed_fetch_has_no_password() -> Try {
    let temp = tempfile::tempdir().map_err(words)?;
    let project = project(temp.path())?;
    let word = "fatal: unable to access https://ada:hunter2@example.test/o/r: error 500";
    over_ssh(temp.path(), &project, &[word])?;
    let (_, told) = made(temp.path(), &project);
    assert!(told[0].contains("https://example.test/o/r"), "{told:?}");
    assert!(!told[0].contains("hunter2"), "{told:?}");
    Ok(())
}

/// The other transport: an HTTP server that drops the first connection.
#[test]
fn a_dropped_fetch_over_http_is_tried_once_more() -> Try {
    use std::io::{Read, Write};

    let temp = tempfile::tempdir().map_err(words)?;
    let project = project(temp.path())?;
    let newest = newer(temp.path())?;
    let origin = temp.path().join("origin.git");
    git(&origin, &["update-server-info"])?;
    let server = std::net::TcpListener::bind("127.0.0.1:0").map_err(words)?;
    let url = format!("http://{}/o.git", server.local_addr().map_err(words)?);
    git(&project, &["remote", "set-url", "origin", &url])?;
    git(&project, &["config", "http.proxy", ""])?;
    let connections = Arc::new(AtomicUsize::new(0));
    let seen = connections.clone();
    // It ends with the test's process.
    std::thread::spawn(move || {
        for mut stream in server.incoming().flatten() {
            let mut part = [0; 8192];
            let size = stream.read(&mut part).unwrap_or(0);
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                continue;
            }
            let request = String::from_utf8_lossy(&part[..size]);
            let path = request.split([' ', '?']).nth(1).unwrap_or("");
            let file = path.strip_prefix("/o.git/").map(|path| origin.join(path));
            let (status, body) = match file.and_then(|file| std::fs::read(file).ok()) {
                Some(body) => ("200 OK", body),
                None => ("404 Not Found", Vec::new()),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    let (base, told) = made(temp.path(), &project);
    assert_eq!(base?, newest);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(connections.load(Ordering::SeqCst) > 1);
    Ok(())
}

#[test]
fn a_dropped_fetch_stands_in_the_runs_trace() -> Try {
    let shop = shop()?;
    let word = "Connection closed by 192.0.2.1 port 22";
    over_ssh(shop.at.path(), &shop.project, &[word])?;
    let (_, how, why) = shop.end("steps:\n  - {id: build, block: agent.coding}\n")?;
    assert_eq!(how, How::Done, "{why}");
    let store = TraceStore::open(shop.at.path().join("home")).map_err(words)?;
    let told = store.fleet_spans().into_iter().any(|span| {
        let action = span.attrs.get("action").and_then(Value::as_str);
        span.kind == "line.action" && action.is_some_and(|action| action.contains(word))
    });
    assert!(told);
    Ok(())
}

/// Issue #5263: a conflict is said on the first look, checks or none.
#[test]
fn a_conflict_ends_the_wait_for_checks() -> Try {
    for unchecked in [false, true] {
        let shop = shop()?;
        shop.connect_all()?;
        shop.services.conflicted.store(true, Ordering::Relaxed);
        shop.services.unchecked.store(unchecked, Ordering::Relaxed);
        let (_, how, why) = shop.end("steps:\n  - {id: build, block: agent.coding, output: draft-pr}\n  - {id: ci, block: gate.ci}\n")?;
        assert_eq!(how, How::Failed, "{why}");
        let newest = git(&shop.origin(), &["rev-parse", "main"])?;
        let told = format!("pull/1 conflicts with `main`. Merge {newest} (the newest main)");
        assert!(why.contains(&told), "{why}");
        assert_eq!(shop.services.asked("/check-runs"), 1, "no second look");
    }
    Ok(())
}

/// Without the grant to read pull requests, the step says nobody looked.
#[test]
fn a_look_that_was_not_allowed_is_said() -> Try {
    let shop = shop()?;
    shop.connect("github", &["github-code", "github-checks"])?;
    let (id, how, why) =
        shop.end("steps:\n  - {id: build, block: agent.coding}\n  - {id: ci, block: gate.ci}\n")?;
    assert_eq!(how, How::Done, "{why}");
    let said = shop
        .values(&id, "ci")?
        .remove("conflicts")
        .unwrap_or_default();
    assert!(
        said.starts_with("Merge conflicts were not looked for"),
        "{said}"
    );
    Ok(())
}

const CHECKED: &str =
    "steps:\n  - {id: build, block: agent.coding}\n  - {id: ci, block: gate.ci}\n";

/// A shop whose checks fail, and that may or may not start workflows again.
fn red_shop(rerun: bool, red: Red) -> Result<Shop, String> {
    let shop = shop()?;
    shop.connect("github", &["github-code", "github-pr", "github-checks"])?;
    if rerun {
        shop.connect("github-actions", &["github-actions"])?;
    }
    *shop.services.red.lock().map_err(|e| e.to_string())? = Red { on: true, ..red };
    Ok(shop)
}

fn asked_again(shop: &Shop) -> Result<Vec<u64>, String> {
    Ok(shop
        .services
        .red
        .lock()
        .map_err(|e| e.to_string())?
        .asked
        .clone())
}

/// Issue #5012: each failed workflow is asked for once, the old answer of
/// the list is waited out, and the gate goes on.
#[test]
fn failed_checks_are_run_again_once() -> Try {
    let shop = red_shop(
        true,
        Red {
            stale: 2,
            ..Red::default()
        },
    )?;
    let (_, how, why) = shop.end(CHECKED)?;
    assert_eq!(how, How::Done, "{why}");
    assert_eq!(asked_again(&shop)?, [7, 8]);
    Ok(())
}

#[test]
fn without_the_grant_nothing_is_run_again() -> Try {
    let shop = red_shop(false, Red::default())?;
    let (_, how, why) = shop.end(CHECKED)?;
    assert_ne!(how, How::Done);
    assert!(why.contains("These checks failed: tests, lint."), "{why}");
    assert_eq!(asked_again(&shop)?, Vec::<u64>::new());
    Ok(())
}

/// One refusal leaves the other workflow to be asked for.
#[test]
fn a_refused_rerun_is_said() -> Try {
    let red = Red {
        refuses: Some(7),
        ..Red::default()
    };
    let shop = red_shop(true, red)?;
    let (_, how, why) = shop.end(CHECKED)?;
    assert_ne!(how, How::Done);
    assert_eq!(asked_again(&shop)?, [7, 8]);
    assert!(why.contains("check `tests` was not rerun:"), "{why}");
    assert!(why.contains("too old to rerun"), "{why}");
    assert!(!why.contains("`lint` was not rerun"), "{why}");
    Ok(())
}

#[test]
fn a_foreign_failure_leaves_nothing_to_rerun() -> Try {
    let red = Red {
        status: true,
        ..Red::default()
    };
    let shop = red_shop(true, red)?;
    let (_, how, why) = shop.end(CHECKED)?;
    assert_ne!(how, How::Done);
    assert_eq!(asked_again(&shop)?, Vec::<u64>::new());
    assert!(why.contains("not a GitHub Actions job: guard."), "{why}");
    Ok(())
}

/// A check that was asked for and never comes back has not passed, however
/// green the rest is.
#[test]
fn a_rerun_check_that_disappears_stays_red() -> Try {
    let red = Red {
        gone: true,
        ..Red::default()
    };
    let shop = red_shop(true, red)?;
    let (_, how, why) = shop.end(CHECKED)?;
    assert_ne!(how, How::Done);
    assert!(why.contains("These checks failed: lint."), "{why}");
    Ok(())
}

/// Issue #5262: a running check that leaves the list has not passed.
#[test]
fn a_running_check_that_vanishes_is_no_green() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    shop.services.vanishes.store(true, Ordering::Relaxed);
    let (_, how, why) = shop.end(CHECKED)?;
    assert_eq!(how, How::Failed, "{why}");
    assert!(
        why.contains("left the list before they ended: slow."),
        "{why}"
    );
    Ok(())
}

/// Issue #5262: a read of the checks that keeps failing for a moment does
/// not end the gate.
#[test]
fn a_failed_read_of_the_checks_is_tried_again() -> Try {
    let shop = shop()?;
    shop.connect_all()?;
    let lost = "GET /repos/o/r/commits";
    shop.services
        .lost
        .lock()
        .map_err(|e| e.to_string())?
        .extend([lost; 4]);
    let (_, how, why) = shop.end(CHECKED)?;
    assert_eq!(how, How::Done, "{why}");
    Ok(())
}

/// What a merge of the newest base brought in is not the run's change.
#[test]
fn a_merged_base_is_not_the_runs_change() -> Try {
    let temp = tempfile::tempdir().map_err(words)?;
    let project = project(temp.path())?;
    let folder = temp.path().join("run");
    std::fs::create_dir_all(&folder).map_err(words)?;
    let making = tree::Making::default();
    let made = tree::Tree::of(
        &making,
        &folder,
        &project,
        ("line", "one"),
        "",
        &|| false,
        &|_| {},
    );
    let tree = made.map_err(|trouble| format!("{trouble:?}"))?;
    write(&tree.dir.join("mine.txt"), "mine\n")?;
    tree.keep("mine")?;
    write(&project.join("theirs.txt"), "theirs\n")?;
    git(&project, &["add", "-A"])?;
    git(&project, &["commit", "-q", "-m", "theirs"])?;
    let newest = git(&project, &["rev-parse", "HEAD"])?;
    git(
        &tree.dir,
        &["merge", "-q", "--no-ff", "-m", "merge", &newest],
    )?;
    assert_eq!(tree.files()?, ["mine.txt", "theirs.txt"]);
    tree.found_newest(&newest)?;
    assert_eq!(tree.files()?, ["mine.txt"]);
    assert!(!tree.diff()?.contains("theirs"));
    assert!(!tree.subjects()?.contains(&"theirs".to_string()));
    Ok(())
}

/// A second server with a copy of the project, one commit ahead on `main`.
fn second_remote(at: &Path, project: &Path, name: &str) -> Result<String, String> {
    let other = at.join(format!("{name} with space.git"));
    let path = other.display().to_string();
    let from = at.join("origin.git").display().to_string();
    git(at, &["clone", "-q", "--bare", &from, &path])?;
    let who = ["-c", "user.name=Ada", "-c", "user.email=ada@example.test"];
    let make = ["commit-tree", "main^{tree}", "-p", "main", "-m", "theirs"];
    let commit = git(&other, &[&who[..], &make[..]].concat())?;
    git(&other, &["update-ref", "refs/heads/main", &commit])?;
    git(project, &["remote", "add", name, &path])?;
    git(project, &["fetch", "-q", name])?;
    Ok(commit)
}

#[test]
fn the_named_remote_is_the_base_and_origin_is_not() -> Try {
    let at = tempfile::tempdir().map_err(words)?;
    let dir = project(at.path())?;
    let ours = git(&dir, &["rev-parse", "HEAD"])?;
    let theirs = second_remote(at.path(), &dir, "upstream")?;
    // Unnamed, `origin` it is, though another remote is ahead.
    assert_eq!(tree::remote(&dir)?.as_deref(), Some("origin"));
    assert_eq!(made(at.path(), &dir).0?, ours);

    git(&dir, &["config", "spiral.remote", "upstream"])?;
    assert_eq!(tree::remote(&dir)?.as_deref(), Some("upstream"));
    let next = at.path().join("next");
    std::fs::create_dir_all(&next).map_err(words)?;
    git(&dir, &["branch", "-q", "-D", "spiral/line-one"]).ok();
    let making = tree::Making::default();
    let name = ("line", "two");
    let made = tree::Tree::of(&making, &next, &dir, name, "", &|| false, &|_| {});
    assert_eq!(made.map_err(|why| format!("{why:?}"))?.base, theirs);
    Ok(())
}

#[test]
fn the_only_remote_is_used_and_two_are_never_chosen_between() -> Try {
    let at = tempfile::tempdir().map_err(words)?;
    let dir = project(at.path())?;
    git(&dir, &["remote", "remove", "origin"])?;
    assert_eq!(tree::remote(&dir)?, None);

    git(&dir, &["config", "remote...url", "."])?;
    assert_eq!(tree::remote(&dir)?, None);
    git(&dir, &["config", "spiral.remote", "."])?;
    assert!(tree::remote(&dir).is_err(), "`.` is never chosen");
    git(&dir, &["config", "--unset", "spiral.remote"])?;

    // One server under any name is the one meant.
    let theirs = second_remote(at.path(), &dir, "upstream")?;
    assert_eq!(tree::remote(&dir)?.as_deref(), Some("upstream"));
    let one = at.path().join("one");
    std::fs::create_dir_all(&one).map_err(words)?;
    assert_eq!(made(&one, &dir).0?, theirs);

    second_remote(at.path(), &dir, "fork")?;
    let why = tree::remote(&dir).err().ok_or("a remote was guessed")?;
    assert!(why.contains("spiral.remote"), "{why}");
    let (made, _) = made(at.path(), &dir);
    assert!(made.err().is_some_and(|why| why.contains("spiral.remote")));
    assert_eq!(git(&dir, &["worktree", "list"])?.lines().count(), 2);
    assert_eq!(tree::home(&dir, at.path()), Default::default());
    Ok(())
}

#[test]
fn a_run_records_the_remote_it_began_with() -> Try {
    let shop = shop()?;
    git(&shop.project, &["remote", "rename", "origin", "mirror"])?;
    git(&shop.project, &["config", "spiral.remote", "mirror"])?;
    let id = shop.begin("version: 1\nname: x\ntrigger: {type: prompt}\nsteps:\n  - {id: tell, block: notify.slack, channel: \"#a\", message: hi}\n")?;
    let about = shop.runner.runs().about(&id).map_err(words)?;
    assert_eq!(
        (about.remote.as_str(), about.repo.as_str()),
        ("mirror", "o/r")
    );
    let store = TraceStore::open(shop.at.path().join("home")).map_err(words)?;
    let told = store.fleet_spans();
    assert!(told
        .iter()
        .any(|span| span.attrs.get("remote") == Some(&json!("mirror"))));
    Ok(())
}
