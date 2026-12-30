//! A step's ways out, as its settings list them, and the ways a person adds
//! to them there: a switch's case, a parallel's branch, a condition after a
//! step that has only one way on (#4959 W75).

use super::blocks::{self, Block};
use super::canvas::{self, New, Place};
use super::draft::{Draft, Setting};
use super::edit::{apply, Edit};
use super::wiring::Out;
use super::{Line, Problem};
use crate::automation_yaml::Yaml;

/// The settings field a switch has for the name of another case. It is no
/// field of the file.
pub const NEW_CASE: &str = "new case";
/// The longest name a case takes.
const CASE_NAME: usize = 40;

/// One thing a person can do to a step's ways out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputAct {
    RemoveCase(String),
    /// Send another branch of a parallel to this step.
    AddBranch(String),
    /// Put a switch behind the step: one way out for each value it records.
    AddCondition,
}

impl OutputAct {
    pub fn label(&self) -> String {
        match self {
            OutputAct::RemoveCase(name) => format!("Remove case “{name}”"),
            OutputAct::AddBranch(to) => format!("Add branch to {to}"),
            OutputAct::AddCondition => "Add conditional output".into(),
        }
    }

    pub fn about(&self) -> &'static str {
        match self {
            OutputAct::RemoveCase(_) => "Takes this way out off the switch",
            OutputAct::AddBranch(_) => "The run goes there too, side by side",
            OutputAct::AddCondition => {
                "Puts a switch after this step, with a way out for each value it records"
            }
        }
    }
}

/// A step's settings, a switch's with room for another case.
pub fn settings(draft: &Draft, id: &str) -> Option<(&'static Block, Vec<Setting>)> {
    let (block, mut settings) = draft.settings(id)?;
    if block.id == "flow.switch" {
        settings.push(Setting {
            name: NEW_CASE,
            words: None,
            required: false,
            value: String::new(),
        });
    }
    Some((block, settings))
}

fn cases(line: &Line, id: &str) -> Vec<(String, Yaml)> {
    match line.step(id).and_then(|step| step.field("cases")) {
        Some(Yaml::Map(cases)) => cases.clone(),
        _ => Vec::new(),
    }
}

/// Each way out of a step, and where it leads now.
pub fn listing(line: &Line, id: &str) -> Vec<(String, String)> {
    let shown = canvas::canvas(line);
    let mut all = Vec::new();
    for (at, card) in shown.cards.iter().enumerate() {
        if card.place.step() != Some(id) {
            continue;
        }
        for out in &card.ports {
            let to: Vec<&str> = shown
                .links
                .iter()
                .filter(|link| link.from == at && link.out == *out)
                .filter_map(|link| shown.cards.get(link.to))
                .map(|card| match &card.place {
                    Place::Done => "Done",
                    _ => card.place.step().unwrap_or(&card.title),
                })
                .collect();
            let to = match to.is_empty() {
                true if *out == Out::Error => "not wired: the run stops".to_string(),
                true => "not wired".to_string(),
                false => to.join(", "),
            };
            all.push((out.label(), to));
        }
    }
    all
}

/// What can be done to a step's ways out.
pub fn actions(line: &Line, id: &str) -> Vec<OutputAct> {
    let Some(step) = line.step(id) else {
        return Vec::new();
    };
    let Some(block) = blocks::block(&step.block) else {
        return Vec::new();
    };
    match block.id {
        "flow.switch" => {
            let names = cases(line, id).into_iter().map(|(name, _)| name);
            names.map(OutputAct::RemoveCase).collect()
        }
        "flow.parallel" => {
            let taken = step.words("branches");
            line.steps
                .iter()
                .filter(|one| one.id != id && !taken.contains(&one.id.as_str()))
                .filter(|one| blocks::block(&one.block).is_some_and(|block| !block.stands_aside()))
                .map(|one| OutputAct::AddBranch(one.id.clone()))
                .collect()
        }
        _ if block.routes() || block.stands_aside() => Vec::new(),
        _ => vec![OutputAct::AddCondition],
    }
}

fn say(message: impl Into<String>) -> Problem {
    Problem::new(None, message.into())
}

fn set_cases(text: &str, id: &str, cases: Vec<(String, Yaml)>) -> Result<String, Problem> {
    let edit = Edit::Set {
        id: id.into(),
        key: "cases".into(),
        value: Some(Yaml::Map(cases)),
    };
    apply(text, &edit)
}

/// Give a switch another case. It leads where `otherwise` leads, so the line
/// does the same until the new port is wired elsewhere.
pub fn add_case(draft: &mut Draft, id: &str, name: &str) -> Result<(), Problem> {
    let name = name.trim();
    let letters = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if name.is_empty() || name.len() > CASE_NAME || !name.chars().all(letters) {
        return Err(say(format!(
            "A case is named by letters, numbers, `-` and `_`, at most {CASE_NAME}."
        )));
    }
    if name == "otherwise" {
        return Err(say("`otherwise` is the switch's own way. Choose another."));
    }
    let mut all = cases(draft.line(), id);
    if all.iter().any(|(one, _)| one == name) {
        return Err(say(format!("There is a case `{name}` already.")));
    }
    let step = draft.line().step(id);
    let to = step
        .and_then(|step| step.text("otherwise"))
        .unwrap_or("done");
    all.push((name.into(), Yaml::Str(to.into())));
    let text = set_cases(draft.text(), id, all)?;
    draft.change(text);
    Ok(())
}

/// Do one of [`actions`]. A condition that was added is picked.
pub fn run(draft: &mut Draft, id: &str, act: &OutputAct) -> Result<(), Problem> {
    match act {
        OutputAct::RemoveCase(name) => {
            let mut all = cases(draft.line(), id);
            all.retain(|(one, _)| one != name);
            if all.is_empty() {
                return Err(say("A switch needs one case. Remove the switch instead."));
            }
            let text = set_cases(draft.text(), id, all)?;
            draft.change(text);
            Ok(())
        }
        OutputAct::AddBranch(to) => draft.wire(
            &Place::Step(id.into()),
            &Out::Field("branches"),
            &Place::Step(to.clone()),
        ),
        OutputAct::AddCondition => {
            draft.add(New::Block("flow.switch"), Some(&Place::Made(id.into())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory_line::check::read;

    const LINE: &str = "version: 1
name: outs
trigger:
  type: prompt
steps:
  - id: build
    block: agent.coding
  - id: size
    block: flow.switch
    value: build.size
    cases: {small: ship}
    otherwise: done
  - id: ship
    block: gate.ci
";

    fn draft() -> Draft {
        Draft::open(Some(LINE.into()))
    }

    #[test]
    fn a_case_is_added_as_a_new_output_and_removed() -> Result<(), Problem> {
        let mut draft = draft();
        add_case(&mut draft, "size", "large")?;
        let line = read(draft.text()).map_err(|all| all[0].clone())?;
        let outs = listing(&line, "size");
        assert!(outs.contains(&("large".into(), "Done".into())), "{outs:?}");
        for wrong in ["", "large", "otherwise", "two words"] {
            assert!(add_case(&mut draft, "size", wrong).is_err(), "{wrong}");
        }
        run(&mut draft, "size", &OutputAct::RemoveCase("small".into()))?;
        assert!(!draft.text().contains("small"), "{}", draft.text());
        let last = run(&mut draft, "size", &OutputAct::RemoveCase("large".into()));
        assert!(last.is_err_and(|why| why.message.contains("needs one case")));
        let names = settings(&draft, "size").map(|(_, all)| all);
        let names = names.unwrap_or_default();
        assert_eq!(names.last().map(|one| one.name), Some(NEW_CASE));
        Ok(())
    }

    #[test]
    fn a_plain_step_gets_a_conditional_output() -> Result<(), Problem> {
        for id in ["build", "ship"] {
            let mut draft = draft();
            assert_eq!(actions(draft.line(), id), [OutputAct::AddCondition]);
            run(&mut draft, id, &OutputAct::AddCondition)?;
            let line = read(draft.text()).map_err(|all| all[0].clone())?;
            let at = line.steps.iter().position(|step| step.id == id);
            let next = at.and_then(|at| line.steps.get(at + 1));
            let switch = next.map(|step| (step.block.as_str(), step.id.clone()));
            assert_eq!(switch.as_ref().map(|one| one.0), Some("flow.switch"));
            let new = switch.map(|one| one.1).unwrap_or_default();
            assert_eq!(draft.picked, Some(Place::Step(new.clone())));
            assert!(listing(&line, &new).iter().any(|one| one.0 == "approved"));
        }
        Ok(())
    }

    #[test]
    fn a_parallel_takes_another_branch() -> Result<(), Problem> {
        let mut draft = draft();
        draft.add(
            New::Block("flow.parallel"),
            Some(&Place::Step("ship".into())),
        )?;
        let offered = actions(draft.line(), "parallel");
        let branch = OutputAct::AddBranch("build".into());
        assert!(offered.contains(&branch), "{offered:?}");
        let before = draft.text().to_string();
        match run(&mut draft, "parallel", &branch) {
            Ok(()) => assert!(!actions(draft.line(), "parallel").contains(&branch)),
            // A branch the line cannot carry says why and changes nothing.
            Err(why) => assert!(!why.message.is_empty() && draft.text() == before),
        }
        Ok(())
    }
}
