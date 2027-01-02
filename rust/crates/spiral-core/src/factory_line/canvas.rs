//! The canvas: the line as cards in the file's order, and what a drop on it
//! changes in the file. It keeps nothing the file does not say.

use super::blocks::{self, Block, Group, Kind, Role, FACTS, TRIGGERS};
use super::check::{self, edges, Edge, Way, DONE};
use super::edit::{apply, Edit};
use super::triggers::cron_label;
use super::wiring::{self, Out};
use super::{Line, Problem, Step};
use crate::automation_yaml::Yaml;

/// How a trigger learns that it is time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Something tells Spiral at once.
    Event,
    /// Spiral asks every so often.
    Polling,
    Schedule,
}

/// The top-level entry that says where moved cards stand.
pub const LAYOUT: &str = "layout";

/// What a card stands for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Place {
    Trigger,
    Step(String),
    /// What a step hands on, shown behind it: its draft PR.
    Made(String),
    Done,
}

impl Place {
    /// The step the card belongs to.
    pub fn step(&self) -> Option<&str> {
        match self {
            Place::Step(id) | Place::Made(id) => Some(id),
            Place::Trigger | Place::Done => None,
        }
    }

    /// The card's name in the file's `layout`. A step id holds no dot.
    pub fn key(&self) -> String {
        match self {
            Place::Trigger => "trigger.card".into(),
            Place::Step(id) => id.clone(),
            Place::Made(id) => format!("{id}.made"),
            Place::Done => "done.card".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub place: Place,
    /// The small words on top: `AGENT`.
    pub kind: &'static str,
    pub title: String,
    pub about: String,
    /// How each trigger starts a run, on the trigger's card.
    pub modes: Vec<(Mode, String)>,
    /// The definition of done, on its card: each name, and its words.
    pub criteria: Vec<(String, String)>,
    /// Where the card was put; `None` while it stands in the file's order.
    pub at: Option<(i64, i64)>,
    /// The ports its wires leave from.
    pub ports: Vec<Out>,
}

/// A way from one card to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub from: usize,
    pub to: usize,
    /// `Yes`; empty when the way has no name of its own.
    pub name: String,
    /// Taken only when the step fails.
    pub fails: bool,
    /// The port it leaves from.
    pub out: Out,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Canvas {
    pub cards: Vec<Card>,
    pub links: Vec<Link>,
}

/// A way drawn in the space between two rows, as it does not go to the next
/// card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// The column it leaves from, and whether that card is below the space.
    pub from: usize,
    pub from_below: bool,
    /// The same for the card it goes to; `None` when that is rows away.
    pub to: Option<(usize, bool)>,
    pub words: String,
}

/// A row of cards, with the ways drawn above it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    pub cards: std::ops::Range<usize>,
    pub above: Vec<Track>,
}

/// The line as cards.
pub fn canvas(line: &Line) -> Canvas {
    let mut cards = vec![trigger_card(line)];
    // Where each step's card is, and the last card that belongs to it.
    let mut at = Vec::new();
    for (index, step) in line.steps.iter().enumerate() {
        at.push((cards.len(), cards.len()));
        cards.push(step_card(line, index, step));
        let product = step.text("output").and_then(maker_of);
        if let Some(product) = product {
            at[index].1 = cards.len();
            cards.push(Card {
                place: Place::Made(step.id.clone()),
                kind: "ARTIFACT",
                title: product.title.into(),
                about: product.about.into(),
                modes: Vec::new(),
                criteria: Vec::new(),
                at: None,
                ports: Vec::new(),
            });
        }
    }
    let end = cards.len();
    cards.push(done_card(line));
    let mut links: Vec<Link> = Vec::new();
    for (index, (first, last)) in at.iter().enumerate() {
        if first != last {
            // What a step makes comes from the step itself: no port draws it.
            links.push(link(*first, *last, &Way::Next, Out::Next));
        }
        for Edge { to, way, .. } in edges(line).iter().filter(|edge| edge.from == Some(index)) {
            let target = to.map_or(DONE, |to| line.steps[to].id.as_str());
            let to = to.map_or(end, |to| at[to].0);
            // A failure leaves nothing made.
            let from = if *way == Way::Error { *first } else { *last };
            let new = link(from, to, way, out_of(&line.steps[index], way, target));
            if !links.contains(&new) {
                links.push(new);
            }
        }
    }
    for edge in edges(line).iter().filter(|edge| edge.from.is_none()) {
        let to = edge.to.map_or(end, |to| at[to].0);
        links.push(link(0, to, &Way::Next, Out::Next));
    }
    for card in &mut cards {
        card.at = put_at(line, &card.place);
        card.ports = wiring::ports(line, &card.place);
    }
    Canvas { cards, links }
}

/// A step that is gone keeps no place for the next one of its name.
fn forget_places(text: &str, id: &str) -> Result<String, Problem> {
    let line = read(text)?;
    let Some(Yaml::Map(cards)) = line.entry(LAYOUT) else {
        return Ok(text.into());
    };
    let gone = [Place::Step(id.into()).key(), Place::Made(id.into()).key()];
    let mut left = cards.clone();
    left.retain(|(name, _)| !gone.contains(name));
    if left.len() == cards.len() {
        return Ok(text.into());
    }
    let value = (!left.is_empty()).then_some(Yaml::Map(left));
    apply(
        text,
        &Edit::Head {
            key: LAYOUT.into(),
            value,
        },
    )
}

/// The text with a step under another id, its cards where they stood.
pub fn rename(text: &str, id: &str, to: &str) -> Result<String, Problem> {
    let edit = Edit::Rename {
        id: id.into(),
        to: to.into(),
    };
    let text = apply(text, &edit)?;
    let line = read(&text)?;
    let Some(Yaml::Map(cards)) = line.entry(LAYOUT) else {
        return Ok(text);
    };
    let mut cards = cards.clone();
    for (name, _) in &mut cards {
        for place in [Place::Step, Place::Made] {
            if *name == place(id.into()).key() {
                *name = place(to.into()).key();
            }
        }
    }
    let value = Some(Yaml::Map(cards));
    apply(
        &text,
        &Edit::Head {
            key: LAYOUT.into(),
            value,
        },
    )
}

fn put_at(line: &Line, place: &Place) -> Option<(i64, i64)> {
    match line.entry(LAYOUT)?.get(&place.key())? {
        Yaml::Seq(at) => match at.as_slice() {
            [Yaml::Int(x), Yaml::Int(y)] => Some((*x, *y)),
            _ => None,
        },
        _ => None,
    }
}

/// The text with these cards put where `at` says. Nothing else moves.
pub fn put(text: &str, at: &[(Place, (i64, i64))]) -> Result<String, Problem> {
    let line = read(text)?;
    let mut cards = match line.entry(LAYOUT) {
        Some(Yaml::Map(cards)) => cards.clone(),
        _ => Vec::new(),
    };
    for (place, (x, y)) in at {
        let key = place.key();
        let value = Yaml::Seq(vec![Yaml::Int((*x).max(0)), Yaml::Int((*y).max(0))]);
        match cards.iter_mut().find(|(name, _)| *name == key) {
            Some(card) => card.1 = value,
            None => cards.push((key, value)),
        }
    }
    let value = Some(Yaml::Map(cards));
    apply(
        text,
        &Edit::Head {
            key: LAYOUT.into(),
            value,
        },
    )
}

/// Whether a step shows what it makes on a card of its own.
pub(super) fn makes(step: &Step) -> bool {
    step.text("output").and_then(maker_of).is_some()
}

/// The port a way of this step leaves from.
fn out_of(step: &Step, way: &Way, to: &str) -> Out {
    let name = match way {
        Way::Next => return Out::Next,
        Way::Error => return Out::Error,
        Way::Route(name) => name.as_str(),
    };
    let block = blocks::block(&step.block);
    let fields = block.map_or(&[][..], |block| block.fields);
    let leads = match step.field("cases") {
        Some(Yaml::Map(cases)) => cases.iter().find(|(case, _)| case == name),
        _ => None,
    };
    let case = leads.is_some();
    // A case may go by a field's name: where it leads tells them apart.
    if leads.is_some_and(|(_, at)| at.as_str() == Some(to)) && step.text(name) != Some(to) {
        return Out::Case(name.to_string());
    }
    match fields.iter().find(|field| field.name == name) {
        Some(field) if field.kind != blocks::Kind::Cases => Out::Field(field.name),
        _ if case => Out::Case(name.to_string()),
        _ => Out::Next,
    }
}

fn link(from: usize, to: usize, way: &Way, out: Out) -> Link {
    Link {
        out,
        from,
        to,
        name: match way {
            // These say no more than the arrow does.
            Way::Route(name) if !["branches", "then", "back-to"].contains(&name.as_str()) => {
                words(name)
            }
            Way::Next | Way::Route(_) => String::new(),
            Way::Error => "Fails".into(),
        },
        fails: *way == Way::Error,
    }
}

impl Canvas {
    /// The ways from a card to the one after it.
    pub fn next(&self, card: usize) -> Vec<&Link> {
        let ways = self.links.iter();
        ways.filter(|link| link.from == card && link.to == card + 1)
            .collect()
    }

    /// The cards in rows of `columns`, with every other way between them.
    pub fn rows(&self, columns: usize) -> Vec<Row> {
        let columns = columns.max(1);
        let count = self.cards.len().div_ceil(columns);
        let mut rows: Vec<Row> = (0..count)
            .map(|row| Row {
                cards: row * columns..((row + 1) * columns).min(self.cards.len()),
                above: Vec::new(),
            })
            .collect();
        for link in self.links.iter().filter(|link| link.to != link.from + 1) {
            let (from, to) = (link.from / columns, link.to / columns);
            // Down goes through the space under its row, all else above it.
            let space = if to > from { from + 1 } else { from };
            let across = to == space || to + 1 == space;
            rows[space].above.push(Track {
                from: link.from % columns,
                from_below: from == space,
                to: across.then_some((link.to % columns, to == space)),
                words: self.track_words(link),
            });
        }
        rows
    }

    fn track_words(&self, link: &Link) -> String {
        let to = &self.cards[link.to];
        let title = match to.place {
            Place::Done => "Done",
            _ => &to.title,
        };
        let (arrow, way) = match link.to <= link.from {
            true => ("↩", "back to"),
            false => ("↪", "on to"),
        };
        match link.name.is_empty() {
            true => format!("{arrow} {} {title}", sentence(way)),
            false => format!("{arrow} {} · {way} {title}", link.name),
        }
    }
}

fn trigger_card(line: &Line) -> Card {
    let triggers = line.triggers();
    let kind = |trigger: &Yaml| {
        let id = trigger.get("type").and_then(Yaml::as_str).unwrap_or("");
        blocks::trigger(id).map(|known| (id.to_string(), known.title))
    };
    let known: Vec<(String, &str)> = triggers.iter().filter_map(|one| kind(one)).collect();
    let titles: Vec<&str> = known.iter().map(|(_, title)| *title).collect();
    let about = match known.as_slice() {
        [] => "Nothing starts a run yet".into(),
        [(id, _)] => match id.as_str() {
            "prompt" => "A prompt starts a run".into(),
            "issue" => "An issue starts a run".into(),
            "schedule" => "The clock starts a run".into(),
            _ => "A webhook starts a run".to_string(),
        },
        _ => "Each of these starts a run".into(),
    };
    Card {
        place: Place::Trigger,
        kind: "TRIGGER",
        title: match titles.is_empty() {
            true => "No trigger".into(),
            false => titles.join(" or "),
        },
        about,
        modes: triggers.iter().filter_map(|one| mode_of(one)).collect(),
        criteria: Vec::new(),
        at: None,
        ports: Vec::new(),
    }
}

fn mode_of(trigger: &Yaml) -> Option<(Mode, String)> {
    let text = |key: &str| trigger.get(key).and_then(Yaml::as_str);
    let every = text("every").map(|every| (Mode::Polling, format!("Polling · {every}")));
    match text("type")? {
        "prompt" => Some((Mode::Event, "Event · manual".into())),
        "schedule" => {
            let cron = text("cron").unwrap_or("cron");
            let words = cron_label(cron).unwrap_or_else(|| cron.to_string());
            Some((Mode::Schedule, format!("Schedule · {words}")))
        }
        _ => every.or_else(|| Some((Mode::Event, "Event · webhook".into()))),
    }
}

/// The block that stands for a product: `draft-pr`.
fn maker_of(product: &str) -> Option<&'static Block> {
    let mut artifacts = blocks::blocks()
        .iter()
        .filter(|block| block.group == Group::Artifacts);
    artifacts.find(|block| block.makes == Some(product))
}

fn step_card(line: &Line, index: usize, step: &Step) -> Card {
    let block = blocks::block(&step.block);
    let kind = match (block.map(|block| block.group), step.block.as_str()) {
        (_, "flow.condition") => "◆ FLOW · CONDITION",
        (Some(Group::Agents), _) => "AGENT",
        (Some(Group::Integrations), _) => "INTEGRATION",
        (Some(Group::Flow), _) => "◆ FLOW",
        (Some(Group::Gates), _) => "GATE",
        (Some(Group::Artifacts), _) => "ARTIFACT",
        (Some(Group::More), _) => "NOTIFICATION",
        (None, _) => "UNKNOWN BLOCK",
    };
    let name = block.map_or(step.block.as_str(), |block| block.title);
    // An agent with a name of its own is known by it: `pr-review-agent`.
    let agent = step.text("agent").filter(|agent| agent.ends_with("-agent"));
    let title = match (step.text("title"), step.block.as_str()) {
        (Some(title), _) => title.into(),
        (None, "flow.condition") => format!("{}?", words(&step.id)),
        (None, _) => agent.map_or(name.into(), words),
    };
    let about = match (step.text("note"), step.block.as_str()) {
        (Some(note), _) => note.into(),
        (None, "flow.condition") => {
            let way = |key: &str, word: &str| {
                let to = step.text(key).unwrap_or("");
                let to = match line.steps.iter().position(|step| step.id == to) {
                    Some(to) if to <= index => "loops back",
                    Some(_) => "continues",
                    None => "ends the line",
                };
                format!("{word} {to}.")
            };
            format!("{} {}", way("yes", "Yes"), way("no", "No"))
        }
        (None, "agent.review") if step.text("on") == Some("ready-pr") => "Final review pass".into(),
        (None, "notify.slack") => match step.text("message") {
            Some(message) => {
                let said = message.split([':', '{']).next().unwrap_or("").trim();
                format!("“{said}” to the company Slack")
            }
            None => "Tells the company Slack".into(),
        },
        (None, _) => block.map_or(String::new(), |block| block.about.into()),
    };
    Card {
        place: Place::Step(step.id.clone()),
        kind,
        title,
        about,
        modes: Vec::new(),
        criteria: Vec::new(),
        at: None,
        ports: Vec::new(),
    }
}

fn done_card(line: &Line) -> Card {
    let criteria = line.criteria();
    Card {
        place: Place::Done,
        kind: "✓ DONE · DEFINITION OF DONE",
        title: "Done when".into(),
        about: match criteria.is_empty() {
            true => "Nothing is asked for yet".into(),
            false => String::new(),
        },
        modes: Vec::new(),
        criteria: criteria
            .into_iter()
            .map(|name| (name.to_string(), words(name)))
            .collect(),
        at: None,
        ports: Vec::new(),
    }
}

/// `pr-review-agent` as people write it: `PR review agent`.
pub(super) fn words(name: &str) -> String {
    let text: Vec<String> = name
        .split('-')
        .map(|word| match word {
            "pr" | "ci" => word.to_uppercase(),
            _ => word.to_string(),
        })
        .collect();
    sentence(&text.join(" "))
}

fn sentence(text: &str) -> String {
    let mut letters = text.chars();
    let first = letters.next().map(|first| first.to_uppercase().to_string());
    first.unwrap_or_default() + letters.as_str()
}

/// What the palette hands to the canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum New {
    Trigger(&'static str),
    Block(&'static str),
    Done,
}

/// One part of the palette, in the frame's order.
pub struct Shelf {
    pub title: &'static str,
    pub items: Vec<(New, &'static str)>,
}

pub fn palette() -> Vec<Shelf> {
    let triggers = TRIGGERS.iter();
    let triggers = triggers
        .map(|trigger| (New::Trigger(trigger.id), trigger.title))
        .collect();
    // The frame has no place for these, so they close the list.
    let late = ["integration.merge", "integration.release", "flow.for-each"];
    let shelf = |group: Group| {
        let mine = blocks::blocks()
            .iter()
            .filter(|block| block.group == group && !late.contains(&block.id));
        let mut items: Vec<(New, &'static str)> = mine
            .map(|block| (New::Block(block.id), block.palette.unwrap_or(block.title)))
            .collect();
        if group == Group::More {
            let late = late.iter().filter_map(|id| blocks::block(id));
            items.extend(late.map(|block| (New::Block(block.id), block.title)));
        }
        items
    };
    let mut shelves = vec![Shelf {
        title: "TRIGGERS",
        items: triggers,
    }];
    for (group, title) in [
        (Group::Agents, "AGENTS"),
        (Group::Integrations, "INTEGRATIONS"),
        (Group::Flow, "FLOW"),
        (Group::Gates, "GATES"),
        (Group::Artifacts, "ARTIFACTS"),
        (Group::More, "MORE"),
    ] {
        if group == Group::More {
            shelves.push(Shelf {
                title: "DONE",
                items: vec![(New::Done, "Done")],
            });
        }
        shelves.push(Shelf {
            title,
            items: shelf(group),
        });
    }
    shelves
}

/// Where in the file a drop on this card puts a step: before it, and behind
/// what a step made. Beside every card it goes to the end.
fn drop_at(line: &Line, on: Option<&Place>) -> usize {
    let index = |id: &str| line.steps.iter().position(|step| step.id == id);
    match on {
        Some(Place::Trigger) => 0,
        Some(Place::Step(id)) => index(id).unwrap_or(line.steps.len()),
        Some(Place::Made(id)) => index(id).map_or(line.steps.len(), |at| at + 1),
        Some(Place::Done) | None => line.steps.len(),
    }
}

/// The file after `new` is dropped on a card, and the step that was added.
pub fn add(text: &str, new: New, on: Option<&Place>) -> Result<(String, Option<String>), Problem> {
    let line = read(text)?;
    match new {
        New::Trigger(id) => {
            let edit = add_trigger(&line, id)?;
            Ok((apply(text, &edit)?, None))
        }
        New::Done if !line.criteria().is_empty() => Err(Problem::new(
            None,
            "This line has its definition of done. Change it in the file.",
        )),
        New::Done => {
            let criteria = Yaml::Seq(vec![Yaml::Str("tests-green".into())]);
            let value = Some(Yaml::Map(vec![("criteria".into(), criteria)]));
            let key = DONE.to_string();
            Ok((apply(text, &Edit::Head { key, value })?, None))
        }
        New::Block(id) => {
            let block = blocks::block(id)
                .ok_or_else(|| Problem::new(None, format!("There is no block `{id}`.")))?;
            let at = drop_at(&line, on);
            let main = check::main_line(&line);
            if block.id == "flow.join" && main.range(..at).count() < 2 {
                let message = "Join waits for two steps. Drop it behind them.";
                return Err(Problem::new(None, message));
            }
            let step = new_step(&line, block, at);
            let id = step.id.clone();
            let out = follow(text, &line, at, block, step)?;
            // Only a plain step has one way on: the others ask the person.
            let sound = check::read(text).is_ok();
            if sound && !block.routes() && !block.stands_aside() {
                same_line(&line, &out, &id)?;
            }
            Ok((out, Some(id)))
        }
    }
}

fn read(text: &str) -> Result<Line, Problem> {
    super::parse(text).map_err(|problems| {
        let first = problems.into_iter().next();
        first.unwrap_or_else(|| Problem::new(None, "This is no factory file."))
    })
}

fn add_trigger(line: &Line, id: &str) -> Result<Edit, Problem> {
    let word = |key: &str, value: &str| (key.to_string(), Yaml::Str(value.into()));
    let mut fields = vec![word("type", id)];
    match id {
        "issue" => {
            let first = Role::Issues.words().first();
            fields.push(word("source", first.copied().unwrap_or("")));
        }
        "schedule" => fields.push(word("cron", "0 9 * * 1-5")),
        "webhook" => fields.push(word("event", "deploy")),
        _ => {}
    }
    let mut triggers: Vec<Yaml> = line.triggers().into_iter().cloned().collect();
    let same = |one: &Yaml| one.get("type").and_then(Yaml::as_str) == Some(id);
    if triggers.iter().any(same) {
        let title = blocks::trigger(id).map_or(id, |known| known.title);
        return Err(Problem::new(
            None,
            format!("{title} starts this line already."),
        ));
    }
    triggers.push(Yaml::Map(fields));
    let value = match triggers.len() {
        1 => triggers.pop(),
        _ => Some(Yaml::Seq(triggers)),
    };
    Ok(Edit::Head {
        key: "trigger".into(),
        value,
    })
}

/// A step the check takes as it is, wherever that can be known.
fn new_step(line: &Line, block: &Block, at: usize) -> Step {
    let base = block.id.rsplit('.').next().unwrap_or(block.id);
    let mut id = base.to_string();
    let mut count = 2;
    while line.step(&id).is_some() || id == DONE || FACTS.contains(&id.as_str()) {
        id = format!("{base}-{count}");
        count += 1;
    }
    let word = |text: &str| Yaml::Str(text.into());
    let next = next_on(line, at).map_or(DONE, |step| step.id.as_str());
    let main = check::main_line(line);
    let before = |back: usize| {
        // A step only a failure leads to is not before this one.
        let mut steps = (0..at).rev().filter(|index| main.contains(index));
        let step = steps.nth(back - 1).and_then(|at| line.steps.get(at));
        step.map_or(next, |step| step.id.as_str())
    };
    let mut fields: Vec<(String, Yaml)> = Vec::new();
    for field in block.fields.iter().filter(|field| field.required) {
        let value = match (field.name, field.kind) {
            ("back-to", _) => word(before(1)),
            // What a failure leads to is not the line itself.
            _ if block.stands_aside() && field.kind == Kind::Goes => word(DONE),
            (_, Kind::Goes | Kind::Step) => word(next),
            (_, Kind::AllGo) => Yaml::Seq(vec![word(next)]),
            (_, Kind::Needs) => Yaml::Seq(vec![word(before(1))]),
            (_, Kind::When) => word("ci-green"),
            (_, Kind::Count(_)) => Yaml::Int(10),
            (_, Kind::Recorded) => word(&format!("{}.verdict", before(1))),
            (_, Kind::Cases) => Yaml::Map(vec![("approved".into(), word(next))]),
            (_, kind @ (Kind::OneOf(_) | Kind::From(_))) => {
                let first = kind.words().and_then(<[_]>::first);
                word(first.copied().unwrap_or(""))
            }
            ("channel", _) => word("#general"),
            ("message", _) => word("Done"),
            ("who", _) => word("owner"),
            ("line", _) => word("standard-ship"),
            _ => word("Fill this in"),
        };
        fields.push((field.name.into(), value));
    }
    match block.id {
        "flow.condition" => fields.insert(0, ("when".into(), word("changes-requested"))),
        "flow.wait" => fields.push(("for".into(), word("10m"))),
        "flow.join" => {
            let waits = vec![word(before(2)), word(before(1))];
            fields.push(("requires".into(), Yaml::Seq(waits)));
        }
        "flow.loop" if line.entry("limits").is_none() => {
            let limits = [("rounds", 3), ("minutes", 60)];
            let limits = limits.map(|(key, count)| (key.to_string(), Yaml::Int(count)));
            fields.push(("limits".into(), Yaml::Map(limits.to_vec())));
        }
        _ => {}
    }
    Step {
        id,
        block: block.id.into(),
        fields,
        at: None,
    }
}

/// The first step from place `at` that the run reaches while nothing fails.
fn next_on(line: &Line, at: usize) -> Option<&Step> {
    let main = check::main_line(line);
    let mut steps = line.steps.iter().enumerate().skip(at);
    let next = steps.find(|(index, _)| main.contains(index));
    next.map(|(_, step)| step)
}

/// The file with `step` at place `at`. The step before may name the one
/// there, and the one there may name what it comes after: the new step
/// stands between the two.
fn follow(
    text: &str,
    line: &Line,
    at: usize,
    block: &Block,
    mut step: Step,
) -> Result<String, Problem> {
    let mut out = text.to_string();
    let new = step.id.clone();
    let next = next_on(line, at).filter(|_| !block.stands_aside());
    if !block.stands_aside() {
        let main = check::main_line(line);
        let before = (0..at).rev().find(|index| main.contains(index));
        if let Some(before) = before.and_then(|index| line.steps.get(index)) {
            let named = next.map_or(DONE, |next| next.id.as_str());
            let known = blocks::block(&before.block);
            for (key, value) in &before.fields {
                let kind = known.and_then(|block| block.field(key));
                let kind = kind.map(|field| field.kind);
                if key != "on-error" && kind.is_some_and(blocks::is_route) {
                    if let Some(edit) = reroute(before, key, value, named, Some(&new)) {
                        out = apply(&out, &edit)?;
                    }
                }
            }
        }
    }
    if let Some(next) = next {
        // What the next step came after, the new one comes after.
        if let Some(after) = next.field("after") {
            if step.field("after").is_none() {
                step.fields.push(("after".into(), after.clone()));
            }
        }
        let set = |value: Option<Yaml>| Edit::Set {
            id: next.id.clone(),
            key: "after".into(),
            value,
        };
        if block.routes() {
            // A block with its own ways out names the step already.
            if next.field("after").is_some() {
                out = apply(&out, &set(None))?;
            }
        } else {
            let left = read(&out)?;
            let index = left.steps.iter().position(|step| step.id == next.id);
            let ways = edges(&left);
            let named = ["after", "on", "requires"];
            let named = named.iter().any(|key| next.field(key).is_some());
            // The plain way on is not drawn to a step that others name.
            if named || index.is_some_and(|index| check::sent(&ways, index)) {
                out = apply(&out, &set(Some(Yaml::Str(new))))?;
            }
        }
    }
    apply(&out, &Edit::Add { at, step })
}

/// Refuse a change after which the line still passes but runs other steps:
/// one cut off, or one that only a failure led to.
fn same_line(line: &Line, out: &str, but: &str) -> Result<(), Problem> {
    let Ok(new) = check::read(out) else {
        // The check says what is wrong, and nothing is saved until then.
        return Ok(());
    };
    let names = |line: &Line| -> Vec<String> {
        let main = check::main_line(line).into_iter();
        let main = main.filter_map(|index| line.steps.get(index));
        let mut names: Vec<String> = main.map(|step| step.id.clone()).collect();
        names.retain(|name| name != but);
        names.sort();
        names
    };
    let (old, new) = (names(line), names(&new));
    let lost = old.iter().find(|name| !new.contains(name));
    match lost.or_else(|| new.iter().find(|name| !old.contains(name))) {
        None => Ok(()),
        Some(name) => Err(Problem::new(
            None,
            format!("This would change when `{name}` runs. Take `{name}` out first, or change the file."),
        )),
    }
}

/// `value` with every `old` step replaced by `new`, or left out.
fn swapped(value: &Yaml, old: &str, new: Option<&str>) -> Option<Yaml> {
    match value {
        Yaml::Str(name) if name == old => new.map(|new| Yaml::Str(new.into())),
        Yaml::Seq(items) => {
            let mut out: Vec<Yaml> = Vec::new();
            for item in items.iter().filter_map(|item| swapped(item, old, new)) {
                if !out.contains(&item) {
                    out.push(item);
                }
            }
            (!out.is_empty()).then_some(Yaml::Seq(out))
        }
        Yaml::Map(entries) => {
            let kept: Vec<(String, Yaml)> = entries
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), swapped(value, old, new)?)))
                .collect();
            (!kept.is_empty()).then_some(Yaml::Map(kept))
        }
        other => Some(other.clone()),
    }
}

fn reroute(step: &Step, key: &str, value: &Yaml, old: &str, new: Option<&str>) -> Option<Edit> {
    let to = swapped(value, old, new);
    (to.as_ref() != Some(value)).then(|| Edit::Set {
        id: step.id.clone(),
        key: key.into(),
        value: to,
    })
}

/// The file without a step. What led to it leads to the step after it, and
/// nothing waits for it any more. A failure leads nowhere else: the step it
/// led to is gone.
pub fn remove(text: &str, id: &str) -> Result<String, Problem> {
    let line = read(text)?;
    let at = line.steps.iter().position(|step| step.id == id);
    let at = at.ok_or_else(|| Problem::new(None, format!("There is no step `{id}`.")))?;
    let ways = edges(&line);
    let plain = |edge: &&Edge| edge.way == Way::Next;
    let on = ways.iter().filter(plain);
    let on: Vec<Option<usize>> = on
        .filter(|edge| edge.from == Some(at))
        .map(|edge| edge.to)
        .collect();
    let next = match on.first() {
        Some(to) => to.and_then(|to| line.steps.get(to)),
        None => next_on(&line, at + 1),
    };
    let next = next.map_or(DONE, |step| step.id.as_str());
    let mut out = text.to_string();
    for step in line.steps.iter().filter(|step| step.id != id) {
        for (key, value) in &step.fields {
            let kind = blocks::block(&step.block).and_then(|block| block.field(key));
            let edit = match kind.map(|field| field.kind) {
                _ if key == "on-error" => reroute(step, key, value, id, None),
                // A step cannot go to itself.
                Some(kind) if blocks::is_route(kind) => {
                    let to = if next == step.id { DONE } else { next };
                    reroute(step, key, value, id, Some(to))
                }
                Some(Kind::Step | Kind::Needs) => reroute(step, key, value, id, None),
                _ => None,
            };
            if let Some(edit) = edit {
                out = apply(&out, &edit)?;
            }
        }
    }
    out = apply(&out, &Edit::Remove { id: id.into() })?;
    // The steps it led to come after the one that led to it.
    let mut into = ways.iter().filter(plain);
    let into = into.rfind(|edge| edge.to == Some(at));
    let into = into.and_then(|edge| line.steps.get(edge.from?));
    for to in on.into_iter().flatten().filter_map(|to| line.steps.get(to)) {
        let Some(before) = into else {
            continue;
        };
        let left = read(&out)?;
        let place = |id: &str| left.steps.iter().position(|step| step.id == id);
        let (from, index) = (place(&before.id), place(&to.id));
        let ways = edges(&left);
        let led = |edge: &Edge| edge.to == index && edge.way != Way::Error;
        let there = ways.iter().any(|edge| led(edge) && edge.from == from);
        if !there
            && left
                .steps
                .iter()
                .all(|step| step.id != to.id || step.field("after").is_none())
        {
            let edit = Edit::Set {
                id: to.id.clone(),
                key: "after".into(),
                value: Some(Yaml::Str(before.id.clone())),
            };
            out = apply(&out, &edit)?;
        }
    }
    let routes = blocks::block(&line.steps[at].block).is_some_and(Block::routes);
    // A line that does not pass is being put right.
    if !routes && check::read(text).is_ok() {
        same_line(&line, &out, id)?;
    }
    forget_places(&out, id)
}

/// The file without the trigger that was added last. A line keeps one.
pub fn remove_trigger(text: &str) -> Result<String, Problem> {
    let line = read(text)?;
    let mut triggers: Vec<Yaml> = line.triggers().into_iter().cloned().collect();
    if triggers.len() < 2 {
        let message = "A line needs a trigger. Add another one first.";
        return Err(Problem::new(None, message));
    }
    triggers.pop();
    let value = match triggers.len() {
        1 => triggers.pop(),
        _ => Some(Yaml::Seq(triggers)),
    };
    let key = "trigger".to_string();
    apply(text, &Edit::Head { key, value })
}

/// The file with a step taken to another card.
pub fn carry(text: &str, id: &str, on: Option<&Place>) -> Result<String, Problem> {
    let line = read(text)?;
    let from = line.steps.iter().position(|step| step.id == id);
    let from = from.ok_or_else(|| Problem::new(None, format!("There is no step `{id}`.")))?;
    let mut to = drop_at(&line, on);
    // The place is counted without the step itself.
    if to > from {
        to -= 1;
    }
    if to == from {
        return Ok(text.into());
    }
    apply(text, &Edit::Move { id: id.into(), to })
}
