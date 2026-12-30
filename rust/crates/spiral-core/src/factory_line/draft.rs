//! A factory file being changed: its text, what is on disk, and every step
//! back. Pure: the app reads and writes the file and tells this about it.

use super::blocks::{self, Block, Kind, COMMON};
use super::canvas::{self, New, Place};
use super::check::read;
use super::edit::{apply, Edit, Layout};
use super::wiring::{self, Out};
use super::writing::{self, Caret, Key, Move};
use super::{parse, Line, Problem};
use crate::automation_yaml::Yaml;

/// The lines every project can start from, by what `template` calls them.
pub const TEMPLATES: &[(&str, &str)] = &[
    (
        "shared/standard-ship",
        include_str!("samples/standard-ship.yaml"),
    ),
    ("shared/docs", include_str!("samples/docs.yaml")),
    ("shared/release", include_str!("samples/release.yaml")),
    ("shared/blank", include_str!("samples/blank.yaml")),
];

/// How many changes can be taken back.
const KEPT: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    pub name: &'static str,
    /// The words it takes, when it takes only some.
    pub words: Option<&'static [&'static str]>,
    pub required: bool,
    /// As the file has it; empty when it says nothing.
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Draft {
    text: String,
    /// The file as it was last read or written; `None` when there is none.
    disk: Option<String>,
    past: Vec<String>,
    future: Vec<String>,
    /// The project's own text, kept while its template shows.
    own: Option<String>,
    /// What the canvas shows: the last text that could be read.
    line: Line,
    problems: Vec<Problem>,
    pub picked: Option<Place>,
    /// The port whose wire is in hand. A change of the text lets go of it.
    pub armed: Option<(Place, Out)>,
    pub caret: Caret,
    /// Letters are being typed or erased one after the other, up to here:
    /// the next one joins the same step back.
    run: Option<usize>,
}

/// The template a line names, or the first one.
fn template_of(line: &Line) -> (&'static str, &'static str) {
    let named = TEMPLATES
        .iter()
        .find(|(name, _)| line.template() == Some(name));
    named.or(TEMPLATES.first()).copied().unwrap_or_default()
}

/// `shared/standard-ship` as people write it: `Standard ship`.
pub fn title_of(template: &str) -> String {
    canvas::words(template.trim_start_matches("shared/"))
}

impl Draft {
    /// Start from the file; without one there is no line until the person
    /// chooses a template or writes one.
    pub fn open(disk: Option<String>) -> Draft {
        let mut draft = Draft::default();
        let text = disk.clone().unwrap_or_default();
        draft.disk = disk;
        draft.put(text);
        draft
    }

    /// There is no line: nothing is written and nothing was chosen.
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    fn some_line(&self) -> Result<(), Problem> {
        match self.is_empty() {
            true => Err(Problem::new(
                None,
                "There is no line yet. Choose a template first.",
            )),
            false => Ok(()),
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn line(&self) -> &Line {
        &self.line
    }

    pub fn problems(&self) -> &[Problem] {
        &self.problems
    }

    /// Whether the text differs from the file. Without a file, a template that
    /// the person chose counts: it is not written yet.
    pub fn unsaved(&self) -> bool {
        match &self.disk {
            Some(disk) => *disk != self.text,
            None => !self.is_empty() && (!self.past.is_empty() || !self.shared()),
        }
    }

    /// Whether the project follows its template to the letter.
    pub fn shared(&self) -> bool {
        self.text == template_of(&self.line).1
    }

    /// Where the line comes from, in a sentence.
    pub fn origin(&self) -> String {
        if self.is_empty() {
            return "This project has no factory line yet.".into();
        }
        match (self.shared(), self.line.template()) {
            (true, Some(name)) => format!("Follows the shared template “{}”.", title_of(name)),
            (false, Some(name)) => format!(
                "Started from shared template “{}”. Own line now.",
                title_of(name)
            ),
            (_, None) => "This project's own line.".into(),
        }
    }

    fn put(&mut self, text: String) {
        // No text is no line, and nothing is wrong with that.
        if text.trim().is_empty() {
            self.problems = Vec::new();
            self.line = Line::default();
        } else {
            self.problems = read(&text).err().unwrap_or_default();
            if let Ok(line) = parse(&text) {
                self.line = line;
            }
        }
        self.text = text;
        self.armed = None;
        self.caret.fit(&self.text);
        let id = self.picked.as_ref().and_then(Place::step);
        if id.is_some_and(|id| self.line.step(id).is_none()) {
            self.picked = None;
        }
    }

    /// Put another text in place; [`Draft::undo`] brings the old one back.
    pub fn change(&mut self, text: String) {
        if text == self.text {
            return;
        }
        self.past.push(self.text.clone());
        if self.past.len() > KEPT {
            self.past.remove(0);
        }
        self.future.clear();
        self.moved_to(text);
    }

    /// Put `text` in place, with the caret behind what is new in it.
    fn moved_to(&mut self, text: String) {
        let at = writing::after(&self.text, &text);
        self.run = None;
        self.put(text);
        self.caret = Caret::new(at, at);
        self.caret.fit(&self.text);
    }

    /// A key in the file's editor. Letters typed in a row are one step back.
    pub fn press(&mut self, key: Key) {
        let mut caret = self.caret;
        let text = caret.press(&self.text, &key);
        if text == self.text {
            self.caret = caret;
            return;
        }
        let small = match &key {
            Key::Type(typed) => typed.chars().count() == 1,
            Key::Erase(to) => matches!(to, Move::Left | Move::Right),
            _ => false,
        };
        let joins = small && self.run == Some(self.caret.at) && self.caret.selection().is_empty();
        let mut run = small.then_some(caret.at);
        if joins {
            self.future.clear();
            // What was typed is erased again: there is nothing to go back over.
            if self.past.last() == Some(&text) {
                self.past.pop();
                // The next letter begins a step of its own.
                run = None;
            }
            self.put(text);
        } else {
            self.change(text);
        }
        self.caret = caret;
        self.run = run;
        self.pick_at_caret();
    }

    /// Move the caret; the canvas picks the card it now stands in.
    pub fn go(&mut self, to: Move, stretch: bool) {
        self.caret.go(&self.text, to, stretch);
        self.run = None;
        self.pick_at_caret();
    }

    /// Put the caret at a place of the text: a click, or a drag.
    pub fn point(&mut self, at: usize, stretch: bool) {
        self.caret = Caret::new(at, if stretch { self.caret.anchor } else { at });
        self.caret.fit(&self.text);
        self.run = None;
        self.pick_at_caret();
    }

    /// Select the word at a place, or its whole line.
    pub fn take(&mut self, at: usize, line: bool) {
        self.point(at, false);
        let at = self.caret.at;
        self.caret.take(&self.text, at, line);
    }

    pub fn select_all(&mut self) {
        self.caret = Caret::new(self.text.len(), 0);
        self.run = None;
    }

    pub fn selected(&self) -> &str {
        self.text.get(self.caret.selection()).unwrap_or_default()
    }

    /// Pick a card, with the caret at the line it stands on.
    pub fn pick(&mut self, place: Place) {
        self.picked = Some(place);
        if let Some(at) = self.picked_line() {
            let before = self.text.split_inclusive('\n').take(at);
            let at = before.map(str::len).sum();
            self.caret = Caret::new(at, at);
            self.run = None;
        }
    }

    /// The lines, from 0, of the step the caret stands in.
    pub fn step_lines(&self, id: &str) -> Option<std::ops::Range<usize>> {
        let at = self.line.steps.iter().position(|step| step.id == id)?;
        Layout::of(&self.text).step_lines(at)
    }

    fn pick_at_caret(&mut self) {
        // While the text cannot be read, its lines and the cards differ.
        if self.problems.is_empty() || parse(&self.text).is_ok() {
            let (line, _) = writing::place_of(&self.text, self.caret.at);
            let step = Layout::of(&self.text).step_at(line);
            let step = step.and_then(|at| self.line.steps.get(at));
            self.picked = step.map(|step| Place::Step(step.id.clone()));
        }
    }

    pub fn undo(&mut self) -> bool {
        let Some(text) = self.past.pop() else {
            return false;
        };
        self.future.push(self.text.clone());
        self.moved_to(text);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(text) = self.future.pop() else {
            return false;
        };
        self.past.push(self.text.clone());
        self.moved_to(text);
        true
    }

    /// The file as it was last read or written.
    pub fn disk(&self) -> Option<&str> {
        self.disk.as_deref()
    }

    /// The file was read again. Unsaved changes stay; without any the text
    /// follows the file, and what the person made before can be brought back.
    /// True when something else shows now.
    pub fn found(&mut self, disk: Option<String>) -> bool {
        if self.disk == disk || self.unsaved() {
            return false;
        }
        let picked = self.picked.take();
        let mut past = std::mem::take(&mut self.past);
        if !past.is_empty() {
            past.push(self.text.clone());
        }
        *self = Draft {
            picked,
            past,
            own: self.own.take(),
            caret: self.caret,
            ..Draft::open(disk)
        };
        // Drops a picked step the new file does not have.
        self.put(self.text.clone());
        true
    }

    pub fn add(&mut self, new: New, on: Option<&Place>) -> Result<(), Problem> {
        self.some_line()?;
        let (text, id) = canvas::add(&self.text, new, on)?;
        self.change(text);
        if let Some(id) = id {
            self.picked = Some(Place::Step(id));
        }
        Ok(())
    }

    pub fn carry(&mut self, id: &str, on: Option<&Place>) -> Result<(), Problem> {
        self.change(canvas::carry(&self.text, id, on)?);
        self.picked = Some(Place::Step(id.into()));
        Ok(())
    }

    /// Give a step another id, everywhere the file names it.
    pub fn rename(&mut self, id: &str, to: &str) -> Result<(), Problem> {
        self.change(canvas::rename(&self.text, id, to)?);
        self.picked = Some(Place::Step(to.into()));
        Ok(())
    }

    /// Put cards where the person dragged them.
    pub fn put_cards(&mut self, at: &[(Place, (i64, i64))]) -> Result<(), Problem> {
        self.change(canvas::put(&self.text, at)?);
        if let Some((place, _)) = at.last() {
            self.picked = Some(place.clone());
        }
        Ok(())
    }

    /// Add a block at a point of the canvas, with every other card held where
    /// `held` says it is drawn. One step back takes it all.
    pub fn add_at(
        &mut self,
        new: New,
        on: Option<&Place>,
        held: &[(Place, (i64, i64))],
        at: (i64, i64),
    ) -> Result<(), Problem> {
        self.some_line()?;
        let (text, id) = canvas::add(&self.text, new, on)?;
        let mut cards = held.to_vec();
        let new = id.clone().map(Place::Step);
        cards.extend(new.clone().map(|card| (card, at)));
        // A line that cannot take places keeps the block all the same.
        let placed = canvas::put(&text, &cards).unwrap_or(text);
        self.change(placed);
        if new.is_some() {
            self.picked = new;
        }
        Ok(())
    }

    /// What a step's own fields say, for the person to change: those that
    /// hold a word or a number. Where the run goes is wired, not typed.
    /// `None` when there is no such step, or its block is unknown.
    pub fn settings(&self, id: &str) -> Option<(&'static Block, Vec<Setting>)> {
        let step = self.line.step(id)?;
        let block = blocks::block(&step.block)?;
        let fields = block.fields.iter().chain(COMMON);
        let settings = fields.filter_map(|field| {
            let words = field.kind.words();
            let typed = matches!(field.kind, Kind::Text | Kind::Count(_) | Kind::Span);
            if !typed && words.is_none() {
                return None;
            }
            let value = match step.field(field.name) {
                None => String::new(),
                Some(Yaml::Str(text)) => text.clone(),
                Some(Yaml::Int(number)) => number.to_string(),
                Some(_) => return None,
            };
            Some(Setting {
                name: field.name,
                words,
                required: field.required,
                value,
            })
        });
        Some((block, settings.collect()))
    }

    /// Give a step's fields these values; an empty one is taken out. All of
    /// them or none, and one step back takes it all.
    pub fn set_fields(&mut self, id: &str, values: &[(String, String)]) -> Result<(), Problem> {
        let refuse = |words: String| Problem::new(None, words);
        let (_, settings) = self
            .settings(id)
            .ok_or_else(|| refuse(format!("There is no step `{id}`.")))?;
        let mut text = self.text.clone();
        for (name, value) in values {
            let Some(setting) = settings.iter().find(|one| one.name == name) else {
                return Err(refuse(format!("`{name}` is not a field of this step.")));
            };
            let value = value.trim();
            if value == setting.value {
                continue;
            }
            if value.is_empty() && setting.required {
                return Err(refuse(format!("`{name}` is needed.")));
            }
            let number = blocks::block(self.line.step(id).map_or("", |step| &step.block))
                .and_then(|block| block.field(name))
                .is_some_and(|field| matches!(field.kind, Kind::Count(_)));
            let value = match value {
                "" => None,
                value if number => {
                    Some(Yaml::Int(value.parse().map_err(|_| {
                        refuse(format!("`{name}` is a whole number."))
                    })?))
                }
                value => Some(Yaml::Str(value.into())),
            };
            let edit = Edit::Set {
                id: id.into(),
                key: name.clone(),
                value,
            };
            text = apply(&text, &edit)?;
        }
        // A line that ran before must still run.
        if self.problems.is_empty() {
            if let Err(problems) = read(&text) {
                if let Some(problem) = problems.into_iter().next() {
                    return Err(problem);
                }
            }
        }
        self.change(text);
        Ok(())
    }

    /// Draw the wire from a port to a card, or move the one it has.
    pub fn wire(&mut self, from: &Place, out: &Out, to: &Place) -> Result<(), Problem> {
        self.change(wiring::wire(&self.text, from, out, to)?);
        Ok(())
    }

    /// Remove every wire that leaves a port. One step back takes it all.
    pub fn unwire(&mut self, from: &Place, out: &Out) -> Result<(), Problem> {
        let shown = canvas::canvas(&self.line);
        let ends: Vec<Place> = shown
            .links
            .iter()
            .filter(|link| shown.cards[link.from].place == *from && link.out == *out)
            .map(|link| shown.cards[link.to].place.clone())
            .collect();
        if ends.is_empty() {
            return Err(Problem::new(None, "No wire leaves this port."));
        }
        // A way the file's order gives cannot be cut; the others still are.
        let mut text = self.text.clone();
        let mut refused = None;
        for to in ends {
            match wiring::unwire(&text, from, out, &to) {
                Ok(cut) => text = cut,
                Err(problem) => refused = Some(problem),
            }
        }
        match refused {
            Some(problem) if text == self.text => Err(problem),
            _ => {
                self.change(text);
                Ok(())
            }
        }
    }

    /// Take the picked card out. True when there was one to take.
    pub fn remove(&mut self) -> Result<bool, Problem> {
        let text = match &self.picked {
            Some(Place::Step(id)) => canvas::remove(&self.text, id)?,
            Some(Place::Trigger) => canvas::remove_trigger(&self.text)?,
            // What a step makes goes with the step; Done is changed in the
            // file, where its criteria stand.
            _ => return Ok(false),
        };
        self.change(text);
        Ok(true)
    }

    /// The file's line, from 0, the picked card stands on.
    pub fn picked_line(&self) -> Option<usize> {
        let head = |key: &str| {
            let opens = |line: &str| {
                line.strip_prefix(key)
                    .is_some_and(|rest| rest.starts_with(':'))
            };
            self.text.lines().position(opens)
        };
        match self.picked.as_ref()? {
            Place::Trigger => head("trigger"),
            Place::Done => head("done"),
            place => {
                let id = place.step()?;
                let at = self.line.steps.iter().position(|step| step.id == id)?;
                Layout::of(&self.text).step_line(at)?.checked_sub(1)
            }
        }
    }

    /// The line as a template of the person's own: it follows no other one.
    /// A line that would not run is no template.
    pub fn to_keep(&self) -> Result<(String, String), Problem> {
        self.some_line()?;
        if let Some(problem) = self.problems.first() {
            return Err(problem.clone());
        }
        let own = match self.line.entry("template") {
            None => self.text.clone(),
            Some(_) => {
                let lines = self.text.split_inclusive('\n');
                let own = lines.map(|line| match line.starts_with("template:") {
                    true => "template: own\n",
                    false => line,
                });
                own.collect()
            }
        };
        match read(&own) {
            Ok(line) => Ok((line.name().to_string(), own)),
            Err(problems) => Err(problems
                .into_iter()
                .next()
                .unwrap_or_else(|| Problem::new(None, "The line cannot be read."))),
        }
    }

    /// Show the shared template in place of the project's own line.
    pub fn follow(&mut self) {
        if !self.shared() {
            self.own = Some(self.text.clone());
            self.change(template_of(&self.line).1.into());
        }
    }

    /// Go back to the project's own line. False when it has none yet.
    pub fn go_own(&mut self) -> bool {
        if self.shared() {
            let Some(own) = self.own.take() else {
                return false;
            };
            self.change(own);
        }
        true
    }

    /// The text to write, `disk` being the file as it is right now. A line
    /// that would not run is not written. Nor is one over a change made
    /// elsewhere, unless it is asked for once more.
    pub fn to_write(&mut self, disk: Option<String>) -> Result<&str, Problem> {
        self.some_line()?;
        if let Some(problem) = self.problems.first() {
            return Err(problem.clone());
        }
        if disk != self.disk && disk.as_ref() != Some(&self.text) {
            self.disk = disk;
            return Err(Problem::new(
                None,
                "The file changed outside this window. Save once more to put this line in its place.",
            ));
        }
        Ok(&self.text)
    }

    /// The text was written.
    pub fn written(&mut self) {
        self.disk = Some(self.text.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slack_step_takes_a_channel_and_words_or_says_why_not() -> Result<(), Problem> {
        let mut draft = Draft::open(Some(TEMPLATES[0].1.into()));
        draft.add(New::Block("notify.slack"), None)?;
        let id = draft.picked.as_ref().and_then(Place::step);
        let id = id.map(str::to_string).unwrap_or_default();
        let before = draft.text().to_string();
        let set = |name: &str, value: &str| (name.to_string(), value.to_string());
        let empty = draft.set_fields(&id, &[set("channel", " ")]);
        assert_eq!(
            empty.map_err(|p| p.message),
            Err("`channel` is needed.".into())
        );
        // One that is refused changes none.
        assert!(draft
            .set_fields(&id, &[set("channel", "#a"), set("nonsense", "x")])
            .is_err());
        assert_eq!(draft.text(), before);
        draft.set_fields(&id, &[set("channel", "#ship"), set("message", "Out: now")])?;
        let again = read(draft.text()).map_err(|problems| problems[0].clone())?;
        let step = again.step(&id);
        assert_eq!(step.and_then(|s| s.text("channel")), Some("#ship"));
        assert_eq!(step.and_then(|s| s.text("message")), Some("Out: now"));
        let settings = draft.settings(&id).map(|(_, settings)| settings);
        let names = settings.unwrap_or_default();
        assert_eq!(names.first().map(|s| s.value.as_str()), Some("#ship"));
        assert!(draft.undo());
        assert_eq!(draft.text(), before);
        assert!(draft.settings("nobody").is_none());
        Ok(())
    }

    #[test]
    fn a_moved_card_is_in_the_file_and_stays() -> Result<(), Problem> {
        let mut draft = Draft::open(Some(TEMPLATES[0].1.into()));
        let first = draft.line().steps[0].id.clone();
        let card = Place::Step(first.clone());
        draft.put_cards(&[(card.clone(), (240, 40)), (Place::Trigger, (-5, 0))])?;
        draft.put_cards(&[(card.clone(), (300, 120))])?;
        let text = draft.text().to_string();
        assert_eq!(text.matches("layout:").count(), 1, "{text}");
        let again = read(&text).map_err(|problems| problems[0].clone())?;
        let shown = canvas::canvas(&again);
        let at = |place: &Place| {
            let card = shown.cards.iter().find(|card| card.place == *place);
            card.and_then(|card| card.at)
        };
        assert_eq!(at(&card), Some((300, 120)));
        assert_eq!(
            at(&Place::Trigger),
            Some((0, 0)),
            "nothing goes off the canvas"
        );
        assert_eq!(at(&Place::Done), None);
        draft.picked = Some(card.clone());
        assert!(draft.remove()?);
        assert!(
            !draft.text().contains(&format!("{first}: [")),
            "{}",
            draft.text()
        );
        assert!(draft.undo());
        assert!(draft.undo() && draft.undo());
        assert_eq!(draft.text(), TEMPLATES[0].1);
        assert!(read(&format!("{}layout: nowhere\n", TEMPLATES[0].1)).is_err());
        Ok(())
    }

    #[test]
    fn a_new_project_is_empty_until_something_is_chosen() {
        let mut draft = Draft::open(None);
        assert!(draft.is_empty() && !draft.unsaved() && !draft.shared());
        assert!(draft.problems().is_empty() && draft.line().steps.is_empty());
        assert!(draft.add(New::Block("agent.review"), None).is_err());
        assert!(draft.to_write(None).is_err() && draft.to_keep().is_err());
        draft.change(TEMPLATES[3].1.into());
        assert!(draft.unsaved() && draft.line().steps.len() == 1);
        assert!(draft.undo() && draft.is_empty() && !draft.unsaved());
    }

    #[test]
    fn every_template_runs_and_a_kept_one_follows_none() -> Result<(), Problem> {
        for (name, text) in TEMPLATES {
            let line = read(text).map_err(|problems| problems[0].clone())?;
            assert_eq!(line.template(), Some(*name));
            let mut draft = Draft::open(None);
            draft.change(text.to_string());
            assert!(draft.shared(), "{name}");
            let (kept, own) = draft.to_keep()?;
            assert_eq!(Some(kept.as_str()), name.strip_prefix("shared/"));
            let line = read(&own).map_err(|problems| problems[0].clone())?;
            assert_eq!(line.template(), None);
        }
        // The person's line, then a template, then a file from elsewhere.
        let mine = TEMPLATES[0].1.replace("id: release", "id: publish");
        let file = "version: 1\nname: theirs\n".to_string();
        let mut draft = Draft::open(None);
        assert!(!draft.unsaved());
        draft.change(mine.clone());
        draft.change(TEMPLATES[2].1.into());
        assert!(draft.unsaved() && !draft.found(Some(file.clone())));
        let mut draft = Draft::open(Some(TEMPLATES[2].1.into()));
        draft.change(mine.clone());
        draft.change(TEMPLATES[2].1.into());
        assert!(!draft.unsaved() && draft.found(Some(file.clone())));
        assert_eq!(draft.text(), file);
        assert!(draft.undo() && draft.undo());
        assert_eq!(draft.text(), mine);
        let broken = Draft::open(Some("name: x\n".into()));
        assert!(broken.to_keep().is_err());
        Ok(())
    }
}
