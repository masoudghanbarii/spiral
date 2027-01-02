//! The three ways a trigger can work, added to a line from the canvas's chips
//! (#4959 W51). A chip that is lit says what the file says; an unlit one adds
//! the trigger that works that way.

use super::canvas::{self, Mode, New};
use super::edit::{apply, Edit};
use super::{parse, Problem};
use crate::automation_yaml::Yaml;

/// How often an issue trigger added for polling looks.
const EVERY: &str = "1m";

/// Whether an entry of `trigger` is of this type.
fn is(trigger: &Yaml, kind: &str) -> bool {
    trigger.get("type").and_then(Yaml::as_str) == Some(kind)
}

/// The file with a trigger that works this way.
pub fn add(text: &str, mode: Mode) -> Result<String, Problem> {
    let added = |id: &'static str, text: &str| {
        canvas::add(text, New::Trigger(id), None).map(|(text, _)| text)
    };
    match mode {
        Mode::Schedule => added("schedule", text),
        Mode::Event => {
            // A webhook that looks every so often only has to stop looking.
            change(text, "webhook", None).unwrap_or_else(|| added("webhook", text))
        }
        Mode::Polling => change(text, "issue", Some(EVERY)).unwrap_or_else(|| {
            let text = added("issue", text)?;
            change(&text, "issue", Some(EVERY)).unwrap_or(Ok(text))
        }),
    }
}

/// Set or drop `every` on the line's trigger of this type. `None` when the
/// line has no such trigger, or nothing about it would change.
fn change(text: &str, kind: &str, every: Option<&str>) -> Option<Result<String, Problem>> {
    let line = parse(text).ok()?;
    let mut triggers: Vec<Yaml> = line.triggers().into_iter().cloned().collect();
    let found = triggers.iter_mut().find(|one| is(one, kind))?;
    let Yaml::Map(fields) = found else {
        return None;
    };
    let before = fields.clone();
    fields.retain(|(name, _)| name != "every");
    if let Some(every) = every {
        fields.push(("every".into(), Yaml::Str(every.into())));
    }
    if *fields == before {
        return None;
    }
    let value = match triggers.len() {
        1 => triggers.pop(),
        _ => Some(Yaml::Seq(triggers)),
    };
    let edit = Edit::Head {
        key: "trigger".into(),
        value,
    };
    Some(apply(text, &edit))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "version: 1
name: when
trigger:
  type: prompt
steps:
  - id: build
    block: agent.coding
";

    fn modes(text: &str) -> Vec<Mode> {
        let line = parse(text).unwrap_or_default();
        let shown = canvas::canvas(&line);
        let trigger = shown.cards.first();
        trigger.map_or_else(Vec::new, |card| {
            card.modes.iter().map(|(mode, _)| *mode).collect()
        })
    }

    #[test]
    fn each_chip_adds_a_trigger_that_works_that_way() -> Result<(), Problem> {
        let text = add(LINE, Mode::Schedule)?;
        assert!(modes(&text).contains(&Mode::Schedule), "{text}");
        let text = add(&text, Mode::Polling)?;
        assert!(modes(&text).contains(&Mode::Polling), "{text}");
        assert!(text.contains("every"), "{text}");
        assert!(add(&text, Mode::Schedule).is_err_and(|why| why.message.contains("already")));
        let text = add(&text, Mode::Event)?;
        assert!(crate::factory_line::check::read(&text).is_ok(), "{text}");
        Ok(())
    }
}
