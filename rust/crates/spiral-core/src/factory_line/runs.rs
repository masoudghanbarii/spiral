//! The runs a line can have, tried to see that none stops at a step whose
//! wait never ends.

use super::check::{Edge, Way};
use super::{Line, Step};
use crate::automation_yaml::Yaml;
use std::collections::BTreeSet;

/// How many times one step's runs are played before the search gives up. The
/// engine still says so when a wait cannot end.
const PLAYED: usize = 2_000;
/// A step on a loop with more ways out than this is not tried in every mix.
const MIXED: usize = 4;

/// What a step waits for: a name, and the steps that can answer to it.
pub(super) struct Wait<'a> {
    pub name: &'a str,
    pub by: Vec<usize>,
}

/// How many of its waits a step needs.
pub(super) fn needed(step: &Step, waits: usize) -> usize {
    match step.field("wait-for") {
        Some(Yaml::Int(count)) => usize::try_from(*count).unwrap_or(usize::MAX),
        Some(Yaml::Str(word)) if word == "any" => 1,
        _ => waits,
    }
}

/// A step some run waits at for good, what it waits for, and why.
pub(super) struct Stuck<'a> {
    pub step: usize,
    pub name: &'a str,
    pub why: String,
}

/// Every step some run stops at. A run picks one way out of each step it
/// comes to, more where a loop brings it back, and any step with an
/// `on-error` may fail.
pub(super) fn stuck<'a>(line: &'a Line, waits: &[Vec<Wait<'a>>], edges: &[Edge]) -> Vec<Stuck<'a>> {
    let mut found = Vec::new();
    let ways = Ways::of(line, waits, edges.to_vec());
    for step in 0..line.steps.len() {
        if let Some((name, failed)) = ways.stops_at(step) {
            let why = match failed {
                Some(failed) => format!(
                    "and when `{}` fails it never runs.",
                    line.steps[failed].id
                ),
                None => "and a run that goes another way never gets there. Use `after`, or a join with `wait-for: any`.".into(),
            };
            found.push(Stuck { step, name, why });
        }
    }
    // What undoes a step may be called as soon as that step is done.
    for (owner, step) in line.steps.iter().enumerate() {
        let undo = step.text("undo");
        let Some(undo) = undo.and_then(|id| line.steps.iter().position(|step| step.id == id))
        else {
            continue;
        };
        let mut cut: Vec<Edge> = edges
            .iter()
            .filter(|edge| edge.from != Some(owner) || edge.way == Way::Error)
            .cloned()
            .collect();
        cut.push(Edge {
            from: Some(owner),
            to: Some(undo),
            way: Way::Next,
        });
        let ways = Ways::of(line, waits, cut);
        for step in ways.led_to(undo) {
            if let Some((name, _)) = ways.stops_at(step) {
                let why = format!(
                    "and `{}` may have to be undone before that.",
                    line.steps[owner].id
                );
                found.push(Stuck { step, name, why });
            }
        }
    }
    found
}

/// The ways out of every step.
struct Ways<'a, 'w> {
    line: &'a Line,
    waits: &'w [Vec<Wait<'a>>],
    edges: Vec<Edge>,
    /// Per step: each way out, as the arrows a run takes together.
    out: Vec<Vec<Vec<usize>>>,
    /// Which way out is the one of a failure.
    fails: Vec<Option<usize>>,
}

/// What came of one run.
struct Played {
    /// The steps whose waits ended.
    started: BTreeSet<usize>,
    /// The ones left waiting, with the first name each waits for.
    held: Vec<(usize, usize)>,
    /// A step that has yet to pick its way out.
    open: Option<usize>,
}

/// The ways out each step takes in one run, as bits; `None` is not yet picked.
type Picks = Vec<Option<u64>>;

impl<'a, 'w> Ways<'a, 'w> {
    fn of(line: &'a Line, waits: &'w [Vec<Wait<'a>>], edges: Vec<Edge>) -> Self {
        let mut out: Vec<Vec<Vec<usize>>> = Vec::new();
        let mut fails = Vec::new();
        for (index, step) in line.steps.iter().enumerate() {
            let from_here = |fits: &dyn Fn(&Way) -> bool| -> Vec<usize> {
                let mine = edges.iter().enumerate();
                mine.filter(|(_, edge)| edge.from == Some(index) && fits(&edge.way))
                    .map(|(at, _)| at)
                    .collect()
            };
            let mut ways: Vec<Vec<usize>> = Vec::new();
            let routes = from_here(&|way| matches!(way, Way::Route(_)));
            if step.block == "flow.parallel" {
                ways.push(routes);
            } else {
                let mut seen = BTreeSet::new();
                let new = routes.into_iter().filter(|at| seen.insert(edges[*at].to));
                ways.extend(new.map(|at| vec![at]));
            }
            let next = from_here(&|way| *way == Way::Next);
            // The last step of a side path ends there.
            if !next.is_empty() || ways.is_empty() {
                ways.push(next);
            }
            let error = from_here(&|way| *way == Way::Error);
            fails.push((!error.is_empty()).then_some(ways.len()));
            if !error.is_empty() {
                ways.push(error);
            }
            // The picks are bits.
            ways.truncate(64);
            out.push(ways);
        }
        Ways {
            line,
            waits,
            edges,
            out,
            fails,
        }
    }

    /// The steps the arrows `keep` lets through lead to from `from`, itself
    /// only when they come back to it.
    fn reach(&self, from: Vec<usize>, keep: impl Fn(usize) -> bool) -> BTreeSet<usize> {
        let mut reached = BTreeSet::new();
        let mut next = from;
        while let Some(step) = next.pop() {
            for (at, edge) in self.edges.iter().enumerate() {
                if edge.from != Some(step) || !keep(at) {
                    continue;
                }
                if let Some(to) = edge.to.filter(|to| reached.insert(*to)) {
                    next.push(to);
                }
            }
        }
        reached
    }

    fn starts(&self) -> Vec<usize> {
        let first = self.edges.iter().filter(|edge| edge.from.is_none());
        first.filter_map(|edge| edge.to).collect()
    }

    fn led_to(&self, step: usize) -> BTreeSet<usize> {
        let mut led = self.reach(vec![step], |_| true);
        led.insert(step);
        led
    }

    /// Whether every way to `step` runs through an end of `wait`.
    fn sure(&self, step: usize, wait: &Wait) -> bool {
        let starts = self.starts();
        let keep = |at: usize| {
            let edge = &self.edges[at];
            edge.way == Way::Error || edge.from.is_none_or(|from| !wait.by.contains(&from))
        };
        !starts.contains(&step) && !self.reach(starts, keep).contains(&step)
    }

    /// The steps that have a say in whether `step` runs.
    fn before(&self, step: usize) -> BTreeSet<usize> {
        let mut before = BTreeSet::from([step]);
        let mut next = vec![step];
        while let Some(step) = next.pop() {
            let ways = self.edges.iter().filter(|edge| edge.to == Some(step));
            let waits = self.waits[step].iter().flat_map(|wait| wait.by.iter());
            for from in ways.filter_map(|edge| edge.from).chain(waits.copied()) {
                if before.insert(from) {
                    next.push(from);
                }
            }
        }
        before
    }

    /// Play the line with these picks to where it can go no further.
    fn play(&self, picks: &Picks) -> Played {
        let mut played = Played {
            started: self.starts().into_iter().collect(),
            held: Vec::new(),
            open: None,
        };
        let mut reached = std::mem::take(&mut played.started);
        let mut done: BTreeSet<usize> = BTreeSet::new();
        loop {
            let mut moved = false;
            played.held.clear();
            for step in reached.clone() {
                if played.started.contains(&step) {
                    continue;
                }
                let waits = &self.waits[step];
                let mut missing = waits
                    .iter()
                    .enumerate()
                    .filter(|(_, wait)| !wait.by.iter().any(|by| done.contains(by)))
                    .map(|(at, _)| at);
                let first = missing.next();
                let count = first.iter().count() + missing.count();
                if let Some(first) = first
                    .filter(|_| waits.len() - count < needed(&self.line.steps[step], waits.len()))
                {
                    played.held.push((step, first));
                    continue;
                }
                moved = true;
                played.started.insert(step);
                let Some(taken) = picks[step] else {
                    played.open = Some(step);
                    continue;
                };
                for (way, arrows) in self.out[step].iter().enumerate() {
                    if taken & (1 << way) == 0 {
                        continue;
                    }
                    if self.fails[step] != Some(way) {
                        done.insert(step);
                    }
                    reached.extend(arrows.iter().filter_map(|at| self.edges[*at].to));
                }
            }
            if !moved {
                return played;
            }
        }
    }

    /// What `step` picks from, the plainest last: those are played first.
    fn options(&self, step: usize) -> Vec<u64> {
        let ways = self.out[step].len();
        let mut options: Vec<u64> = (0..ways).map(|way| 1 << way).collect();
        if ways > 1 && self.led_back(step) {
            if ways <= MIXED {
                options.extend((1..1u64 << ways).filter(|mix| mix.count_ones() > 1));
            } else {
                options.push(u64::MAX >> (64 - ways));
            }
        }
        options.sort_by_key(|option| std::cmp::Reverse(option.count_ones()));
        options
    }

    fn led_back(&self, step: usize) -> bool {
        self.reach(vec![step], |_| true).contains(&step)
    }

    /// Whether these picks are a run that comes to an end: no step goes round
    /// forever, and one that took more than one way was led back each time.
    fn ends(&self, picks: &Picks, played: &Played) -> bool {
        let taken = |at: usize| {
            let Some(from) = self.edges[at].from else {
                return false;
            };
            let taken = picks[from].unwrap_or(0);
            let mut ways = self.out[from].iter().enumerate();
            played.started.contains(&from)
                && ways.any(|(way, arrows)| taken & (1 << way) != 0 && arrows.contains(&at))
        };
        let last = |step: usize| {
            let mut out = (0..self.edges.len())
                .filter(|at| self.edges[*at].from == Some(step) && taken(*at))
                .peekable();
            !played.started.contains(&step)
                || out.peek().is_none()
                || out.any(|at| self.edges[at].to.is_none())
        };
        played.started.iter().all(|step| {
            let round = self.reach(vec![*step], taken);
            if !last(*step) && !round.iter().any(|step| last(*step)) {
                return false;
            }
            let ways = self.out[*step].iter().enumerate();
            let onward = ways
                .filter(|(way, _)| picks[*step].unwrap_or(0) & (1 << way) != 0)
                .filter(|(_, arrows)| {
                    let to = arrows.iter().filter_map(|at| self.edges[*at].to).collect();
                    let back = |to: &Vec<usize>| {
                        to.contains(step) || self.reach(to.clone(), taken).contains(step)
                    };
                    !back(&to)
                });
            onward.count() <= 1
        })
    }

    /// The name `step` waits for in a run where it never comes, and the step
    /// whose failure made it so.
    fn stops_at(&self, step: usize) -> Option<(&'a str, Option<usize>)> {
        let waits = &self.waits[step];
        let sure = waits.iter().filter(|wait| self.sure(step, wait)).count();
        if waits.is_empty() || sure >= needed(&self.line.steps[step], waits.len()) {
            return None;
        }
        let before = self.before(step);
        // What has no say, and what has one way out, is picked already.
        let first: Picks = (0..self.line.steps.len())
            .map(
                |step| match (before.contains(&step), self.out[step].len()) {
                    (false, _) => Some(0),
                    (true, 1) => Some(1),
                    _ => None,
                },
            )
            .collect();
        let mut next = vec![first];
        for _ in 0..PLAYED {
            let picks = next.pop()?;
            let played = self.play(&picks);
            if let Some(open) = played.open {
                for option in self.options(open) {
                    let mut picks = picks.clone();
                    picks[open] = Some(option);
                    next.push(picks);
                }
                continue;
            }
            let held = played.held.iter().find(|(held, _)| *held == step);
            let Some((_, wait)) = held.filter(|_| self.ends(&picks, &played)) else {
                continue;
            };
            let failed: Vec<usize> = played
                .started
                .iter()
                .copied()
                .filter(|step| self.fails[*step].is_some_and(|way| picks[*step] == Some(1 << way)))
                .collect();
            if !failed.is_empty() {
                // The line itself stops where a step failed. Only what the
                // failure leads to has to go on.
                let mut without = picks.clone();
                for step in &failed {
                    without[*step] = Some(0);
                }
                let line = self.play(&without);
                if line.held.iter().any(|(held, _)| *held == step) {
                    continue;
                }
            }
            return Some((waits[*wait].name, failed.first().copied()));
        }
        None
    }
}
