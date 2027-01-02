//! Starts the lines that start by themselves (issue #3998). It watches the
//! projects a person turned on: their services by asking, their schedules by
//! the clock, and webhooks on this computer's own port.
//!
//! An issue starts one run of a line, however it was heard of: a webhook only
//! makes the next look come at once, so both ways and the look after a sleep
//! agree on what is new. What was there before the first look starts nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use spiral_core::connectors::grants::{intake, lacking};
use spiral_core::factory_line::engine::{Act, Event, Run, State, What};
use spiral_core::factory_line::triggers::{
    by_members, issues, pace, told, unfit, Cron, Issue, Look, Trigger,
};
use spiral_core::factory_line::FILE_NAME;
use spiral_core::intake::verify_signature;
use spiral_core::redact::redact;
use spiral_core::span::span_id;
use spiral_store::connections;
use spiral_store::lock_holder;
use spiral_store::watches::{self, Health, Watched};

use super::{read, tree, Runner, Start};
use crate::connect::http::Request;
use crate::connect::vault::{Key, Vault};
use crate::connect::{now, part, random, Connector};

/// Where webhooks come in, on this computer only.
pub const PORT: u16 = 47_148;
const TICK: Duration = Duration::from_secs(2);
/// How many pages of issues one look reads.
const PAGES: usize = 10;
/// How many a first look reads. It must know them all: one it missed would
/// look new later.
const FIRST: usize = 100;
/// How many runs work at once, and how many may be on, most of them waiting.
const MOST: usize = 4;
const OPEN: usize = 100;
/// How many webhooks are heard at once, and how long one may take to arrive.
const CALLERS: usize = 16;
const ARRIVES: Duration = Duration::from_secs(10);
/// The longest message a webhook may bring.
const LONGEST: u64 = 1024 * 1024;

pub struct Watcher {
    runner: Runner,
    connector: Connector,
    /// Triggers to look at now, whatever their time.
    soon: Mutex<BTreeSet<String>>,
}

/// The name of a project's own webhook address.
pub fn hook(project: &str) -> String {
    span_id("hook", project)
}

fn secret_name(project: &str) -> String {
    format!("webhook-{}", hook(project))
}

/// The secret that signs a project's webhooks, made the first time.
pub fn secret(vault: &dyn Vault, project: &str) -> Result<String, String> {
    let name = secret_name(project);
    if let Some(key) = vault.get(&name)? {
        return Ok(key.key);
    }
    let key = Key {
        key: random(32)?,
        refresh: None,
    };
    vault.set(&name, &key)?;
    Ok(key.key)
}

/// The issues of a look, and the service's tag for them.
type Found = (Vec<Issue>, Option<String>);

/// What a webhook brought.
struct Message {
    event: String,
    delivery: String,
    body: String,
    /// GitHub or GitLab sent it, so its event may be anyone's doing.
    code: bool,
}

/// A connection with an end: a sender may give a byte at a time.
struct Timed<'a> {
    stream: &'a mut TcpStream,
    end: Instant,
    stop: &'a (dyn Fn() -> bool + Sync),
}

impl Read for Timed<'_> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if Instant::now() >= self.end || (self.stop)() {
                return Err(ErrorKind::TimedOut.into());
            }
            match self.stream.read(into) {
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                other => return other,
            }
        }
    }
}

impl Watcher {
    pub fn new(runner: Runner, connector: Connector) -> Watcher {
        Watcher {
            runner,
            connector,
            soon: Mutex::default(),
        }
    }

    fn home(&self) -> &Path {
        self.connector.home()
    }

    /// Watch until `stop`. `say` hears what a person may want to know.
    pub fn run(
        &self,
        stop: &(dyn Fn() -> bool + Sync),
        say: &(dyn Fn(&str) + Sync),
    ) -> Result<(), String> {
        let words = |error: std::io::Error| error.to_string();
        std::fs::create_dir_all(self.home()).map_err(words)?;
        // Not truncated on open: the file names the program that holds it.
        let path = self.home().join("watcher.lock");
        let lock = std::fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(words)?;
        if lock.try_lock().is_err() {
            let holder = lock_holder::words(&path);
            return Err(format!("Another Spiral{holder} watches already."));
        }
        lock_holder::record(&lock);
        let listener = TcpListener::bind(("127.0.0.1", PORT));
        let listener = listener.and_then(|one| one.set_nonblocking(true).map(|()| one));
        if let Err(error) = &listener {
            say(&format!("No webhooks: port {PORT} is not free ({error})."));
        }
        let callers = &AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let mut over = BTreeSet::new();
            let mut on: BTreeMap<String, std::thread::ScopedJoinHandle<()>> = BTreeMap::new();
            let mut told: BTreeSet<String> = BTreeSet::new();
            while !stop() {
                for line in self.look(now(), offset()) {
                    say(&line);
                }
                on.retain(|_, run| !run.is_finished());
                // A run that waits for a person must not keep others out.
                let mut works = 0;
                let mut news = BTreeSet::new();
                for id in on.keys() {
                    let (idle, asks) = self.stands(id);
                    works += usize::from(!idle);
                    news.extend(asks);
                }
                for id in self.waiting(&mut over) {
                    if on.contains_key(&id) {
                        continue;
                    }
                    if on.len() >= OPEN {
                        news.insert(format!(
                            "{OPEN} runs wait. No other one begins until one of them ends."
                        ));
                        break;
                    }
                    if works >= MOST {
                        break;
                    }
                    works += 1;
                    let own = id.clone();
                    let drive = move || {
                        let words = match self.runner.drive(&own, stop) {
                            Ok(Some((how, why))) => format!("Run {own} is {how:?}: {why}"),
                            Ok(None) => return,
                            // Someone else drives it, from a terminal.
                            Err(_) => return std::thread::sleep(TICK),
                        };
                        say(&redact(&words));
                    };
                    on.insert(id, scope.spawn(drive));
                }
                for one in news.difference(&told) {
                    say(one);
                }
                told = news;
                let end = Instant::now() + TICK;
                while Instant::now() < end && !stop() {
                    if callers.load(Ordering::Relaxed) >= CALLERS {
                        std::thread::sleep(Duration::from_millis(100));
                    } else if let Ok((stream, _)) = listener.as_ref().map_or_else(
                        |_| Err(std::io::ErrorKind::WouldBlock.into()),
                        TcpListener::accept,
                    ) {
                        // One slow sender must not hold up the rest.
                        callers.fetch_add(1, Ordering::Relaxed);
                        scope.spawn(move || {
                            self.hear(stream, stop, say);
                            callers.fetch_sub(1, Ordering::Relaxed);
                        });
                    } else {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });
        Ok(())
    }

    /// Whether a run only waits, for a person or for a time, and what a person
    /// should know of it.
    fn stands(&self, id: &str) -> (bool, Vec<String>) {
        let runs = self.runner.runs();
        let line = runs.yaml(id).ok().and_then(|yaml| read(&yaml).ok());
        let (Some(line), Ok(events)) = (line, runs.events(id)) else {
            return (false, Vec::new());
        };
        let blocked = runs.blocked(id);
        let mut say: Vec<String> = blocked
            .iter()
            .map(|(step, why)| redact(&format!("Run {id}: {step} is blocked: {}", why.join(". "))))
            .collect();
        let run = Run::of(&line, &events);
        let mut idle = !events.is_empty();
        for turn in run.turns.iter().filter(|turn| turn.state == State::Running) {
            let step = &line.steps[turn.step];
            if step.block == "flow.approval" {
                let who = step.text("who").unwrap_or("owner");
                let what = step.text("ask").unwrap_or("Go on?");
                say.push(redact(&format!(
                    "Run {id} asks {who}: {what}  (spiral factory line answer {id} {} yes|no)",
                    step.id
                )));
            } else if step.text("line").is_some() {
                // Another line's runs do its work.
                let mut parts = runs.all();
                parts.retain(|one| one.parent.as_deref() == Some(id));
                let mut waits = !parts.is_empty();
                for part in parts {
                    let over = runs.events(&part.id).is_ok_and(|all| ended(&all));
                    if !over {
                        let (part, asks) = self.stands(&part.id);
                        waits &= part;
                        say.extend(asks);
                    }
                }
                idle &= waits;
            } else if step.block != "flow.wait" && !blocked.contains_key(&step.id) {
                idle = false;
            }
        }
        // With no step on, it is between two of them, or waits for a proof.
        let on = run.turns.iter().any(|turn| turn.state == State::Running);
        let asks = run
            .next(now())
            .iter()
            .any(|act| matches!(act, Act::Prove(_)));
        let stuck = run.wants_word(now());
        let none = stuck.is_empty();
        say.extend(stuck.into_iter().map(|one| {
            format!("Run {id}: `{one}` does not hold. The run ends in a day, unless a person waives it: spiral factory line waive {id} {one} --why <words>")
        }));
        (idle && (on || asks || !none), say)
    }

    /// The runs of watched projects that are not over, oldest first.
    /// `over` keeps those that are, so nobody reads them again.
    fn waiting(&self, over: &mut BTreeSet<String>) -> Vec<String> {
        let watched = watches::read(self.home()).unwrap_or_default();
        let on = |project: &str| watched.get(project).is_some_and(|one| one.on);
        let mut all = self.runner.runs().all();
        all.reverse();
        all.retain(|run| run.parent.is_none() && on(&run.project));
        let mut open: Vec<String> = all.into_iter().map(|run| run.id).collect();
        open.retain(|id| {
            if over.contains(id) {
                return false;
            }
            let events = self.runner.runs().events(id).unwrap_or_default();
            let ended = ended(&events);
            if ended {
                over.insert(id.clone());
            }
            !ended
        });
        open
    }

    /// Look at every trigger whose time has come, and begin the runs.
    pub fn look(&self, at: u64, offset: i64) -> Vec<String> {
        let watched = match watches::read(self.home()) {
            Ok(watched) => watched,
            Err(error) => return vec![format!("watches.json: {error}")],
        };
        let mut said = Vec::new();
        for (project, one) in watched.into_iter().filter(|(_, one)| one.on) {
            let before = one.clone();
            let (next, words) = self.project(&project, one, at, offset);
            said.extend(words);
            if next == before {
                continue;
            }
            let kept = watches::change(self.home(), |all| {
                // Turned off or hooked in the meantime: that stays.
                if let Some(now) = all.get_mut(&project) {
                    now.triggers = next.triggers;
                    now.why = next.why;
                }
            });
            if let Err(error) = kept {
                said.push(format!("watches.json: {error}"));
            }
        }
        said
    }

    fn project(
        &self,
        project: &str,
        mut watched: Watched,
        at: u64,
        offset: i64,
    ) -> (Watched, Vec<String>) {
        let file = Path::new(project).join(FILE_NAME);
        let yaml = std::fs::read_to_string(&file).map_err(|error| format!("{FILE_NAME}: {error}"));
        let line = yaml.and_then(|yaml| Ok((read(&yaml)?, yaml)));
        let (line, yaml) = match line {
            Ok(line) => line,
            Err(why) => {
                let new = watched.why.as_ref() != Some(&why);
                let said = new.then(|| format!("{project}: {why}")).into_iter();
                watched.why = Some(why);
                return (watched, said.collect());
            }
        };
        watched.why = None;
        let mut said = Vec::new();
        let mut before = std::mem::take(&mut watched.triggers);
        for trigger in Trigger::all(&line) {
            let key = trigger.key();
            let mut health = before.remove(&key).unwrap_or_default();
            let mut soon = self.soon.lock().unwrap_or_else(PoisonError::into_inner);
            let called = soon.remove(&format!("{project}\n{key}"));
            drop(soon);
            if called || at >= health.next {
                let was = health.why.clone();
                // A webhook that has been silent for a day may be gone.
                let hooked = watched.hooked.is_some_and(|last| at < last + 86_400);
                let looked = health.looked;
                let starts = self.trigger(project, &trigger, &mut health, hooked, at, offset);
                for start in starts {
                    let item = start.item.clone();
                    let what = item.clone().unwrap_or_else(|| key.clone());
                    match self.runner.begin(Path::new(project), &yaml, start) {
                        Ok((id, true)) => {
                            health.started = Some(at);
                            if let Trigger::Issue { source, .. } = &trigger {
                                for need in intake(source) {
                                    self.runner.found(&id, need.connector, &need.scope);
                                }
                            }
                            said.push(format!("{project}: {what} starts run {id}."));
                        }
                        Ok((_, false)) => {}
                        Err(why) => {
                            // The next look comes upon it again.
                            match (&mut health.known, &item) {
                                (Some(known), Some(item)) => drop(known.remove(item)),
                                _ => health.looked = looked,
                            }
                            health.tag = None;
                            health.why = Some(why);
                        }
                    }
                }
                if health.why != was {
                    said.extend(health.why.iter().map(|why| format!("{project}: {why}")));
                }
            }
            watched.triggers.insert(key, health);
        }
        (watched, said)
    }

    fn trigger(
        &self,
        project: &str,
        trigger: &Trigger,
        health: &mut Health,
        hooked: bool,
        at: u64,
        offset: i64,
    ) -> Vec<Start> {
        let before = std::mem::replace(&mut health.looked, at);
        match trigger {
            Trigger::Webhook { event } => {
                health.mode = format!("Webhook `{event}` on this computer");
                health.next = u64::MAX;
                Vec::new()
            }
            Trigger::Schedule { cron } => {
                health.mode = "Schedule, by this computer's clock".into();
                health.next = (at / 60 + 1) * 60;
                // Each by the clock of its own time: when the clocks go
                // forward, the hour they leave out lies between the two.
                let then = health.offset.replace(offset).unwrap_or(offset);
                let local = |at: u64, offset: i64| at.saturating_add_signed(offset);
                let found = Cron::parse(cron);
                health.why = found.as_ref().err().cloned();
                // The first look only learns the time.
                let from = if before == 0 { at } else { before };
                let time = found.ok().and_then(|cron| {
                    let (then, back) = match cron.hourly() {
                        true => (offset, offset),
                        false => (then, 0),
                    };
                    let time = cron.last(local(from, then), local(at, offset))?;
                    Some(local(time, -back))
                });
                let start = time.map(|time| Start {
                    prompt: format!("The schedule `{cron}` came."),
                    item: None,
                    trigger: "schedule".into(),
                    delivery: format!("schedule {cron} {}", time / 60),
                });
                start.into_iter().collect()
            }
            Trigger::Issue {
                source,
                label,
                every,
            } => {
                let found = match unfit(source, label.as_deref()) {
                    Some(why) => Err(why),
                    None => self.issues(project, source, label.as_deref(), health),
                };
                let (look, starts) = match found {
                    Err(why) => {
                        health.why = Some(redact(&why));
                        (Look::Refused, Vec::new())
                    }
                    Ok(None) => {
                        health.why = None;
                        (Look::Same, Vec::new())
                    }
                    Ok(Some((all, tag))) => {
                        health.why = None;
                        health.tag = tag;
                        let first = health.known.is_none();
                        let known = health.known.get_or_insert_default();
                        let mut new = Vec::new();
                        for one in all {
                            // One nobody vouched for may be trusted later.
                            if one.trusted && known.insert(one.item.clone()) && !first {
                                new.push(one);
                            }
                        }
                        let look = if new.is_empty() {
                            Look::Same
                        } else {
                            Look::Changed
                        };
                        (look, new)
                    }
                };
                health.wait = pace(health.wait, *every, hooked, look);
                health.next = at + health.wait;
                health.mode = match hooked {
                    true => format!("Webhook, and a look every {}", long(health.wait)),
                    false => format!("Looks every {}", long(health.wait)),
                };
                let start = |one: Issue| Start {
                    prompt: one.prompt,
                    delivery: format!("issue {}", one.item),
                    item: Some(one.item),
                    trigger: "issue".into(),
                };
                // Oldest first.
                starts.into_iter().rev().map(start).collect()
            }
        }
    }

    /// The open issues that may start this project's line. A look that comes
    /// upon a page of known ones goes no further back. `None` when the service
    /// says nothing changed since the last tag; the new tag comes with them.
    fn issues(
        &self,
        project: &str,
        source: &str,
        label: Option<&str>,
        before: &Health,
    ) -> Result<Option<Found>, String> {
        let known = before.known.as_ref();
        let all = connections::read(self.home()).map_err(|error| error.to_string())?;
        let needs = intake(source);
        let Some(connector) = needs.first().map(|need| need.connector) else {
            return Err(format!("Spiral cannot watch `{source}` yet."));
        };
        let lack = needs
            .into_iter()
            .find_map(|need| lacking(need, project, &all));
        if let Some(lack) = lack {
            return Err(lack.to_string());
        }
        let repo = match source {
            "github" | "gitlab" => {
                let (code, repo) = tree::home(Path::new(project), self.home());
                if code != source {
                    return Err(format!("The project's code is not at `{source}`."));
                }
                repo
            }
            _ => String::new(),
        };
        let mut found = Vec::new();
        let mut next: Option<String> = None;
        let mut tag = None;
        let mut followed = BTreeSet::new();
        let most = if known.is_some() { PAGES } else { FIRST };
        for page in 1..=most {
            let mut request = question(source, &repo, label, page, next.as_deref());
            let old = before.tag.as_ref().filter(|_| page == 1 && known.is_some());
            if let Some(old) = old {
                request.headers.push(("If-None-Match".into(), old.clone()));
            }
            let answer = self.connector.ask(connector, request)?;
            if answer.status == 304 {
                return Ok(None);
            }
            if !answer.ok() {
                return Err(format!("{source} answered {}.", answer.status));
            }
            if page == 1 {
                tag = answer.header("etag").map(str::to_string);
            }
            let answer = answer.json();
            if let Some(why) = answer["errors"][0]["message"].as_str() {
                return Err(format!("{source}: {why}"));
            }
            let (some, more) = issues(source, &repo, label.is_some(), &answer);
            // Half a list is not the list: an end has to be said.
            if more.is_none() && unfinished(source, &answer) {
                return Err(format!(
                    "{source} gave no cursor for the rest of its issues, after {page} pages."
                ));
            }
            let old = known.is_some_and(|known| some.iter().all(|one| known.contains(&one.item)));
            found.extend(some);
            let full = answer.as_array().is_some_and(|all| all.len() == 100);
            next = more;
            if old || !(full || next.is_some()) {
                break;
            }
            if let Some(cursor) = next.as_ref().filter(|one| !followed.insert((*one).clone())) {
                return Err(format!(
                    "{source} repeated the cursor `{cursor}` after {page} pages."
                ));
            }
            if page == FIRST {
                return Err(format!(
                    "{source} has more than {} open issues here. Give the trigger a `label`.",
                    FIRST * 100
                ));
            }
        }
        Ok(Some((found, tag)))
    }

    // Webhooks.

    fn hear(
        &self,
        mut stream: TcpStream,
        stop: &(dyn Fn() -> bool + Sync),
        say: &(dyn Fn(&str) + Sync),
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let timed = Timed {
            stream: &mut stream,
            end: Instant::now() + ARRIVES,
            stop,
        };
        let (status, words) = match self.message(timed) {
            Ok((project, message)) => {
                let what = format!("{project}: the event `{}` came.", message.event);
                say(&redact(&what));
                match self.take(&project, message) {
                    Ok(()) => ("202 Accepted", "ok"),
                    Err(why) => {
                        say(&redact(&format!("{project}: {why}")));
                        ("500 Internal Server Error", "failed")
                    }
                }
            }
            Err(status) => (status, "no"),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{words}",
            words.len()
        );
    }

    /// Read a request, and trust it only with the project's own signature.
    fn message(&self, stream: impl Read) -> Result<(String, Message), &'static str> {
        const BAD: &str = "400 Bad Request";
        const NO: &str = "401 Unauthorized";
        let mut reader = BufReader::new(stream).take(LONGEST + 64 * 1024);
        let mut first = String::new();
        reader.read_line(&mut first).map_err(|_| BAD)?;
        let mut parts = first.split_whitespace();
        let (Some("POST"), Some(path)) = (parts.next(), parts.next()) else {
            return Err("405 Method Not Allowed");
        };
        let mut headers: BTreeMap<String, String> = BTreeMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).map_err(|_| BAD)?;
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').ok_or(BAD)?;
            headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
        }
        let length = headers
            .get("content-length")
            .and_then(|one| one.parse().ok());
        let length: u64 = length.ok_or("411 Length Required")?;
        if length > LONGEST {
            return Err("413 Content Too Large");
        }
        let mut body = Vec::new();
        reader
            .take(length)
            .read_to_end(&mut body)
            .map_err(|_| BAD)?;
        let all = watches::read(self.home()).map_err(|_| NO)?;
        let mut on = all.into_iter().filter(|(_, one)| one.on);
        let named = path.strip_prefix("/hooks/").ok_or("404 Not Found")?;
        let (project, _) = on.find(|(project, _)| hook(project) == named).ok_or(NO)?;
        let secret = self.connector.vault().get(&secret_name(&project));
        let secret = secret.ok().flatten().ok_or(NO)?.key;
        let header = |name: &str| headers.get(name).map(String::as_str);
        let own = header("x-hub-signature-256").or(header("x-spiral-signature"));
        let signed = match (own, header("x-gitlab-token")) {
            (Some(signature), _) => verify_signature(&secret, &body, signature),
            // GitLab sends the secret itself. Compared by signatures, so the
            // time it takes tells nothing.
            (None, Some(token)) => same(&secret, token),
            (None, None) => false,
        };
        if !signed {
            return Err(NO);
        }
        let either = |names: [&str; 3]| names.iter().find_map(|name| header(name));
        let event = either(["x-github-event", "x-gitlab-event", "x-spiral-event"]);
        let event = event
            .filter(|event| !event.is_empty())
            .ok_or(BAD)?
            .to_string();
        let code = header("x-github-event")
            .or(header("x-gitlab-event"))
            .is_some();
        let body = String::from_utf8_lossy(&body).into_owned();
        // The signature does not cover the id a code home gives, and no two of
        // its messages are alike, so the message itself tells them apart.
        let own = header("x-spiral-delivery").filter(|_| !code);
        let delivery = own.map_or_else(|| span_id("body", &body), str::to_string);
        Ok((
            project,
            Message {
                event,
                delivery,
                body,
                code,
            },
        ))
    }

    /// Let a message start runs, bring looks forward, and end waits.
    fn take(&self, project: &str, message: Message) -> Result<(), String> {
        watches::change(self.home(), |all| {
            if let Some(one) = all.get_mut(project) {
                one.hooked = Some(now());
            }
        })
        .map_err(|error| error.to_string())?;
        let yaml = std::fs::read_to_string(Path::new(project).join(FILE_NAME))
            .map_err(|error| format!("{FILE_NAME}: {error}"))?;
        for trigger in Trigger::all(&read(&yaml)?) {
            match &trigger {
                Trigger::Webhook { event } if *event == message.event => {
                    if message.code && !by_members(event) {
                        return Err(format!(
                            "The event `{event}` starts nothing: it can be anyone's doing."
                        ));
                    }
                    let start = Start {
                        prompt: told(event, &message.body),
                        item: None,
                        trigger: "webhook".into(),
                        delivery: format!("webhook {event} {}", message.delivery),
                    };
                    self.runner.begin(Path::new(project), &yaml, start)?;
                }
                Trigger::Issue { .. } => {
                    let mut soon = self.soon.lock().unwrap_or_else(PoisonError::into_inner);
                    soon.insert(format!("{project}\n{}", trigger.key()));
                }
                _ => {}
            }
        }
        // What a stranger can cause ends no wait either.
        if message.code && !by_members(&message.event) {
            return Ok(());
        }
        let own = self.runner.runs().all().into_iter();
        for run in own.filter(|run| run.project == project) {
            let event = message.event.clone();
            // A run that waits for nothing of this name says so; that is fine.
            let _ = self.runner.say(&run.id, |run| match waits(run, &event) {
                true => Ok(What::Heard { event }),
                false => Err("not waiting".into()),
            });
        }
        Ok(())
    }
}

fn ended(events: &[Event]) -> bool {
    events
        .iter()
        .any(|one| matches!(one.what, What::Ended { .. }))
}

/// Whether some step of the run, now or later, waits for this event.
fn waits(run: &Run, event: &str) -> bool {
    let mut steps = run.steps().iter().enumerate();
    steps.any(|(at, step)| {
        let done = run.last(at).is_some_and(|turn| turn.state == State::Done);
        step.block == "flow.wait" && step.text("event") == Some(event) && !done
    })
}

fn same(secret: &str, token: &str) -> bool {
    let hash = |text: &str| spiral_store::credentials::sha256(text.as_bytes());
    let pairs = hash(secret).into_iter().zip(hash(token));
    pairs.fold(0, |all, (a, b)| all | (a ^ b)) == 0
}

fn long(seconds: u64) -> String {
    match seconds {
        ..120 => format!("{seconds} s"),
        _ => format!("{} min", seconds.div_ceil(60)),
    }
}

/// What to ask a service for its open issues, newest change first.
fn unfinished(source: &str, answer: &Value) -> bool {
    match source {
        "jira" => answer["isLast"] == false,
        "linear" => answer["data"]["issues"]["pageInfo"]["hasNextPage"] != false,
        _ => false,
    }
}

fn question(
    source: &str,
    repo: &str,
    label: Option<&str>,
    page: usize,
    next: Option<&str>,
) -> Request {
    let get = |url: String| Request {
        method: "GET",
        url,
        headers: Vec::new(),
        body: None,
    };
    let label = label.unwrap_or("");
    match source {
        "github" => get(format!(
            "/repos/{repo}/issues?state=open&sort=updated&direction=desc&per_page=100&page={page}&labels={}",
            part(label)
        )),
        "gitlab" => get(format!(
            "/projects/{}/issues?state=opened&order_by=updated_at&per_page=100&page={page}&labels={}",
            part(repo),
            part(label)
        )),
        "jira" => {
            let label = label.replace('\\', "\\\\").replace('"', "\\\"");
            let jql = format!("labels = \"{label}\" AND statusCategory != Done ORDER BY updated DESC");
            let more = next.map(|next| format!("&nextPageToken={}", part(next)));
            get(format!(
                "/search/jql?maxResults=100&fields=summary,description&jql={}{}",
                part(&jql),
                more.unwrap_or_default()
            ))
        }
        _ => {
            let query = "query($label: String!, $after: String) { issues(first: 100, after: $after, orderBy: updatedAt, filter: { labels: { name: { eqIgnoreCase: $label } }, state: { type: { nin: [\"completed\", \"canceled\"] } } }) { nodes { identifier title description } pageInfo { hasNextPage endCursor } } }";
            let given: Value = json!({ "label": label, "after": next });
            Request {
                method: "POST",
                url: "/graphql".into(),
                headers: Vec::new(),
                body: Some(json!({ "query": query, "variables": given }).to_string()),
            }
        }
    }
}

/// How far this computer's clock is from UTC, in seconds.
fn offset() -> i64 {
    let out = std::process::Command::new("date").arg("+%z").output();
    let text = out.map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string());
    let read = |text: String| {
        let (sign, rest) = text.split_at_checked(1)?;
        let (hours, minutes) = rest.split_at_checked(2)?;
        let seconds = hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60;
        Some(if sign == "-" { -seconds } else { seconds })
    };
    text.ok().and_then(read).unwrap_or(0)
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
