//! A proposed change of the factory line (#4959 W91, W93): the new text, why,
//! and what became of it. The analysis step writes one, a person decides, and
//! only then is the file changed.

use serde::{Deserialize, Serialize};

use super::check;
use super::{Fields, Line, Step};
use crate::automation_yaml::Yaml;

/// What the analysis asked for and what was decided about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    /// The project's repository, as `project_of` names it.
    pub project: String,
    /// The failure signature that led here.
    pub signature: String,
    pub title: String,
    pub reasoning: String,
    /// The file as the analysis read it; apply refuses any other.
    pub base: String,
    pub text: String,
    /// Seconds since 1970.
    pub created: u64,
    #[serde(default)]
    pub decision: Option<Decision>,
    #[serde(default)]
    pub applied: Option<Applied>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub approved: bool,
    pub by: String,
    pub at: u64,
}

/// The version an applied proposal became.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub by: String,
    pub at: u64,
    /// The commit that holds the new file.
    pub commit: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Approved,
    Rejected,
    Applied,
}

impl Proposal {
    pub fn status(&self) -> Status {
        match (&self.applied, &self.decision) {
            (Some(_), _) => Status::Applied,
            (None, None) => Status::Pending,
            (None, Some(one)) if one.approved => Status::Approved,
            (None, Some(_)) => Status::Rejected,
        }
    }

    /// Whether a person still has something to do with it.
    pub fn open(&self) -> bool {
        matches!(self.status(), Status::Pending | Status::Approved)
    }

    /// Record a person's answer. A pending one takes either; an approved one
    /// that was not applied may still be rejected. Nothing else changes.
    pub fn decide(&mut self, approved: bool, by: &str, at: u64) -> Result<(), String> {
        match (self.status(), approved) {
            (Status::Pending, _) | (Status::Approved, false) => {}
            (Status::Approved, true) => return Err("It is approved already.".into()),
            (Status::Rejected, _) => return Err("It was rejected.".into()),
            (Status::Applied, _) => return Err("It was applied already.".into()),
        }
        self.decision = Some(Decision {
            approved,
            by: by.into(),
            at,
        });
        Ok(())
    }
}

/// Steps that stand between a change and its release.
fn guards(step: &Step) -> bool {
    step.block.starts_with("gate.") || matches!(&*step.block, "flow.approval" | "agent.review")
}

fn ships(step: &Step) -> bool {
    matches!(&*step.block, "integration.merge" | "integration.release")
}

/// The fields of a step that only say something to whoever reads or does it.
/// Every other field decides where the run goes, what it waits for or what it
/// may touch.
const SAYS: [&str; 3] = ["instructions", "title", "note"];

/// The names written in either of two lists of entries, each once.
fn keys<'a>(a: &'a Fields, b: &'a Fields) -> Vec<&'a str> {
    let mut all: Vec<&str> = a.iter().chain(b).map(|(key, _)| key.as_str()).collect();
    all.sort_unstable();
    all.dedup();
    all
}

fn limit(line: &Line, key: &str) -> Option<i64> {
    match line.entry("limits")?.get(key)? {
        Yaml::Int(count) => Some(*count),
        _ => None,
    }
}

/// What the line says outside its steps: it may only get stricter.
fn head(old: &Line, new: &Line, worse: &mut Vec<String>) {
    for key in keys(&old.head, &new.head) {
        match key {
            // Where the canvas puts the cards.
            "layout" => {}
            "limits" => {
                for key in ["rounds", "tokens", "minutes"] {
                    if let Some(before) = limit(old, key) {
                        if limit(new, key).is_none_or(|after| after > before) {
                            worse.push(format!("It raises or drops the `{key}` limit."));
                        }
                    }
                }
            }
            "trigger" => {
                let before = old.triggers();
                if new.triggers().iter().any(|one| !before.contains(one)) {
                    worse.push("It adds or changes what starts a run.".into());
                }
            }
            "done" => done(old, new, worse),
            "name" if old.name() != new.name() => worse.push("It renames the line.".into()),
            _ if old.entry(key) != new.entry(key) => {
                worse.push(format!("It changes `{key}` of the line."));
            }
            _ => {}
        }
    }
}

/// The definition of done keeps everything it had; it may ask for more.
fn done(old: &Line, new: &Line, worse: &mut Vec<String>) {
    let parts = |line: &Line| match line.entry("done") {
        Some(Yaml::Map(entries)) => entries.clone(),
        _ => Fields::new(),
    };
    let (before, after) = (parts(old), parts(new));
    let value = |all: &Fields, key: &str| {
        all.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    };
    for key in keys(&before, &after) {
        let (was, is) = (value(&before, key), value(&after, key));
        if key != "criteria" {
            if was != is {
                worse.push(format!("It changes `{key}` of done."));
            }
            continue;
        }
        let list = |one: Option<Yaml>| match one {
            Some(Yaml::Seq(items)) => items,
            _ => Vec::new(),
        };
        let is = list(is);
        for item in list(was) {
            if !is.contains(&item) {
                let name = item.as_str().or_else(|| item.get("name")?.as_str());
                worse.push(format!(
                    "It drops or changes `{}` of done.",
                    name.unwrap_or("a criterion")
                ));
            }
        }
    }
}

/// The eval before apply: why `text` may not replace `base`. Empty when it may
/// be applied. The text is a model's answer to failures it read, so whatever
/// is not known to be harmless is refused: the steps stay the same, in the
/// same order, and only what a working step is told may change.
pub fn gate(base: &str, text: &str) -> Vec<String> {
    let new = match check::read(text) {
        Ok(line) => line,
        Err(problems) => return problems.iter().map(ToString::to_string).collect(),
    };
    let old = match super::parse(base) {
        Ok(line) => line,
        Err(_) => return vec!["The line it was made from does not read.".into()],
    };
    let mut worse = Vec::new();
    head(&old, &new, &mut worse);
    let shape = |line: &Line| -> Vec<(String, String)> {
        line.steps
            .iter()
            .map(|step| (step.id.clone(), step.block.clone()))
            .collect()
    };
    if shape(&old) != shape(&new) {
        worse.push("It adds, removes, renames or reorders steps.".into());
        return worse;
    }
    for (step, after) in old.steps.iter().zip(&new.steps) {
        let fixed = guards(step) || ships(step);
        for key in keys(&step.fields, &after.fields) {
            if (fixed || !SAYS.contains(&key)) && step.field(key) != after.field(key) {
                worse.push(format!("It changes `{key}` of `{}`.", step.id));
            }
        }
    }
    worse
}

/// One line of a diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Same,
    Gone,
    New,
}

/// The line diff of two files, whole.
pub fn diff<'a>(base: &'a str, text: &'a str) -> Vec<(Mark, &'a str)> {
    let a: Vec<&str> = base.lines().collect();
    let b: Vec<&str> = text.lines().collect();
    // Longest common run of lines from each pair of places to the end.
    let width = b.len() + 1;
    let mut most = vec![0u32; (a.len() + 1) * width];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            most[i * width + j] = if a[i] == b[j] {
                most[(i + 1) * width + j + 1] + 1
            } else {
                most[(i + 1) * width + j].max(most[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            out.push((Mark::Same, a[i]));
            (i, j) = (i + 1, j + 1);
        } else if i < a.len()
            && (j == b.len() || most[(i + 1) * width + j] >= most[i * width + j + 1])
        {
            out.push((Mark::Gone, a[i]));
            i += 1;
        } else {
            out.push((Mark::New, b[j]));
            j += 1;
        }
    }
    out
}

/// Unchanged lines shown round a change.
const ROUND: usize = 2;
/// The longest file that is compared, and the most rows that are shown.
const LINES: usize = 1_000;
const ROWS: usize = 300;
const WIDE: usize = 400;

/// The changed lines of a diff with a few around them; `None` stands for
/// lines left out.
fn hunks<'a>(all: &[(Mark, &'a str)]) -> Vec<Option<(Mark, &'a str)>> {
    let near = |at: usize| {
        let to = (at + ROUND + 1).min(all.len());
        all[at.saturating_sub(ROUND)..to]
            .iter()
            .any(|(mark, _)| *mark != Mark::Same)
    };
    let mut out = Vec::new();
    for (at, line) in all.iter().enumerate() {
        if near(at) {
            out.push(Some(*line));
        } else if out.last().is_some_and(Option::is_some) || out.is_empty() {
            out.push(None);
        }
    }
    out
}

/// What is shown of a change. `None` when it is too large to show whole, and
/// what cannot be read is not approved.
pub fn shown_diff(base: &str, text: &str) -> Option<Vec<Option<(Mark, String)>>> {
    let small = |one: &str| one.lines().count() <= LINES;
    if !small(base) || !small(text) {
        return None;
    }
    let all = diff(base, text);
    let rows = hunks(&all);
    let wide = |row: &Option<(Mark, &str)>| {
        row.is_some_and(|(mark, line)| mark != Mark::Same && line.chars().count() > WIDE)
    };
    if rows.len() > ROWS || rows.iter().any(wide) {
        return None;
    }
    let own = |row: Option<(Mark, &str)>| row.map(|(mark, line)| (mark, line.to_string()));
    Some(rows.into_iter().map(own).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory_line::draft::TEMPLATES;

    fn release() -> &'static str {
        TEMPLATES
            .iter()
            .find(|(name, _)| *name == "shared/release")
            .map_or("", |(_, text)| text)
    }

    #[test]
    fn a_line_that_only_says_more_passes() {
        let base = release();
        let text = base.replace("Change nothing else.", "Change nothing else. Cite commits.");
        assert_ne!(base, text);
        assert_eq!(gate(base, &text), Vec::<String>::new());
    }

    #[test]
    fn a_weaker_line_is_refused() {
        let base = release();
        for (from, to, word) in [
            ("rounds: 3", "rounds: 9", "rounds"),
            ("who: owner", "who: anyone", "approve"),
            ("requires: [ci-green]", "requires: []", ""),
            (", release-published]", "]", "release-published"),
            ("version: 1", "version: 9", "version"),
        ] {
            let why = gate(base, &base.replace(from, to));
            assert!(!why.is_empty(), "{from} -> {to} passed");
            assert!(why.iter().any(|one| one.contains(word)), "{why:?}");
        }
    }

    #[test]
    fn every_change_of_routes_shipping_or_secrets_is_refused() {
        let base = release();
        let second = "  - id: early\n    block: integration.merge\n  - id: approve\n";
        for (from, to) in [
            ("no: changelog", "no: mark-ready"),
            ("== approved", "!= approved"),
            (
                "  - id: merge\n    block: integration.merge\n    requires: [ci-green]\n",
                "  - id: merge2\n    block: integration.merge\n",
            ),
            ("  - id: approve\n", second),
            (
                "    instructions: Bring",
                "    secrets: [scope:prod-deploy]\n    instructions: Deploy, do not bring",
            ),
            ("    requires: [ci-green]\n", ""),
            (
                "    output: draft-pr\n",
                "    output: draft-pr\n    after: release\n",
            ),
            ("agent: review-agent", "agent: claude"),
            ("ask: Release this?", "ask: Carry on?"),
        ] {
            let text = base.replacen(from, to, 1);
            assert_ne!(base, text, "{from} is not in the line");
            assert!(!gate(base, &text).is_empty(), "{from} -> {to} passed");
        }
    }

    #[test]
    fn a_change_too_large_to_read_is_not_shown() {
        let base = "a\n".repeat(10);
        let shown = shown_diff(&base, &format!("{base}b\n"));
        assert_eq!(shown.map(|rows| rows.len()), Some(4));
        assert_eq!(shown_diff(&base, &"b\n".repeat(ROWS + 1)), None);
        assert_eq!(shown_diff(&base, &"a\n".repeat(LINES + 1)), None);
        assert_eq!(shown_diff(&base, &"b".repeat(WIDE + 1)), None);
    }

    #[test]
    fn only_the_lines_round_a_change_are_shown() {
        let base = "1\n2\n3\n4\n5\n6\n7\n8";
        let text = base.replace('5', "five");
        let rows = hunks(&diff(base, &text));
        let text: Vec<&str> = rows.iter().map(|row| row.map_or("⋯", |r| r.1)).collect();
        assert_eq!(text, ["⋯", "3", "4", "5", "five", "6", "7", "⋯"]);
    }

    #[test]
    fn a_route_around_a_check_is_refused() {
        let base = "version: 1
name: short
trigger:
  type: prompt
limits:
  rounds: 3
  minutes: 60
steps:
  - id: build
    block: agent.coding
    agent: claude
    output: draft-pr
  - id: check
    block: agent.review
    agent: review-agent
    on: draft-pr
  - id: approved
    block: flow.condition
    when: check.verdict == approved
    yes: mark-ready
    no: build
  - id: mark-ready
    block: gate.mark-ready
    requires: [check]
  - id: merge
    block: integration.merge
    after: mark-ready
    requires: [ci-green]
";
        assert_eq!(gate(base, base), Vec::<String>::new());
        let why = gate(base, &base.replace("no: build", "no: merge"));
        assert!(why.iter().any(|one| one.contains("`no` of")), "{why:?}");
    }

    #[test]
    fn a_diff_marks_what_went_and_came() {
        assert_eq!(
            diff("a\nb\nc", "a\nB\nc\nd"),
            [
                (Mark::Same, "a"),
                (Mark::Gone, "b"),
                (Mark::New, "B"),
                (Mark::Same, "c"),
                (Mark::New, "d"),
            ]
        );
    }

    #[test]
    fn a_decision_is_taken_once() {
        let mut one = Proposal {
            id: "a".into(),
            project: "p".into(),
            signature: String::new(),
            title: String::new(),
            reasoning: String::new(),
            base: String::new(),
            text: String::new(),
            created: 0,
            decision: None,
            applied: None,
        };
        assert!(one.decide(true, "me", 1).is_ok());
        assert!(one.decide(true, "me", 2).is_err());
        assert!(one.decide(false, "me", 3).is_ok());
        assert_eq!(one.status(), Status::Rejected);
        assert!(one.decide(true, "me", 4).is_err());
    }
}
