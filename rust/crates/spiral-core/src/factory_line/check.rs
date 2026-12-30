//! What makes a line safe to run. Everything found is reported at once, on
//! its line, so a person fixes a file in one pass.

use super::blocks::{self, Block, Field, Kind, FACTS, TRIGGERS};
use super::runs::{self, needed, Wait};
use super::{evidence, hidden, is_name, triggers, Line, Problem, Step, VERSION};
use crate::automation_yaml::Yaml;
use crate::credential_scopes::is_credential_env_name;
use std::collections::BTreeSet;

/// The place a run ends; a route may name it, no step may be called it.
pub const DONE: &str = "done";
pub(super) const MAX_ROUNDS: i64 = 50;
pub(super) const MAX_TOKENS: i64 = 1_000_000_000;
pub(super) const MAX_MINUTES: i64 = 10_080;
/// What a line may say outside its steps.
pub const HEAD: [&str; 8] = [
    "version", "name", "template", "trigger", "limits", "steps", "done", "layout",
];

/// Why the run goes from one step to the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Way {
    /// The next step of the file, or a step that names this one.
    Next,
    /// A way out by its name: `yes`, `no`, `then`, a branch or a case.
    Route(String),
    /// Only when the step fails.
    Error,
}

/// One arrow of the line. `None` is the trigger at the start, and the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub from: Option<usize>,
    pub to: Option<usize>,
    pub way: Way,
}

/// Read and check a file in one go: the line, or everything wrong with it.
pub fn read(text: &str) -> Result<Line, Vec<Problem>> {
    let mut problems = secrets_in(text);
    match super::parse(text) {
        Ok(line) => {
            problems.extend(check(&line));
            match problems.is_empty() {
                true => Ok(line),
                false => Err(problems),
            }
        }
        Err(more) => {
            problems.extend(more);
            Err(problems)
        }
    }
}

/// Text that looks like a secret, comments included: a file in Git is no
/// place for one. The message never repeats what it found.
fn secrets_in(text: &str) -> Vec<Problem> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| hidden(line) != *line)
        .map(|(index, _)| {
            Problem::new(
                Some(index + 1),
                "This looks like a secret. Remove it, replace the key at its provider, and name a `scope:` instead.",
            )
        })
        .collect()
}

pub fn check(line: &Line) -> Vec<Problem> {
    let mut problems = Vec::new();
    head(line, &mut problems);
    for (index, step) in line.steps.iter().enumerate() {
        one_step(line, index, step, &mut problems);
    }
    // Arrows between steps that do not exist would only repeat the above.
    if problems.is_empty() {
        shape(line, &mut problems);
    }
    problems
}

fn head(line: &Line, problems: &mut Vec<Problem>) {
    let mut say = |message: String| problems.push(Problem::new(None, message));
    match line.entry("version") {
        Some(Yaml::Int(VERSION)) => {}
        Some(_) => say(format!("`version` must be {VERSION}.")),
        None => say(format!("Add `version: {VERSION}`.")),
    }
    if !is_name(line.name()) {
        say("`name` must be small letters, digits and dashes: `standard-ship`.".into());
    }
    if let Some(template) = line.entry("template") {
        let known = template
            .as_str()
            .is_some_and(|text| text == "own" || text.strip_prefix("shared/").is_some_and(is_name));
        if !known {
            say("`template` must be `own` or `shared/<name>`.".into());
        }
    }
    for (key, _) in &line.head {
        if !HEAD.contains(&key.as_str()) {
            say(unknown(key, &HEAD.join(", ")));
        }
    }
    if let Some(limits) = line.entry("limits") {
        if let Err(message) = limits_of(limits) {
            say(message);
        }
    }
    if line.steps.is_empty() {
        say("Add at least one step.".into());
    }
    let triggers = line.triggers();
    if triggers.is_empty() {
        say("Add a `trigger` with a `type`.".into());
    }
    for trigger in triggers {
        for message in trigger_problems(trigger) {
            say(message);
        }
    }
    if let Some(layout) = line.entry(super::canvas::LAYOUT) {
        let pair = |at: &Yaml| matches!(at, Yaml::Seq(at) if matches!(at.as_slice(), [Yaml::Int(_), Yaml::Int(_)]));
        if !matches!(layout, Yaml::Map(cards) if cards.iter().all(|(_, at)| pair(at))) {
            say("`layout` maps a card to where it stands: `build: [240, 40]`.".into());
        }
    }
    if let Some(done) = line.entry(DONE) {
        for message in done_problems(line, done) {
            say(message);
        }
    }
}

fn trigger_problems(trigger: &Yaml) -> Vec<String> {
    let kind = trigger.get("type").and_then(Yaml::as_str).unwrap_or("");
    let Some(known) = blocks::trigger(kind) else {
        let kinds: Vec<&str> = TRIGGERS.iter().map(|trigger| trigger.id).collect();
        return vec![format!(
            "A trigger's `type` is one of {}.",
            kinds.join(", ")
        )];
    };
    let entries = trigger.as_map().map(Vec::as_slice).unwrap_or_default();
    let mut found: Vec<String> = Vec::new();
    for (key, value) in entries.iter().filter(|(key, _)| key != "type") {
        match known.fields.iter().find(|field| field.name == key) {
            Some(field) => found.extend(value_problem(field, value)),
            None => found.push(unknown(key, &names(known.fields))),
        }
    }
    for field in known.fields.iter().filter(|field| field.required) {
        if trigger.get(field.name).is_none() {
            found.push(format!("The `{kind}` trigger needs `{}`.", field.name));
        }
    }
    if let Some(event) = trigger.get("event").and_then(Yaml::as_str) {
        found.extend(triggers::open_to_anyone(event));
    }
    if let Some(cron) = trigger.get("cron").and_then(Yaml::as_str) {
        found.extend(triggers::Cron::parse(cron).err());
    }
    found
}

fn done_problems(line: &Line, done: &Yaml) -> Vec<String> {
    let mut found = Vec::new();
    let Some(entries) = done.as_map() else {
        return vec!["`done` needs `criteria`.".into()];
    };
    for (key, _) in entries.iter().filter(|(key, _)| key != "criteria") {
        found.push(unknown(key, "criteria"));
    }
    let criteria = done.get("criteria").and_then(Yaml::as_seq);
    let Some(criteria) = criteria.filter(|criteria| !criteria.is_empty()) else {
        found.push("`done` needs at least one of its `criteria`.".into());
        return found;
    };
    let mut seen = BTreeSet::new();
    for criterion in criteria {
        let name = match criterion {
            Yaml::Str(name) => {
                if !FACTS.contains(&name.as_str()) {
                    found.push(format!(
                        "Spiral cannot prove `{name}` by itself. Write `name` and the `when` that proves it, or use one of {}.",
                        FACTS.join(", ")
                    ));
                }
                name.as_str()
            }
            Yaml::Map(entries) => {
                let when = criterion.get("when").and_then(Yaml::as_str).unwrap_or("");
                asked(line, when, &mut |message| found.push(message));
                for (key, _) in entries {
                    if !["name", "when"].contains(&key.as_str()) {
                        found.push(unknown(key, "name, when"));
                    }
                }
                criterion.get("name").and_then(Yaml::as_str).unwrap_or("")
            }
            _ => "",
        };
        if !is_name(name) {
            found.push("A criterion needs a name: `tests-green`.".into());
        } else if !seen.insert(name) {
            found.push(format!("The criterion `{name}` is written twice."));
        }
    }
    found
}

fn one_step(line: &Line, index: usize, step: &Step, problems: &mut Vec<Problem>) {
    let mut say = |message: String| problems.push(Problem::new(step.at, message));
    if !is_name(&step.id) || step.id == DONE {
        say(format!(
            "`{}` cannot name a step. Use small letters, digits and dashes: `mark-ready`.",
            step.id
        ));
    }
    if line.steps[..index].iter().any(|other| other.id == step.id) {
        say(format!("Two steps are called `{}`.", step.id));
    }
    let Some(block) = blocks::block(&step.block) else {
        say(format!("There is no block `{}`.", step.block));
        return;
    };
    for (key, value) in &step.fields {
        let Some(field) = block.field(key) else {
            say(unknown(key, &names(block.fields)));
            continue;
        };
        if let Some(message) = value_problem(field, value) {
            say(message);
            continue;
        }
        for name in named_steps(field.kind, value) {
            let known = line.step(name).is_some()
                || (blocks::is_route(field.kind) && name == DONE)
                || (field.kind == Kind::Needs && is_fact(line, name));
            if name == step.id {
                say(format!("`{key}` names the step itself."));
            } else if !known {
                say(format!(
                    "`{key}` names `{name}`, and there is no such step."
                ));
            }
        }
        if field.kind == Kind::Made && maker(line, index, value.as_str().unwrap_or("")).is_none() {
            say(format!(
                "No step before this one makes `{}`.",
                value.as_str().unwrap_or("")
            ));
        }
        if field.kind == Kind::When {
            asked(line, value.as_str().unwrap_or(""), &mut say);
        }
        if field.kind == Kind::Recorded {
            let asks = value.as_str().and_then(evidence::recorded);
            if let Some((step, _)) = asks.filter(|(step, _)| line.step(step).is_none()) {
                say(format!("There is no step `{step}` to ask about."));
            }
        }
    }
    for field in block.fields.iter().filter(|field| field.required) {
        if step.field(field.name).is_none() {
            say(format!("`{}` needs `{}`.", block.title, field.name));
        }
    }
    if let Some(event) = step.text("event").filter(|_| block.id == "flow.wait") {
        triggers::open_to_anyone(event)
            .into_iter()
            .for_each(&mut say);
    }
    match block.id {
        // The step's own name is the question when it asks no other.
        "flow.condition" if step.field("when").is_none() && !is_fact(line, &step.id) => {
            say(format!(
                "Add `when`: `{}` is not a fact Spiral can prove.",
                step.id
            ));
        }
        "flow.wait" if step.field("for").is_some() == step.field("event").is_some() => {
            say("Wait takes either `for` or `event`.".into());
        }
        "flow.wait" if step.field("event").is_some() && step.field("timeout").is_none() => {
            say("Waiting for an event needs a `timeout`.".into());
        }
        "flow.join" => {
            let branches = step.words("requires").len() as i64;
            if branches < 2 {
                say("Join needs `requires` with the steps it waits for.".into());
            }
            if matches!(step.field("wait-for"), Some(Yaml::Int(count)) if *count > branches) {
                say("`wait-for` is more than the steps the join waits for.".into());
            }
        }
        _ => {}
    }
}

/// Every name in a question must be a step or a fact.
fn asked(line: &Line, text: &str, say: &mut impl FnMut(String)) {
    let clauses = match evidence::question(text) {
        Ok(clauses) => clauses,
        Err(message) => return say(message),
    };
    for clause in clauses {
        match clause {
            evidence::Clause::Fact { name, .. } if !is_fact(line, &name) => {
                say(format!("`{name}` is not a fact Spiral can prove."));
            }
            evidence::Clause::Compare { step, .. } if line.step(&step).is_none() => {
                say(format!("There is no step `{step}` to ask about."));
            }
            _ => {}
        }
    }
}

/// A fact is one Spiral proves itself, or what a block of the line makes.
fn is_fact(line: &Line, name: &str) -> bool {
    FACTS.contains(&name) || line.steps.iter().any(|step| makes(step) == Some(name))
}

pub(super) fn makes(step: &Step) -> Option<&str> {
    step.text("output")
        .or_else(|| blocks::block(&step.block).and_then(|block| block.makes))
}

/// The nearest step before `index` that makes `product`.
fn maker(line: &Line, index: usize, product: &str) -> Option<usize> {
    makers(line, index, product).pop()
}

/// Every step before `end` that makes `product`, in the file's order.
fn makers(line: &Line, end: usize, product: &str) -> Vec<usize> {
    (0..end)
        .filter(|at| makes(&line.steps[*at]) == Some(product))
        .collect()
}

fn names(fields: &[Field]) -> String {
    let names: Vec<&str> = fields.iter().map(|field| field.name).collect();
    match names.is_empty() {
        true => "none".into(),
        false => names.join(", "),
    }
}

fn unknown(key: &str, known: &str) -> String {
    match is_credential_env_name(&key.to_ascii_uppercase().replace('-', "_")) {
        true => format!(
            "`{key}` would hold a secret. Name what the step may do instead: `secrets: [scope:github-pr]`."
        ),
        false => format!("`{key}` is not known here. This takes: {known}."),
    }
}

fn limits_of(value: &Yaml) -> Result<(), String> {
    let entries = value
        .as_map()
        .ok_or("`limits` needs `rounds`, and `tokens` or `minutes`.")?;
    let mut has = BTreeSet::new();
    for (key, value) in entries {
        let most = match key.as_str() {
            "rounds" => MAX_ROUNDS,
            "tokens" => MAX_TOKENS,
            "minutes" => MAX_MINUTES,
            _ => return Err(unknown(key, "rounds, tokens, minutes")),
        };
        if !matches!(value, Yaml::Int(count) if (1..=most).contains(count)) {
            return Err(format!("`{key}` must be a whole number from 1 to {most}."));
        }
        has.insert(key.as_str());
    }
    match has.contains("rounds") && (has.contains("tokens") || has.contains("minutes")) {
        true => Ok(()),
        false => Err("`limits` needs `rounds`, and `tokens` or `minutes`.".into()),
    }
}

/// `30s`, `10m`, `2h` or `1d`, in seconds.
pub fn span_seconds(text: &str) -> Option<u64> {
    let unit = match text.chars().last()? {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        _ => return None,
    };
    let count = &text[..text.len() - 1];
    if count.is_empty() || !count.chars().all(|c| c.is_ascii_digit()) || count.starts_with('0') {
        return None;
    }
    count.parse::<u64>().ok()?.checked_mul(unit)
}

/// What is wrong with one field's value, whatever the other steps are.
pub(super) fn value_problem(field: &Field, value: &Yaml) -> Option<String> {
    let name = field.name;
    let text = value.as_str();
    let named = |text: Option<&str>| text.is_some_and(is_name);
    let (fits, should) = match field.kind {
        Kind::Text => (text.is_some_and(|text| !text.is_empty()), "words".into()),
        Kind::OneOf(_) | Kind::From(_) => {
            let words = field.kind.words().unwrap_or_default();
            (
                text.is_some_and(|text| words.contains(&text)),
                format!("one of {}", words.join(", ")),
            )
        }
        Kind::Count(most) => (
            matches!(value, Yaml::Int(count) if (1..=most).contains(count)),
            format!("a whole number from 1 to {most}"),
        ),
        Kind::Span => (
            text.and_then(span_seconds).is_some(),
            "a time such as `30s`, `10m`, `2h` or `1d`".into(),
        ),
        Kind::Step | Kind::Goes => (named(text), "one step's id".into()),
        Kind::Made => (named(text), "what an earlier step makes".into()),
        Kind::AllGo | Kind::Needs => (
            names_in(value).is_some_and(|names| names.into_iter().all(is_name)),
            "a list of names".into(),
        ),
        Kind::When => (
            text.is_some_and(|text| !text.is_empty()),
            "a question about evidence".into(),
        ),
        Kind::Recorded => (
            text.and_then(evidence::recorded).is_some(),
            "what a step recorded: `step.field`".into(),
        ),
        Kind::Cases => (
            value.as_map().is_some_and(|cases| {
                !cases.is_empty() && cases.iter().all(|(_, step)| named(step.as_str()))
            }),
            "`value: step` for each way out".into(),
        ),
        Kind::Join => (
            matches!(text, Some("all" | "any")) || matches!(value, Yaml::Int(1..=64)),
            "`all`, `any` or how many".into(),
        ),
        Kind::Scopes => (
            names_in(value).is_some_and(|scopes| {
                scopes
                    .into_iter()
                    .all(|scope| scope.strip_prefix("scope:").is_some_and(is_name))
            }),
            "a list of scopes, never a value: `[scope:github-pr]`".into(),
        ),
        Kind::Limits => return limits_of(value).err(),
    };
    (!fits).then(|| format!("`{name}` must be {should}."))
}

/// A list of words with at least one in it, and none twice.
fn names_in(value: &Yaml) -> Option<Vec<&str>> {
    let items = value.as_seq().filter(|items| !items.is_empty())?;
    let names: Vec<&str> = items.iter().filter_map(Yaml::as_str).collect();
    let once: BTreeSet<&&str> = names.iter().collect();
    (names.len() == items.len() && once.len() == names.len()).then_some(names)
}

/// The steps a field's value names.
fn named_steps(kind: Kind, value: &Yaml) -> Vec<&str> {
    match (kind, value) {
        (Kind::Step | Kind::Goes, Yaml::Str(name)) => vec![name],
        (Kind::AllGo | Kind::Needs, Yaml::Seq(items)) => {
            items.iter().filter_map(Yaml::as_str).collect()
        }
        (Kind::Cases, Yaml::Map(cases)) => {
            cases.iter().filter_map(|(_, step)| step.as_str()).collect()
        }
        _ => Vec::new(),
    }
}

/// The steps that stand beside the line: error handlers, and what undoes
/// another step.
fn aside(line: &Line) -> BTreeSet<usize> {
    let undo: BTreeSet<&str> = line
        .steps
        .iter()
        .filter_map(|step| step.text("undo"))
        .collect();
    let stands = |step: &Step| {
        undo.contains(step.id.as_str())
            || blocks::block(&step.block).is_some_and(Block::stands_aside)
    };
    (0..line.steps.len())
        .filter(|index| stands(&line.steps[*index]))
        .collect()
}

/// Every arrow of a line whose steps are sound. The canvas draws these and
/// the engine follows them.
pub fn edges(line: &Line) -> Vec<Edge> {
    let place = |id: &str| line.steps.iter().position(|step| step.id == id);
    let aside = aside(line);
    let mut edges: Vec<Edge> = Vec::new();
    for (from, step) in line.steps.iter().enumerate() {
        let Some(block) = blocks::block(&step.block) else {
            continue;
        };
        for (key, value) in &step.fields {
            let Some(field) = block
                .field(key)
                .filter(|field| blocks::is_route(field.kind))
            else {
                continue;
            };
            let ways: Vec<(String, &str)> = match value {
                Yaml::Map(cases) => cases
                    .iter()
                    .filter_map(|(case, step)| Some((case.clone(), step.as_str()?)))
                    .collect(),
                _ => named_steps(field.kind, value)
                    .into_iter()
                    .map(|step| (key.clone(), step))
                    .collect(),
            };
            for (name, target) in ways {
                let to = place(target);
                if to.is_none() && target != DONE {
                    continue;
                }
                let way = match key.as_str() {
                    "on-error" => Way::Error,
                    _ => Way::Route(name),
                };
                edges.push(Edge {
                    from: Some(from),
                    to,
                    way,
                });
            }
        }
        let catches = match block.stands_aside() {
            true => step.words("catches"),
            false => Vec::new(),
        };
        for caught in catches.into_iter().filter_map(place) {
            edges.push(Edge {
                from: Some(caught),
                to: Some(from),
                way: Way::Error,
            });
        }
    }
    let side = side_of(line, &edges);
    let mut before: Option<usize> = None;
    for (index, step) in line.steps.iter().enumerate() {
        if aside.contains(&index) {
            continue;
        }
        let named = named_before(line, index, step);
        if !sent(&edges, index) {
            let from: Vec<Option<usize>> = match named.is_empty() {
                false => named.into_iter().map(Some).collect(),
                true => vec![before],
            };
            for from in from {
                // A step that names its ways out has no other.
                if from.is_some_and(|from| routes(&line.steps[from])) {
                    continue;
                }
                edges.push(Edge {
                    from,
                    to: Some(index),
                    way: Way::Next,
                });
            }
        } else if let Some(from) = after(line, step) {
            // Ways that part may meet again: `after` is one more way in.
            edges.push(Edge {
                from: Some(from),
                to: Some(index),
                way: Way::Next,
            });
        }
        if !side.contains(&index) {
            before = Some(index);
        }
    }
    if let Some(last) = before.filter(|last| !routes(&line.steps[*last])) {
        edges.push(Edge {
            from: Some(last),
            to: None,
            way: Way::Next,
        });
    }
    edges
}

/// The steps the run reaches while nothing fails, by their place.
pub(super) fn main_line(line: &Line) -> BTreeSet<usize> {
    let edges = edges(line);
    let mut reached = BTreeSet::new();
    let mut from = vec![None];
    while let Some(at) = from.pop() {
        let ways = edges
            .iter()
            .filter(|edge| edge.from == at && edge.way != Way::Error);
        for to in ways.filter_map(|edge| edge.to) {
            if reached.insert(to) {
                from.push(Some(to));
            }
        }
    }
    reached
}

/// Whether an earlier step sends the run here by name.
pub(super) fn sent(edges: &[Edge], index: usize) -> bool {
    edges
        .iter()
        .any(|edge| edge.to == Some(index) && edge.from.is_some_and(|from| from < index))
}

/// The steps only a failure leads to: they may end without rejoining the
/// line. `routed` are the arrows the steps name themselves.
fn side_of(line: &Line, routed: &[Edge]) -> BTreeSet<usize> {
    let mut side = aside(line);
    for (index, step) in line.steps.iter().enumerate() {
        let sent: Vec<&Edge> = routed
            .iter()
            .filter(|edge| edge.to == Some(index) && edge.from.is_some_and(|from| from < index))
            .collect();
        let named = named_before(line, index, step);
        let on_side = match sent.is_empty() {
            false => {
                after(line, step).is_none_or(|from| side.contains(&from))
                    && sent.iter().all(|edge| {
                        edge.way == Way::Error || edge.from.is_some_and(|from| side.contains(&from))
                    })
            }
            true => !named.is_empty() && named.iter().all(|from| side.contains(from)),
        };
        if on_side {
            side.insert(index);
        }
    }
    side
}

fn routes(step: &Step) -> bool {
    blocks::block(&step.block).is_some_and(Block::routes)
}

/// The step `after` names, unless that one names its own ways out.
fn after(line: &Line, step: &Step) -> Option<usize> {
    let id = step.text("after")?;
    let from = line.steps.iter().position(|step| step.id == id)?;
    (!routes(&line.steps[from])).then_some(from)
}

/// The steps this one says it comes after.
fn named_before(line: &Line, index: usize, step: &Step) -> BTreeSet<usize> {
    let mut named: BTreeSet<usize> = step
        .words("requires")
        .into_iter()
        .chain(step.text("after"))
        .filter_map(|id| line.steps.iter().position(|step| step.id == id))
        .collect();
    named.extend(
        step.text("on")
            .and_then(|product| maker(line, index, product)),
    );
    named
}

/// Loops have an end, and every step leads somewhere.
fn shape(line: &Line, problems: &mut Vec<Problem>) {
    let edges = edges(line);
    let side = side_of(line, &edges);
    let aside = aside(line);
    let bounded = |step: &Step| line.entry("limits").is_some() || step.field("limits").is_some();
    let open: Vec<(usize, usize)> = edges
        .iter()
        .filter_map(|edge| Some((edge.from?, edge.to?, &edge.way)))
        .filter(|(from, _, way)| **way == Way::Next || !bounded(&line.steps[*from]))
        .map(|(from, to, _)| (from, to))
        .collect();
    let round = in_a_circle(line.steps.len(), &open);
    let turns: Vec<usize> = round
        .iter()
        .copied()
        .filter(|index| {
            routes(&line.steps[*index]) || line.steps[*index].field("on-error").is_some()
        })
        .collect();
    for index in &turns {
        let step = &line.steps[*index];
        problems.push(Problem::new(
            step.at,
            format!(
                "`{}` could go round forever. Add `limits` to the file, with `rounds` and `tokens` or `minutes`.",
                step.id
            ),
        ));
    }
    if turns.is_empty() && !round.is_empty() {
        let names: Vec<String> = round
            .iter()
            .map(|index| format!("`{}`", line.steps[*index].id))
            .collect();
        problems.push(Problem::new(
            round.first().and_then(|index| line.steps[*index].at),
            format!("{} wait for each other.", names.join(", ")),
        ));
    }
    let mut reached: BTreeSet<usize> = aside.clone();
    let mut next: Vec<usize> = edges
        .iter()
        .filter(|edge| edge.from.is_none())
        .filter_map(|edge| edge.to)
        .chain(aside.iter().copied())
        .collect();
    while let Some(index) = next.pop() {
        reached.insert(index);
        let on = edges.iter().filter(|edge| edge.from == Some(index));
        next.extend(
            on.filter_map(|edge| edge.to)
                .filter(|to| !reached.contains(to)),
        );
    }
    for (index, step) in line.steps.iter().enumerate() {
        if !reached.contains(&index) {
            problems.push(Problem::new(
                step.at,
                format!("Nothing leads to `{}`.", step.id),
            ));
        }
        let goes_on = edges
            .iter()
            .any(|edge| edge.from == Some(index) && edge.way != Way::Error);
        if !goes_on && !side.contains(&index) {
            problems.push(Problem::new(
                step.at,
                format!(
                    "`{}` leads nowhere. Add `after: {}` to the step that comes after it.",
                    step.id, step.id
                ),
            ));
        }
    }
    for (index, step) in line.steps.iter().enumerate() {
        if let Some(id) = step.text("undo") {
            if line.steps[..index].iter().any(|step| step.id == id) {
                problems.push(Problem::new(
                    step.at,
                    format!("`{id}` undoes `{}`, so it must stand after it.", step.id),
                ));
            }
            if line
                .step(id)
                .is_some_and(|undo| undo.field("undo").is_some())
            {
                problems.push(Problem::new(
                    step.at,
                    format!("`{id}` undoes a step, so it cannot have an `undo` itself."),
                ));
            }
        }
        if index == 0 && !edges.iter().any(|edge| edge.from.is_none()) {
            problems.push(Problem::new(
                step.at,
                "The trigger starts no step: every one waits for a failure.",
            ));
        }
    }
    if problems.is_empty() {
        waits(line, &edges, &aside, problems);
    }
}

fn waits_of<'a>(line: &'a Line, index: usize) -> Vec<Wait<'a>> {
    let step = &line.steps[index];
    let all = line.steps.len();
    let mut waits = Vec::new();
    for name in step.words("requires") {
        let by = match line.steps.iter().position(|step| step.id == name) {
            Some(place) => vec![place],
            // Proof of these can come from outside the line.
            None if FACTS.contains(&name) => continue,
            None => makers(line, all, name),
        };
        waits.push(Wait { name, by });
    }
    if let Some(name) = step.text("on") {
        let by = makers(line, index, name);
        waits.push(Wait { name, by });
    }
    waits
}

/// The steps a run reaches and then waits at for good, when it can take the
/// arrows `keep` lets through; each with the first name it waits for.
fn stuck<'a>(
    line: &'a Line,
    waits: &[Vec<Wait<'a>>],
    starts: &BTreeSet<usize>,
    edges: &[Edge],
    keep: impl Fn(&Edge) -> bool,
) -> Vec<(usize, &'a str)> {
    let mut ran: BTreeSet<usize> = BTreeSet::new();
    let open: Vec<&Edge> = edges.iter().filter(|edge| keep(edge)).collect();
    loop {
        let mut held = Vec::new();
        let before = ran.len();
        for (index, step) in line.steps.iter().enumerate() {
            let reached = starts.contains(&index)
                || open.iter().any(|edge| {
                    edge.to == Some(index) && edge.from.is_none_or(|from| ran.contains(&from))
                });
            if ran.contains(&index) || !reached {
                continue;
            }
            let missing: Vec<&str> = waits[index]
                .iter()
                .filter(|wait| !wait.by.iter().any(|by| ran.contains(by)))
                .map(|wait| wait.name)
                .collect();
            let needed = needed(step, waits[index].len());
            match missing.first() {
                Some(name) if waits[index].len() - missing.len() < needed => {
                    held.push((index, *name));
                }
                _ => {
                    ran.insert(index);
                }
            }
        }
        if ran.len() == before {
            return held;
        }
    }
}

/// No run may stop at a step whose wait never ends. What no run gets past, or
/// none without a failure, is said first: those need other words.
fn waits(line: &Line, edges: &[Edge], aside: &BTreeSet<usize>, problems: &mut Vec<Problem>) {
    let waits: Vec<Vec<Wait>> = (0..line.steps.len())
        .map(|index| waits_of(line, index))
        .collect();
    let mut said = BTreeSet::new();
    let mut say = |found: Vec<(usize, &str)>, why: &str| {
        for (index, name) in found {
            if said.insert(index) {
                let step = &line.steps[index];
                let message = format!("`{}` waits for `{name}`, {why}", step.id);
                problems.push(Problem::new(step.at, message));
            }
        }
    };
    let found = stuck(line, &waits, aside, edges, |_| true);
    say(found, "which comes only after it.");
    let sound = stuck(line, &waits, &BTreeSet::new(), edges, |edge| {
        edge.way != Way::Error
    });
    say(sound, "which runs only when something fails.");
    for stuck in runs::stuck(line, &waits, edges) {
        say(vec![(stuck.step, stuck.name)], &stuck.why);
    }
}

/// The steps that sit on a circle of arrows, in order.
fn in_a_circle(count: usize, edges: &[(usize, usize)]) -> Vec<usize> {
    let mut left: BTreeSet<usize> = (0..count).collect();
    // Drop every step nothing leads to, and every step that leads nowhere,
    // until none is left to drop.
    loop {
        let on = |index: &usize| {
            let into = edges
                .iter()
                .any(|(from, to)| to == index && left.contains(from));
            let out = edges
                .iter()
                .any(|(from, to)| from == index && left.contains(to));
            into && out
        };
        let kept: BTreeSet<usize> = left.iter().copied().filter(on).collect();
        if kept.len() == left.len() {
            return kept.into_iter().collect();
        }
        left = kept;
    }
}
