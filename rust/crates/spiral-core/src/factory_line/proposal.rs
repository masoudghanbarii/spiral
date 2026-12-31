//! A proposed change of the factory line (#4959 W91, W93): the new text, why,
//! and what became of it. The analysis step writes one, a person decides, and
//! only then is the file changed.

use serde::{Deserialize, Serialize};

use super::check::{self, edges, Way};
use super::{Line, Step};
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
    pub commit: Option<String>,
    /// Why there is no commit.
    pub note: Option<String>,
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

/// Whether the run can get from the trigger to `to` without passing `not`.
fn reaches(line: &Line, to: &str, not: &str) -> bool {
    let all = edges(line);
    let place = |id: &str| line.steps.iter().position(|step| step.id == id);
    let (Some(to), not) = (place(to), place(not)) else {
        return false;
    };
    let mut seen = vec![false; line.steps.len()];
    let mut next: Vec<usize> = all
        .iter()
        .filter(|edge| edge.from.is_none() && edge.way != Way::Error)
        .filter_map(|edge| edge.to)
        .collect();
    while let Some(at) = next.pop() {
        if Some(at) == not || seen.get(at).copied().unwrap_or(true) {
            continue;
        }
        seen[at] = true;
        next.extend(
            all.iter()
                .filter(|edge| edge.from == Some(at))
                .filter_map(|edge| edge.to),
        );
    }
    seen.get(to).copied().unwrap_or(false)
}

fn limit(line: &Line, key: &str) -> Option<i64> {
    match line.entry("limits")?.get(key)? {
        Yaml::Int(count) => Some(*count),
        _ => None,
    }
}

/// The eval before apply: why `text` is a worse line than `base`. Empty when
/// it may be applied.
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
    if new.name() != old.name() {
        worse.push("It renames the line.".into());
    }
    for key in ["rounds", "tokens", "minutes"] {
        if let Some(before) = limit(&old, key) {
            if limit(&new, key).is_none_or(|after| after > before) {
                worse.push(format!("It raises or drops the `{key}` limit."));
            }
        }
    }
    for trigger in new.triggers() {
        if !old.triggers().contains(&trigger) {
            worse.push("It adds or changes what starts a run.".into());
            break;
        }
    }
    for name in old.criteria() {
        if !new.criteria().contains(&name) {
            worse.push(format!("It drops `{name}` from done."));
        }
    }
    for step in old.steps.iter().filter(|step| guards(step)) {
        if new.step(&step.id) != Some(step) {
            worse.push(format!("It removes or changes the check `{}`.", step.id));
            continue;
        }
        for later in old.steps.iter().filter(|later| ships(later)) {
            if !reaches(&old, &later.id, &step.id) && reaches(&new, &later.id, &step.id) {
                worse.push(format!(
                    "`{}` could be reached without `{}`.",
                    later.id, step.id
                ));
            }
        }
    }
    for step in old.steps.iter().filter(|step| ships(step)) {
        let Some(after) = new.step(&step.id) else {
            continue;
        };
        for needs in step.words("requires") {
            if !after.words("requires").contains(&needs) {
                worse.push(format!("`{}` no longer requires `{needs}`.", step.id));
            }
        }
    }
    // A step that ships and did not before needs a person to write it.
    for step in new.steps.iter().filter(|step| ships(step)) {
        if !old.steps.iter().any(|one| one.block == step.block) {
            worse.push(format!("It adds a step that ships: `{}`.", step.id));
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
        assert!(why.iter().any(|one| one.contains("without")), "{why:?}");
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
