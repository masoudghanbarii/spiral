//! Relay handoff (issue #5230): a run does one bounded slice of a long task,
//! leaves a handoff artifact, and a fresh run picks up from it. Off unless
//! `factory.toml` says `[relay] enabled = true`.
//!
//! Pure: the artifact, its strict parser and the prompt text.

use serde::{Deserialize, Serialize};

use crate::span::{ItemRef, Span, Stage};

/// The note the agent leaves in its worktree when the task is not finished.
pub const NOTE_FILE: &str = ".spiral-relay.json";
/// The span a handed-off slice records on its item.
pub const HANDOFF_KIND: &str = "relay_handoff";
/// The `run_started` attrs a run that picks a handoff up carries.
pub const ATTR_FROM_RUN: &str = "relay_from_run";
pub const ATTR_SLICE: &str = "relay_slice";
/// The artifact's schema.
pub const SCHEMA: u64 = 1;
/// A patch over this is not handed off: the artifact must hold all of it.
pub const MAX_PATCH_BYTES: usize = 2 * 1024 * 1024;
/// The most commands an artifact keeps (the newest).
pub const MAX_COMMANDS: usize = 200;
/// The most of each list the next slice's prompt quotes.
const PROMPT_COMMANDS: usize = 20;
const PROMPT_LINE_CHARS: usize = 200;

/// The `[relay]` table of `factory.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayConfig {
    pub enabled: bool,
    /// The wall-clock budget of one slice, never above `run_minutes`.
    pub slice_minutes: u64,
    /// The most slices one task takes before it waits for a person.
    pub max_slices: u64,
}

impl Default for RelayConfig {
    fn default() -> Self {
        RelayConfig {
            enabled: false,
            slice_minutes: 20,
            max_slices: 5,
        }
    }
}

impl RelayConfig {
    /// Whether the table still says what an absent one says.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == RelayConfig::default()
    }
}

/// What the agent writes in [`NOTE_FILE`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Note {
    pub remaining: String,
    pub open_questions: Vec<String>,
}

/// The note, when it says what is left.
pub fn parse_note(text: &str) -> Result<Note, String> {
    let note: Note = serde_json::from_str(text).map_err(|e| format!("relay note: {e}"))?;
    if note.remaining.trim().is_empty() {
        return Err("relay note: `remaining` is empty".to_string());
    }
    Ok(note)
}

/// One command the slice ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandRun {
    pub command: String,
    /// What the transcript says came back, `unrecorded` when it says nothing.
    pub outcome: String,
}

/// The contract between two slices. Every field is required: a reader that
/// misses one refuses, it does not guess.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub schema: u64,
    pub item: String,
    pub factory_version: String,
    /// The slice that wrote it, from 1.
    pub slice: u64,
    pub worktree: String,
    /// The task branch's whole diff against its base.
    pub patch: String,
    pub commands: Vec<CommandRun>,
    pub open_questions: Vec<String>,
    pub remaining: String,
}

/// Parse an artifact written for `item`.
pub fn parse(text: &str, item: &ItemRef) -> Result<Artifact, String> {
    let artifact: Artifact =
        serde_json::from_str(text).map_err(|e| format!("relay artifact: {e}"))?;
    if artifact.schema != SCHEMA {
        return Err(format!(
            "relay artifact: unknown schema {}",
            artifact.schema
        ));
    }
    if artifact.item != item.to_string() {
        return Err(format!("relay artifact: it belongs to {}", artifact.item));
    }
    if artifact.slice == 0
        || artifact.worktree.trim().is_empty()
        || artifact.remaining.trim().is_empty()
    {
        return Err("relay artifact: `slice`, `worktree` or `remaining` is empty".to_string());
    }
    Ok(artifact)
}

/// The commands of one attempt's transcript, the newest [`MAX_COMMANDS`].
/// A command's outcome is the `tool_result` line that follows it.
#[must_use]
pub fn commands(transcript: &str) -> Vec<CommandRun> {
    let results: Vec<_> = transcript
        .lines()
        .map(crate::transcript::parse_transcript_line)
        .collect();
    let mut runs: Vec<CommandRun> = crate::cmd_safety::scan_transcript(transcript)
        .into_iter()
        .map(|finding| {
            // `line_no` is 1-based, so it indexes the line after.
            let outcome = results
                .get(finding.line_no)
                .filter(|block| block.kind == "tool_result")
                .map(|block| clip(&block.body))
                .unwrap_or_else(|| "unrecorded".to_string());
            CommandRun {
                command: finding.command,
                outcome,
            }
        })
        .collect();
    let extra = runs.len().saturating_sub(MAX_COMMANDS);
    runs.drain(..extra);
    runs
}

fn clip(text: &str) -> String {
    text.trim().chars().take(PROMPT_LINE_CHARS).collect()
}

/// The relay section of a slice's prompt: the rules, and from the second
/// slice on what the artifact hands over.
#[must_use]
pub fn prompt_section(
    slice: u64,
    config: &RelayConfig,
    minutes: u64,
    from: Option<(&Artifact, &str)>,
) -> String {
    let mut out = format!(
        "\n\n---\n\n# Relay slice {slice} of at most {max}\n\nThis run has {minutes} minutes. \
         Commit as you go, and do not open or merge a pull request before the whole task is \
         done. While the task is unfinished keep `{NOTE_FILE}` in the worktree \
         root (never commit it) as JSON: {{\"remaining\": \"what is left, what was tried \
         and rejected, which files matter\", \"open_questions\": []}}. A fresh run that has \
         not seen this conversation continues from it. Delete the file once the whole task \
         is done.",
        max = config.max_slices,
    );
    let Some((artifact, path)) = from else {
        return out;
    };
    out.push_str(&format!(
        "\n\n## Handoff from slice {}\n\nRead the artifact before acting: `{path}` holds the \
         patch and the commands. The commits are in this worktree. If something you need is \
         missing from it, say so instead of guessing.\n\n### Remaining\n\n{}\n\n### Open \
         questions\n",
        artifact.slice, artifact.remaining
    ));
    for question in &artifact.open_questions {
        out.push_str(&format!("\n- {question}"));
    }
    if artifact.open_questions.is_empty() {
        out.push_str("\n- none recorded");
    }
    out.push_str("\n\n### Last commands\n");
    let skip = artifact.commands.len().saturating_sub(PROMPT_COMMANDS);
    for run in artifact.commands.iter().skip(skip) {
        out.push_str(&format!(
            "\n- `{}`: {}",
            clip(&run.command),
            clip(&run.outcome)
        ));
    }
    out
}

/// The handoff a slice records.
#[must_use]
pub fn handoff_span(
    item: &ItemRef,
    run: u64,
    slice: u64,
    path: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let attrs = [
        (ATTR_SLICE.to_string(), serde_json::json!(slice)),
        ("artifact".to_string(), serde_json::json!(path)),
    ]
    .into_iter()
    .collect();
    Span::new(
        crate::span::span_id("spiral", &format!("{HANDOFF_KIND}:{item}:{run}:{ts}")),
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        Stage::Build,
        HANDOFF_KIND,
        "spiral",
        factory_version,
        attrs,
    )
}

/// The handoff still waiting for a run: the newest one no run has picked up
/// and no run has started after. Returns `(from_run, slice)`.
#[must_use]
pub fn pending(spans: &[Span]) -> Option<(u64, u64)> {
    let handoff = spans
        .iter()
        .filter(|span| span.kind == HANDOFF_KIND)
        .max_by(|a, b| a.ts.cmp(&b.ts).then(a.run.cmp(&b.run)))?;
    let run = handoff.run?;
    let slice = handoff.attrs.get(ATTR_SLICE)?.as_u64()?;
    let taken = spans.iter().any(|span| {
        span.kind == "run_started"
            && (span.ts > handoff.ts
                || span.attrs.get(ATTR_FROM_RUN).and_then(|v| v.as_u64()) == Some(run))
    });
    (!taken).then_some((run, slice))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item() -> ItemRef {
        ItemRef {
            owner: "octo".into(),
            repo: "spiral".into(),
            issue: 7,
        }
    }

    fn artifact() -> Artifact {
        Artifact {
            schema: SCHEMA,
            item: item().to_string(),
            factory_version: "f".into(),
            slice: 1,
            worktree: "wt".into(),
            patch: "diff --git a/x b/x\n".into(),
            commands: vec![CommandRun {
                command: "cargo test".into(),
                outcome: "ok".into(),
            }],
            open_questions: vec!["which store?".into()],
            remaining: "the API".into(),
        }
    }

    #[test]
    fn an_artifact_missing_any_field_is_refused() {
        let value = serde_json::to_value(artifact()).unwrap_or_default();
        let full = value.as_object().cloned().unwrap_or_default();
        assert_eq!(full.len(), 9, "every field of the artifact");
        for field in full.keys() {
            let mut cut = full.clone();
            cut.remove(field);
            let text = serde_json::Value::Object(cut).to_string();
            assert!(parse(&text, &item()).is_err(), "{field} was optional");
        }
    }

    #[test]
    fn the_artifact_alone_gives_back_the_patch_and_the_commands() {
        let text = serde_json::to_string(&artifact()).unwrap_or_default();
        let read = parse(&text, &item());
        assert_eq!(read, Ok(artifact()));
    }

    #[test]
    fn another_items_artifact_is_refused() {
        let text = serde_json::to_string(&artifact()).unwrap_or_default();
        let other = ItemRef { issue: 8, ..item() };
        assert!(parse(&text, &other).is_err());
    }

    #[test]
    fn commands_carry_the_result_that_follows() {
        let log = "{\"type\":\"tool_use\",\"tool\":\"bash\",\"text\":\"ls\"}\n\
                   {\"type\":\"tool_result\",\"text\":\"a b\"}\n\
                   {\"type\":\"tool_use\",\"tool\":\"bash\",\"text\":\"pwd\"}";
        let runs = commands(log);
        let got: Vec<_> = runs
            .iter()
            .map(|r| (r.command.as_str(), r.outcome.as_str()))
            .collect();
        assert_eq!(got, [("ls", "a b"), ("pwd", "unrecorded")]);
    }

    #[test]
    fn a_handoff_is_pending_until_a_run_picks_it_up() {
        let handoff = handoff_span(&item(), 3, 1, "p", "2026-01-01T00:00:00+00:00", "f");
        assert_eq!(pending(std::slice::from_ref(&handoff)), Some((3, 1)));
        let mut started = handoff.clone();
        started.kind = "run_started".into();
        started
            .attrs
            .insert(ATTR_FROM_RUN.into(), serde_json::json!(3));
        assert_eq!(pending(&[handoff, started]), None);
    }
}
