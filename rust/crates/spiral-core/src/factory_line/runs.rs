//! The runs a line can have, tried to see that none stops at a step whose
//! wait never ends.

use super::check::{Edge, Way};
use super::{Line, Step};
use crate::automation_yaml::Yaml;
use std::collections::BTreeSet;

/// How many times one step's runs are played before the search gives up. The
/// engine still says so when a wait cannot end.
const PLAYED: usize = 500;
/// A step on a loop with more ways out than this is not tried in every mix.
const MIXED: usize = 4;
/// A step's ways out are bits, and the last two are kept for its next step
/// and its failure.
const ROUTES: usize = 62;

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
    /// Per step: the arrows from it.
    from: Vec<Vec<usize>>,
    /// Per step: the ones that wait for it.
    waiting: Vec<Vec<usize>>,
}

/// What came of one run.
struct Played {
    reached: Vec<bool>,
    /// The steps whose waits ended.
    started: Vec<bool>,
    /// The ones that left proof.
    done: Vec<bool>,
    /// A step that has yet to pick its way out.
    open: Option<usize>,
}

/// The ways out each step takes in one run, as bits; `None` is not yet picked.
type Picks = Vec<Option<u64>>;

/// The name a step waits for, and the step whose failure made it so.
type Stop<'a> = (&'a str, Option<usize>);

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
                ways.extend(new.map(|at| vec![at]).take(ROUTES));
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
            out.push(ways);
        }
        let mut from = vec![Vec::new(); line.steps.len()];
        for (at, edge) in edges.iter().enumerate() {
            if let Some(step) = edge.from {
                from[step].push(at);
            }
        }
        let mut waiting = vec![Vec::new(); line.steps.len()];
        for (step, waits) in waits.iter().enumerate() {
            for by in waits.iter().flat_map(|wait| wait.by.iter()) {
                waiting[*by].push(step);
            }
        }
        Ways {
            line,
            waits,
            edges,
            out,
            fails,
            from,
            waiting,
        }
    }

    /// The steps the arrows `keep` lets through lead to from `from`, itself
    /// only when they come back to it.
    fn reach(&self, from: Vec<usize>, keep: impl Fn(usize) -> bool) -> BTreeSet<usize> {
        let mut reached = BTreeSet::new();
        let mut next = from;
        while let Some(step) = next.pop() {
            for at in self.from[step].iter().filter(|at| keep(**at)) {
                if let Some(to) = self.edges[*at].to.filter(|to| reached.insert(*to)) {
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

    /// The first of its waits that keeps `step` from starting.
    fn held(&self, step: usize, done: &[bool]) -> Option<usize> {
        let waits = &self.waits[step];
        let mut missing = waits
            .iter()
            .enumerate()
            .filter(|(_, wait)| !wait.by.iter().any(|by| done[*by]))
            .map(|(at, _)| at);
        let first = missing.next()?;
        let ended = waits.len() - 1 - missing.count();
        (ended < needed(&self.line.steps[step], waits.len())).then_some(first)
    }

    /// Play the line with these picks to where it can go no further, or to
    /// the first step that has yet to pick.
    fn play(&self, picks: &Picks) -> Played {
        let none = vec![false; self.line.steps.len()];
        let mut played = Played {
            reached: none.clone(),
            started: none.clone(),
            done: none,
            open: None,
        };
        let mut next = self.starts();
        while let Some(step) = next.pop() {
            played.reached[step] = true;
            if played.started[step] || self.held(step, &played.done).is_some() {
                continue;
            }
            played.started[step] = true;
            let Some(taken) = picks[step] else {
                played.open = Some(step);
                return played;
            };
            for (way, arrows) in self.out[step].iter().enumerate() {
                if taken & (1 << way) == 0 {
                    continue;
                }
                if self.fails[step] != Some(way) && !played.done[step] {
                    played.done[step] = true;
                    let waiting = self.waiting[step].iter().copied();
                    next.extend(waiting.filter(|step| played.reached[*step]));
                }
                next.extend(arrows.iter().filter_map(|at| self.edges[*at].to));
            }
        }
        played
    }

    /// How many arrows each step is from `goal`; too far when none lead there.
    fn far(&self, goal: usize) -> Vec<usize> {
        let mut far = vec![usize::MAX; self.line.steps.len()];
        far[goal] = 0;
        let mut next = std::collections::VecDeque::from([goal]);
        while let Some(step) = next.pop_front() {
            for from in self.edges.iter().filter(|edge| edge.to == Some(step)) {
                if let Some(from) = from.from.filter(|from| far[*from] == usize::MAX) {
                    far[from] = far[step] + 1;
                    next.push_back(from);
                }
            }
        }
        far
    }

    /// What `step` picks from, the plainest last, and of those the one that
    /// is nearest to the goal: they are played first.
    fn options(&self, step: usize, far: &[usize]) -> Vec<u64> {
        let ways = self.out[step].len();
        let mut options: Vec<u64> = (0..ways).map(|way| 1 << way).collect();
        if ways > 1 && self.led_back(step) {
            if ways <= MIXED {
                options.extend((1..1u64 << ways).filter(|mix| mix.count_ones() > 1));
            } else {
                options.push(u64::MAX >> (64 - ways));
            }
        }
        let near = |option: &u64| {
            let ways = self.out[step].iter().enumerate();
            let taken = ways.filter(|(way, _)| option & (1 << way) != 0);
            let to =
                taken.flat_map(|(_, arrows)| arrows.iter().filter_map(|at| self.edges[*at].to));
            to.map(|to| far[to]).min().unwrap_or(usize::MAX)
        };
        options.sort_by_cached_key(|option| std::cmp::Reverse((option.count_ones(), near(option))));
        options
    }

    fn led_back(&self, step: usize) -> bool {
        self.reach(vec![step], |_| true).contains(&step)
    }

    /// Whether the run takes this arrow.
    fn takes(&self, picks: &Picks, played: &Played, at: usize) -> bool {
        let Some(from) = self.edges[at].from else {
            return false;
        };
        let taken = picks[from].unwrap_or(0);
        let mut ways = self.out[from].iter().enumerate();
        played.started[from]
            && ways.any(|(way, arrows)| taken & (1 << way) != 0 && arrows.contains(&at))
    }

    /// Whether these picks are a run that comes to an end: no step goes round
    /// forever, and one that took more than one way was led back each time.
    fn ends(&self, picks: &Picks, played: &Played) -> bool {
        let taken = |at: usize| self.takes(picks, played, at);
        let last = |step: usize| {
            let mut out = self.from[step].iter().filter(|at| taken(**at)).peekable();
            !played.started[step]
                || out.peek().is_none()
                || out.any(|at| self.edges[*at].to.is_none())
        };
        (0..self.line.steps.len())
            .filter(|step| played.started[*step])
            .all(|step| {
                let step = &step;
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
    fn stops_at(&self, step: usize) -> Option<Stop<'a>> {
        let waits = &self.waits[step];
        let sure = waits.iter().filter(|wait| self.sure(step, wait)).count();
        if waits.is_empty() || sure >= needed(&self.line.steps[step], waits.len()) {
            return None;
        }
        let before = self.before(step);
        let far = self.far(step);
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
        // First every way out once, the rest going straight to the step. This
        // finds a wait that hangs on one choice, however many come after it.
        let straight: Picks = first
            .iter()
            .enumerate()
            .map(|(at, pick)| pick.or_else(|| self.options(at, &far).pop()))
            .collect();
        for at in (0..first.len()).filter(|at| first[*at].is_none()) {
            for option in self.options(at, &far) {
                let mut picks = straight.clone();
                picks[at] = Some(option);
                let stop = self.stop_in(step, &picks, &self.play(&picks));
                if stop.is_some() {
                    return stop;
                }
            }
        }
        // Then the ways out in every mix.
        let mut next = vec![first];
        for _ in 0..PLAYED {
            let picks = next.pop()?;
            let played = self.play(&picks);
            if let Some(open) = played.open {
                for option in self.options(open, &far) {
                    let mut picks = picks.clone();
                    picks[open] = Some(option);
                    next.push(picks);
                }
                continue;
            }
            let stop = self.stop_in(step, &picks, &played);
            if stop.is_some() {
                return stop;
            }
        }
        None
    }

    /// The same for one run that was played to its end.
    fn stop_in(&self, step: usize, picks: &Picks, played: &Played) -> Option<Stop<'a>> {
        let wait = self
            .held(step, &played.done)
            .filter(|_| played.reached[step] && self.ends(picks, played))?;
        let failed: Vec<usize> = (0..self.line.steps.len())
            .filter(|step| played.started[*step])
            .filter(|step| self.fails[*step].is_some_and(|way| picks[*step] == Some(1 << way)))
            .collect();
        if !failed.is_empty() {
            // The line itself stops where a step failed. Only what the
            // failure leads to has to go on.
            let led = self.reach(failed.clone(), |at| self.takes(picks, played, at));
            if !led.contains(&step) {
                return None;
            }
        }
        Some((self.waits[step][wait].name, failed.first().copied()))
    }
}
