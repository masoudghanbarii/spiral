//! spiral_core::factory_line - the factory line as code, `spiral.factory.yaml`
//! (issue #3995).
//!
//! The file is the truth and the canvas is a view of it. That gives the one
//! promise this module keeps: **nothing in the file is lost**. [`parse`]
//! reads the text into a [`Line`]; [`edit::apply`] changes the *text*, line
//! by line, so comments, order and spacing stay as the person wrote them,
//! and it hands the new text back only when reading it gives exactly the
//! line the edit asked for.
//!
//!   - [`blocks`]: the blocks a step can be, with the fields each takes. The
//!     palette, the checks and the JSON Schema all come from this one table.
//!   - [`canvas`]: the line as cards, and what a drop on them changes.
//!   - [`check`]: what makes a line safe to run - known blocks, real steps,
//!     bounded loops, no dead ends, no secret values.
//!   - [`draft`]: a file being changed, with its way back.
//!   - [`writing`]: the caret and the keys of the file's own editor.
//!   - [`evidence`]: what a condition may ask. Facts, never an opinion.
//!   - [`edit`]: the canvas's changes as text changes.
//!   - [`engine`]: what a run does next, from what has happened.
//!   - [`proof`]: what a run can show for itself, to take elsewhere.
//!   - [`triggers`]: when a line starts by itself.
//!   - [`work`]: the words an agent gets, and how its answer is read.
//!   - [`json_schema`]: the published schema, for editors and CI.
//!
//! Pure, as every module here (ADR-0001 D2): no files, no clock.

pub mod blocks;
pub mod canvas;
pub mod check;
pub mod draft;
pub mod edit;
pub mod engine;
pub mod evidence;
pub mod json_schema;
pub mod outputs;
pub mod proof;
pub mod proposal;
mod runs;
pub mod trigger_modes;
pub mod triggers;
pub mod wiring;
pub mod work;
pub mod writing;

use crate::automation_yaml::{self, Yaml};
use crate::redact::{redact, REDACTED};

/// The file, at the root of a project's repository.
pub const FILE_NAME: &str = "spiral.factory.yaml";
/// The schema version this module reads.
pub const VERSION: i64 = 1;

/// One thing wrong with a file: where, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// 1-based, when the problem sits on a line.
    pub line: Option<usize>,
    pub message: String,
}

impl Problem {
    pub fn new(line: Option<usize>, message: impl Into<String>) -> Problem {
        Problem {
            line,
            // A message quotes the file, and the file may hold a secret.
            message: hidden(&message.into()),
        }
    }
}

/// `text` without anything that looks like a secret. An address that lets
/// whoever has it post is one too.
pub(crate) fn hidden(text: &str) -> String {
    const ADDRESSES: [&str; 4] = [
        "hooks.slack.com/",
        "discord.com/api/webhooks/",
        "discordapp.com/api/webhooks/",
        "webhook.office.com/",
    ];
    let mut out = redact(text);
    for address in ADDRESSES {
        let mut from = 0;
        // Lowered this way, every letter keeps its place.
        while let Some(at) = out[from..].to_ascii_lowercase().find(address) {
            let start = from + at + address.len();
            let rest = &out[start..];
            let ends = |c: char| c.is_whitespace() || "`'\",]}".contains(c);
            let end = start + rest.find(ends).unwrap_or(rest.len());
            from = end;
            if end > start {
                out.replace_range(start..end, REDACTED);
                from = start + REDACTED.len();
            }
        }
    }
    out
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(f, "line {line}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

/// Named values in the order they were written.
pub type Fields = Vec<(String, Yaml)>;

/// One step of the line: an id, the block it is, and that block's fields.
#[derive(Debug, Clone)]
pub struct Step {
    pub id: String,
    pub block: String,
    pub fields: Fields,
    /// The 1-based line the step starts on; no part of what the step means.
    pub at: Option<usize>,
}

impl PartialEq for Step {
    fn eq(&self, other: &Step) -> bool {
        self.id == other.id && self.block == other.block && self.fields == other.fields
    }
}

impl Step {
    pub fn field(&self, key: &str) -> Option<&Yaml> {
        self.fields
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        self.field(key).and_then(Yaml::as_str)
    }

    /// The words of a field that is one word or a list of them.
    pub fn words(&self, key: &str) -> Vec<&str> {
        match self.field(key) {
            Some(Yaml::Str(word)) => vec![word],
            Some(Yaml::Seq(items)) => items.iter().filter_map(Yaml::as_str).collect(),
            _ => Vec::new(),
        }
    }
}

/// A factory line, as the file says it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Line {
    /// Every top-level entry but `steps`, in the file's order.
    pub head: Fields,
    pub steps: Vec<Step>,
}

impl Line {
    pub fn entry(&self, key: &str) -> Option<&Yaml> {
        self.head
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub fn name(&self) -> &str {
        self.entry("name").and_then(Yaml::as_str).unwrap_or("")
    }

    /// The shared template the line follows; `None` once it is its own line.
    pub fn template(&self) -> Option<&str> {
        self.entry("template")
            .and_then(Yaml::as_str)
            .filter(|template| *template != "own")
    }

    /// What starts a run. One trigger may stand without a list.
    pub fn triggers(&self) -> Vec<&Yaml> {
        match self.entry("trigger") {
            Some(Yaml::Seq(items)) => items.iter().collect(),
            Some(one @ Yaml::Map(_)) => vec![one],
            _ => Vec::new(),
        }
    }

    /// The definition of done, one name per criterion.
    pub fn criteria(&self) -> Vec<&str> {
        let criteria = self
            .entry("done")
            .and_then(|done| done.get("criteria"))
            .and_then(Yaml::as_seq);
        criteria
            .into_iter()
            .flatten()
            .filter_map(|item| match item {
                Yaml::Str(name) => Some(name.as_str()),
                other => other.get("name").and_then(Yaml::as_str),
            })
            .collect()
    }

    pub fn step(&self, id: &str) -> Option<&Step> {
        self.steps.iter().find(|step| step.id == id)
    }
}

/// Read a file. An error here means the text is no line at all; whether a
/// line may *run* is [`check::check`]'s answer.
pub fn parse(text: &str) -> Result<Line, Vec<Problem>> {
    let root = automation_yaml::parse(text)
        .map_err(|error| vec![Problem::new(error.line, error.message)])?;
    let Yaml::Map(entries) = root else {
        return Err(vec![Problem::new(
            Some(1),
            "The file needs `version`, `name` and `steps`.",
        )]);
    };
    let layout = edit::Layout::of(text);
    let mut line = Line::default();
    let mut problems = Vec::new();
    repeated(&entries, None, &mut problems);
    for (key, value) in entries {
        if key != "steps" {
            line.head.push((key, value));
            continue;
        }
        let items = match value {
            Yaml::Seq(items) => items,
            Yaml::Null => Vec::new(),
            _ => {
                problems.push(Problem::new(None, "`steps` must be a list."));
                continue;
            }
        };
        for (index, item) in items.into_iter().enumerate() {
            let at = layout.step_line(index);
            match read_step(item, at, &mut problems) {
                Some(step) => line.steps.push(step),
                None => problems.push(Problem::new(at, "A step needs an `id` and a `block`.")),
            }
        }
    }
    match problems.is_empty() {
        true => Ok(line),
        false => Err(problems),
    }
}

fn read_step(item: Yaml, at: Option<usize>, problems: &mut Vec<Problem>) -> Option<Step> {
    let Yaml::Map(entries) = item else {
        return None;
    };
    repeated(&entries, at, problems);
    let mut step = Step {
        id: String::new(),
        block: String::new(),
        fields: Vec::new(),
        at,
    };
    for (key, value) in entries {
        match (key.as_str(), value) {
            ("id", Yaml::Str(id)) => step.id = id,
            ("block", Yaml::Str(block)) => step.block = block,
            ("id" | "block", _) => return None,
            (_, value) => step.fields.push((key, value)),
        }
    }
    (!step.id.is_empty() && !step.block.is_empty()).then_some(step)
}

/// A key written twice means one of the two would be dropped in silence.
fn repeated(entries: &Fields, at: Option<usize>, problems: &mut Vec<Problem>) {
    for (index, (key, value)) in entries.iter().enumerate() {
        if entries[..index].iter().any(|(earlier, _)| earlier == key) {
            problems.push(Problem::new(at, format!("`{key}` is written twice.")));
        }
        // The steps are read one by one, each on its own line.
        if at.is_some() || key != "steps" {
            repeated_in(value, at, problems);
        }
    }
}

fn repeated_in(value: &Yaml, at: Option<usize>, problems: &mut Vec<Problem>) {
    match value {
        Yaml::Map(entries) => repeated(entries, at, problems),
        Yaml::Seq(items) => {
            for item in items {
                repeated_in(item, at, problems);
            }
        }
        _ => {}
    }
}

/// A new file for a line that has none yet. A file that exists is changed
/// with [`edit::apply`], which keeps what the person wrote.
pub fn write(line: &Line) -> String {
    let mut entries = line.head.clone();
    let steps = line
        .steps
        .iter()
        .map(|step| {
            let mut fields = vec![
                ("id".to_string(), Yaml::Str(step.id.clone())),
                ("block".to_string(), Yaml::Str(step.block.clone())),
            ];
            fields.extend(step.fields.iter().cloned());
            Yaml::Map(fields)
        })
        .collect();
    let steps = ("steps".to_string(), Yaml::Seq(steps));
    // `done` closes the file, as it closes the line.
    let end = entries
        .iter()
        .position(|(key, _)| key == "done")
        .unwrap_or(entries.len());
    entries.insert(end, steps);
    automation_yaml::serialize(&Yaml::Map(entries))
}

/// Whether `text` can name a step, a fact or a criterion: `mark-ready`.
pub fn is_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text.starts_with(|c: char| c.is_ascii_lowercase())
        && !text.ends_with('-')
        && text
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod tests;
