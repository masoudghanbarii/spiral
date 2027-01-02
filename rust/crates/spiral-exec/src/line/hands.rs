//! What each block does. A block that ends well leaves values and facts; one
//! that lacks a grant waits; one that cannot do its work says why.
//!
//! Work that is done twice must come out once. A pull request, a merge and a
//! release are looked up before they are made. A message cannot be looked up,
//! so [`Desk::once`] leaves a mark before it goes out: a run that was cut off
//! in between fails there, and does not say it twice.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use spiral_core::ci_poll::Ending;
use spiral_core::connectors::grants::{blocked, lacking, Need};
use spiral_core::connectors::{manifest, manifests, Connections};
use spiral_core::factory_line::engine::{Outcome, State, Turn};
use spiral_core::factory_line::work::{self, next_version, Checks, Task, Verdict};
use spiral_core::harness::{May, Said};
use spiral_store::connections;
use spiral_store::line_runs::About;

use super::check_watch::Watch;
use super::code::{stand, Checked, Code, For, Pull, RERUN};
use super::guard::{Holds, Mark};
use super::tree::{put_away, Tree};
use super::{Hands, How, Trouble, Work};
use crate::connect::http::{Request, Response};
use crate::connect::Connector;
use crate::harness;
use crate::mcp::Delivery;

/// How long one agent may work on one step.
const LONGEST: Duration = Duration::from_secs(2 * 3600);
/// How long checks may take, and how long none may show up.
const CHECKS: Duration = Duration::from_secs(3 * 3600);
const NO_CHECKS: Duration = Duration::from_secs(180);
/// How long checks must stay green: some show up later than others.
const SETTLED: Duration = Duration::from_secs(30);
/// How many reads of the checks may fail in a row before the gate gives up.
const UNREAD: u32 = 5;
/// How many versions a release looks through for a free one.
const VERSIONS: usize = 20;

/// The checks asked for again.
struct Rerun {
    ids: BTreeSet<u64>,
    jobs: BTreeSet<Job>,
    asked: Instant,
}

/// A check by the workflow run it is in and its name, which a new attempt
/// keeps.
type Job = (Option<u64>, String);

fn job(one: &Checked) -> Job {
    (one.workflow, one.name.clone())
}

impl Rerun {
    /// How the checks stand after the rerun. GitHub may show the old attempt
    /// for a while (`hold`): an old id still there, or a job asked for that
    /// is missing. After that the list counts as it is, but a job that is
    /// still missing has not passed.
    fn judge(&self, listed: &[Checked], hold: Duration) -> Checks {
        let old = |one: &Checked| one.id.is_some_and(|id| self.ids.contains(&id));
        let seen: BTreeSet<Job> = listed.iter().map(job).collect();
        let missing: Vec<String> = self
            .jobs
            .difference(&seen)
            .map(|(_, name)| name.clone())
            .collect();
        let held = self.asked.elapsed() <= hold;
        match stand(listed) {
            _ if held && (!missing.is_empty() || listed.iter().any(old)) => Checks::Pending,
            stands if missing.is_empty() => stands,
            Checks::Red(mut names) => {
                names.extend(missing);
                Checks::Red(names)
            }
            _ => Checks::Red(missing),
        }
    }
}

fn said(trouble: Trouble) -> String {
    match trouble {
        Trouble::Failed { why, .. } => why,
        Trouble::Blocked(lacks) => lacks.join(", "),
        Trouble::Stopped => "stopped".into(),
    }
}

/// The hands that do real work.
pub struct Real {
    pub(super) connector: Connector,
    /// The last answers of the services, by address, with their ETag: asking
    /// again costs nothing while nothing changed.
    seen: Mutex<BTreeMap<String, (String, Value)>>,
    /// Since when a commit's checks are green.
    green: Mutex<BTreeMap<String, Instant>>,
    /// How long a second of waiting is, for the tests.
    pub(super) second: Duration,
    /// The programs that run containers; the first one there is taken.
    pub(super) docker: Vec<String>,
    pub(super) holds: Holds,
}

impl Real {
    pub fn new(connector: Connector) -> Real {
        Real {
            connector,
            seen: Mutex::default(),
            green: Mutex::default(),
            second: Duration::from_secs(1),
            docker: ["docker", "podman"].map(String::from).into(),
            holds: Holds::default(),
        }
    }
}

impl Hands for Real {
    fn work(&self, work: &Work) -> Result<Outcome, Trouble> {
        let desk = Desk { hands: self, work };
        desk.allowed()?;
        let _hold = desk.hold()?;
        match work.step.block.as_str() {
            "agent.coding" => desk.write_code(),
            "agent.review" => desk.review(),
            "agent.docs" => desk.document(),
            "artifact.draft-pr" => desk.draft(),
            "artifact.docs" => desk.docs(),
            "artifact.release-notes" => desk.notes(),
            "gate.ci" => desk.checks(),
            "gate.mark-ready" => desk.mark_ready(),
            "integration.merge" => desk.merge(),
            "integration.release" => desk.release(),
            "integration.code" => desk.at_home(),
            "integration.slack" | "notify.slack" => desk.slack(),
            "integration.jira" => desk.jira(),
            "integration.linear" => desk.linear(),
            "integration.rest" => desk.rest(),
            "integration.mcp" => desk.mcp(),
            "notify.webhook" => desk.webhook(),
            "gate.tests" => desk.tests(),
            "local.shell" => desk.shell(),
            "local.docker" => desk.docker(),
            "local.folder" => desk.folder(),
            "local.git" => desk.local_git(),
            other => Err(Trouble::for_good(format!(
                "This version of Spiral cannot do `{other}`."
            ))),
        }
    }

    fn prove(&self, work: &Work, fact: &str) -> Result<Option<(bool, String)>, Trouble> {
        let desk = Desk { hands: self, work };
        let Some(commit) = desk.value("commit") else {
            return Ok(None);
        };
        let by = work.about.code.clone();
        if by.is_empty() {
            return Err(Trouble::Blocked(vec![format!(
                "Nothing can say whether `{fact}` holds: the project's code is at neither GitHub nor GitLab."
            )]));
        }
        let code = Code::of(&desk)?;
        match fact {
            "ci-green" | "tests-green" => Ok(
                match desk.settled(&commit, stand(&code.checks(&commit)?))? {
                    Checks::Green => Some((true, by)),
                    Checks::Red(_) => Some((false, by)),
                    Checks::Pending | Checks::None => None,
                },
            ),
            "review-approved" | "changes-requested" => {
                let tree = desk.tree()?;
                let Some(pull) = code.pull(For::Pull, &tree.branch)? else {
                    return Ok(None);
                };
                let wanted = fact == "review-approved";
                match code.reviews(&pull)? {
                    Some(yes) => Ok(Some((yes == wanted, by))),
                    // The run does not go on by itself from here.
                    None => Err(Trouble::Blocked(vec![match desk.agreed(&commit) {
                        Err(Trouble::Failed { why, .. }) => why,
                        _ => format!("Nobody has reviewed {} yet.", pull.url),
                    }])),
                }
            }
            _ => Ok(None),
        }
    }

    fn over(&self, about: &About, folder: &Path, how: How) {
        // A run that failed keeps its files, for the person who looks.
        // Nor is git asked about a folder that nobody could clean.
        if how == How::Done && !Mark::there(folder) {
            put_away(folder, Path::new(&about.project));
        }
    }
}

/// What a look for merge conflicts found.
enum Look {
    Clear,
    /// What to say of one. The next agent to write code reads it.
    Conflicts(String),
    /// Why nobody looked.
    Unread(String),
}

/// One step's work, with the hands that do it.
pub struct Desk<'a> {
    pub(super) hands: &'a Real,
    pub(super) work: &'a Work<'a>,
}

/// The error says whether the work may have been done all the same.
pub(super) type Sent<T> = Result<T, (bool, Trouble)>;

impl Desk<'_> {
    pub(super) fn connections(&self) -> Result<Connections, Trouble> {
        connections::read(self.hands.connector.home())
            .map_err(|error| Trouble::failed(error.to_string()))
    }

    /// Whether the step may have all it needs, before it begins.
    fn allowed(&self) -> Result<(), Trouble> {
        let about = self.work.about;
        let all = self.connections()?;
        let lacks = blocked(self.work.step, &about.code, &about.project, &all);
        match lacks.is_empty() {
            true => Ok(()),
            false => Err(Trouble::Blocked(
                lacks.iter().map(ToString::to_string).collect(),
            )),
        }
    }

    /// Whether this project may use this scope now. A grant taken back while
    /// the run is on counts at once.
    pub(super) fn may(&self, connector: &str, scope: &str) -> Result<(), Trouble> {
        let Some(known) = manifest(connector) else {
            return Err(Trouble::for_good(format!("No connector `{connector}`.")));
        };
        let need = Need {
            connector: &known.id,
            scope: scope.into(),
        };
        match lacking(need, &self.work.about.project, &self.connections()?) {
            Some(lack) => Err(Trouble::Blocked(vec![lack.to_string()])),
            None => Ok(()),
        }
    }

    /// The key, for git alone, and the host it is for.
    pub(super) fn key(&self, connector: &str) -> Result<(String, Option<String>), Trouble> {
        let key = self.hands.connector.key(connector).map_err(|why| {
            // A key that is gone is a person's to renew.
            Trouble::Blocked(vec![why])
        })?;
        let host = self.connections()?.remove(connector);
        Ok((key.key, host.and_then(|one| one.host)))
    }

    pub(super) fn ask(&self, (connector, scope): (&str, &str), request: Request) -> Sent<Response> {
        self.may(connector, scope).map_err(|why| (false, why))?;
        let name = manifest(connector).map_or(connector, |one| &one.name);
        self.hands.connector.ask(connector, request).map_err(|why| {
            match self.may(connector, scope) {
                Err(lack) => (false, lack),
                // Nobody knows whether it got there.
                Ok(()) => (true, Trouble::failed(format!("{name}: {why}"))),
            }
        })
    }

    /// Read something. `None` when it is not there.
    pub(super) fn read(
        &self,
        scope: (&str, &str),
        what: &str,
        path: &str,
    ) -> Result<Option<Value>, Trouble> {
        let place = format!("{} {path}", scope.0);
        let lock = || {
            self.hands
                .seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        let known = lock().get(&place).cloned();
        let mut tries = 0;
        loop {
            let tag = known
                .iter()
                .map(|(tag, _)| ("If-None-Match".into(), tag.clone()));
            let request = Request {
                method: "GET",
                url: path.into(),
                headers: tag.collect(),
                body: None,
            };
            let answer = self.ask(scope, request);
            tries += 1;
            let trouble = match answer {
                Ok(answer) if answer.status == 304 => {
                    return Ok(known.map(|(_, value)| value));
                }
                Ok(answer) if answer.ok() => {
                    (self.work.note)(scope.0, scope.1, what);
                    let value = answer.json();
                    if let Some(tag) = answer.header("etag") {
                        lock().insert(place, (tag.to_string(), value.clone()));
                    }
                    return Ok(Some(value));
                }
                Ok(answer) if answer.status == 404 => return Ok(None),
                Ok(answer) if answer.status < 500 && answer.status != 429 => {
                    return Err(refused(scope.0, &answer))
                }
                Ok(answer) => refused(scope.0, &answer),
                Err((true, trouble)) => trouble,
                Err((false, trouble)) => return Err(trouble),
            };
            if tries == 4 {
                return Err(trouble);
            }
            self.pause(5 * tries)?;
        }
    }

    /// Change something, once. The error says whether it may have happened
    /// all the same.
    pub(super) fn send(
        &self,
        scope: (&str, &str),
        what: &str,
        method: &'static str,
        path: &str,
        body: Value,
    ) -> Sent<Value> {
        let request = Request {
            method,
            url: path.into(),
            headers: Vec::new(),
            body: Some(body.to_string()),
        };
        let answer = self.ask(scope, request)?;
        if !answer.ok() {
            return Err((answer.status >= 500, refused(scope.0, &answer)));
        }
        (self.work.note)(scope.0, scope.1, what);
        Ok(answer.json())
    }

    pub(super) fn pause(&self, seconds: u64) -> Result<(), Trouble> {
        let long = self.hands.second * u32::try_from(seconds).unwrap_or(u32::MAX);
        let end = Instant::now() + long;
        loop {
            if (self.work.stop)() {
                return Err(Trouble::Stopped);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(200)));
        }
    }

    /// Do what cannot be looked up later. A mark goes first, so a run that
    /// was cut off does not do it again without knowing.
    pub(super) fn once<T: Kept>(&self, go: impl FnOnce() -> Sent<T>) -> Result<T, Trouble> {
        let failed = |error: std::io::Error| Trouble::failed(error.to_string());
        let dir = self.work.folder.join("sent");
        std::fs::create_dir_all(&dir).map_err(failed)?;
        let mark = |round: u32| dir.join(format!("{}-{round}", self.work.step.id));
        // Also one that an earlier try left open: that may have arrived.
        let open = |round| std::fs::read_to_string(mark(round)).is_ok_and(|text| text.is_empty());
        if (1..self.work.round).any(open) {
            return Err(Trouble::for_good(
                "An earlier try may have gone out. Look whether it arrived.",
            ));
        }
        let mark = mark(self.work.round);
        match std::fs::read_to_string(&mark) {
            Ok(text) if !text.is_empty() => {
                if let Some(kept) = T::back(&text) {
                    return Ok(kept);
                }
                return Err(Trouble::for_good("What this step left cannot be read."));
            }
            Ok(_) => {
                return Err(Trouble::for_good(
                    "The run was cut off while this went out. Look whether it arrived.",
                ))
            }
            Err(_) => std::fs::write(&mark, "").map_err(failed)?,
        }
        match go() {
            Ok(made) => {
                std::fs::write(&mark, made.text()).map_err(failed)?;
                Ok(made)
            }
            // Another try could say it twice.
            Err((true, Trouble::Failed { why, tokens, .. })) => Err(Trouble::Failed {
                why: format!("{why} Look whether it arrived."),
                for_good: true,
                tokens,
            }),
            Err((true, trouble)) => Err(trouble),
            Err((false, trouble)) => {
                std::fs::remove_file(&mark).map_err(failed)?;
                Err(trouble)
            }
        }
    }

    // What the run knows.

    /// The turns that ended well, newest first.
    fn turns(&self) -> impl Iterator<Item = &Turn> {
        let turns = self.work.run.turns.iter().rev();
        turns.filter(|turn| turn.state == State::Done && turn.undoes.is_none())
    }

    fn block(&self, turn: &Turn) -> &str {
        &self.work.line.steps[turn.step].block
    }

    /// The newest value of this name that any step recorded.
    pub(super) fn value(&self, name: &str) -> Option<String> {
        self.turns()
            .find_map(|turn| turn.out.values.get(name).cloned())
    }

    pub(super) fn merged(&self) -> Option<String> {
        self.value("merged")
    }

    /// The step's own words, with what other steps recorded filled in.
    pub(super) fn text(&self, field: &str) -> Option<String> {
        let text = self.work.step.text(field)?;
        Some(self.work.run.filled(text))
    }

    /// Who does this step's work: the name a person gave the agent, so two
    /// steps with one name are one author.
    fn who(&self) -> String {
        let step = self.work.step;
        step.text("agent").unwrap_or(&step.id).to_string()
    }

    pub(super) fn tree(&self) -> Result<Tree, Trouble> {
        let about = self.work.about;
        let project = Path::new(&about.project);
        let name = (&*about.line, &*about.id);
        let (making, folder) = (self.work.making, self.work.folder);
        let lost = |why: &str| (self.work.note)(&about.code, "fetch", why);
        Tree::of(
            making,
            folder,
            project,
            name,
            &about.remote,
            self.work.stop,
            &lost,
        )
    }

    fn task<'b>(&'b self, instructions: &'b Option<String>) -> Task<'b> {
        Task {
            prompt: &self.work.about.prompt,
            item: self.work.about.item.as_deref(),
            instructions: instructions.as_deref(),
        }
    }

    /// What reviewers and gates said since the code was last written.
    fn remarks(&self) -> String {
        let turns = &self.work.run.turns;
        let last = turns
            .iter()
            .rposition(|turn| turn.state == State::Done && self.block(turn) == "agent.coding");
        let since = last.map_or(0, |last| last + 1);
        let words = turns[since..].iter().filter_map(|turn| match turn.state {
            State::Failed => Some(turn.why.clone()),
            _ => turn.out.values.get("remarks").cloned(),
        });
        let words: Vec<String> = words.filter(|one| !one.is_empty()).collect();
        words.join("\n")
    }

    // The agents.

    fn agent(&self, may: May, dir: &Path, prompt: &str) -> Result<Said, Trouble> {
        let home = self.hands.connector.home();
        let roster = harness::roster(home).map_err(Trouble::for_good)?;
        let word = self.work.step.text("agent");
        let project = &self.work.about.project;
        let (name, agent) = roster
            .agent(word, project, &harness::installed())
            .map_err(Trouble::for_good)?;
        let key = harness::key_of(self.hands.connector.vault(), &name).map_err(Trouble::failed)?;
        let mcp = match may {
            May::Write if !agent.mcp.is_empty() => {
                let all = crate::mcp::servers(home).map_err(Trouble::for_good)?;
                let vault = self.hands.connector.vault();
                let given = Delivery::new(&agent.mcp, &all, vault);
                Some(given.map_err(Trouble::for_good)?)
            }
            _ => None,
        };
        let mut log = self.log()?;
        let prompt = format!("{}\n\n{prompt}", harness::host_note());
        let said = harness::run(harness::Job {
            agent: &agent,
            may,
            dir,
            prompt: &prompt,
            session: None,
            key: key.as_deref(),
            mcp: mcp.as_ref(),
            run_id: spiral_core::filled_values::ambient_run_id(),
            limit: LONGEST,
            log: &mut log,
            stop: self.work.stop,
        });
        said.map_err(Trouble::failed)
    }

    /// Where the step's program says what it does.
    pub(super) fn log(&self) -> Result<std::fs::File, Trouble> {
        let logs = self.work.folder.join("logs");
        let failed = |error: std::io::Error| Trouble::failed(error.to_string());
        std::fs::create_dir_all(&logs).map_err(failed)?;
        let log = logs.join(format!("{}-{}.log", self.work.step.id, self.work.round));
        std::fs::File::create(log).map_err(failed)
    }

    fn write_code(&self) -> Result<Outcome, Trouble> {
        let tree = self.tree()?;
        let before = self.value("commit").unwrap_or_else(|| tree.base.clone());
        let instructions = self.text("instructions");
        let prompt = work::coding(self.task(&instructions), self.work.missing, &self.remarks());
        let said = self.agent(May::Write, &tree.dir, &prompt)?;
        let spent = |trouble| with_tokens(trouble, said.tokens);
        let title = work::title(&self.work.about.prompt);
        tree.on_branch()
            .map_err(|why| spent(Trouble::for_good(why)))?;
        let kept = tree.keep(&title).and_then(|()| tree.onward(&title));
        kept.map_err(|why| spent(Trouble::failed(why)))?;
        let commit = tree.head().map_err(Trouble::failed)?;
        if commit == before {
            let why = format!("The agent changed nothing. It said: {}", first(&said.text));
            return Err(spent(Trouble::for_good(why)));
        }
        let mut out = self.of(&tree, &said)?;
        if self.work.step.text("output") == Some("draft-pr") || self.value("pr").is_some() {
            self.publish(&tree, &commit, &said.text, &mut out)
                .map_err(spent)?;
        }
        Ok(out)
    }

    /// Push the branch and have its pull request open.
    pub(super) fn publish(
        &self,
        tree: &Tree,
        commit: &str,
        text: &str,
        out: &mut Outcome,
    ) -> Result<(), Trouble> {
        let code = Code::of(self)?;
        code.push(tree, commit)?;
        let about = self.work.about;
        let mut body = text.trim().to_string();
        if let Some((_, number)) = self.issue() {
            body.push_str(&format!("\n\nCloses #{number}"));
        } else if let Some(item) = &about.item {
            body.push_str(&format!("\n\nFor {item}"));
        }
        body.push_str(&format!(
            "\n\nMade by the factory line `{}`, run `{}`.",
            about.line, about.id
        ));
        // The project's own template leads, as on its host's web page.
        if let Some(template) = tree.template(code.hub()) {
            body = format!("{}\n\n{body}", template.trim_end());
        }
        let pull = code.open(tree, &about.prompt, &body)?;
        told(out, &pull);
        Ok(())
    }

    fn of(&self, tree: &Tree, said: &Said) -> Result<Outcome, Trouble> {
        let files = tree.files().map_err(Trouble::failed)?;
        let mut out = Outcome {
            by: self.who(),
            tokens: said.tokens,
            ..Outcome::default()
        };
        let commit = tree.head().map_err(Trouble::failed)?;
        for (key, value) in [
            ("commit", commit),
            ("branch", tree.branch.clone()),
            ("files", files.len().to_string()),
            ("changed", files.join("\n")),
            ("summary", said.text.trim().to_string()),
        ] {
            out.values.insert(key.into(), value);
        }
        // The names alone; the run's trace keeps what a step put out.
        if !said.mcp.is_empty() {
            out.values.insert("mcp".into(), said.mcp.join(","));
        }
        Ok(out)
    }

    fn review(&self) -> Result<Outcome, Trouble> {
        let tree = self.tree()?;
        let diff = tree.diff().map_err(Trouble::failed)?;
        if diff.is_empty() {
            return Err(Trouble::for_good("There is no change to review."));
        }
        let commit = tree.head().map_err(Trouble::failed)?;
        let instructions = self.text("instructions");
        let prompt = work::review(self.task(&instructions), &work::shortened(&diff));
        let said = self.agent(May::Read, &tree.dir, &prompt)?;
        // It may only read. One that wrote all the same has judged another
        // change than the one that goes out.
        let clean = super::tree::git(
            &tree.dir,
            &["status", "--porcelain", "--ignore-submodules=dirty"],
        );
        let same = tree.head().is_ok_and(|now| now == commit);
        if !same || clean.is_ok_and(|text| !text.is_empty()) {
            let why = Trouble::for_good("The reviewer changed files. Its word does not count.");
            return Err(with_tokens(why, said.tokens));
        }
        let Some(verdict) = Verdict::read(&said.text) else {
            let why = format!(
                "The reviewer gave no verdict. It said: {}",
                first(&said.text)
            );
            return Err(with_tokens(Trouble::failed(why), said.tokens));
        };
        let mut out = Outcome {
            by: self.who(),
            tokens: said.tokens,
            ..Outcome::default()
        };
        out.values.insert("verdict".into(), verdict.word().into());
        out.values
            .insert("remarks".into(), verdict.remarks.join("\n"));
        out.values.insert("reviewed".into(), commit);
        out.facts.insert("review-approved".into(), verdict.approved);
        out.facts
            .insert("changes-requested".into(), !verdict.approved);
        Ok(out)
    }

    fn document(&self) -> Result<Outcome, Trouble> {
        let tree = self.tree()?;
        let diff = tree.diff().map_err(Trouble::failed)?;
        let instructions = self.text("instructions");
        let prompt = work::docs(self.task(&instructions), &work::shortened(&diff));
        let merged = self.merged();
        // Without a home for the code there is nobody to send it to.
        let homeless = self.work.about.code.is_empty();
        // The branch of a merged change is history: its documentation goes
        // out as a change of its own.
        let at = match &merged {
            Some(made) => {
                let onto = match homeless {
                    true => made.clone(),
                    false => Code::of(self)?.fetch(&tree)?,
                };
                let project = Path::new(&self.work.about.project);
                Tree::after(self.work.making, self.work.folder, project, &tree, &onto)?
            }
            None => tree,
        };
        // What the line knows of, not what lies here: an earlier try may
        // have written documentation that never went out.
        let before = match merged {
            Some(_) => at.base.clone(),
            None => self.value("commit").unwrap_or_else(|| at.base.clone()),
        };
        let said = self.agent(May::Write, &at.dir, &prompt)?;
        let spent = |trouble| with_tokens(trouble, said.tokens);
        let title = format!("docs: {}", work::title(&self.work.about.prompt));
        at.on_branch()
            .map_err(|why| spent(Trouble::for_good(why)))?;
        let kept = at.keep(&title).and_then(|()| at.onward(&title));
        kept.map_err(|why| spent(Trouble::failed(why)))?;
        let head = at.head().map_err(Trouble::failed)?;
        let changed = head != before;
        let mut out = self.of(&at, &said)?;
        if merged.is_some() {
            // What goes on in the line is still the merged change.
            out.values.remove("commit");
            out.values.remove("branch");
        }
        if changed && merged.is_some() && homeless {
            out.values.insert("docs-branch".into(), at.branch.clone());
        } else if changed && (merged.is_some() || self.value("pr").is_some()) {
            let mut sent = Outcome::default();
            self.publish(&at, &head, &said.text, &mut sent)
                .map_err(spent)?;
            let name = if merged.is_some() { "docs-pr" } else { "pr" };
            let of = |key: &str| sent.values.get(key).cloned().unwrap_or_default();
            out.values.insert(name.into(), of("pr"));
            out.values.insert("url".into(), of("url"));
        }
        out.facts.insert("docs-updated".into(), true);
        Ok(out)
    }

    // The code home.

    pub(super) fn outcome(&self, by: &str) -> Outcome {
        Outcome {
            by: by.into(),
            ..Outcome::default()
        }
    }

    fn draft(&self) -> Result<Outcome, Trouble> {
        let tree = self.tree()?;
        let mut out = self.outcome(&self.work.about.code);
        let words = self.value("summary").unwrap_or_default();
        // The code an earlier step recorded, not whatever lies there now.
        let commit = match self.value("commit") {
            Some(commit) => commit,
            None => tree.head().map_err(Trouble::failed)?,
        };
        self.publish(&tree, &commit, &words, &mut out)?;
        out.values.insert("commit".into(), commit);
        Ok(out)
    }

    fn docs(&self) -> Result<Outcome, Trouble> {
        let wrote = self.turns().find(|turn| self.block(turn) == "agent.docs");
        let Some(wrote) = wrote else {
            return Err(Trouble::for_good(
                "No step of this run wrote documentation.",
            ));
        };
        let mut out = self.outcome(&wrote.out.by);
        for key in ["changed", "files", "url", "docs-pr"] {
            if let Some(value) = wrote.out.values.get(key) {
                out.values.insert(key.into(), value.clone());
            }
        }
        Ok(out)
    }

    fn notes(&self) -> Result<Outcome, Trouble> {
        let subjects = self.tree()?.subjects().map_err(Trouble::failed)?;
        let mut notes = work::title(&self.work.about.prompt);
        if let Some(url) = self.value("url") {
            notes.push_str(&format!(" ({url})"));
        }
        notes.push('\n');
        for subject in subjects {
            notes.push_str(&format!("\n- {subject}"));
        }
        let mut out = self.outcome("spiral");
        out.values.insert("notes".into(), notes);
        Ok(out)
    }

    /// The commit the run's code stands at, and it must have gone out.
    pub(super) fn commit(&self) -> Result<String, Trouble> {
        self.value("commit")
            .ok_or_else(|| Trouble::for_good("No step of this run wrote code."))
    }

    /// How the checks stand, green only once they have been so for a while.
    fn settled(&self, commit: &str, checks: Checks) -> Result<Checks, Trouble> {
        let mut green = self
            .hands
            .green
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if checks != Checks::Green {
            green.remove(commit);
            return Ok(checks);
        }
        let since = *green.entry(commit.into()).or_insert_with(Instant::now);
        Ok(match since.elapsed() >= self.long(SETTLED) {
            true => Checks::Green,
            false => Checks::Pending,
        })
    }

    fn checks(&self) -> Result<Outcome, Trouble> {
        let commit = self.commit()?;
        let code = Code::of(self)?;
        let begun = Instant::now();
        let mut wait = 10;
        let mut again: Option<Rerun> = None;
        let kept = |error: std::io::Error| {
            Trouble::for_good(format!(
                "What was seen of the checks cannot be kept: {error}"
            ))
        };
        let mut watch = Watch::load(self.work.folder, &commit).map_err(kept)?;
        let mut unread = 0;
        loop {
            let listed = match code.checks(&commit) {
                Ok(listed) => listed,
                // A read that failed says nothing: what runs still runs.
                Err(Trouble::Failed {
                    for_good: false, ..
                }) if unread < UNREAD && begun.elapsed() <= self.long(CHECKS) => {
                    unread += 1;
                    self.pause(wait)?;
                    wait = (wait * 3 / 2).min(60);
                    continue;
                }
                Err(trouble) => return Err(trouble),
            };
            unread = 0;
            let stands = match &again {
                Some(again) => again.judge(&listed, self.long(NO_CHECKS)),
                None => stand(&listed),
            };
            // GitLab lists only the newest pipeline, which takes the place
            // of the one before.
            let missing = match code.hub() {
                true => {
                    let before = watch.clone();
                    let now = SystemTime::now().duration_since(UNIX_EPOCH);
                    let now = now.map_or(0, |since| since.as_millis() as u64);
                    let hold = self.long(NO_CHECKS).as_millis() as u64;
                    let missing = watch.observe(&listed, now, hold);
                    if watch != before {
                        watch.save(self.work.folder, &commit).map_err(kept)?;
                    }
                    missing
                }
                false => Default::default(),
            };
            if !missing.lost.is_empty() {
                return Err(Trouble::for_good(format!(
                    "These checks left the list before they ended: {}.",
                    missing.lost.join(", ")
                )));
            }
            let stands = match stands {
                Checks::Green | Checks::None if !missing.waiting.is_empty() => Checks::Pending,
                stands => stands,
            };
            let stands = self.settled(&commit, stands)?;
            // Read on every look, the first too: a branch that conflicts
            // may get no check at all.
            let (conflict, unread) = match self.conflict(&code, &commit)? {
                Look::Clear => (None, None),
                Look::Conflicts(why) => (Some(why), None),
                Look::Unread(why) => (None, Some(why)),
            };
            if let (Some(why), false) = (&conflict, matches!(stands, Checks::Red(_))) {
                return Err(Trouble::for_good(why.clone()));
            }
            // What a failure says of the conflicts, or of not looking.
            let also = |why: String| match conflict.as_ref().or(unread.as_ref()) {
                Some(more) => Trouble::for_good(format!("{why} {more}")),
                None => Trouble::for_good(why),
            };
            match stands {
                Checks::Green => {
                    let (connector, scope) = code.scope(For::Checks);
                    let settled = match code.hub() {
                        true => format!("{} checks of {commit} settled: green", watch.ended()),
                        false => format!("the checks of {commit} settled: green"),
                    };
                    (self.work.note)(connector, scope, &settled);
                    let mut out = self.outcome(&self.work.about.code);
                    out.values.insert("checked".into(), commit);
                    if let Some(unread) = unread {
                        out.values.insert("conflicts".into(), unread);
                    }
                    out.facts.insert("tests-green".into(), true);
                    return Ok(out);
                }
                Checks::Red(names) => {
                    let why = format!("These checks failed: {}.", names.join(", "));
                    // Once a step, and only where it can turn the gate green.
                    let foreign: Vec<&str> = listed
                        .iter()
                        .filter(|one| one.ending == Ending::Failed && one.workflow.is_none())
                        .map(|one| one.name.as_str())
                        .collect();
                    let may = again.is_none() && conflict.is_none() && code.may_rerun();
                    let running = listed.iter().any(|one| one.ending == Ending::Running);
                    match may {
                        // Its failure would stand whatever else passes.
                        true if !foreign.is_empty() => {
                            let kept = format!(
                                "Nothing was rerun: not a GitHub Actions job: {}.",
                                foreign.join(", ")
                            );
                            (self.work.note)(RERUN.0, RERUN.1, &kept);
                            return Err(also(format!("{why} {kept}")));
                        }
                        // A workflow that still runs refuses a rerun.
                        true if running && begun.elapsed() <= self.long(CHECKS) => {}
                        true => match self.rerun(&code, &listed)? {
                            (Some(asked), _) => again = Some(asked),
                            (None, kept) => return Err(also(format!("{why} {kept}"))),
                        },
                        false => return Err(also(why)),
                    }
                }
                Checks::None if begun.elapsed() > self.long(NO_CHECKS) => {
                    let why = format!("No check ran for {commit}. Without one nothing is green.");
                    return Err(also(why));
                }
                _ if begun.elapsed() > self.long(CHECKS) => {
                    return Err(also("The checks did not end in 3 hours.".into()));
                }
                _ => {}
            }
            self.pause(wait)?;
            wait = (wait * 3 / 2).min(60);
        }
    }

    /// Ask once for every failed workflow again, saying of each failed
    /// check what was decided. `None`, and why, when a failure would stand
    /// all the same.
    fn rerun(&self, code: &Code, listed: &[Checked]) -> Result<(Option<Rerun>, String), Trouble> {
        let failed = || listed.iter().filter(|one| one.ending == Ending::Failed);
        let workflows: BTreeSet<u64> = failed().filter_map(|one| one.workflow).collect();
        let mut refusals = BTreeMap::new();
        for workflow in workflows {
            match code.rerun(workflow) {
                Ok(()) => {}
                Err(Trouble::Stopped) => return Err(Trouble::Stopped),
                // One refusal leaves the others to be asked for.
                Err(why) => {
                    refusals.insert(workflow, said(why));
                }
            }
        }
        let mut kept = Vec::new();
        for one in failed() {
            let Some(why) = one.workflow.and_then(|workflow| refusals.get(&workflow)) else {
                let what = format!("rerun asked for check `{}`", one.name);
                (self.work.note)(RERUN.0, RERUN.1, &what);
                continue;
            };
            let what = format!("check `{}` was not rerun: {why}", one.name);
            (self.work.note)(RERUN.0, RERUN.1, &what);
            kept.push(what);
        }
        if !kept.is_empty() {
            return Ok((None, format!("The {}.", kept.join("; the "))));
        }
        let asked = Rerun {
            ids: failed().filter_map(|one| one.id).collect(),
            jobs: failed().map(job).collect(),
            asked: Instant::now(),
        };
        Ok((Some(asked), String::new()))
    }

    /// Whether the run's pull request conflicts at `commit`.
    fn conflict(&self, code: &Code, commit: &str) -> Result<Look, Trouble> {
        let (connector, scope) = code.scope(For::Pull);
        match self.may(connector, scope) {
            Err(Trouble::Blocked(lacks)) => {
                let lacks = lacks.join(", ");
                return Ok(Look::Unread(format!(
                    "Merge conflicts were not looked for: {lacks}."
                )));
            }
            other => other?,
        }
        let tree = self.tree()?;
        let read = code.pull(For::Pull, &tree.branch).and_then(|pull| {
            let Some(pull) = pull.filter(|one| one.open && one.head == commit) else {
                return Ok(None);
            };
            let base = code.conflict(&pull)?;
            Ok(base.map(|base| (pull.url, base)))
        });
        // What cannot be read is no conflict: the checks still decide, and
        // the host refuses a merge that conflicts.
        let (url, base) = match read {
            Err(Trouble::Stopped) => return Err(Trouble::Stopped),
            Ok(Some(found)) => found,
            _ => return Ok(Look::Clear),
        };
        // The agent merges what is here, and the run's base is as old as the
        // run. Without the newest one, the branch's name is all there is.
        let newest = code.fetch(&tree).ok();
        let newest = newest.filter(|commit| tree.found_newest(commit).is_ok());
        if (self.work.stop)() {
            return Err(Trouble::Stopped);
        }
        let merge = match newest {
            Some(newest) => format!("Merge {newest} (the newest {base})"),
            None => format!("Merge `{base}`"),
        };
        Ok(Look::Conflicts(format!(
            "The pull request {url} conflicts with `{base}`. {merge} into the branch and resolve the conflicts."
        )))
    }

    pub(super) fn long(&self, time: Duration) -> Duration {
        self.hands.second * u32::try_from(time.as_secs()).unwrap_or(u32::MAX)
    }

    fn pull(&self, code: &Code, used: For) -> Result<Pull, Trouble> {
        let branch = self.tree()?.branch;
        code.pull(used, &branch)?
            .ok_or_else(|| Trouble::for_good("The run has no open pull request."))
    }

    fn mark_ready(&self) -> Result<Outcome, Trouble> {
        let code = Code::of(self)?;
        let pull = self.pull(&code, For::Pull)?;
        code.mark_ready(&pull)?;
        // A pull request that is ready may get checks a draft did not.
        let green = self.hands.green.lock();
        green
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&pull.head);
        let mut out = self.outcome(&self.work.about.code);
        told(&mut out, &pull);
        Ok(out)
    }

    fn merge(&self) -> Result<Outcome, Trouble> {
        let commit = self.commit()?;
        let code = Code::of(self)?;
        let pull = self.pull(&code, For::Code)?;
        let mut made = pull.made.clone();
        // Also when somebody merged it by hand: what goes on from here must
        // be what this run knows.
        self.agreed(&commit)?;
        if pull.head != commit {
            let why = format!(
                "The pull request {} at {}, but this run knows {commit}.",
                if pull.merged { "was merged" } else { "stands" },
                pull.head
            );
            return Err(Trouble::for_good(why));
        }
        if !pull.merged {
            if pull.draft {
                let why = "The pull request is a draft. Put `gate.mark-ready` before the merge.";
                return Err(Trouble::for_good(why));
            }
            made = code.merge(&pull, &commit)?;
        }
        let mut out = self.outcome(&self.work.about.code);
        told(&mut out, &pull);
        out.values.insert("merged".into(), made);
        Ok(out)
    }

    /// No reviewer of this run may still ask for changes, and none may have
    /// read other code than what is merged.
    pub(super) fn agreed(&self, commit: &str) -> Result<(), Trouble> {
        for (place, step) in self.work.line.steps.iter().enumerate() {
            if step.block != "agent.review" {
                continue;
            }
            let Some(turn) = self.turns().find(|turn| turn.step == place) else {
                continue;
            };
            let value = |key: &str| turn.out.values.get(key).map(String::as_str);
            if value("verdict") != Some("approved") {
                let why = format!("`{}` still asks for changes.", step.id);
                return Err(Trouble::for_good(why));
            }
            if value("reviewed") != Some(commit) {
                let why = format!("`{}` read an older version of the code.", step.id);
                return Err(Trouble::for_good(why));
            }
        }
        Ok(())
    }

    fn release(&self) -> Result<Outcome, Trouble> {
        let code = Code::of(self)?;
        let Some(commit) = self.merged() else {
            return Err(Trouble::for_good(
                "Nothing was merged, so there is nothing to release.",
            ));
        };
        // The version is chosen once, so a second try finds the first.
        let note = self.work.folder.join("version");
        let failed = |error: std::io::Error| Trouble::failed(error.to_string());
        let next = |last: Option<&str>| -> Result<String, Trouble> {
            let version = next_version(last).map_err(Trouble::for_good)?;
            std::fs::write(&note, &version).map_err(failed)?;
            Ok(version)
        };
        let mut version = match std::fs::read_to_string(&note) {
            Ok(version) if !version.is_empty() => version,
            _ => next(code.latest()?.as_deref())?,
        };
        // A tag that stands at other code is somebody else's version.
        let mut looked = 0;
        while code.tagged(&version)?.is_some_and(|at| at != commit) {
            looked += 1;
            if looked == VERSIONS {
                let why = format!("The versions up to {version} are taken.");
                return Err(Trouble::for_good(why));
            }
            version = next(Some(&version))?;
        }
        let url = match code.released(&version)? {
            Some(url) => url,
            None => {
                let notes = self.value("notes").unwrap_or_default();
                code.release(&version, &commit, &notes)?
            }
        };
        // Another run may have made the tag in between.
        if code.tagged(&version)?.is_some_and(|at| at != commit) {
            let why = format!("The tag {version} stands at other code than this run merged.");
            return Err(Trouble::failed(why));
        }
        let mut out = self.outcome(&self.work.about.code);
        out.values.insert("version".into(), version);
        out.values.insert("url".into(), url);
        out.facts.insert("release-published".into(), true);
        Ok(out)
    }

    /// The issue at the project's own code home that the run is for.
    fn issue(&self) -> Option<(String, u64)> {
        let (repo, number) = self.work.about.item.as_deref()?.rsplit_once('#')?;
        let here = repo == self.work.about.repo;
        here.then_some((repo.to_string(), number.parse().ok()?))
    }

    fn at_home(&self) -> Result<Outcome, Trouble> {
        let code = Code::of(self)?;
        let action = self.work.step.text("action").unwrap_or("");
        let text = self.text("text").unwrap_or_default();
        let issue = self.issue().map(|(_, number)| number);
        let needed =
            || issue.ok_or_else(|| Trouble::for_good("The run is for no issue of this project."));
        if text.trim().is_empty() && action != "close-issue" {
            return Err(Trouble::for_good(format!("`{action}` needs a `text`.")));
        }
        match action {
            "comment" => {
                let pull = self.value("pr").and_then(|number| number.parse().ok());
                let issue = if pull.is_none() { needed()? } else { 0 };
                self.once(|| {
                    let sent = code.comment(pull, issue, &text);
                    sent.map_err(|trouble| (unknown(&trouble), trouble))
                })?;
            }
            "label" => code.label(needed()?, text.trim())?,
            _ => code.close(needed()?)?,
        }
        Ok(self.outcome(&self.work.about.code))
    }

    // Other services.

    fn slack(&self) -> Result<Outcome, Trouble> {
        let channel = self.text("channel").unwrap_or_default();
        let text = self.text("message").unwrap_or_default();
        let scope = ("slack", "slack-post");
        self.once(|| {
            let what = format!("post to {channel}");
            let ask = json!({ "channel": channel, "text": text });
            let answer = self.send(scope, &what, "POST", "/chat.postMessage", ask)?;
            // Slack says no with a 200.
            if answer["ok"].as_bool() == Some(true) {
                return Ok(());
            }
            let why = answer["error"].as_str().unwrap_or("no reason given");
            let key = [
                "invalid_auth",
                "token_revoked",
                "token_expired",
                "account_inactive",
            ];
            if key.contains(&why) {
                let _ = self.hands.connector.check(scope.0);
                return Err((false, Trouble::Blocked(vec!["Reconnect Slack".into()])));
            }
            Err((false, Trouble::for_good(format!("Slack: {why}"))))
        })?;
        let mut out = self.outcome("slack");
        out.facts.insert("slack-notified".into(), true);
        Ok(out)
    }

    fn item(&self, kind: &str) -> Result<&str, Trouble> {
        let item = self.work.about.item.as_deref();
        let key = item.and_then(|item| item.strip_prefix(kind)?.strip_prefix(':'));
        let fits = |key: &&str| {
            key.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        };
        key.filter(fits)
            .ok_or_else(|| Trouble::for_good(format!("The run is for no issue in {kind}.")))
    }

    fn jira(&self) -> Result<Outcome, Trouble> {
        let key = self.item("jira")?;
        let scope = ("jira", "jira-issues");
        if self.work.step.text("action") == Some("comment") {
            let text = self.text("text").unwrap_or_default();
            // Jira takes a document, and an empty line in it is refused.
            let lines = text.lines().filter(|line| !line.trim().is_empty());
            let lines: Vec<Value> = lines
                .map(|line| json!({ "type": "paragraph", "content": [{ "type": "text", "text": line }] }))
                .collect();
            if lines.is_empty() {
                return Err(Trouble::for_good("`comment` needs a `text`."));
            }
            let ask = json!({ "body": { "type": "doc", "version": 1, "content": lines } });
            self.once(|| {
                let path = format!("/issue/{key}/comment");
                self.send(scope, &format!("comment on {key}"), "POST", &path, ask)
                    .map(|_| ())
            })?;
            return Ok(self.outcome("jira"));
        }
        let to = self.text("to").unwrap_or_default();
        let path = format!("/issue/{key}/transitions");
        let found = self.read(scope, "read the issue's ways on", &path)?;
        let found = found.unwrap_or_default();
        let ways = found["transitions"].as_array().cloned().unwrap_or_default();
        let named = |name: &Value| {
            name.as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(&to))
        };
        let way = ways.iter().find(|one| named(&one["to"]["name"]));
        let way = way.or_else(|| ways.iter().find(|one| named(&one["name"])));
        let Some(way) = way else {
            // It may stand there already: then there is no way to it.
            let path = format!("/issue/{key}?fields=status");
            let now = self
                .read(scope, "read the issue", &path)?
                .unwrap_or_default();
            let now = now["fields"]["status"]["name"].as_str().unwrap_or("");
            if !to.is_empty() && now.eq_ignore_ascii_case(&to) {
                return Ok(self.outcome("jira"));
            }
            let why = format!("{key} cannot go from `{now}` to `{to}`.");
            return Err(Trouble::for_good(why));
        };
        let ask = json!({ "transition": { "id": way["id"] } });
        self.send(scope, &format!("move {key} to {to}"), "POST", &path, ask)
            .map_err(|(_, trouble)| trouble)?;
        Ok(self.outcome("jira"))
    }

    fn linear(&self) -> Result<Outcome, Trouble> {
        let key = self.item("linear")?;
        let scope = ("linear", "linear-issues");
        let ask = |what: &str, query: &str, given: Value| -> Sent<Value> {
            let body = json!({ "query": query, "variables": given });
            let answer = self.send(scope, what, "POST", "/graphql", body)?;
            match answer["errors"][0]["message"].as_str() {
                Some(why) => Err((false, Trouble::for_good(format!("Linear: {why}")))),
                None => Ok(answer["data"].clone()),
            }
        };
        let query =
            "query($id: String!) { issue(id: $id) { id team { states { nodes { id name } } } } }";
        let found = ask("read the issue", query, json!({ "id": key }));
        let found = found.map_err(|(_, trouble)| trouble)?;
        let issue = &found["issue"];
        if self.work.step.text("action") == Some("comment") {
            let text = self.text("text").unwrap_or_default();
            if text.trim().is_empty() {
                return Err(Trouble::for_good("`comment` needs a `text`."));
            }
            let query = "mutation($id: String!, $body: String!) { commentCreate(input: {issueId: $id, body: $body}) { success } }";
            let given = json!({ "id": issue["id"], "body": text });
            self.once(|| ask(&format!("comment on {key}"), query, given).map(|_| ()))?;
            return Ok(self.outcome("linear"));
        }
        let to = self.text("to").unwrap_or_default();
        let states = issue["team"]["states"]["nodes"].as_array();
        let state = states.into_iter().flatten().find(|one| {
            let name = one["name"].as_str();
            name.is_some_and(|name| name.eq_ignore_ascii_case(&to))
        });
        let Some(state) = state else {
            return Err(Trouble::for_good(format!(
                "{key}'s team has no state `{to}`."
            )));
        };
        let query = "mutation($id: String!, $state: String!) { issueUpdate(id: $id, input: {stateId: $state}) { success } }";
        let given = json!({ "id": issue["id"], "state": state["id"] });
        ask(&format!("move {key} to {to}"), query, given).map_err(|(_, trouble)| trouble)?;
        Ok(self.outcome("linear"))
    }
}

/// What a step that ran once leaves, so a second try has it too.
pub(super) trait Kept: Sized {
    /// Never empty: an empty mark is one of a step that was cut off.
    fn text(&self) -> String;
    fn back(text: &str) -> Option<Self>;
}

impl Kept for () {
    fn text(&self) -> String {
        "done".into()
    }
    fn back(text: &str) -> Option<()> {
        (text == "done").then_some(())
    }
}

impl Kept for Outcome {
    fn text(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "?".into())
    }
    fn back(text: &str) -> Option<Outcome> {
        serde_json::from_str(text).ok()
    }
}

/// Whether work that ended so may have been done all the same.
fn unknown(trouble: &Trouble) -> bool {
    matches!(
        trouble,
        Trouble::Failed {
            for_good: false,
            ..
        }
    )
}

/// A service's no, in its own words.
pub(super) fn refused(connector: &str, answer: &Response) -> Trouble {
    let name = manifests().iter().find(|one| one.id == connector);
    let name = name.map_or(connector, |one| &one.name);
    let said = answer.json();
    let words = [
        &said["errors"][0]["message"],
        &said["errorMessages"][0],
        &said["message"],
        &said["error"],
    ];
    let detail = words.iter().find_map(|one| one.as_str());
    // GitHub names the field in one and the reason in the other.
    let whole = said["message"].as_str().filter(|one| Some(*one) != detail);
    let words: Vec<&str> = whole.into_iter().chain(detail).collect();
    let why = match words.is_empty() {
        true => format!("{name} answered {}.", answer.status),
        false => format!("{name} answered {}: {}", answer.status, words.join(": ")),
    };
    let why = spiral_core::redact::redact(&why);
    match answer.status >= 500 || answer.status == 429 {
        true => Trouble::failed(why),
        false => Trouble::for_good(why),
    }
}

fn told(out: &mut Outcome, pull: &Pull) {
    out.values.insert("pr".into(), pull.number.to_string());
    out.values.insert("url".into(), pull.url.clone());
}

fn with_tokens(trouble: Trouble, spent: u64) -> Trouble {
    match trouble {
        Trouble::Failed { why, for_good, .. } => Trouble::Failed {
            why,
            for_good,
            tokens: spent,
        },
        other => other,
    }
}

/// The first words of an answer, for a message.
fn first(text: &str) -> String {
    let text = spiral_core::redact::redact(text.trim());
    match text.char_indices().nth(300) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}
