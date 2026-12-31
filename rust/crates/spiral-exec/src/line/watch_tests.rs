use std::path::PathBuf;
use std::sync::Arc;

use spiral_core::connectors::Reach;
use spiral_core::span::ItemRef;
use spiral_store::line_runs::About;

use super::*;
use crate::connect::http::{Http, Response};
use crate::connect::vault::Memory;
use crate::connect::Wish;
use crate::line::tree::git;
use crate::line::{Hands, Outcome, Trouble, Work};

type Try = Result<(), String>;

/// One hour, at a full minute.
const AT: u64 = 1_800_000_000;

struct Idle;

impl Hands for Idle {
    fn work(&self, _: &Work) -> Result<Outcome, Trouble> {
        Ok(Outcome::default())
    }
    fn prove(&self, _: &Work, _: &str) -> Result<Option<(bool, String)>, Trouble> {
        Ok(None)
    }
}

/// A service with a list of issues; `status` is its trouble.
#[derive(Default)]
struct Service {
    issues: Mutex<Vec<Value>>,
    status: Mutex<u16>,
    asked: Mutex<Vec<(String, u16)>>,
    /// The answers to `/graphql`, in turn; the last one stays.
    pages: Mutex<Vec<Value>>,
}

fn held<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Http for Service {
    fn send(&self, request: &Request) -> Result<Response, String> {
        if request.url.ends_with("/user") {
            return Ok(Response {
                status: 200,
                body: json!({ "login": "ada" }).to_string(),
                ..Response::default()
            });
        }
        let body = request.body.as_deref().unwrap_or_default();
        if body.contains("viewer") {
            return Ok(Response {
                status: 200,
                body: json!({ "data": { "viewer": { "email": "ada" } } }).to_string(),
                ..Response::default()
            });
        }
        if request.url.ends_with("/graphql") {
            let mut pages = held(&self.pages);
            let page = match pages.len() {
                0 => Value::Null,
                1 => pages[0].clone(),
                _ => pages.remove(0),
            };
            held(&self.asked).push((request.url.clone(), 200));
            return Ok(Response {
                status: 200,
                body: page.to_string(),
                ..Response::default()
            });
        }
        let issues = held(&self.issues);
        let tag = format!("\"{}\"", issues.len());
        let old = ("If-None-Match".to_string(), tag.clone());
        let status = match *held(&self.status) {
            0 if request.headers.contains(&old) => 304,
            0 => 200,
            other => other,
        };
        held(&self.asked).push((request.url.clone(), status));
        Ok(Response {
            status,
            headers: vec![("etag".into(), tag)],
            body: Value::from(issues.iter().rev().cloned().collect::<Vec<_>>()).to_string(),
        })
    }
}

struct Desk {
    _at: tempfile::TempDir,
    project: String,
    service: Arc<Service>,
    watcher: Watcher,
}

fn desk(triggers: &str) -> Result<Desk, String> {
    desk_on("github", "github-issues", triggers)
}

fn desk_on(source: &str, connector_id: &str, triggers: &str) -> Result<Desk, String> {
    let words = |error: std::io::Error| error.to_string();
    let at = tempfile::tempdir().map_err(words)?;
    let dir = at.path().join("shop");
    std::fs::create_dir_all(&dir).map_err(words)?;
    git(&dir, &["init", "-q", "-b", "main"])?;
    let origin = "https://github.com/o/r.git";
    git(&dir, &["remote", "add", "origin", origin])?;
    let yaml = format!("version: 1\nname: x\ntrigger: [{triggers}]\nsteps:\n  - {{id: wait, block: flow.wait, event: deployed, timeout: 1h}}\n");
    std::fs::write(dir.join(FILE_NAME), yaml).map_err(words)?;
    let project = crate::connect::project_of(&dir)?;
    let home: PathBuf = at.path().join("home");
    let service = Arc::new(Service::default());
    let connector = Connector::new(home.clone(), Arc::new(Memory::default()), service.clone());
    let wish = Wish {
        id: connector_id.into(),
        scopes: intake(source).into_iter().map(|need| need.scope).collect(),
        reach: Reach::Shared,
        ..Wish::default()
    };
    connector.with_key(&wish, "sesame-key")?;
    watches::change(&home, |all| {
        all.entry(project.clone()).or_default().on = true;
    })
    .map_err(words)?;
    let runner = Runner::new(home, Arc::new(Idle));
    Ok(Desk {
        _at: at,
        project,
        service,
        watcher: Watcher::new(runner, connector),
    })
}

impl Desk {
    fn runs(&self) -> Vec<About> {
        let mut all = self.watcher.runner.runs().all();
        all.sort_by(|a, b| a.delivery.cmp(&b.delivery));
        all
    }

    fn health(&self) -> Result<Health, String> {
        let all = watches::read(self.watcher.home()).map_err(|error| error.to_string())?;
        let one = all
            .get(&self.project)
            .and_then(|one| one.triggers.values().next());
        one.cloned().ok_or_else(|| "no health".into())
    }

    fn issue(&self, number: u64, of: &str) {
        let one = json!({ "number": number, "title": format!("t{number}"), "body": "b", "author_association": of });
        held(&self.service.issues).push(one);
    }

    /// Send a message to the watcher's own door and read the status.
    fn send(&self, head: &str, body: &str) -> Result<String, String> {
        let words = |error: std::io::Error| error.to_string();
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(words)?;
        let mut stream =
            TcpStream::connect(listener.local_addr().map_err(words)?).map_err(words)?;
        let path = hook(&self.project);
        write!(
            stream,
            "POST /hooks/{path} HTTP/1.1\r\nContent-Length: {}\r\n{head}\r\n{body}",
            body.len()
        )
        .map_err(words)?;
        let (theirs, _) = listener.accept().map_err(words)?;
        self.watcher.hear(theirs, &|| false, &|_| {});
        let mut answer = String::new();
        stream.read_to_string(&mut answer).map_err(words)?;
        Ok(answer.split(' ').nth(1).unwrap_or_default().to_string())
    }
}

#[test]
fn a_new_issue_starts_one_run_and_an_old_one_none() -> Try {
    let desk = desk("{type: issue, source: github}")?;
    desk.issue(1, "OWNER");
    let look = |at| desk.watcher.look(at, 0);
    look(AT);
    assert!(desk.runs().is_empty(), "it was there before");
    desk.issue(2, "OWNER");
    desk.issue(3, "NONE");
    look(AT + 1);
    assert!(desk.runs().is_empty(), "not its time yet");
    look(AT + 100);
    look(AT + 1000);
    look(AT + 2000);
    let runs = desk.runs();
    let seen: Vec<_> = runs
        .iter()
        .map(|run| (run.item.as_deref(), run.prompt.as_str()))
        .collect();
    assert_eq!(
        seen,
        [(Some("o/r#2"), "t2\n\nb")],
        "a stranger starts nothing"
    );
    let asked: Vec<u16> = held(&desk.service.asked).iter().map(|one| one.1).collect();
    assert_eq!(asked, [200, 200, 304, 304]);
    let trace = spiral_store::trace::TraceStore::open(desk.watcher.home());
    let trace = trace.map_err(|error| error.to_string())?;
    let item = ItemRef::parse("o/r#2").map_err(|error| error.to_string())?;
    let spans = trace.read_item(&item).spans;
    assert!(spans.iter().any(|span| {
        span.attrs.get("connector") == Some(&json!("github-issues"))
            && span.attrs.contains_key("scope")
    }));
    Ok(())
}

#[test]
fn trouble_is_said_and_asked_less_often() -> Try {
    let desk = desk("{type: issue, source: github}")?;
    desk.watcher.look(AT, 0);
    *held(&desk.service.status) = 403;
    let said = desk.watcher.look(AT + 100, 0);
    assert_eq!(said.len(), 1);
    let sick = desk.health()?;
    assert_eq!(sick.why.as_deref(), Some("github answered 403."));
    assert!(desk.watcher.look(AT + 1000, 0).is_empty(), "said once");
    assert!(desk.health()?.wait > sick.wait);
    *held(&desk.service.status) = 0;
    desk.watcher.look(AT + 5000, 0);
    assert_eq!(desk.health()?.why, None);
    Ok(())
}

#[test]
fn a_schedule_starts_a_run_for_each_of_its_times() -> Try {
    let desk = desk("{type: schedule, cron: \"0 * * * *\"}")?;
    // AT is a full hour; the zone is half an hour off.
    let half = 1800;
    desk.watcher.look(AT, half);
    desk.watcher.look(AT + 1790, half);
    assert!(desk.runs().is_empty());
    desk.watcher.look(AT + 1805, half);
    desk.watcher.look(AT + 1870, half);
    assert_eq!(desk.runs().len(), 1);
    // The hour the clocks leave out in spring still brings its time.
    let hour = AT / 3600 % 24;
    let once = format!("{{type: schedule, cron: \"30 {hour} * * *\"}}");
    let spring = self::desk(&once)?;
    spring.watcher.look(AT - 60, 0);
    spring.watcher.look(AT, 3600);
    assert_eq!(spring.runs().len(), 1);
    // And the hour they show twice in autumn is two hours.
    let autumn =
        self::desk("{type: schedule, cron: \"0 * * * *\"}, {type: schedule, cron: \"0 1 * * *\"}")?;
    let midnight = AT / 86_400 * 86_400;
    for minutes in 0..5 * 60 {
        let at = midnight + 60 + minutes * 60;
        let offset = if at < midnight + 7200 { 0 } else { -3600 };
        autumn.watcher.look(at, offset);
    }
    let daily = autumn.runs().into_iter();
    let daily = daily.filter(|run| run.delivery.starts_with("schedule 0 1"));
    assert_eq!((autumn.runs().len(), daily.count()), (6, 1));
    // Asleep for five hours: the newest is made up for, not all five.
    desk.watcher.look(AT + 20_000, half);
    assert_eq!(desk.runs().len(), 2);
    Ok(())
}

#[test]
fn a_webhook_counts_only_with_the_projects_own_signature() -> Try {
    let desk = desk("{type: webhook, event: ping}, {type: issue, source: github}")?;
    desk.watcher.look(AT, 0);
    let secret = secret(desk.watcher.connector.vault(), &desk.project)?;
    let body = "{\"prompt\":\"Do it\"}";
    let signed = spiral_core::intake::sign(&secret, body.as_bytes());
    let head = |event: &str, id: &str, signature: &str| {
        format!("X-Hub-Signature-256: {signature}\r\nX-GitHub-Event: {event}\r\nX-GitHub-Delivery: {id}\r\n")
    };
    assert_eq!(desk.send(&head("ping", "d1", "sha256=00"), body)?, "401");
    assert_eq!(desk.send("X-Spiral-Event: ping\r\n", body)?, "401");
    assert_eq!(
        desk.send("X-Gitlab-Token: guess\r\nX-Gitlab-Event: ping\r\n", body)?,
        "401"
    );
    assert!(desk.runs().is_empty());
    for _ in 0..2 {
        assert_eq!(desk.send(&head("ping", "d1", &signed), body)?, "202");
    }
    let runs = desk.runs();
    assert_eq!(runs.len(), 1, "one delivery is one run");
    assert_eq!(runs[0].prompt, "Do it");
    // The id is not signed: a new one on the same message changes nothing.
    assert_eq!(desk.send(&head("ping", "d8", &signed), body)?, "202");
    assert_eq!(desk.runs().len(), 1);
    // An issue's webhook only brings the look forward.
    desk.issue(7, "OWNER");
    assert_eq!(desk.send(&head("issues", "d2", &signed), body)?, "202");
    desk.watcher.look(AT + 1, 0);
    assert_eq!(desk.runs().len(), 2);
    // And a run that waits for the event hears it.
    let id = &runs[0].id;
    // But not from the code home, where a stranger may have caused it.
    desk.send(&head("deployed", "d3", &signed), body)?;
    desk.send(
        &format!("X-Hub-Signature-256: {signed}\r\nX-Spiral-Event: deployed\r\n"),
        body,
    )?;
    let events = desk
        .watcher
        .runner
        .runs()
        .events(id)
        .map_err(|error| error.to_string())?;
    let heard = |one: &Event| matches!(&one.what, What::Heard { event } if event == "deployed");
    assert_eq!(events.iter().filter(|one| heard(one)).count(), 1);
    // Turned off, nobody listens.
    watches::change(desk.watcher.home(), |all| all.clear()).map_err(|error| error.to_string())?;
    assert_eq!(desk.send(&head("ping", "d9", &signed), body)?, "401");
    Ok(())
}

#[test]
fn an_event_anyone_can_cause_starts_nothing() -> Try {
    let line = "version: 1\nname: x\ntrigger: {type: webhook, event: issues}\nsteps:\n  - {id: a, block: agent.coding}\n";
    let refused = read(line).err().unwrap_or_default();
    assert!(refused.contains("type: issue"), "{refused}");
    let waits = "version: 1\nname: x\ntrigger: {type: prompt}\nsteps:\n  - {id: a, block: flow.wait, event: issue_comment, timeout: 1h}\n";
    let refused = read(waits).err().unwrap_or_default();
    assert!(refused.contains("Anyone can cause"), "{refused}");
    // One this Spiral does not know may be anyone's, too.
    let desk = desk("{type: webhook, event: sponsorship}")?;
    let secret = secret(desk.watcher.connector.vault(), &desk.project)?;
    let signed = spiral_core::intake::sign(&secret, b"{}");
    let head = |name: &str| format!("X-Hub-Signature-256: {signed}\r\n{name}: sponsorship\r\n");
    assert_eq!(desk.send(&head("X-GitHub-Event"), "{}")?, "500");
    assert!(desk.runs().is_empty());
    assert_eq!(desk.send(&head("X-Spiral-Event"), "{}")?, "202");
    assert_eq!(desk.runs().len(), 1);
    Ok(())
}

/// Runs that wait for a person leave the others their place, and say so.
#[test]
fn runs_that_wait_keep_nobody_out() -> Try {
    let desk = desk("{type: webhook, event: ping}")?;
    let yaml = "version: 1\nname: x\ntrigger: {type: prompt}\nsteps:\n  - {id: ok, block: flow.approval, who: Ada, ask: Ship it?}\n";
    for nth in 0..MOST + 2 {
        let start = Start {
            prompt: "Do it".into(),
            trigger: "prompt".into(),
            delivery: format!("d{nth}"),
            ..Start::default()
        };
        desk.watcher
            .runner
            .begin(Path::new(&desk.project), yaml, start)?;
    }
    let begun = Instant::now();
    let said = Mutex::new(Vec::new());
    let asks = || {
        held(&said)
            .iter()
            .filter(|one: &&String| one.contains("Ada: Ship it?"))
            .count()
    };
    let stop = || asks() >= MOST + 2 || begun.elapsed() > Duration::from_secs(30);
    desk.watcher
        .run(&stop, &|one| held(&said).push(one.to_string()))?;
    assert_eq!(asks(), MOST + 2);
    Ok(())
}

/// A sender that gives a byte at a time does not hold up the end.
#[test]
fn a_slow_sender_is_let_go() -> Try {
    let desk = desk("{type: webhook, event: ping}")?;
    let words = |error: std::io::Error| error.to_string();
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(words)?;
    let _slow = TcpStream::connect(listener.local_addr().map_err(words)?).map_err(words)?;
    let (theirs, _) = listener.accept().map_err(words)?;
    let begun = Instant::now();
    let stop = || begun.elapsed() > Duration::from_millis(300);
    desk.watcher.hear(theirs, &stop, &|_| {});
    assert!(begun.elapsed() < Duration::from_secs(5));
    Ok(())
}

#[test]
fn a_second_watcher_is_told_which_process_watches() -> Result<(), String> {
    let desk = desk("{type: prompt}")?;
    let home = desk.watcher.home();
    let words = |error: std::io::Error| error.to_string();
    std::fs::create_dir_all(home).map_err(words)?;
    let held = std::fs::File::create(home.join("watcher.lock")).map_err(words)?;
    held.try_lock().map_err(|error| error.to_string())?;
    spiral_store::lock_holder::record(&held);
    let pid = std::process::id();
    // Asked twice: a refused start must not wipe the holder's name.
    for _ in 0..2 {
        assert_eq!(
            desk.watcher.run(&|| true, &|_| {}),
            Err(format!("Another Spiral (process {pid}) watches already."))
        );
    }
    Ok(())
}

fn linear(ids: &[&str], more: bool, cursor: Option<&str>) -> Value {
    let nodes: Vec<Value> = ids
        .iter()
        .map(|id| json!({ "identifier": id, "title": id, "description": "" }))
        .collect();
    let page = json!({ "hasNextPage": more, "endCursor": cursor });
    json!({ "data": { "issues": { "nodes": nodes, "pageInfo": page } } })
}

/// A desk on Linear that has looked once, at an empty list.
fn linear_desk() -> Result<Desk, String> {
    let desk = desk_on(
        "linear",
        "linear",
        "{type: issue, source: linear, label: go}",
    )?;
    *held(&desk.service.pages) = vec![linear(&[], false, None)];
    desk.watcher.look(AT, 0);
    assert_eq!(desk.health()?.why, None);
    Ok(desk)
}

#[test]
fn a_walk_that_cannot_finish_is_an_error_and_starts_nothing() -> Try {
    let repeated = vec![
        linear(&["A-1"], true, Some("c1")),
        linear(&["A-2"], true, Some("c1")),
    ];
    let dropped = vec![linear(&["A-1"], true, None)];
    for (pages, why) in [
        (repeated, "linear repeated the cursor `c1` after 2 pages."),
        (
            dropped,
            "linear gave no cursor for the rest of its issues, after 1 pages.",
        ),
    ] {
        let desk = linear_desk()?;
        *held(&desk.service.pages) = pages;
        desk.watcher.look(AT + 1000, 0);
        let health = desk.health()?;
        assert_eq!(health.why.as_deref(), Some(why));
        assert_eq!(health.known, Some(Default::default()), "nothing is learnt");
        assert!(desk.runs().is_empty());
    }
    Ok(())
}

#[test]
fn cursors_need_no_order_and_an_issue_on_two_pages_starts_once() -> Try {
    let desk = linear_desk()?;
    *held(&desk.service.pages) = vec![
        linear(&["A-1"], true, Some("z")),
        linear(&["A-1", "A-2"], true, Some("a")),
        linear(&["A-3"], false, None),
    ];
    desk.watcher.look(AT + 1000, 0);
    assert_eq!(desk.health()?.why, None);
    assert_eq!(desk.runs().len(), 3);
    Ok(())
}
