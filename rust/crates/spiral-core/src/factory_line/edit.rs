//! The canvas's changes, made to the text. Only the lines a change is about
//! are touched: every other byte of the file stays.

use super::{is_name, parse, Fields, Line, Problem, Step};
use crate::automation_yaml::{self, Yaml};

/// One change a person makes on the canvas.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// Put a new step at this place in the file.
    Add {
        at: usize,
        step: Step,
    },
    Remove {
        id: String,
    },
    /// Take a step out and put it back at this place.
    Move {
        id: String,
        to: usize,
    },
    /// Set a step's field, or clear it with `None`.
    Set {
        id: String,
        key: String,
        value: Option<Yaml>,
    },
    /// Give a step another id, in every place that names it.
    Rename {
        id: String,
        to: String,
    },
    /// Set a top-level entry such as `template` or `done`, or clear it.
    Head {
        key: String,
        value: Option<Yaml>,
    },
}

/// The text after `edit`. It is handed back only when reading it gives the
/// line the edit asks for; a file written in a way this cannot change
/// safely is refused, never damaged.
pub fn apply(text: &str, edit: &Edit) -> Result<String, Problem> {
    let line = parse(text).map_err(first)?;
    let wanted = changed(line, edit)?;
    let mut file = File::of(text);
    file.apply(edit, &wanted)?;
    let out = file.lines.concat();
    match parse(&out) {
        Ok(line) if line == wanted => Ok(out),
        _ => Err(refused()),
    }
}

fn first(problems: Vec<Problem>) -> Problem {
    problems.into_iter().next().unwrap_or_else(refused)
}

fn refused() -> Problem {
    Problem::new(
        None,
        "This file is written in a way the canvas cannot change safely. Change it in the YAML editor.",
    )
}

fn no_step(id: &str) -> Problem {
    Problem::new(None, format!("There is no step `{id}`."))
}

/// What the line means after the edit.
fn changed(mut line: Line, edit: &Edit) -> Result<Line, Problem> {
    let place = |line: &Line, id: &str| {
        line.steps
            .iter()
            .position(|step| step.id == id)
            .ok_or_else(|| no_step(id))
    };
    match edit {
        Edit::Add { at, step } => {
            if line.step(&step.id).is_some() {
                let message = format!("Two steps are called `{}`.", step.id);
                return Err(Problem::new(None, message));
            }
            line.steps.insert((*at).min(line.steps.len()), step.clone());
        }
        Edit::Remove { id } => {
            let index = place(&line, id)?;
            line.steps.remove(index);
        }
        Edit::Move { id, to } => {
            let index = place(&line, id)?;
            let step = line.steps.remove(index);
            line.steps.insert((*to).min(line.steps.len()), step);
        }
        Edit::Set { id, key, value } => {
            let index = place(&line, id)?;
            if ["id", "block"].contains(&key.as_str()) {
                return Err(Problem::new(
                    None,
                    format!("`{key}` cannot be set as a field."),
                ));
            }
            set(&mut line.steps[index].fields, key, value.clone());
        }
        Edit::Rename { id, to } => {
            let index = place(&line, id)?;
            if !is_name(to) || line.step(to).is_some() {
                let message = format!("`{to}` cannot be this step's id.");
                return Err(Problem::new(None, message));
            }
            line.steps[index].id = to.clone();
            for step in &mut line.steps {
                let block = super::blocks::block(&step.block);
                for (key, value) in &mut step.fields {
                    let kind = block
                        .and_then(|block| block.field(key))
                        .map(|field| field.kind);
                    if let Some(kind) = kind {
                        renamed(kind, value, id, to);
                    }
                }
            }
        }
        Edit::Head { key, value } => {
            if key == "steps" {
                return Err(Problem::new(None, "Change the steps one by one."));
            }
            set(&mut line.head, key, value.clone());
        }
    }
    Ok(line)
}

fn set(fields: &mut Fields, key: &str, value: Option<Yaml>) {
    let place = fields.iter().position(|(name, _)| name == key);
    match (place, value) {
        (Some(place), Some(value)) => fields[place].1 = value,
        (Some(place), None) => {
            fields.remove(place);
        }
        (None, Some(value)) => fields.push((key.to_string(), value)),
        (None, None) => {}
    }
}

/// Put the new id wherever a field names the step.
fn renamed(kind: super::blocks::Kind, value: &mut Yaml, id: &str, to: &str) {
    use super::blocks::Kind;
    match (kind, value) {
        (Kind::Step | Kind::Goes, Yaml::Str(name)) if name == id => *name = to.to_string(),
        (Kind::AllGo | Kind::Needs, Yaml::Seq(items)) => {
            for item in items {
                renamed(Kind::Step, item, id, to);
            }
        }
        (Kind::Cases, Yaml::Map(cases)) => {
            for (_, step) in cases {
                renamed(Kind::Step, step, id, to);
            }
        }
        (Kind::When, Yaml::Str(question)) => {
            let words: Vec<String> = question
                .split(' ')
                .map(|word| match word.split_once('.') {
                    Some((step, field)) if step == id => format!("{to}.{field}"),
                    _ => word.to_string(),
                })
                .collect();
            *question = words.join(" ");
        }
        _ => {}
    }
}

/// Where the steps stand in a text.
pub struct Layout {
    /// The first line of each step, its comments not counted, from 0.
    starts: Vec<usize>,
    /// How far the dashes are in.
    indent: usize,
    /// The `steps:` line.
    key: Option<usize>,
    /// The first line after the last step.
    end: usize,
}

impl Layout {
    pub fn of(text: &str) -> Layout {
        let lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
        Layout::read(&lines)
    }

    /// The 1-based line a step starts on.
    pub fn step_line(&self, index: usize) -> Option<usize> {
        self.starts.get(index).map(|line| line + 1)
    }

    fn read(lines: &[String]) -> Layout {
        let key = lines
            .iter()
            .position(|line| indent_of(line) == Some(0) && key_of(line) == Some("steps"));
        let mut layout = Layout {
            starts: Vec::new(),
            indent: 2,
            key,
            end: key.map_or(lines.len(), |key| key + 1),
        };
        let Some(key) = key else {
            return layout;
        };
        for (index, line) in lines.iter().enumerate().skip(key + 1) {
            let Some(indent) = indent_of(line) else {
                continue;
            };
            let dash = line.trim_start().starts_with("- ") || line.trim() == "-";
            if layout.starts.is_empty() && dash {
                layout.indent = indent;
            }
            if indent == layout.indent && dash {
                layout.starts.push(index);
            } else if indent <= layout.indent && (indent == 0 || !layout.starts.is_empty()) {
                break;
            }
            layout.end = index + 1;
        }
        layout
    }
}

/// The spaces before a line's text; `None` for an empty line or a comment.
fn indent_of(line: &str) -> Option<usize> {
    let text = line.trim_start_matches(' ');
    let bare = text.trim();
    (!bare.is_empty() && !bare.starts_with('#')).then(|| line.len() - text.len())
}

/// The plain key a line opens with, past a dash.
fn key_of(line: &str) -> Option<&str> {
    let text = line.trim_start().trim_start_matches("- ").trim_start();
    let (key, rest) = text.split_once(':')?;
    let ends = rest.is_empty() || rest.starts_with([' ', '\n', '\r']);
    (ends && !key.contains(['"', '\'', '#', '{', '['])).then_some(key.trim())
}

struct File {
    /// Each with its own line ending.
    lines: Vec<String>,
    /// The ending the file uses.
    ending: &'static str,
}

impl File {
    fn of(text: &str) -> File {
        File {
            lines: text.split_inclusive('\n').map(str::to_string).collect(),
            ending: if text.contains("\r\n") { "\r\n" } else { "\n" },
        }
    }

    fn apply(&mut self, edit: &Edit, wanted: &Line) -> Result<(), Problem> {
        match edit {
            Edit::Add { at, step } => {
                let layout = Layout::read(&self.lines);
                let lines = self.written(step, layout.indent)?;
                self.put(*at, lines)
            }
            Edit::Remove { id } => self.take(id).map(|_| ()),
            Edit::Move { id, to } => {
                let lines = self.take(id)?;
                self.put(*to, lines)
            }
            Edit::Set { id, key, value } => self.set_field(id, key, value.as_ref()),
            Edit::Rename { id, to } => {
                // The fields first: the step still answers to its old id.
                let line = parse(&self.lines.concat()).map_err(first)?;
                for (old, new) in line.steps.iter().zip(&wanted.steps) {
                    for ((key, was), (_, is)) in old.fields.iter().zip(&new.fields) {
                        if was != is {
                            self.set_field(&old.id, key, Some(is))?;
                        }
                    }
                }
                let (start, end) = self.step(id)?;
                let at = (start..end)
                    .find(|at| key_of(&self.lines[*at]) == Some("id"))
                    .ok_or_else(refused)?;
                self.lines[at] = with_value(&self.lines[at], to).ok_or_else(refused)?;
                Ok(())
            }
            Edit::Head { key, value } => self.set_head(key, value.as_ref()),
        }
    }

    /// The lines of a step, from its dash to the last one with content.
    fn step(&self, id: &str) -> Result<(usize, usize), Problem> {
        let line = parse(&self.lines.concat()).map_err(first)?;
        let index = line
            .steps
            .iter()
            .position(|step| step.id == id)
            .ok_or_else(|| no_step(id))?;
        let layout = Layout::read(&self.lines);
        // A list the layout does not see, such as `steps: [{...}]`.
        if layout.starts.len() != line.steps.len() {
            return Err(refused());
        }
        let start = layout.starts[index];
        let end = layout.starts.get(index + 1).copied().unwrap_or(layout.end);
        let last = (start..end)
            .rev()
            .find(|at| indent_of(&self.lines[*at]).is_some())
            .unwrap_or(start);
        Ok((start, last + 1))
    }

    /// The comments right above a step belong to it.
    fn with_comments(&self, start: usize) -> usize {
        let comment = |at: &usize| self.lines[*at].trim_start().starts_with('#');
        start - (0..start).rev().take_while(comment).count()
    }

    fn take(&mut self, id: &str) -> Result<Vec<String>, Problem> {
        let (start, end) = self.step(id)?;
        let start = self.with_comments(start);
        self.end_last_line();
        Ok(self.lines.drain(start..end).collect())
    }

    fn put(&mut self, at: usize, lines: Vec<String>) -> Result<(), Problem> {
        self.end_last_line();
        let layout = Layout::read(&self.lines);
        let Some(key) = layout.key else {
            return Err(Problem::new(None, "The file has no `steps`."));
        };
        if layout.starts.is_empty() {
            // `steps: []` or `steps:` alone.
            self.lines[key] = format!("steps:{}{}", tail(&self.lines[key]), self.ending);
        }
        let place = match layout.starts.get(at) {
            Some(start) => self.with_comments(*start),
            None => layout.end,
        };
        self.lines.splice(place..place, lines);
        Ok(())
    }

    /// So that what comes after the last line starts on its own.
    fn end_last_line(&mut self) {
        if let Some(last) = self.lines.last_mut().filter(|last| !last.ends_with('\n')) {
            last.push_str(self.ending);
        }
    }

    fn written(&self, step: &Step, indent: usize) -> Result<Vec<String>, Problem> {
        let pad = " ".repeat(indent);
        let mut lines = vec![
            format!(
                "{pad}- id: {}{}",
                inline(&Yaml::Str(step.id.clone()))?,
                self.ending
            ),
            format!(
                "{pad}  block: {}{}",
                inline(&Yaml::Str(step.block.clone()))?,
                self.ending
            ),
        ];
        for (key, value) in &step.fields {
            lines.push(format!("{pad}  {key}: {}{}", inline(value)?, self.ending));
        }
        Ok(lines)
    }

    fn set_field(&mut self, id: &str, key: &str, value: Option<&Yaml>) -> Result<(), Problem> {
        let (start, end) = self.step(id)?;
        let first = &self.lines[start];
        let dash = first.len() - first.trim_start().len();
        let after = &first[dash + 1..];
        let indent = match after.trim().is_empty() {
            true => (start + 1..end)
                .find_map(|at| indent_of(&self.lines[at]))
                .ok_or_else(refused)?,
            false => dash + 1 + (after.len() - after.trim_start().len()),
        };
        self.end_last_line();
        let place = (start..end).find(|at| {
            let own = *at == start || indent_of(&self.lines[*at]) == Some(indent);
            own && key_of(&self.lines[*at]) == Some(key)
        });
        match (place, value) {
            (Some(at), Some(value)) => self.replace(at, end, indent, value),
            // The dash holds this field: moving it would rewrite the step.
            (Some(at), None) if at == start => Err(refused()),
            (Some(at), None) => {
                self.drain_value(at, end, indent);
                self.lines.remove(at);
                Ok(())
            }
            (None, Some(value)) => {
                let pad = " ".repeat(indent);
                let line = format!("{pad}{key}: {}{}", inline(value)?, self.ending);
                self.lines.insert(end, line);
                Ok(())
            }
            (None, None) => Ok(()),
        }
    }

    fn set_head(&mut self, key: &str, value: Option<&Yaml>) -> Result<(), Problem> {
        self.end_last_line();
        let end = self.lines.len();
        let place = (0..end).find(|at| {
            indent_of(&self.lines[*at]) == Some(0) && key_of(&self.lines[*at]) == Some(key)
        });
        match (place, value) {
            (Some(at), Some(value)) => self.replace(at, end, 0, value),
            (Some(at), None) => {
                self.drain_value(at, end, 0);
                self.lines.remove(at);
                Ok(())
            }
            (None, Some(value)) => {
                let block = Yaml::Map(vec![(key.to_string(), value.clone())]);
                let text = automation_yaml::serialize(&block).replace('\n', self.ending);
                self.lines
                    .extend(text.split_inclusive('\n').map(str::to_string));
                Ok(())
            }
            (None, None) => Ok(()),
        }
    }

    /// Put a value in place of the one a key has, and keep the comment that
    /// stands behind it.
    fn replace(
        &mut self,
        at: usize,
        end: usize,
        indent: usize,
        value: &Yaml,
    ) -> Result<(), Problem> {
        self.drain_value(at, end, indent);
        self.lines[at] = with_value(&self.lines[at], &inline(value)?).ok_or_else(refused)?;
        Ok(())
    }

    /// Drop the lines a key's value runs on for; its comments stay.
    fn drain_value(&mut self, at: usize, end: usize, indent: usize) {
        let mut next = at + 1;
        let mut left = end.saturating_sub(next);
        while left > 0 && next < self.lines.len() {
            left -= 1;
            match indent_of(&self.lines[next]) {
                None => next += 1,
                Some(deep) => {
                    let list = deep == indent && self.lines[next].trim_start().starts_with('-');
                    if deep <= indent && !list {
                        break;
                    }
                    self.lines.remove(next);
                }
            }
        }
    }
}

/// `  key: old  # why` with another value.
fn with_value(line: &str, value: &str) -> Option<String> {
    let colon = line.find(':')?;
    let ending = &line[line.trim_end_matches(['\n', '\r']).len()..];
    Some(format!("{}: {value}{}{ending}", &line[..colon], tail(line)))
}

/// The comment at the end of a line, with the spaces before it.
fn tail(line: &str) -> &str {
    let line = line.trim_end_matches(['\n', '\r']);
    let bare = automation_yaml::without_comment(line);
    match bare.len() == line.len() {
        true => "",
        false => &line[bare.trim_end().len()..],
    }
}

/// A value on one line.
fn inline(value: &Yaml) -> Result<String, Problem> {
    let all = |items: Vec<Result<String, Problem>>| -> Result<Vec<String>, Problem> {
        items.into_iter().collect()
    };
    Ok(match value {
        Yaml::Seq(items) => {
            let items = all(items.iter().map(flow).collect())?;
            format!("[{}]", items.join(", "))
        }
        Yaml::Map(entries) => {
            let entries = entries
                .iter()
                .map(|(key, value)| {
                    let key = flow(&Yaml::Str(key.clone()))?;
                    Ok(format!("{key}: {}", flow(value)?))
                })
                .collect();
            format!("{{{}}}", all(entries)?.join(", "))
        }
        scalar => automation_yaml::serialize(scalar).trim_end().to_string(),
    })
}

/// A value inside `[ ]` or `{ }`, where a comma or a bracket would end it.
fn flow(value: &Yaml) -> Result<String, Problem> {
    let Yaml::Str(text) = value else {
        return inline(value);
    };
    let ends = |c: char| ",[]{}#'\"\\\n\t".contains(c);
    if !text.contains(ends) && !text.contains(": ") && !text.ends_with(':') {
        return inline(value);
    }
    let text = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t");
    Ok(format!("\"{text}\""))
}
