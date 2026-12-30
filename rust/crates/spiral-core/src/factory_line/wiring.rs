//! Wires: which ways leave a card, and what drawing, moving or removing one
//! changes in the file. A wire is only what the file says.

use super::blocks::{self, Kind};
use super::canvas::{self, Place};
use super::check::{self, DONE};
use super::edit::{apply, Edit};
use super::{parse, Line, Problem, Step};
use crate::automation_yaml::Yaml;

/// A way out of a card: the port a wire leaves from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// On to the step that comes after.
    Next,
    /// A field that names where to go: `yes`, `then`, `branches`.
    Field(&'static str),
    /// One value of a switch.
    Case(String),
    /// Where the run goes when the step fails.
    Error,
}

impl Out {
    /// The words beside the port.
    pub fn label(&self) -> String {
        match self {
            Out::Next => "next".into(),
            Out::Field(name) => (*name).replace('-', " "),
            Out::Case(name) => name.clone(),
            Out::Error => "on error".into(),
        }
    }
}

/// The ways out of a card, in the order their ports stand. A step that makes
/// something hands its ways on to the card of what it makes; its error way
/// stays with the step.
pub fn ports(line: &Line, place: &Place) -> Vec<Out> {
    let Some(step) = place.step().and_then(|id| line.step(id)) else {
        return Vec::new();
    };
    let made = canvas::makes(step);
    let ways = match place {
        Place::Step(_) => !made,
        Place::Made(_) => true,
        Place::Trigger | Place::Done => false,
    };
    let mut ports = Vec::new();
    let block = blocks::block(&step.block);
    if let Some(block) = block.filter(|_| ways) {
        for field in block.fields {
            match field.kind {
                Kind::Goes | Kind::AllGo => ports.push(Out::Field(field.name)),
                Kind::Cases => {
                    if let Some(Yaml::Map(cases)) = step.field(field.name) {
                        ports.extend(cases.iter().map(|(case, _)| Out::Case(case.clone())));
                    }
                }
                _ => {}
            }
        }
        if !block.routes() && !block.stands_aside() {
            ports.push(Out::Next);
        }
    }
    if matches!(place, Place::Step(_)) {
        ports.push(Out::Error);
    }
    ports
}

fn say(message: impl Into<String>) -> Problem {
    Problem::new(None, message.into())
}

fn read(text: &str) -> Result<Line, Problem> {
    parse(text).map_err(|problems| {
        let first = problems.into_iter().next();
        first.unwrap_or_else(|| say("This is no factory file."))
    })
}

fn step_of<'a>(line: &'a Line, place: &Place) -> Result<&'a Step, Problem> {
    place
        .step()
        .and_then(|id| line.step(id))
        .ok_or_else(|| say("No wire leaves this card."))
}

fn set(text: &str, id: &str, key: &str, value: Option<Yaml>) -> Result<String, Problem> {
    let edit = Edit::Set {
        id: id.into(),
        key: key.into(),
        value,
    };
    apply(text, &edit)
}

fn list(names: Vec<String>) -> Option<Yaml> {
    (!names.is_empty()).then(|| Yaml::Seq(names.into_iter().map(Yaml::Str).collect()))
}

fn owned(step: &Step, key: &str) -> Vec<String> {
    step.words(key).into_iter().map(str::to_string).collect()
}

/// The steps that wait for `id` to fail by naming it in `catches`.
fn catchers<'a>(line: &'a Line, id: &'a str) -> impl Iterator<Item = &'a Step> {
    line.steps.iter().filter(move |step| {
        blocks::block(&step.block).is_some_and(|block| block.stands_aside())
            && step.words("catches").contains(&id)
    })
}

/// The wires the file's order draws, by the ids they join.
fn ordered_wires(line: &Line) -> Vec<(String, String)> {
    let id = |at: usize| line.steps.get(at).map(|step| step.id.clone());
    check::edges(line)
        .into_iter()
        .filter(|edge| edge.way == check::Way::Next)
        .filter_map(|edge| Some((id(edge.from?)?, id(edge.to?)?)))
        .collect()
}

/// Refuses an edit that would make the file's order draw a wire nobody asked
/// for: such a wire cannot be removed afterwards.
fn no_new_order(line: &Line, edited: &str, asked: Option<(&str, &str)>) -> Result<(), Problem> {
    let before = ordered_wires(line);
    let new = ordered_wires(&read(edited)?)
        .into_iter()
        .find(|wire| !before.contains(wire) && asked != Some((wire.0.as_str(), wire.1.as_str())));
    match new {
        Some((from, to)) => Err(say(format!(
            "The order of the file would then lead from `{from}` to `{to}`. Move a step first."
        ))),
        None => Ok(()),
    }
}

/// The text with a wire drawn from the port `out` of `from` to the card `to`.
/// A port that already has its one wire moves it. A wire the line cannot
/// carry is refused with the reason.
pub fn wire(text: &str, from: &Place, out: &Out, to: &Place) -> Result<String, Problem> {
    let line = read(text)?;
    let source = step_of(&line, from)?;
    let id = source.id.as_str();
    let target = match to {
        Place::Step(to) => to.as_str(),
        Place::Done => DONE,
        Place::Made(_) => return Err(say("That card is what a step makes. Wire to a step.")),
        Place::Trigger => return Err(say("No wire leads back to the trigger.")),
    };
    if target == id {
        return Err(say("A step cannot lead to itself."));
    }
    let aside = line
        .step(target)
        .and_then(|step| blocks::block(&step.block))
        .is_some_and(|block| block.stands_aside());
    if aside && *out != Out::Error {
        return Err(say("Only the error way leads to an error handler."));
    }
    let wired = match out {
        Out::Error => {
            // The port has one wire: every other way it fails over is cut.
            let mut text = set(text, id, "on-error", None)?;
            for handler in catchers(&line, id).filter(|step| step.id != target) {
                let mut caught = owned(handler, "catches");
                caught.retain(|one| one != id);
                if caught.is_empty() {
                    return Err(say(format!(
                        "`{}` would catch nothing. Remove it, or wire another step to it first.",
                        handler.id
                    )));
                }
                text = set(&text, &handler.id, "catches", list(caught))?;
            }
            if aside {
                let handler = line.step(target).ok_or_else(|| say("No such step."))?;
                let mut caught = owned(handler, "catches");
                if !caught.iter().any(|one| one == id) {
                    caught.push(id.into());
                    text = set(&text, target, "catches", list(caught))?;
                }
                text
            } else {
                set(&text, id, "on-error", Some(Yaml::Str(target.into())))?
            }
        }
        Out::Field("branches") => {
            let mut branches = owned(source, "branches");
            if branches.iter().any(|one| one == target) {
                return Ok(text.into());
            }
            branches.push(target.into());
            set(text, id, "branches", list(branches))?
        }
        Out::Field(field) => set(text, id, field, Some(Yaml::Str(target.into())))?,
        Out::Case(case) => {
            let Some(Yaml::Map(cases)) = source.field("cases") else {
                return Err(say("This switch has no cases."));
            };
            let mut cases = cases.clone();
            match cases.iter_mut().find(|(name, _)| name == case) {
                Some(found) => found.1 = Yaml::Str(target.into()),
                None => return Err(say(format!("There is no case `{case}`."))),
            }
            set(text, id, "cases", Some(Yaml::Map(cases)))?
        }
        Out::Next => {
            let place = |id: &str| line.steps.iter().position(|step| step.id == id);
            if target == DONE {
                return Err(say(
                    "A step ends the line by standing last. Move it there instead.",
                ));
            }
            if place(target) <= place(id) {
                return Err(say(
                    "A step comes after one that stands before it. To go back, use a Loop or a Condition.",
                ));
            }
            // The wire this port had moves: no other step stays behind it.
            let mut text = text.to_string();
            for step in &line.steps {
                if step.id != target && step.text("after") == Some(id) {
                    text = set(&text, &step.id, "after", None)?;
                }
            }
            let text = set(&text, target, "after", Some(Yaml::Str(id.into())))?;
            // The file's order is a wire too, and no edit of `after` cuts it.
            let moved = read(&text)?;
            let from = moved.steps.iter().position(|step| step.id == id);
            let stays = check::edges(&moved)
                .into_iter()
                .filter(|edge| edge.from == from && edge.way == check::Way::Next)
                .filter_map(|edge| moved.steps.get(edge.to?))
                .find(|step| step.id != target);
            if let Some(next) = stays {
                return Err(say(format!(
                    "The order of the file leads from `{id}` to `{}`. Move the step, or wire with a Condition.",
                    next.id
                )));
            }
            text
        }
    };
    let before: Vec<String> = check::read(text)
        .err()
        .unwrap_or_default()
        .into_iter()
        .map(|problem| problem.message)
        .collect();
    let new = check::read(&wired).err().unwrap_or_default();
    if let Some(problem) = new.into_iter().find(|one| !before.contains(&one.message)) {
        return Err(say(problem.message));
    }
    let asked = (*out == Out::Next).then_some((id, target));
    no_new_order(&line, &wired, asked)?;
    Ok(wired)
}

/// The text without the wire from the port `out` of `from` to `to`.
pub fn unwire(text: &str, from: &Place, out: &Out, to: &Place) -> Result<String, Problem> {
    let line = read(text)?;
    let source = step_of(&line, from)?;
    let id = source.id.as_str();
    let target = match to {
        Place::Step(to) | Place::Made(to) => to.as_str(),
        Place::Done => DONE,
        Place::Trigger => return Err(say("No wire leads back to the trigger.")),
    };
    let ordered = || {
        say("This way follows the order of the file. Move the step, or wire this port elsewhere.")
    };
    let cut = match out {
        Out::Error if source.text("on-error") == Some(target) => set(text, id, "on-error", None),
        Out::Error => {
            let handler = catchers(&line, id)
                .find(|step| step.id == target)
                .ok_or_else(|| say("There is no wire there."))?;
            let mut caught = owned(handler, "catches");
            caught.retain(|one| one != id);
            set(text, target, "catches", list(caught))
        }
        Out::Field("branches") => {
            let mut branches = owned(source, "branches");
            branches.retain(|one| one != target);
            set(text, id, "branches", list(branches))
        }
        Out::Field(field) => set(text, id, field, None),
        Out::Case(case) => {
            let Some(Yaml::Map(cases)) = source.field("cases") else {
                return Err(say("This switch has no cases."));
            };
            let mut cases = cases.clone();
            cases.retain(|(name, _)| name != case);
            let value = (!cases.is_empty()).then_some(Yaml::Map(cases));
            set(text, id, "cases", value)
        }
        Out::Next => match line.step(target) {
            Some(step) if step.text("after") == Some(id) => set(text, target, "after", None),
            _ => Err(ordered()),
        },
    };
    let cut = cut?;
    // The same way can stand by the file's order as well as by `after`.
    let still = |wire: &(String, String)| wire.0 == id && wire.1 == target;
    if *out == Out::Next && ordered_wires(&read(&cut)?).iter().any(still) {
        return Err(ordered());
    }
    // Cutting an error way gives back the order the file had before it.
    if *out != Out::Error {
        let asked = Some((id, target));
        no_new_order(&line, &cut, asked.filter(|_| *out == Out::Next))?;
    }
    Ok(cut)
}

#[cfg(test)]
mod tests {
    use super::{ports, unwire, wire, Out};
    use crate::factory_line::canvas::{canvas, Place};
    use crate::factory_line::parse;

    const LINE: &str = "version: 1
name: wires
trigger:
  - type: prompt
steps:
  - id: build
    block: agent.coding
  - id: tests
    block: gate.ci
  - id: green
    block: flow.condition
    when: tests.tests == passed
    yes: ship
    no: build
    limits: {rounds: 3, minutes: 60}
  - id: ship
    block: notify.slack
    channel: \"#a\"
    message: hi
  - id: rescue
    block: flow.error-handler
    then: done
done:
  criteria: [tests-green]
";

    fn step(id: &str) -> Place {
        Place::Step(id.into())
    }

    /// The wires as `from port to`.
    fn drawn(text: &str) -> Vec<String> {
        let line = parse(text).unwrap_or_default();
        let shown = canvas(&line);
        let name = |at: usize| shown.cards[at].place.key();
        let links = shown.links.iter();
        links
            .map(|link| format!("{} {} {}", name(link.from), link.out.label(), name(link.to)))
            .collect()
    }

    fn has(text: &str, wire: &str) -> bool {
        drawn(text).iter().any(|one| one == wire)
    }

    #[test]
    fn a_card_has_a_port_for_each_way_out() {
        let line = parse(LINE).unwrap_or_default();
        let green = ports(&line, &step("green"));
        assert_eq!(green, [Out::Field("yes"), Out::Field("no"), Out::Error]);
        assert_eq!(ports(&line, &step("build")), [Out::Next, Out::Error]);
        assert!(ports(&line, &Place::Trigger).is_empty());
        assert!(ports(&line, &Place::Done).is_empty());
    }

    #[test]
    fn a_wire_is_drawn_moved_and_removed_in_the_file() -> Result<(), crate::factory_line::Problem> {
        let text = wire(LINE, &step("green"), &Out::Field("yes"), &Place::Done)?;
        assert!(has(&text, "green yes done.card"), "{:?}", drawn(&text));
        assert!(!has(&text, "green yes ship"));
        let text = unwire(&text, &step("green"), &Out::Field("yes"), &Place::Done)?;
        assert!(!has(&text, "green yes done.card"));
        let failing = wire(LINE, &step("build"), &Out::Error, &step("rescue"))?;
        assert!(
            has(&failing, "build on error rescue"),
            "{:?}",
            drawn(&failing)
        );
        let back = unwire(&failing, &step("build"), &Out::Error, &step("rescue"))?;
        assert!(!has(&back, "build on error rescue"));
        Ok(())
    }

    #[test]
    fn a_port_keeps_one_wire() -> Result<(), crate::factory_line::Problem> {
        let failing = wire(LINE, &step("build"), &Out::Error, &step("ship"))?;
        let caught = wire(&failing, &step("build"), &Out::Error, &step("rescue"))?;
        assert!(
            has(&caught, "build on error rescue"),
            "{:?}",
            drawn(&caught)
        );
        assert!(!has(&caught, "build on error ship"), "{:?}", drawn(&caught));
        // Moving off a handler's only step is refused, never doubled.
        let off = wire(&caught, &step("build"), &Out::Error, &step("ship"));
        assert!(off.is_err_and(|problem| problem.message.contains("catch nothing")));
        // The file's order already leads on, so a second way is refused.
        let second = wire(LINE, &step("build"), &Out::Next, &step("ship"));
        assert!(second.is_err_and(|problem| problem.message.contains("order")));
        Ok(())
    }

    #[test]
    fn a_rewire_never_leaves_a_wire_the_order_drew() {
        let line = "version: 1
name: wires
trigger:
  - type: prompt
steps:
  - id: draft
    block: agent.coding
  - id: asked
    block: flow.condition
    when: draft.tests == passed
    yes: ready
    no: ready
    limits: {rounds: 3, minutes: 60}
  - id: ready
    block: gate.ci
    requires: [draft]
";
        let moved = wire(line, &step("asked"), &Out::Field("no"), &step("draft"));
        assert!(moved.is_ok(), "{moved:?}");
        let before = parse(line).unwrap_or_default();
        let after = parse(&moved.unwrap_or_default()).unwrap_or_default();
        let old = super::ordered_wires(&before);
        assert!(super::ordered_wires(&after).iter().all(|w| old.contains(w)));
    }

    #[test]
    fn an_error_wire_that_can_be_drawn_can_be_removed() {
        let (from, to) = (step("build"), step("ship"));
        let line = "version: 1
name: wires
trigger:
  - type: prompt
steps:
  - id: build
    block: agent.coding
  - id: tests
    block: gate.ci
  - id: ship
    block: notify.slack
    channel: \"#a\"
    message: hi
";
        let wired = wire(line, &from, &Out::Error, &to).unwrap_or_default();
        assert!(!wired.is_empty());
        let cut = unwire(&wired, &from, &Out::Error, &to).unwrap_or_default();
        assert_eq!(parse(&cut).ok(), parse(line).ok());
    }

    #[test]
    fn a_wire_the_line_cannot_carry_is_refused_with_the_reason() {
        let why = |from: &str, out: Out, to: Place| {
            wire(LINE, &step(from), &out, &to)
                .err()
                .map(|problem| problem.message)
                .unwrap_or_default()
        };
        assert!(why("build", Out::Next, Place::Trigger).contains("trigger"));
        assert!(why("tests", Out::Next, step("build")).contains("stands before"));
        assert!(why("build", Out::Next, step("rescue")).contains("error handler"));
        assert!(why("build", Out::Error, step("build")).contains("itself"));
        // A way that comes from the order of the file cannot be cut.
        let cut = unwire(LINE, &step("build"), &Out::Next, &step("tests"));
        assert!(cut.is_err_and(|problem| problem.message.contains("order")));
    }
}
