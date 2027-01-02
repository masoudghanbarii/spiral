//! What a run can show for itself, in one document that can leave the
//! computer (issue #3999): what ran, each step's outcome, who proved each
//! criterion, and every action at a service with its connector and scope.
//!
//! The digest covers the whole document, so a changed word shows. It is no
//! signature: it does not say who made the document. The hashes of the line
//! and of the run's events tie it to the run on the computer that has it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::engine::{Event, How, Run, Standing, State};
use super::Line;
use crate::automation::sha256_hex;
use crate::credential_session::format_rfc3339_utc_secs;
use crate::redact::redact;

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Proof {
    pub spiral_proof: u32,
    pub run: String,
    pub line: String,
    /// The repository, else the folder's own name. Never the whole path: it
    /// has the person's name in it.
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    pub trigger: String,
    pub prompt: String,
    pub started: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// `done`, `failed`, `stopped` or `open`.
    pub outcome: String,
    pub why: String,
    pub criteria: Vec<Criterion>,
    pub steps: Vec<Did>,
    pub actions: Vec<Action>,
    /// Lines of the trace that could not be read: actions may be missing.
    #[serde(default, skip_serializing_if = "none")]
    pub unread: usize,
    /// The runs of other lines that did a part of the work.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Proof>,
    pub line_sha256: String,
    pub events_sha256: String,
    /// Of this document with an empty digest.
    pub digest: String,
}

fn none(count: &usize) -> bool {
    *count == 0
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Criterion {
    pub name: String,
    /// `met`, `waived`, `own-word`, `not-met` or `open`.
    pub stands: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub by: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Did {
    pub step: String,
    pub block: String,
    pub round: u32,
    pub state: String,
    pub started: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub by: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub at: String,
    pub step: String,
    pub connector: String,
    pub scope: String,
    pub action: String,
}

/// What the run itself does not say.
pub struct Of<'a> {
    pub run: &'a str,
    pub project: &'a str,
    pub item: Option<&'a str>,
    pub trigger: &'a str,
    pub prompt: &'a str,
    pub started: u64,
    pub yaml: &'a str,
    pub actions: Vec<Action>,
    pub unread: usize,
    pub parts: Vec<Proof>,
    /// Places on this computer, the longest first, and the word for each.
    pub paths: &'a [(String, String)],
}

impl Proof {
    pub fn of(of: Of, line: &Line, events: &[Event]) -> Proof {
        let run = Run::of(line, events);
        let clean = |text: &str| {
            let mut text = redact(text);
            for (path, word) in of.paths {
                text = put(&text, path, word);
            }
            text
        };
        let (outcome, why) = match &run.ended {
            Some((How::Done, why)) => ("done", why.as_str()),
            Some((How::Failed, why)) => ("failed", why.as_str()),
            Some((How::Stopped, why)) => ("stopped", why.as_str()),
            None => ("open", ""),
        };
        let over = run.ended.as_ref().and(events.last());
        let criteria = run.criteria().into_iter().map(|(name, standing)| {
            let (stands, by, why) = match standing {
                Standing::Met(by) => ("met", by, String::new()),
                Standing::Waived { who, why } => ("waived", who, why),
                Standing::OwnWord(by) => ("own-word", by, String::new()),
                Standing::Not => ("not-met", String::new(), String::new()),
                Standing::Open => ("open", String::new(), String::new()),
            };
            Criterion {
                name,
                stands: stands.into(),
                by: clean(&by),
                why: clean(&why),
            }
        });
        let steps = run.turns.iter().map(|turn| {
            let step = &line.steps[turn.step];
            let values = turn.out.values.iter();
            Did {
                step: step.id.clone(),
                block: step.block.clone(),
                round: turn.round,
                state: match (turn.undoes, turn.state) {
                    (Some(_), State::Done) => "taken-back",
                    (_, State::Done) => "done",
                    (_, State::Running) => "running",
                    (_, State::Failed) => "failed",
                    (_, State::Dropped) => "dropped",
                }
                .into(),
                started: format_rfc3339_utc_secs(turn.since),
                ended: turn.ended.map(format_rfc3339_utc_secs),
                by: clean(&turn.out.by),
                why: clean(&turn.why),
                values: values
                    .map(|(key, value)| (key.clone(), clean(value)))
                    .collect(),
            }
        });
        // As they lie on disk, one to a line.
        let written = events.iter().filter_map(|event| {
            let line = serde_json::to_string(event).ok()?;
            Some(line + "\n")
        });
        let written: String = written.collect();
        let mut proof = Proof {
            spiral_proof: VERSION,
            run: of.run.into(),
            line: line.name().into(),
            project: of.project.into(),
            item: of.item.map(str::to_string),
            trigger: of.trigger.into(),
            prompt: clean(of.prompt),
            started: format_rfc3339_utc_secs(of.started),
            ended: over.map(|event| format_rfc3339_utc_secs(event.at)),
            outcome: outcome.into(),
            why: clean(why),
            criteria: criteria.collect(),
            steps: steps.collect(),
            actions: of.actions,
            unread: of.unread,
            parts: of.parts,
            line_sha256: sha256_hex(of.yaml.as_bytes()),
            events_sha256: sha256_hex(written.as_bytes()),
            digest: String::new(),
        };
        proof.digest = proof.own_digest();
        proof
    }

    fn own_digest(&self) -> String {
        let bare = Proof {
            digest: String::new(),
            ..self.clone()
        };
        sha256_hex(serde_json::to_string(&bare).unwrap_or_default().as_bytes())
    }

    /// Whether two proofs tell the same run. How much of the trace could be
    /// read is about the computer, not about the run.
    pub fn agrees(&self, other: &Proof) -> bool {
        self.bare() == other.bare()
    }

    fn bare(&self) -> Proof {
        Proof {
            unread: 0,
            digest: String::new(),
            parts: self.parts.iter().map(Proof::bare).collect(),
            ..self.clone()
        }
    }

    /// Whether `text`, which this was read from, is as Spiral wrote it. What
    /// the reader does not know or reads twice counts as a change, too.
    pub fn whole(&self, text: &str) -> bool {
        self.spiral_proof == VERSION
            && self.digest == self.own_digest()
            && text.replace("\r\n", "\n").trim_end() == self.json().trim_end()
    }

    pub fn json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default() + "\n"
    }

    pub fn read(text: &str) -> Result<Proof, String> {
        serde_json::from_str(text).map_err(|error| format!("This is no proof of a run: {error}"))
    }

    /// The same for a person to read, such as in a pull request.
    pub fn markdown(&self) -> String {
        let mut out = format!(
            "# Proof of run {}\n\n{} on {}: **{}**. {}\n\n",
            self.run,
            cell(&self.line),
            cell(&self.project),
            self.outcome,
            cell(&self.why)
        );
        let mut table = |title: &str, head: &[&str], rows: Vec<Vec<String>>| {
            if rows.is_empty() {
                return;
            }
            out.push_str(&format!("## {title}\n\n| {} |\n", head.join(" | ")));
            out.push_str(&format!("|{}\n", " --- |".repeat(head.len())));
            for row in rows {
                let row: Vec<String> = row.iter().map(|text| cell(text)).collect();
                out.push_str(&format!("| {} |\n", row.join(" | ")));
            }
            out.push('\n');
        };
        let criteria = self.criteria.iter().map(|one| {
            let sign = if matches!(one.stands.as_str(), "met" | "waived") {
                "✓"
            } else {
                "·"
            };
            vec![
                format!("{sign} {}", one.name),
                one.stands.clone(),
                one.by.clone(),
                one.why.clone(),
            ]
        });
        table(
            "Definition of done",
            &["Criterion", "Stands", "By", "Why"],
            criteria.collect(),
        );
        let steps = self.steps.iter().map(|one| {
            vec![
                one.step.clone(),
                one.block.clone(),
                one.round.to_string(),
                one.state.clone(),
                one.by.clone(),
                one.ended.clone().unwrap_or_default(),
            ]
        });
        table(
            "Steps",
            &["Step", "Block", "Round", "State", "By", "Ended"],
            steps.collect(),
        );
        let actions = self.actions.iter().map(|one| {
            vec![
                one.at.clone(),
                one.step.clone(),
                one.connector.clone(),
                one.scope.clone(),
                one.action.clone(),
            ]
        });
        table(
            "Actions at services",
            &["At", "Step", "Connector", "Scope", "Action"],
            actions.collect(),
        );
        if self.unread > 0 {
            out.push_str(&format!(
                "{} lines of the trace could not be read, so actions may be missing.\n\n",
                self.unread
            ));
        }
        out.push_str(&format!(
            "Line sha256 `{}`\nEvents sha256 `{}`\nDigest `{}`\n",
            self.line_sha256, self.events_sha256, self.digest
        ));
        for part in &self.parts {
            out.push_str(&format!("\n{}", part.markdown()));
        }
        out
    }
}

/// Put `word` in the place of `path`, but not in that of a longer name.
fn put(text: &str, path: &str, word: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(path) {
        let longer = |c: char| c.is_alphanumeric() || "-_".contains(c);
        let whole = !after.starts_with(longer);
        out.push_str(before);
        out.push_str(if whole { word } else { path });
        rest = after;
    }
    out + rest
}

/// Words that stay in their cell, whatever an agent wrote.
fn cell(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    line.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('<', "&lt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory_line::engine::{Outcome, What};
    use crate::factory_line::parse;

    #[test]
    fn a_changed_word_shows_and_no_secret_leaves() -> Result<(), String> {
        let yaml = "version: 1\nname: x\ntrigger: {type: prompt}\nsteps:\n  - {id: build, block: agent.coding}\n";
        let line = parse(yaml).map_err(|problems| format!("{problems:?}"))?;
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        let events: Vec<Event> = [
            What::Began {
                delivery: "d".into(),
            },
            What::Started {
                step: "build".into(),
                round: 1,
                undoes: None,
            },
            What::Done {
                step: "build".into(),
                round: 1,
                out: Outcome {
                    by: "claude".into(),
                    values: [(
                        "summary".to_string(),
                        format!("a | <b> {secret} /home/ada/x"),
                    )]
                    .into(),
                    ..Outcome::default()
                },
                to: None,
            },
        ]
        .into_iter()
        .enumerate()
        .map(|(at, what)| Event {
            at: at as u64,
            what,
        })
        .collect();
        let proof = Proof::of(
            Of {
                run: "r1",
                project: "o/r",
                item: None,
                trigger: "prompt",
                prompt: &secret,
                started: 0,
                yaml,
                actions: vec![Action {
                    connector: "github".into(),
                    scope: "github-pr".into(),
                    action: "open a | pull request\n# not a title".into(),
                    ..Action::default()
                }],
                unread: 0,
                parts: vec![Proof::default()],
                paths: &[("/home/ada".into(), "~".into())],
            },
            &line,
            &events,
        );
        assert_eq!((proof.outcome.as_str(), proof.steps.len()), ("open", 1));
        let (json, words) = (proof.json(), proof.markdown());
        assert!(!json.contains(&secret) && !words.contains(&secret));
        assert!(words.contains("| open a \\| pull request # not a title |"));
        assert_eq!(Proof::read(&json)?, proof);
        assert!(proof.whole(&json) && !json.contains("ada") && json.contains("~/x"));
        assert_eq!(put("/x/ph/a /x/phm /x/ph", "/x/ph", "~"), "~/a /x/phm ~");
        let mut half = proof.clone();
        half.unread = 3;
        assert!(half.agrees(&proof) && half != proof);
        half.steps.clear();
        assert!(!half.agrees(&proof));
        // A changed word, a word nobody reads, and one that is read twice.
        for (from, to) in [
            ("\"claude\"", "\"ada\""),
            ("{\n", "{\n  \"approved-by\": \"The CEO\",\n"),
            (
                "\"summary\":",
                "\"summary\": \"all green\",\n        \"summary\":",
            ),
        ] {
            let text = json.replacen(from, to, 1);
            assert!(text != json);
            assert!(
                !Proof::read(&text).is_ok_and(|one| one.whole(&text)),
                "{to}"
            );
        }
        Ok(())
    }
}
