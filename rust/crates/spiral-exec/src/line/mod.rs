//! Runs a factory line (issue #3998). The engine in
//! `spiral_core::factory_line::engine` says what comes next; this module does
//! it and writes down what came of it. Everything it knows stands in the
//! run's folder, so a run that was cut off goes on where it was.
//!
//!   - [`hands`]: the work of each block.
//!   - [`watch`]: starts the lines that start by themselves.
//!   - `code`: pull requests, checks, merges and releases at GitHub and GitLab.
//!   - `tree`: the run's own worktree.
//!
//! An agent never gets a connector's key. What a service must be asked, the
//! hands ask, and each such action goes to the trace with its scope.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map};
use spiral_core::automation::sha256_hex;
use spiral_core::credential_session::format_rfc3339_utc_secs;
use spiral_core::factory_line::engine::{self, Act, Event, How, Outcome, Run, State, What};
use spiral_core::factory_line::{check, is_name, Line, Step, FILE_NAME};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::line_runs::{About, Blocked, LineRuns};
use spiral_store::trace::TraceStore;

use crate::connect::{now, project_of};

mod check_watch;
mod code;
mod generic;
mod guard;
pub mod hands;
mod local;
pub mod overview;
pub mod proposals;
pub mod shown;
mod tree;
pub mod watch;

/// How deep lines may run lines.
const DEEPEST: u32 = 5;
const LOOK: u64 = 30;
/// How often a blocked step looks whether it may go on.
const AGAIN: u64 = 5;
/// A person or another program may write to the run at any time.
const TICK: Duration = Duration::from_millis(1500);
/// A step that was blocked works again when a new try lasts this long; until
/// then it may just be looking.
const LOOKS: Duration = Duration::from_secs(3);

/// Why work did not end well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    /// A person must allow something first. The step waits.
    Blocked(Vec<String>),
    Failed {
        why: String,
        for_good: bool,
        tokens: u64,
    },
    /// The run was stopped. Nothing is written, so it is done again.
    Stopped,
}

impl Trouble {
    pub fn failed(why: impl Into<String>) -> Trouble {
        Trouble::Failed {
            why: why.into(),
            for_good: false,
            tokens: 0,
        }
    }

    pub fn for_good(why: impl Into<String>) -> Trouble {
        Trouble::Failed {
            why: why.into(),
            for_good: true,
            tokens: 0,
        }
    }
}

/// One step's work, and all there is to know for it.
pub struct Work<'a> {
    pub about: &'a About,
    pub line: &'a Line,
    pub run: Run<'a>,
    pub step: &'a Step,
    pub round: u32,
    pub missing: &'a [String],
    /// The run's own folder.
    pub folder: &'a Path,
    /// The worktrees this program makes now.
    pub making: &'a tree::Making,
    pub stop: &'a dyn Fn() -> bool,
    /// Tell the trace of a connector's action: connector, scope, what.
    pub note: &'a dyn Fn(&str, &str, &str),
}

/// What does the work. The tests have their own.
pub trait Hands: Send + Sync {
    fn work(&self, work: &Work) -> Result<Outcome, Trouble>;
    /// Whether a fact holds, and who says so. `None` while nobody knows.
    fn prove(&self, work: &Work, fact: &str) -> Result<Option<(bool, String)>, Trouble>;
    /// The run is over.
    fn over(&self, _about: &About, _folder: &Path, _how: How) {}
}

pub struct Runner {
    home: PathBuf,
    runs: LineRuns,
    hands: Arc<dyn Hands>,
    /// How often a fact from outside is looked up, in seconds.
    look: u64,
    making: tree::Making,
}

/// What starts a run.
#[derive(Debug, Clone, Default)]
pub struct Start {
    pub prompt: String,
    pub item: Option<String>,
    pub trigger: String,
    pub delivery: String,
}

/// What a worker brings back.
struct Came {
    key: Key,
    what: Result<Option<What>, Trouble>,
}

/// Step and round with the part of it, or the fact that is looked up.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Part(usize, u32, usize),
    Fact(String),
}

impl Runner {
    pub fn new(home: PathBuf, hands: Arc<dyn Hands>) -> Runner {
        Runner {
            runs: LineRuns::open(&home),
            home,
            hands,
            look: LOOK,
            making: tree::Making::default(),
        }
    }

    pub fn runs(&self) -> &LineRuns {
        &self.runs
    }

    /// Begin a run of `project`'s line. The same delivery twice is one run:
    /// the second time says `false`.
    pub fn begin(
        &self,
        project: &Path,
        yaml: &str,
        start: Start,
    ) -> Result<(String, bool), String> {
        let line = read(yaml)?;
        let project = project_of(project)?;
        let (code, repo) = tree::home(Path::new(&project), &self.home);
        // A remote that cannot be chosen is told by the step that needs it.
        let remote = tree::remote(Path::new(&project));
        let about = About {
            remote: remote.ok().flatten().unwrap_or_default(),
            id: LineRuns::id(&project, line.name(), &start.delivery),
            line: line.name().into(),
            project,
            code,
            repo,
            item: start.item,
            prompt: start.prompt,
            trigger: start.trigger,
            delivery: start.delivery,
            parent: None,
            depth: 0,
            started: now(),
        };
        let fresh = self
            .runs
            .begin(&about, yaml)
            .map_err(|error| error.to_string())?;
        if fresh {
            self.tell(&about, &line, yaml, 0, &began(&about));
        }
        Ok((about.id, fresh))
    }

    /// Write to the trace with which connector and scope a run's work was
    /// found.
    fn found(&self, id: &str, connector: &str, scope: &str) {
        let (Ok(about), Ok(yaml)) = (self.runs.about(id), self.runs.yaml(id)) else {
            return;
        };
        let mut attrs = attrs(&about, &yaml);
        attrs.insert("connector".into(), json!(connector));
        attrs.insert("scope".into(), json!(scope));
        attrs.insert("action".into(), json!("find the issue"));
        let span = span_id("line-action", &format!("{id} {connector} {scope} found"));
        let kind = "line.action".to_string();
        self.span(&about, about.started, span, Stage::Intake, kind, attrs);
    }

    /// Run it until it ends or `stop` says so. `None` when it was stopped.
    pub fn drive(
        &self,
        id: &str,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<(How, String)>, String> {
        let words = |error: std::io::Error| error.to_string();
        let Some(_driving) = self.runs.drive(id).map_err(words)? else {
            let holder = self.runs.driver(id);
            return Err(format!("Another program{holder} runs it already."));
        };
        let about = self.runs.about(id).map_err(words)?;
        let yaml = self.runs.yaml(id).map_err(words)?;
        let line = read(&yaml)?;
        let folder = self.runs.folder(id).map_err(words)?;
        let over = AtomicBool::new(false);
        let ended = std::thread::scope(|scope| -> Result<Option<(How, String)>, String> {
            // However this ends, the workers must hear of it, or the scope
            // waits for them.
            let _last = Last(&over);
            let (tell, heard) = channel();
            let mut on: BTreeMap<Key, (Arc<AtomicBool>, Instant)> = BTreeMap::new();
            let mut later: BTreeMap<Key, u64> = BTreeMap::new();
            let mut blocked = Blocked::new();
            self.runs.set_blocked(id, &blocked).map_err(words)?;
            loop {
                if stop() {
                    return Ok(None);
                }
                let events = self.write(&about, &line, &yaml)?;
                let run = Run::of(&line, &events);
                if let Some(ended) = &run.ended {
                    return Ok(Some(ended.clone()));
                }
                for (key, (gone, _)) in &on {
                    if !stands(&run, key) {
                        gone.store(true, Ordering::Relaxed);
                    }
                }
                let acts = run.next(now());
                let wanted: BTreeSet<Key> = acts.iter().filter_map(key_of).collect();
                let before = blocked.len();
                let names: BTreeSet<String> = wanted.iter().map(|key| name(&line, key)).collect();
                blocked.retain(|name, _| names.contains(name));
                for (key, (_, since)) in &on {
                    if matches!(key, Key::Part(..)) && since.elapsed() >= LOOKS {
                        blocked.remove(&name(&line, key));
                    }
                }
                if blocked.len() != before {
                    self.runs.set_blocked(id, &blocked).map_err(words)?;
                }
                let mut wake = None;
                for act in acts {
                    if let Act::Sleep(until) = act {
                        wake = Some(until);
                    }
                    let Some(key) = key_of(&act) else { continue };
                    let early = later.get(&key).is_some_and(|at| now() < *at);
                    if early || on.contains_key(&key) {
                        continue;
                    }
                    let gone = Arc::new(AtomicBool::new(false));
                    on.insert(key.clone(), (gone.clone(), Instant::now()));
                    let worker = Worker {
                        runner: self,
                        about: &about,
                        line: &line,
                        yaml: &yaml,
                        folder: &folder,
                        over: &over,
                        stop,
                        gone,
                    };
                    let (tell, events) = (tell.clone(), events.clone());
                    scope.spawn(move || worker.go(key, act, &events, &tell));
                }
                let wait = wake.map_or(TICK, |until| {
                    TICK.min(Duration::from_secs(until.saturating_sub(now()).max(1)))
                });
                let came: Came = match heard.recv_timeout(wait) {
                    Ok(came) => came,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err("The workers are gone.".into())
                    }
                };
                on.remove(&came.key);
                let place = name(&line, &came.key);
                match came.what {
                    Ok(Some(what)) => {
                        blocked.remove(&place);
                        self.add(&about, &line, &yaml, |_| vec![what])?;
                    }
                    Ok(None) => {
                        later.insert(came.key, now() + self.look);
                        if blocked.remove(&place).is_some() {
                            self.runs.set_blocked(id, &blocked).map_err(words)?;
                        }
                    }
                    Err(Trouble::Blocked(why)) => {
                        // A fact is asked of a server, so not as often.
                        let again = match came.key {
                            Key::Fact(_) => self.look,
                            Key::Part(..) => AGAIN,
                        };
                        later.insert(came.key, now() + again);
                        if blocked.get(&place) != Some(&why) {
                            blocked.insert(place, why);
                            self.runs.set_blocked(id, &blocked).map_err(words)?;
                        }
                    }
                    Err(Trouble::Stopped) => {}
                    // Looking something up may fail; the next look may not.
                    // Until then a person can see why nothing goes on.
                    Err(Trouble::Failed { why, .. }) => {
                        later.insert(came.key, now() + self.look);
                        blocked.insert(place, vec![why]);
                        self.runs.set_blocked(id, &blocked).map_err(words)?;
                    }
                }
            }
        })?;
        if let Some((how, _)) = &ended {
            self.hands.over(&about, &folder, *how);
        }
        Ok(ended)
    }

    /// Write all the engine decides by itself; the events after that.
    fn write(&self, about: &About, line: &Line, yaml: &str) -> Result<Vec<Event>, String> {
        // A line has few steps, so this many turns without a pause are a bug.
        for _ in 0..1000 {
            let wrote = self.add(about, line, yaml, |events| {
                let acts = engine::next(line, events, now());
                let writes = acts.into_iter().filter_map(|act| match act {
                    Act::Write(what) => Some(what),
                    _ => None,
                });
                writes.collect()
            })?;
            if !wrote {
                return self
                    .runs
                    .events(&about.id)
                    .map_err(|error| error.to_string());
            }
        }
        Err("The line goes round without any work.".into())
    }

    fn add(
        &self,
        about: &About,
        line: &Line,
        yaml: &str,
        what: impl FnOnce(&[Event]) -> Vec<What>,
    ) -> Result<bool, String> {
        let at = now();
        let added = self.runs.add(&about.id, |events| {
            let new = what(events).into_iter().map(|what| Event { at, what });
            let new: Vec<Event> = new.collect();
            Ok((new.clone(), (events.len(), new)))
        });
        let (before, new) = added.map_err(|error| error.to_string())??;
        for (nth, event) in new.iter().enumerate() {
            self.tell(about, line, yaml, before + nth, event);
        }
        Ok(!new.is_empty())
    }

    /// A person's word: an answer, a waiver, or an event a step waits for.
    pub fn say(
        &self,
        id: &str,
        what: impl FnOnce(&Run) -> Result<What, String>,
    ) -> Result<(), String> {
        let words = |error: std::io::Error| error.to_string();
        let about = self.runs.about(id).map_err(words)?;
        let yaml = self.runs.yaml(id).map_err(words)?;
        let line = read(&yaml)?;
        let added = self.runs.add(id, |events| {
            let run = Run::of(&line, events);
            if run.ended.is_some() {
                return Err("The run is over.".into());
            }
            let event = Event {
                at: now(),
                what: what(&run)?,
            };
            Ok((vec![event.clone()], (events.len(), event)))
        });
        let (nth, event) = added.map_err(words)??;
        self.tell(&about, &line, &yaml, nth, &event);
        Ok(())
    }

    /// An event's span. The run's own list is the truth, so a trace that
    /// cannot be written stops nothing.
    fn tell(&self, about: &About, line: &Line, yaml: &str, nth: usize, event: &Event) {
        let mut attrs = attrs(about, yaml);
        let raw = serde_json::to_value(&event.what).unwrap_or_default();
        let kind = raw["did"].as_str().unwrap_or("event").to_string();
        for (key, value) in raw.as_object().into_iter().flatten() {
            if key != "did" {
                attrs.insert(key.clone(), value.clone());
            }
        }
        let step = raw["step"].as_str();
        let stage = stage(step.and_then(|step| line.step(step)));
        let id = span_id("line", &format!("{} {nth} {}", about.id, raw));
        self.span(about, event.at, id, stage, format!("line.{kind}"), attrs);
    }

    fn span(
        &self,
        about: &About,
        at: u64,
        id: String,
        stage: Stage,
        kind: String,
        attrs: Map<String, serde_json::Value>,
    ) {
        let item = about.item.as_deref();
        let item = item.and_then(|item| ItemRef::parse(item).ok());
        let at = format_rfc3339_utc_secs(at);
        let version = env!("CARGO_PKG_VERSION");
        let span = Span::new(id, at, item, None, stage, kind, "line", version, attrs);
        let wrote = TraceStore::open(&self.home)
            .and_then(|store| store.append(&span).map_err(std::io::Error::from));
        if let Err(error) = wrote {
            eprintln!("spiral: the trace was not written: {error}");
        }
    }
}

struct Last<'a>(&'a AtomicBool);

impl Drop for Last<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn began(about: &About) -> Event {
    Event {
        at: about.started,
        what: What::Began {
            delivery: about.delivery.clone(),
        },
    }
}

fn attrs(about: &About, yaml: &str) -> Map<String, serde_json::Value> {
    let hash: String = sha256_hex(yaml.as_bytes()).chars().take(12).collect();
    let mut attrs = Map::new();
    attrs.insert("run".into(), json!(about.id));
    attrs.insert("line".into(), json!(about.line));
    attrs.insert("line_hash".into(), json!(hash));
    attrs.insert("project".into(), json!(about.project));
    if !about.remote.is_empty() {
        attrs.insert("remote".into(), json!(about.remote));
    }
    attrs
}

fn stage(step: Option<&Step>) -> Stage {
    match step.map(|step| step.block.as_str()) {
        Some("agent.coding" | "artifact.draft-pr") => Stage::Build,
        Some("agent.review" | "gate.ci" | "gate.mark-ready") => Stage::Verify,
        Some("integration.merge") => Stage::Merge,
        Some("integration.release") => Stage::Release,
        _ => Stage::Run,
    }
}

/// Read a file as a line that may run.
pub fn read(yaml: &str) -> Result<Line, String> {
    check::read(yaml).map_err(|problems| {
        let problems: Vec<String> = problems.iter().map(ToString::to_string).collect();
        format!("{FILE_NAME}: {}", problems.join(" "))
    })
}

fn key_of(act: &Act) -> Option<Key> {
    match act {
        Act::Work { step, round, .. } => Some(Key::Part(*step, *round, 0)),
        Act::RunLine {
            step, round, part, ..
        } => Some(Key::Part(*step, *round, *part)),
        Act::Prove(fact) => Some(Key::Fact(fact.clone())),
        _ => None,
    }
}

/// What a person sees as blocked: the step, or the fact.
fn name(line: &Line, key: &Key) -> String {
    match key {
        Key::Part(step, ..) => line.steps[*step].id.clone(),
        Key::Fact(fact) => fact.clone(),
    }
}

/// Whether the run still wants this work.
fn stands(run: &Run, key: &Key) -> bool {
    match key {
        Key::Part(step, round, _) => run
            .turns
            .iter()
            .any(|turn| turn.step == *step && turn.round == *round && turn.state == State::Running),
        Key::Fact(_) => true,
    }
}

struct Worker<'a> {
    runner: &'a Runner,
    about: &'a About,
    line: &'a Line,
    yaml: &'a str,
    folder: &'a Path,
    over: &'a AtomicBool,
    stop: &'a (dyn Fn() -> bool + Sync),
    /// This one step's round is over.
    gone: Arc<AtomicBool>,
}

impl Worker<'_> {
    fn stopped(&self) -> bool {
        self.over.load(Ordering::Relaxed) || self.gone.load(Ordering::Relaxed) || (self.stop)()
    }

    fn go(&self, key: Key, act: Act, events: &[Event], tell: &Sender<Came>) {
        // A bug in one block must not leave the run waiting for ever.
        let work = std::panic::AssertUnwindSafe(|| self.act(act.clone(), events));
        let what = std::panic::catch_unwind(work)
            .unwrap_or_else(|_| Err(Trouble::for_good("Spiral itself failed at this step.")));
        let what = match (what, act) {
            (Err(_), _) if self.stopped() => Err(Trouble::Stopped),
            // A step that fails has ended, too.
            (
                Err(Trouble::Failed {
                    why,
                    for_good,
                    tokens,
                }),
                Act::Work { step, round, .. },
            ) => Ok(Some(What::Failed {
                step: self.line.steps[step].id.clone(),
                round,
                why,
                for_good,
                tokens,
            })),
            (
                Err(Trouble::Failed { why, tokens, .. }),
                Act::RunLine {
                    step, round, part, ..
                },
            ) => Ok(Some(What::Part {
                step: self.line.steps[step].id.clone(),
                round,
                part,
                why,
                tokens,
            })),
            (what, _) => what,
        };
        let _ = tell.send(Came { key, what });
    }

    fn act(&self, act: Act, events: &[Event]) -> Result<Option<What>, Trouble> {
        match act {
            Act::Work {
                step,
                round,
                missing,
            } => {
                let step = &self.line.steps[step];
                let out = self.with(step, round, &missing, events, |work| {
                    self.runner.hands.work(work)
                })?;
                Ok(Some(What::Done {
                    step: step.id.clone(),
                    round,
                    out,
                    to: None,
                }))
            }
            Act::Prove(fact) => {
                let Some(step) = self.line.steps.first() else {
                    return Ok(None);
                };
                let found = self.with(step, 0, &[], events, |work| {
                    self.runner.hands.prove(work, &fact)
                })?;
                Ok(found.map(|(holds, by)| What::Proven { fact, holds, by }))
            }
            Act::RunLine {
                step,
                round,
                part,
                item,
            } => self
                .line_in(&self.line.steps[step], round, part, item)
                .map(Some),
            Act::Write(_) | Act::Ask { .. } | Act::Sleep(_) => Ok(None),
        }
    }

    fn with<T>(
        &self,
        step: &Step,
        round: u32,
        missing: &[String],
        events: &[Event],
        go: impl FnOnce(&Work) -> T,
    ) -> T {
        let stop = || self.stopped();
        let note = |connector: &str, scope: &str, what: &str| {
            let mut attrs = attrs(self.about, self.yaml);
            attrs.insert("step".into(), json!(step.id));
            attrs.insert("round".into(), json!(round));
            attrs.insert("connector".into(), json!(connector));
            attrs.insert("scope".into(), json!(scope));
            attrs.insert("action".into(), json!(what));
            let (id, step_id) = (&self.about.id, &step.id);
            // The same action of the same round is one span, however often a
            // look at the checks repeats it.
            let raw = format!("{id} {step_id} {round} {connector} {scope} {what}");
            let id = span_id("line-action", &raw);
            let kind = "line.action".to_string();
            let stage = stage(Some(step));
            self.runner.span(self.about, now(), id, stage, kind, attrs);
        };
        go(&Work {
            about: self.about,
            line: self.line,
            run: Run::of(self.line, events),
            step,
            round,
            missing,
            folder: self.folder,
            making: &self.runner.making,
            stop: &stop,
            note: &note,
        })
    }

    /// Run another line of the project as a part of this step.
    fn line_in(
        &self,
        step: &Step,
        round: u32,
        part: usize,
        item: Option<String>,
    ) -> Result<What, Trouble> {
        let name = step.text("line").unwrap_or("");
        if !is_name(name) {
            return Err(Trouble::for_good(format!("`{name}` is no line's name.")));
        }
        if self.about.depth >= DEEPEST {
            let why = format!("Lines run lines {DEEPEST} deep at most.");
            return Err(Trouble::for_good(why));
        }
        let path = Path::new(&self.about.project).join(format!(".spiral/lines/{name}.yaml"));
        let delivery = format!("{}.{}.{round}.{part}", self.about.id, step.id);
        let id = LineRuns::id(&self.about.project, name, &delivery);
        // A part that had begun goes on with the file it began with.
        if self.runner.runs.about(&id).is_err() {
            let yaml = std::fs::read_to_string(&path)
                .map_err(|error| Trouble::for_good(format!("{}: {error}", path.display())))?;
            read(&yaml).map_err(Trouble::for_good)?;
            let about = About {
                id: id.clone(),
                line: name.into(),
                prompt: match &item {
                    Some(item) => format!("{item}\n\nThis is one part of: {}", self.about.prompt),
                    None => self.about.prompt.clone(),
                },
                trigger: "line".into(),
                delivery,
                parent: Some(self.about.id.clone()),
                depth: self.about.depth + 1,
                started: now(),
                ..self.about.clone()
            };
            let begun = self.runner.runs.begin(&about, &yaml);
            begun.map_err(|error| Trouble::failed(error.to_string()))?;
        }
        let ended = self.runner.drive(&id, &|| self.stopped());
        let (how, why) = match ended.map_err(Trouble::for_good)? {
            Some(ended) => ended,
            None => return Err(Trouble::Stopped),
        };
        let events = self.runner.runs.events(&id).unwrap_or_default();
        let tokens = events.iter().map(|event| match &event.what {
            What::Done { out, .. } => out.tokens,
            What::Failed { tokens, .. } | What::Part { tokens, .. } => *tokens,
            _ => 0,
        });
        Ok(What::Part {
            step: step.id.clone(),
            round,
            part,
            why: match how {
                How::Done => String::new(),
                _ => why,
            },
            tokens: tokens.sum(),
        })
    }
}

#[cfg(test)]
mod tests;
