//! What a line does next (issue #3998). The run is its events, in the order
//! they happened: [`next`] reads them and says what to do now. It keeps
//! nothing of its own, so a restart goes on where the run was, and the same
//! events always give the same answer.
//!
//! A run moves by tokens. A step that ends sends one along each arrow it
//! takes; a step starts when a token is there and all it waits for has come.
//! A token that comes back to a step it came through starts the next round of
//! it, and what was proven since the last round counts no more. A token that
//! comes from another branch to a step that already ran changes nothing.
//!
//! No model is asked here (ADR-0004 point 5).

use super::check::{self, Edge, Way};
use super::evidence::{self, Clause, Op};
use super::runs::needed;
use super::{blocks, Line, Step};
use crate::automation_yaml::Yaml;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const DAY: u64 = 86_400;
/// How often a step past the point of no return is tried again.
const FORWARD: usize = 3;
/// What is proven of one state of the code, and says nothing of the next.
const OF_CODE: [&str; 4] = [
    "tests-green",
    "ci-green",
    "review-approved",
    "changes-requested",
];
const FIRST_PAUSE: u64 = 30;

/// Something that happened, and when, in seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub at: u64,
    #[serde(flatten)]
    pub what: What,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "did", rename_all = "kebab-case")]
pub enum What {
    /// A trigger started the run; `delivery` is what makes it this one.
    Began {
        delivery: String,
    },
    Started {
        step: String,
        round: u32,
        /// The step this one takes back, in a run that failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undoes: Option<String>,
    },
    Done {
        step: String,
        round: u32,
        #[serde(flatten)]
        out: Outcome,
        /// Where a step that names its ways out sent the run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<Vec<String>>,
    },
    Failed {
        step: String,
        round: u32,
        why: String,
        /// Trying again would not help.
        #[serde(default)]
        for_good: bool,
        /// What the work cost all the same.
        #[serde(default, skip_serializing_if = "is_zero")]
        tokens: u64,
    },
    /// One part of a step that runs another line.
    Part {
        step: String,
        round: u32,
        part: usize,
        /// Empty when it went well.
        why: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        tokens: u64,
    },
    /// Proof from outside the line.
    Proven {
        fact: String,
        holds: bool,
        by: String,
    },
    /// An event some step may wait for.
    Heard {
        event: String,
    },
    /// A person lets a criterion go.
    Waived {
        criterion: String,
        who: String,
        why: String,
    },
    /// The Done gate sent the run back, with what was missing.
    Returned {
        to: String,
        missing: Vec<String>,
    },
    Ended {
        how: How,
        why: String,
    },
}

/// What a step left behind.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    /// Who did it: an agent, a connector, a person.
    #[serde(default)]
    pub by: String,
    /// What a question may ask: `verdict: approved`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, String>,
    /// The facts it proved or disproved.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: BTreeMap<String, bool>,
    #[serde(default)]
    pub tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum How {
    Done,
    Failed,
    Stopped,
}

/// What to do now.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    /// Write this down first, then ask again.
    Write(What),
    /// Do the block's work, unless it is being done.
    Work {
        step: usize,
        round: u32,
        /// What the Done gate or a loop found missing last time.
        missing: Vec<String>,
    },
    /// Run another line, for one item of a list or for none.
    RunLine {
        step: usize,
        round: u32,
        part: usize,
        item: Option<String>,
    },
    /// Ask this person.
    Ask {
        step: usize,
        round: u32,
        who: String,
    },
    /// Find out whether this holds.
    Prove(String),
    /// Nothing before this moment.
    Sleep(u64),
}

/// How one time through a step stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Done,
    Failed,
    /// Its round was over before it ended. What it brings no longer counts.
    Dropped,
}

/// One time through a step.
#[derive(Debug, Clone)]
pub struct Turn {
    pub step: usize,
    pub round: u32,
    pub state: State,
    pub since: u64,
    pub ended: Option<u64>,
    pub why: String,
    pub out: Outcome,
    /// The turn this one takes back.
    pub undoes: Option<usize>,
    /// The turns that led here.
    past: BTreeSet<usize>,
    /// Its proof is of an earlier round.
    stale: bool,
    missing: Vec<String>,
    parts: BTreeMap<usize, String>,
    /// Which turn it was to end, counted over the run.
    order: Option<usize>,
    /// How many events had been heard when it ended.
    heard: usize,
}

/// Something that leads to a step and has not started it.
#[derive(Debug, Clone)]
struct Token {
    to: usize,
    past: BTreeSet<usize>,
    /// When it came.
    came: u64,
    /// Not before this.
    from: u64,
    missing: Vec<String>,
}

#[derive(Debug, Clone)]
struct Proof {
    holds: bool,
    by: String,
    turn: Option<usize>,
}

/// How a criterion of the Done gate stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// Proven, and by whom.
    Met(String),
    Waived {
        who: String,
        why: String,
    },
    /// Not proven yet.
    Open,
    /// Proven false.
    Not,
    /// Only the one whose work it is says so.
    OwnWord(String),
}

impl Standing {
    pub fn holds(&self) -> bool {
        matches!(self, Standing::Met(_) | Standing::Waived { .. })
    }
}

/// A run, read from its events.
pub struct Run<'a> {
    line: &'a Line,
    edges: Vec<Edge>,
    pub turns: Vec<Turn>,
    tokens: Vec<Token>,
    proof: BTreeMap<String, Proof>,
    heard: Vec<String>,
    /// How many turns have ended.
    over: usize,
    waived: BTreeMap<String, (String, String)>,
    /// The Done gate was reached, and when last.
    at_done: Option<u64>,
    done_past: BTreeSet<usize>,
    /// How often each step sent the run back.
    backs: BTreeMap<Option<usize>, usize>,
    /// Failures nothing took over.
    open_failures: Vec<usize>,
    /// Who wrote the code.
    authors: BTreeSet<String>,
    began: Option<u64>,
    pub ended: Option<(How, String)>,
}

/// What a run on `line` does next. A line that has problems does not run.
pub fn next(line: &Line, events: &[Event], now: u64) -> Vec<Act> {
    Run::of(line, events).next(now)
}

impl<'a> Run<'a> {
    pub fn of(line: &'a Line, events: &[Event]) -> Run<'a> {
        let mut run = Run {
            line,
            edges: check::edges(line),
            turns: Vec::new(),
            tokens: Vec::new(),
            proof: BTreeMap::new(),
            heard: Vec::new(),
            over: 0,
            waived: BTreeMap::new(),
            at_done: None,
            done_past: BTreeSet::new(),
            backs: BTreeMap::new(),
            open_failures: Vec::new(),
            authors: BTreeSet::new(),
            began: None,
            ended: None,
        };
        for event in events {
            run.take(event);
        }
        run
    }

    fn place(&self, id: &str) -> Option<usize> {
        self.line.steps.iter().position(|step| step.id == id)
    }

    fn turn(&self, step: &str, round: u32) -> Option<usize> {
        let step = self.place(step)?;
        let mut turns = self.turns.iter();
        turns.rposition(|turn| turn.step == step && turn.round == round)
    }

    pub fn steps(&self) -> &[Step] {
        &self.line.steps
    }

    /// A step's id.
    pub fn id(&self, step: usize) -> &str {
        &self.line.steps[step].id
    }

    /// The last time through a step.
    pub fn last(&self, step: usize) -> Option<&Turn> {
        self.turns.iter().rfind(|turn| turn.step == step)
    }

    /// How a step stands: its last time through, unless a loop has since
    /// sent the run back past it.
    pub fn stands(&self, step: usize) -> Option<State> {
        let last = self.last(step).filter(|turn| !turn.stale);
        last.map(|turn| turn.state)
    }

    fn take(&mut self, event: &Event) {
        // What comes after the end changes nothing.
        if self.ended.is_some() {
            return;
        }
        let at = event.at;
        match &event.what {
            What::Began { .. } if self.began.is_none() => {
                self.began = Some(at);
                self.send(None, |edge| edge.way != Way::Error, at, 0);
            }
            What::Began { .. } => {}
            What::Started {
                step,
                round,
                undoes,
            } => self.start(step, *round, undoes.as_deref(), at),
            What::Done {
                step,
                round,
                out,
                to,
            } => {
                let Some(turn) = self.running(step, *round) else {
                    // What cannot be taken back was done all the same.
                    let late = self.turn(step, *round);
                    let late = late.filter(|turn| self.turns[*turn].state == State::Dropped);
                    if let Some(turn) = late {
                        self.turns[turn].out.tokens = out.tokens;
                        if is_pivot(&self.line.steps[self.turns[turn].step]) {
                            self.end(turn, State::Done, at);
                        }
                    }
                    return;
                };
                self.end(turn, State::Done, at);
                // What its parts cost is told already.
                let parts = self.turns[turn].out.tokens;
                self.turns[turn].out = out.clone();
                self.turns[turn].out.tokens += parts;
                self.finish(turn, to.as_deref(), at);
            }
            What::Failed {
                step,
                round,
                why,
                for_good,
                tokens,
            } => {
                let Some(turn) = self.running(step, *round) else {
                    return;
                };
                self.end(turn, State::Failed, at);
                self.turns[turn].out.tokens += tokens;
                self.turns[turn].why = why.clone();
                if self.turns[turn].undoes.is_none() {
                    self.fail(turn, *for_good, at);
                }
            }
            What::Part {
                step,
                round,
                part,
                why,
                tokens,
            } => {
                if let Some(turn) = self.running(step, *round) {
                    self.turns[turn].parts.insert(*part, why.clone());
                    self.turns[turn].out.tokens += tokens;
                }
            }
            What::Proven { fact, holds, by } => {
                self.prove(fact, *holds, by, None);
            }
            What::Heard { event } => self.heard.push(event.clone()),
            What::Waived {
                criterion,
                who,
                why,
            } => {
                if self.may_waive(criterion, who, why).is_ok() {
                    let waiver = (who.clone(), why.clone());
                    self.waived.insert(criterion.clone(), waiver);
                }
            }
            What::Returned { to, missing } => {
                if let Some(to) = self.place(to) {
                    *self.backs.entry(None).or_default() += 1;
                    self.at_done = None;
                    self.tokens.push(Token {
                        to,
                        past: (0..self.turns.len()).collect(),
                        came: at,
                        from: at,
                        missing: missing.clone(),
                    });
                }
            }
            What::Ended { how, why } => self.ended = Some((*how, why.clone())),
        }
    }

    fn end(&mut self, turn: usize, state: State, at: u64) {
        let turn = &mut self.turns[turn];
        turn.state = state;
        turn.ended = Some(at);
        turn.order = Some(self.over);
        turn.heard = self.heard.len();
        self.over += 1;
    }

    fn running(&self, step: &str, round: u32) -> Option<usize> {
        self.turn(step, round)
            .filter(|turn| self.turns[*turn].state == State::Running)
    }

    fn start(&mut self, step: &str, round: u32, undoes: Option<&str>, at: u64) {
        // The same start told twice is one.
        if self.turn(step, round).is_some() {
            return;
        }
        let Some(step) = self.place(step) else {
            return;
        };
        let undoes = undoes.and_then(|id| self.place(id)).and_then(|owner| {
            let mut turns = self.turns.iter();
            turns.rposition(|turn| turn.step == owner && turn.undoes.is_none())
        });
        let mut past = BTreeSet::new();
        let mut missing = Vec::new();
        if undoes.is_none() {
            let (mine, rest): (Vec<Token>, Vec<Token>) = std::mem::take(&mut self.tokens)
                .into_iter()
                .partition(|token| token.to == step);
            self.tokens = rest;
            for token in mine {
                past.extend(token.past);
                missing.extend(token.missing);
            }
            for name in self.waits(step) {
                past.extend(self.answer(&name).into_iter().flat_map(|turn| {
                    let mut all = self.turns[turn].past.clone();
                    all.insert(turn);
                    all
                }));
            }
            self.renew(step, &past, at);
        }
        self.turns.push(Turn {
            step,
            round,
            state: State::Running,
            since: at,
            ended: None,
            why: String::new(),
            out: Outcome::default(),
            undoes,
            past,
            stale: false,
            missing,
            parts: BTreeMap::new(),
            order: None,
            heard: 0,
        });
    }

    /// A step that comes round again makes old what came of its last turn:
    /// its proof, the work still under way, and where that was to lead.
    fn renew(&mut self, step: usize, past: &BTreeSet<usize>, at: u64) {
        let last = self
            .turns
            .iter()
            .rposition(|turn| turn.step == step && turn.undoes.is_none());
        let Some(last) = last.filter(|last| past.contains(last) && !self.turns[*last].stale) else {
            return;
        };
        for index in 0..self.turns.len() {
            if index == last || self.turns[index].past.contains(&last) {
                self.turns[index].stale = true;
                if self.turns[index].state == State::Running {
                    self.end(index, State::Dropped, at);
                }
            }
        }
        self.tokens.retain(|token| !token.past.contains(&last));
        if self.done_past.contains(&last) {
            self.at_done = None;
            self.done_past.clear();
        }
        let turns = &self.turns;
        self.proof
            .retain(|_, proof| proof.turn.is_some_and(|turn| !turns[turn].stale));
    }

    fn prove(&mut self, fact: &str, holds: bool, by: &str, turn: Option<usize>) {
        let by = by.to_string();
        self.proof
            .insert(fact.to_string(), Proof { holds, by, turn });
    }

    fn finish(&mut self, turn: usize, to: Option<&[String]>, at: u64) {
        let (step, out) = (self.turns[turn].step, self.turns[turn].out.clone());
        if self.turns[turn].undoes.is_some() {
            return;
        }
        let line = self.line;
        if line.steps[step].block == "agent.coding" {
            self.authors.insert(out.by.clone());
        }
        let commit = |turn: &Turn| turn.out.values.get("commit").cloned();
        let mut earlier = self.turns.iter().enumerate().rev();
        let earlier = earlier.find_map(|(at, one)| commit(one).filter(|_| at != turn));
        let new = out.values.get("commit").is_some_and(|new| {
            // Whichever block wrote it.
            earlier.is_some_and(|earlier| earlier != *new)
        });
        if new || line.steps[step].block == "agent.coding" {
            // New code: what was proven of the old counts no more, and
            // neither does what a person let go.
            self.proof
                .retain(|fact, proof| proof.turn.is_some() && !OF_CODE.contains(&fact.as_str()));
            self.waived.clear();
        }
        if let Some(made) = check::makes(&line.steps[step]) {
            self.prove(made, true, &out.by, Some(turn));
        }
        for (fact, holds) in &out.facts {
            self.prove(fact, *holds, &out.by, Some(turn));
        }
        match to {
            None => self.send(Some(turn), |edge| edge.way == Way::Next, at, 0),
            Some(to) => {
                let goes = |edge: &Edge| {
                    let target = edge.to.map(|to| line.steps[to].id.as_str());
                    matches!(edge.way, Way::Route(_))
                        && to.iter().any(|id| id == target.unwrap_or(check::DONE))
                };
                let pause = self.pause(step);
                self.send(Some(turn), goes, at, pause);
            }
        }
    }

    /// How long a loop waits before it goes back.
    fn pause(&self, step: usize) -> u64 {
        let backoff = self.line.steps[step].text("backoff");
        let first = backoff.and_then(check::span_seconds).unwrap_or(0);
        let times = self.backs.get(&Some(step)).copied().unwrap_or(0);
        doubled(first, times)
    }

    /// Send the run along the arrows from here that `takes` picks. A way back
    /// waits for `pause`. Every circle comes past here, so its limit counts
    /// whatever kind of step closes it: at the limit that step fails.
    fn send(&mut self, turn: Option<usize>, takes: impl Fn(&Edge) -> bool, at: u64, pause: u64) {
        let from = turn.map(|turn| self.turns[turn].step);
        let mut past = turn.map_or_else(BTreeSet::new, |turn| self.turns[turn].past.clone());
        past.extend(turn);
        let mut seen = BTreeSet::new();
        let ways: Vec<Option<usize>> = self
            .edges
            .iter()
            .filter(|edge| edge.from == from && takes(edge) && seen.insert(edge.to))
            .map(|edge| edge.to)
            .collect();
        let mut back = ways
            .iter()
            .flatten()
            .filter(|to| self.goes_back(**to, &past));
        if let Some(limit) = back.find_map(|to| self.spent(from, *to, at)) {
            if let Some(turn) = turn {
                self.turns[turn].why = format!("The limit of {limit} is reached.");
                self.fail(turn, true, at);
            }
            return;
        }
        let mut went_back = false;
        for to in ways {
            let Some(to) = to else {
                self.at_done = Some(at);
                self.done_past.extend(past.iter().copied());
                continue;
            };
            let back = self.goes_back(to, &past);
            went_back |= back;
            let ran = self
                .turns
                .iter()
                .any(|turn| turn.step == to && turn.undoes.is_none() && !turn.stale);
            // Another branch was here first.
            if ran && !back {
                continue;
            }
            self.tokens.push(Token {
                to,
                past: past.clone(),
                came: at,
                from: if back { at.saturating_add(pause) } else { at },
                missing: Vec::new(),
            });
        }
        if went_back {
            *self.backs.entry(from).or_default() += 1;
        }
    }

    /// Whether a way to `to` closes a circle.
    fn goes_back(&self, to: usize, past: &BTreeSet<usize>) -> bool {
        past.iter().any(|turn| {
            let turn = &self.turns[*turn];
            turn.step == to && !turn.stale
        })
    }

    fn fail(&mut self, turn: usize, for_good: bool, at: u64) {
        let step = self.turns[turn].step;
        let mut past = self.turns[turn].past.clone();
        past.insert(turn);
        let ways: Vec<Option<usize>> = self
            .edges
            .iter()
            .filter(|edge| edge.from == Some(step) && edge.way == Way::Error)
            .map(|edge| edge.to)
            .collect();
        let over = ways
            .iter()
            .flatten()
            .any(|to| self.goes_back(*to, &past) && self.spent(Some(step), *to, at).is_some());
        if !ways.is_empty() && !over {
            return self.send(Some(turn), |edge| edge.way == Way::Error, at, 0);
        }
        // Past the point of no return there is no way back: try again.
        let mine = self.turns.iter().rev().filter(|other| other.step == step);
        let failed = mine
            .take_while(|other| other.state == State::Failed)
            .count();
        if !for_good && self.pivot().is_some() && failed <= FORWARD {
            self.tokens.push(Token {
                to: step,
                past: self.turns[turn].past.clone(),
                came: at,
                from: at.saturating_add(doubled(FIRST_PAUSE, failed.saturating_sub(1))),
                missing: Vec::new(),
            });
            return;
        }
        self.open_failures.push(turn);
    }

    /// The last thing done that cannot be taken back.
    pub fn pivot(&self) -> Option<usize> {
        let done = (0..self.turns.len()).filter(|turn| {
            let turn = &self.turns[*turn];
            turn.state == State::Done
                && turn.undoes.is_none()
                && is_pivot(&self.line.steps[turn.step])
        });
        done.max_by_key(|turn| self.turns[*turn].order)
    }

    /// Why a way back to `to` is no longer open: its limit is reached.
    fn spent(&self, from: Option<usize>, to: usize, now: u64) -> Option<String> {
        let own = from.and_then(|from| self.line.steps[from].field("limits"));
        let file = self.line.entry("limits");
        let some = self.line.steps.iter().find_map(|step| step.field("limits"));
        let limits = own.or(file).or(some)?;
        let count = |key: &str| match limits.get(key) {
            Some(Yaml::Int(count)) => u64::try_from(*count).ok(),
            _ => None,
        };
        let backs = self.backs.get(&from).copied().unwrap_or(0) as u64;
        let first = self.turns.iter().position(|turn| turn.step == to)?;
        let since = self.turns[first].since;
        let tokens: u64 = self.turns[first..].iter().map(|turn| turn.out.tokens).sum();
        // The first round is one of them.
        match (count("rounds"), count("tokens"), count("minutes")) {
            (Some(most), _, _) if backs + 1 >= most => Some(format!("{most} rounds")),
            (_, Some(most), _) if tokens >= most => Some(format!("{most} tokens")),
            (_, _, Some(most)) if now.saturating_sub(since) >= most * 60 => {
                Some(format!("{most} minutes"))
            }
            _ => None,
        }
    }

    /// The names a step waits for.
    fn waits(&self, step: usize) -> Vec<String> {
        let step = &self.line.steps[step];
        let names = step.words("requires").into_iter().chain(step.text("on"));
        names.map(str::to_string).collect()
    }

    /// The turn that answers to a name, a step's or a product's.
    fn answer(&self, name: &str) -> Option<usize> {
        match self.place(name) {
            Some(step) => self.turns.iter().rposition(|turn| {
                turn.step == step
                    && turn.state == State::Done
                    && !turn.stale
                    && turn.undoes.is_none()
            }),
            None => self.proof.get(name).filter(|proof| proof.holds)?.turn,
        }
    }

    fn has(&self, name: &str) -> bool {
        match self.place(name) {
            Some(_) => self.answer(name).is_some(),
            None => self.proof.get(name).is_some_and(|proof| proof.holds),
        }
    }

    /// Whether only something outside the line can answer to this name.
    fn outside(&self, name: &str) -> bool {
        self.place(name).is_none()
            && blocks::FACTS.contains(&name)
            && !self
                .line
                .steps
                .iter()
                .any(|step| check::makes(step) == Some(name))
    }

    /// What a question says now; an unknown fact is named instead.
    fn asks(&self, text: &str) -> Result<bool, String> {
        let Ok(question) = evidence::question(text) else {
            return Ok(false);
        };
        let mut all = true;
        for clause in question {
            all &= match clause {
                Clause::Fact { name, holds } => match self.proof.get(&name) {
                    Some(proof) => proof.holds == holds,
                    None if self.outside(&name) => return Err(name),
                    None => !holds,
                },
                Clause::Compare {
                    step,
                    field,
                    op,
                    value,
                } => self
                    .recorded(&step, &field)
                    .is_some_and(|found| compare(found, op, &value)),
            };
        }
        Ok(all)
    }

    fn recorded(&self, step: &str, field: &str) -> Option<&str> {
        let turn = self.answer(step)?;
        self.turns[turn].out.values.get(field).map(String::as_str)
    }

    /// The steps at work now, by id, each in a word.
    pub fn doing(&self) -> BTreeMap<String, String> {
        let on = self.turns.iter();
        let on = on.filter(|turn| turn.state == State::Running);
        on.map(|turn| {
            let step = &self.line.steps[turn.step];
            let word = match (turn.undoes, step.block.as_str()) {
                (Some(_), _) => "taking back".into(),
                (_, "agent.coding") => "building".into(),
                (_, "agent.review") => "reviewing".into(),
                (_, "agent.docs") => "writing".into(),
                (_, "gate.ci") => "checking".into(),
                (_, "integration.merge") => "merging".into(),
                (_, "integration.release") => "releasing".into(),
                (_, "flow.approval") => {
                    format!("asks {}", step.text("who").unwrap_or("owner"))
                }
                (_, "flow.wait") => "waiting".into(),
                _ => "running".into(),
            };
            (step.id.clone(), word)
        })
        .collect()
    }

    /// A value written `step.field`, as a step's words may hold it in
    /// `{{ }}`.
    pub fn filled(&self, text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some((before, after)) = rest.split_once("{{") {
            let Some((name, behind)) = after.split_once("}}") else {
                break;
            };
            out.push_str(before);
            let found = evidence::recorded(name.trim())
                .and_then(|(step, field)| self.recorded(step, field));
            out.push_str(found.unwrap_or(""));
            rest = behind;
        }
        out.push_str(rest);
        out
    }

    /// The criteria that only a person can still see to: nothing else is on,
    /// and no proof will come.
    pub fn wants_word(&self, now: u64) -> Vec<String> {
        let only_waits = |act: &Act| matches!(act, Act::Prove(_) | Act::Sleep(_));
        let on = self.turns.iter().any(|turn| turn.state == State::Running);
        if on || self.at_done.is_none() || !self.next(now).iter().all(only_waits) {
            return Vec::new();
        }
        let all = self.criteria().into_iter();
        let stuck = all.filter(|(_, how)| matches!(how, Standing::Not | Standing::OwnWord(_)));
        stuck.map(|(name, _)| name).collect()
    }

    /// Each criterion of the Done gate, and how it stands.
    pub fn criteria(&self) -> Vec<(String, Standing)> {
        let done = self.line.entry("done");
        let all = done
            .and_then(|done| done.get("criteria"))
            .and_then(Yaml::as_seq);
        let all = all.into_iter().flatten();
        all.filter_map(|one| {
            let (name, when) = match one {
                Yaml::Str(name) => (name.as_str(), None),
                other => (
                    other.get("name").and_then(Yaml::as_str)?,
                    other.get("when").and_then(Yaml::as_str),
                ),
            };
            let standing = match (self.waived.get(name), when) {
                (Some((who, why)), _) => Standing::Waived {
                    who: who.clone(),
                    why: why.clone(),
                },
                (None, Some(when)) => match self.asks(when) {
                    Ok(true) => Standing::Met(self.witness(when)),
                    Ok(false) => Standing::Not,
                    Err(_) => Standing::Open,
                },
                (None, None) => match self.proof.get(name) {
                    Some(proof) if !proof.holds => Standing::Not,
                    Some(proof) => Standing::Met(proof.by.clone()),
                    None => Standing::Open,
                },
            };
            let own = |by: &str| by.is_empty() || self.authors.contains(by);
            Some((
                name.to_string(),
                match standing {
                    Standing::Met(by) if own(&by) => Standing::OwnWord(by),
                    other => other,
                },
            ))
        })
        .collect()
    }

    /// Whose word a question rests on: the writer's own if any part is.
    fn witness(&self, when: &str) -> String {
        let question = evidence::question(when).unwrap_or_default();
        let by: Vec<&str> = question
            .iter()
            .filter_map(|clause| match clause {
                Clause::Fact { name, .. } => Some(self.proof.get(name)?.by.as_str()),
                Clause::Compare { step, .. } => {
                    Some(self.turns[self.answer(step)?].out.by.as_str())
                }
            })
            .collect();
        let own = by.iter().find(|by| self.authors.contains(**by));
        own.or(by.first()).copied().unwrap_or("").to_string()
    }

    /// Whether this person may let a criterion go, or why not.
    pub fn may_waive(&self, criterion: &str, who: &str, why: &str) -> Result<(), String> {
        if !self.line.criteria().contains(&criterion) {
            return Err(format!("`{criterion}` is not one of this line's criteria."));
        }
        if who.trim().is_empty() || self.is_agent(who) {
            return Err("Only a named person can waive a criterion.".into());
        }
        match why.trim().is_empty() {
            true => Err("Say why it is waived.".into()),
            false => Ok(()),
        }
    }

    /// Whether this name is of someone at work in the line, not a person.
    fn is_agent(&self, who: &str) -> bool {
        self.authors.contains(who)
            || self
                .line
                .steps
                .iter()
                .any(|step| step.text("agent") == Some(who))
    }

    /// A person's answer to a step that asks for one.
    /// `round` is the one they were asked about.
    pub fn answered(&self, step: &str, round: u32, who: &str, yes: bool) -> Result<What, String> {
        let place = self.place(step);
        let asked = place.and_then(|place| self.line.steps[place].text("who"));
        let turn = place
            .and_then(|place| self.last(place))
            .filter(|turn| turn.state == State::Running && turn.undoes.is_none())
            .filter(|turn| turn.round == round);
        let (Some(asked), Some(_)) = (asked, turn) else {
            return Err(format!("`{step}` is not waiting for an answer."));
        };
        if who.trim().is_empty() || self.is_agent(who) {
            return Err("Only a named person can answer.".into());
        }
        if asked != "owner" && !asked.eq_ignore_ascii_case(who) {
            return Err(format!("`{step}` asks {asked}, not {who}."));
        }
        let step = step.to_string();
        Ok(match yes {
            true => What::Done {
                step,
                round,
                out: Outcome {
                    by: who.to_string(),
                    values: [("verdict".to_string(), "approved".to_string())].into(),
                    ..Outcome::default()
                },
                to: None,
            },
            false => What::Failed {
                step,
                round,
                why: format!("{who} said no."),
                for_good: true,
                tokens: 0,
            },
        })
    }

    pub fn next(&self, now: u64) -> Vec<Act> {
        if self.began.is_none() || self.ended.is_some() {
            return Vec::new();
        }
        let mut now_on = Pending::default();
        for (index, turn) in self.turns.iter().enumerate() {
            if turn.state == State::Running {
                self.go_on(index, now, &mut now_on);
            }
        }
        let failing = !self.open_failures.is_empty();
        // What is written now may be a failure, and then nothing new starts.
        if !failing && now_on.write.is_empty() {
            self.start_ready(now, &mut now_on);
        }
        if !now_on.acts.is_empty() || !now_on.write.is_empty() || now_on.wake.is_some() {
            return now_on.out(now);
        }
        // Nothing runs, and nothing will by itself.
        if failing {
            return vec![Act::Write(self.unwind())];
        }
        match self.at_done {
            Some(since) => self.gate(since, now),
            None => vec![Act::Write(self.unwind())],
        }
    }

    fn failed(&self, turn: usize, why: String) -> What {
        let turn = &self.turns[turn];
        What::Failed {
            step: self.line.steps[turn.step].id.clone(),
            round: turn.round,
            why,
            for_good: true,
            tokens: 0,
        }
    }

    fn done(&self, turn: usize, to: Option<Vec<String>>) -> What {
        let turn = &self.turns[turn];
        What::Done {
            step: self.line.steps[turn.step].id.clone(),
            round: turn.round,
            out: Outcome {
                by: "spiral".into(),
                ..Outcome::default()
            },
            to,
        }
    }

    /// What a step that has started needs.
    fn go_on(&self, index: usize, now: u64, on: &mut Pending) {
        let turn = &self.turns[index];
        let step = &self.line.steps[turn.step];
        let over = |key: &str| {
            let limit = step.text(key).and_then(check::span_seconds)?;
            Some(turn.since.saturating_add(limit))
        };
        let (place, round) = (turn.step, turn.round);
        match step.block.as_str() {
            "flow.condition" | "flow.switch" | "flow.loop" => match self.choose(place) {
                Err(fact) => {
                    let end = turn.since.saturating_add(DAY);
                    match now >= end {
                        true => {
                            on.write(self.failed(index, format!("Nothing says whether `{fact}`.")))
                        }
                        false => on.prove(fact, end),
                    }
                }
                Ok(to) => {
                    let mut past = turn.past.clone();
                    past.insert(index);
                    let target = self.place(&to);
                    let back = target.filter(|target| self.goes_back(*target, &past));
                    let spent = back.and_then(|to| self.spent(Some(place), to, now));
                    on.write(match spent {
                        Some(limit) => {
                            self.failed(index, format!("The limit of {limit} is reached."))
                        }
                        None => self.done(index, Some(vec![to])),
                    });
                }
            },
            "flow.parallel" => {
                let to = step.words("branches").into_iter().map(str::to_string);
                on.write(self.done(index, Some(to.collect())));
            }
            "flow.error-handler" => {
                let to = step.text("then").unwrap_or(check::DONE).to_string();
                on.write(self.done(index, Some(vec![to])));
            }
            "flow.join" => on.write(self.done(index, None)),
            "flow.wait" => match (over("for"), step.text("event")) {
                (Some(end), _) if now >= end => on.write(self.done(index, None)),
                (Some(end), _) => on.wake(end),
                (None, Some(event)) => {
                    // What came while an earlier step ran counts too, but
                    // not what let this step pass before.
                    let earlier = self.turns[..index].iter().rfind(|one| one.step == place);
                    let used = earlier.map_or(0, |one| one.heard);
                    let end = over("timeout").unwrap_or(turn.since.saturating_add(DAY));
                    if self.heard[used..].iter().any(|name| name == event) {
                        on.write(self.done(index, None));
                    } else if now >= end {
                        on.write(self.failed(index, format!("`{event}` did not come in time.")));
                    } else {
                        on.wake(end);
                    }
                }
                (None, None) => on.write(self.done(index, None)),
            },
            "flow.approval" => match over("timeout") {
                Some(end) if now >= end => {
                    on.write(self.failed(index, "Nobody answered in time.".into()));
                }
                end => {
                    if let Some(end) = end {
                        on.wake(end);
                    }
                    on.acts.push(Act::Ask {
                        step: place,
                        round,
                        who: step.text("who").unwrap_or("owner").to_string(),
                    });
                }
            },
            "flow.sub-line" => self.parts(index, vec![None], 1, on),
            "flow.for-each" => {
                let count = |key: &str| match step.field(key) {
                    Some(Yaml::Int(count)) => usize::try_from(*count).unwrap_or(1),
                    _ => 1,
                };
                let named = step.text("items").and_then(evidence::recorded);
                let found = named.and_then(|(step, field)| self.recorded(step, field));
                let Some(found) = found else {
                    let named = step.text("items").unwrap_or("");
                    return on.write(self.failed(index, format!("`{named}` was not recorded.")));
                };
                let items = listed(found);
                let most = count("at-most");
                match items.len() > most {
                    true => on.write(self.failed(
                        index,
                        format!("{} items are more than `at-most: {most}`.", items.len()),
                    )),
                    false => {
                        let items = items.into_iter().map(Some).collect();
                        self.parts(index, items, count("together"), on);
                    }
                }
            }
            _ => on.acts.push(Act::Work {
                step: place,
                round,
                missing: turn.missing.clone(),
            }),
        }
    }

    /// The runs of another line a step is made of.
    fn parts(&self, index: usize, items: Vec<Option<String>>, together: usize, on: &mut Pending) {
        let turn = &self.turns[index];
        let bad = turn.parts.values().find(|why| !why.is_empty());
        if let Some(why) = bad {
            return on.write(self.failed(index, why.clone()));
        }
        if turn.parts.len() >= items.len() {
            return on.write(self.done(index, None));
        }
        let open = items.into_iter().enumerate();
        let open = open.filter(|(part, _)| !turn.parts.contains_key(part));
        for (part, item) in open.take(together.max(1)) {
            on.acts.push(Act::RunLine {
                step: turn.step,
                round: turn.round,
                part,
                item,
            });
        }
    }

    /// Where a step that asks sends the run, or the fact nobody has told.
    fn choose(&self, place: usize) -> Result<String, String> {
        let step = &self.line.steps[place];
        let goes = |key: &str| step.text(key).unwrap_or(check::DONE).to_string();
        match step.block.as_str() {
            "flow.condition" => {
                let when = step.text("when").unwrap_or(&step.id);
                Ok(goes(if self.asks(when)? { "yes" } else { "no" }))
            }
            "flow.loop" => {
                let until = self.asks(step.text("until").unwrap_or(""))?;
                Ok(goes(if until { "then" } else { "back-to" }))
            }
            _ => {
                let named = step.text("value").and_then(evidence::recorded);
                let found = named.and_then(|(step, field)| self.recorded(step, field));
                let to = found.and_then(|found| step.field("cases")?.get(found)?.as_str());
                Ok(to.map_or_else(|| goes("otherwise"), str::to_string))
            }
        }
    }

    fn start_ready(&self, now: u64, on: &mut Pending) {
        let mut seen = BTreeSet::new();
        let mut held = Vec::new();
        for token in &self.tokens {
            if !seen.insert(token.to) {
                continue;
            }
            let from = self.tokens.iter().filter(|other| other.to == token.to);
            let from = from.map(|other| other.from).min().unwrap_or(now);
            if from > now {
                on.wake(from);
                continue;
            }
            // One turn of a step at a time.
            if self
                .last(token.to)
                .is_some_and(|turn| turn.state == State::Running)
            {
                continue;
            }
            let step = &self.line.steps[token.to];
            let waits = self.waits(token.to);
            let open: Vec<&String> = waits.iter().filter(|name| !self.has(name)).collect();
            if waits.len() - open.len() >= needed(step, waits.len()) {
                on.write(self.started(token.to, None));
                continue;
            }
            let outside = open.iter().find(|name| self.outside(name));
            let end = token.came.saturating_add(DAY);
            match outside {
                Some(fact) if now < end => on.prove(fact.to_string(), end),
                _ => held.push((token.to, open.first().map(|name| name.to_string()))),
            }
        }
        // Whatever could still answer has ended: so must the wait.
        if on.acts.is_empty() && on.write.is_empty() && on.wake.is_none() && self.at_done.is_none()
        {
            if let Some((step, Some(name))) = held.first() {
                on.write(self.started(*step, None));
                on.write(What::Failed {
                    step: self.line.steps[*step].id.clone(),
                    round: self.round(*step),
                    why: format!("It waits for `{name}`, which can no longer come."),
                    for_good: true,
                    tokens: 0,
                });
            }
        }
    }

    fn round(&self, step: usize) -> u32 {
        let last = self.turns.iter().filter(|turn| turn.step == step);
        last.map(|turn| turn.round).max().unwrap_or(0) + 1
    }

    fn started(&self, step: usize, undoes: Option<usize>) -> What {
        What::Started {
            step: self.line.steps[step].id.clone(),
            round: self.round(step),
            undoes: undoes.map(|owner| self.line.steps[owner].id.clone()),
        }
    }

    /// A run that will not get there takes back what it can, last thing
    /// first, and then ends. What stands behind a point of no return stays.
    fn unwind(&self) -> What {
        let pivot = self.pivot().and_then(|turn| self.turns[turn].order);
        let undone: BTreeSet<usize> = self
            .turns
            .iter()
            .filter_map(|turn| turn.undoes)
            .map(|turn| self.turns[turn].step)
            .collect();
        // What had ended before it was part of what went out.
        let mut after: Vec<&Turn> = self.turns.iter().collect();
        after.retain(|turn| turn.order > pivot);
        after.sort_by_key(|turn| std::cmp::Reverse(turn.order));
        for turn in after {
            let undo = self.line.steps[turn.step].text("undo");
            let undo = undo.and_then(|id| self.place(id));
            if let Some(undo) = undo.filter(|_| turn.undoes.is_none()) {
                if !undone.contains(&turn.step) {
                    return self.started(undo, Some(turn.step));
                }
            }
        }
        let left = self
            .turns
            .iter()
            .filter(|turn| turn.undoes.is_some() && turn.state == State::Failed);
        let left: Vec<&str> = left
            .map(|turn| self.line.steps[turn.step].id.as_str())
            .collect();
        let failed = self.open_failures.last().copied().or_else(|| {
            let mut turns = self.turns.iter();
            turns.rposition(|turn| turn.state == State::Failed && turn.undoes.is_none())
        });
        let mut why = match failed.map(|turn| &self.turns[turn]) {
            Some(turn) => format!("`{}` failed: {}", self.line.steps[turn.step].id, turn.why),
            None => "The run came to no end.".into(),
        };
        if !left.is_empty() {
            why.push_str(&format!(" Not taken back: {}.", left.join(", ")));
        }
        What::Ended {
            how: How::Failed,
            why,
        }
    }

    /// The Done gate: every criterion holds, or the run is not done.
    fn gate(&self, since: u64, now: u64) -> Vec<Act> {
        let criteria = self.criteria();
        let open: Vec<&(String, Standing)> =
            criteria.iter().filter(|(_, how)| !how.holds()).collect();
        if open.is_empty() {
            return vec![Act::Write(What::Ended {
                how: How::Done,
                why: format!("{0}/{0} criteria hold.", criteria.len()),
            })];
        }
        let missing: Vec<String> = open.iter().map(|(name, _)| name.clone()).collect();
        let not = open.iter().any(|(_, how)| *how == Standing::Not);
        // What failed goes back to the one who can put it right.
        let writer = self
            .done_past
            .iter()
            .rev()
            .find(|turn| self.line.steps[self.turns[**turn].step].block == "agent.coding");
        if let Some(writer) = writer.filter(|_| not) {
            let step = self.turns[*writer].step;
            let bounded = self.line.entry("limits").is_some();
            // What is merged or released is not written again.
            if bounded && self.pivot().is_none() && self.spent(None, step, now).is_none() {
                return vec![Act::Write(What::Returned {
                    to: self.line.steps[step].id.clone(),
                    missing,
                })];
            }
        }
        let end = since.saturating_add(DAY);
        if now >= end {
            let held = criteria.len() - open.len();
            return vec![Act::Write(What::Ended {
                how: How::Failed,
                why: format!(
                    "{held}/{} criteria hold. Missing: {}.",
                    criteria.len(),
                    missing.join(", ")
                ),
            })];
        }
        let mut acts: Vec<Act> = open
            .iter()
            .filter(|(name, how)| *how != Standing::Not && blocks::FACTS.contains(&name.as_str()))
            .map(|(name, _)| Act::Prove(name.clone()))
            .collect();
        acts.push(Act::Sleep(end));
        acts
    }
}

/// What [`Run::next`] has found so far.
#[derive(Default)]
struct Pending {
    write: Vec<What>,
    acts: Vec<Act>,
    wake: Option<u64>,
}

impl Pending {
    fn write(&mut self, what: What) {
        self.write.push(what);
    }

    fn wake(&mut self, at: u64) {
        self.wake = Some(self.wake.map_or(at, |wake| wake.min(at)));
    }

    fn prove(&mut self, fact: String, end: u64) {
        let act = Act::Prove(fact);
        if !self.acts.contains(&act) {
            self.acts.push(act);
        }
        self.wake(end);
    }

    /// A decision is written before anything else is done.
    fn out(self, now: u64) -> Vec<Act> {
        if !self.write.is_empty() {
            return self.write.into_iter().map(Act::Write).collect();
        }
        let mut acts = self.acts;
        acts.extend(self.wake.map(|wake| Act::Sleep(wake.max(now))));
        acts
    }
}

/// Whether what this step does cannot be taken back.
pub fn is_pivot(step: &Step) -> bool {
    matches!(
        step.block.as_str(),
        "integration.merge" | "integration.release" | "local.git"
    )
}

/// `first`, doubled so many times; never more than a day.
fn doubled(first: u64, times: usize) -> u64 {
    let factor = 1u64 << times.min(20);
    first.saturating_mul(factor).min(DAY)
}

fn compare(found: &str, op: Op, value: &str) -> bool {
    let numbers = found.parse::<f64>().ok().zip(value.parse::<f64>().ok());
    match (op, numbers) {
        // By its letters: version 1.10 is not 1.1.
        (Op::Is, _) => found == value,
        (Op::IsNot, _) => found != value,
        (Op::AtLeast, Some((a, b))) => a >= b,
        (Op::AtMost, Some((a, b))) => a <= b,
        (Op::Above, Some((a, b))) => a > b,
        (Op::Below, Some((a, b))) => a < b,
        (_, None) => false,
    }
}

/// The items of a recorded list: a JSON list, or one on each line.
fn listed(text: &str) -> Vec<String> {
    if let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(text) {
        let items = items.into_iter().map(|item| match item {
            serde_json::Value::String(words) => words,
            other => other.to_string(),
        });
        return items.collect();
    }
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    lines.map(str::to_string).collect()
}

fn is_zero(count: &u64) -> bool {
    *count == 0
}
