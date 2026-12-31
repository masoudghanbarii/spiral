//! What a stopped run's notification says (issue #5007): the agent's own
//! last message, else a sentence about the last tool it called, else a
//! plain completion sentence. The text a tool printed is never read.
//!
//! The runner builds the [`Notice`] where the transcript is still at hand
//! and keeps it on the run's finish ([`NOTICE_ATTR`]). A finish without
//! one, or with one whose marker cannot be read, says the kind's plain
//! words and quotes nothing.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `run_finished` attribute holding the run's [`Notice`].
pub const NOTICE_ATTR: &str = "notice";

/// Where a notice's words come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The agent's reply.
    Assistant,
    /// A sentence about a tool call.
    Tool,
    /// The error that ended the turn.
    Error,
    /// The turn named neither.
    Generic,
}

/// One notification's words and what they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub body: String,
    pub origin: Origin,
    /// Whether the words come from a tool call. Never defaulted: a record
    /// without it is unknown, not "no".
    pub tool_output: bool,
}

impl Notice {
    fn of(body: String, origin: Origin) -> Notice {
        Notice {
            body,
            origin,
            tool_output: origin == Origin::Tool,
        }
    }
}

/// The notice for the newest attempt in `transcript` (lines of agent
/// events, each attempt behind its `# run ` header).
#[must_use]
pub fn build(transcript: &str) -> Notice {
    let mut tool = None;
    for line in transcript.lines().rev() {
        if line.starts_with("# run ") {
            break;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let (words, origin) = match event["type"].as_str() {
            Some("text") => (event["part"]["text"].as_str(), Origin::Assistant),
            Some("error") => (
                event["error"]["message"]
                    .as_str()
                    .or_else(|| event["error"]["data"]["message"].as_str()),
                Origin::Error,
            ),
            Some("tool_use") => {
                tool = tool.or_else(|| tool_sentence(&event["part"]));
                continue;
            }
            _ => continue,
        };
        if let Some(words) = words.and_then(crate::failure_reason::clean) {
            let one_line = words.split_whitespace().collect::<Vec<_>>().join(" ");
            return Notice::of(one_line, origin);
        }
    }
    match tool {
        Some(sentence) => Notice::of(sentence, Origin::Tool),
        None => Notice::of("the run ended with no message".into(), Origin::Generic),
    }
}

/// The name of the tool and how it ended. Nothing it was given or printed.
fn tool_sentence(part: &Value) -> Option<String> {
    let name = part["tool"].as_str()?;
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
    if name.is_empty() || name.len() > 64 || !name.chars().all(plain) {
        return None;
    }
    let ended = match part["state"]["status"].as_str() {
        Some("completed") => "completed",
        Some("error") => "failed",
        _ => "did not finish",
    };
    Some(format!(
        "the run's last step was the `{name}` tool, which {ended}"
    ))
}

/// A recorded notice. `None`, so the safe path, when a field is missing or
/// the marker disagrees with the origin.
#[must_use]
pub fn recorded(attr: Option<&Value>) -> Option<Notice> {
    let notice = Notice::deserialize(attr?).ok()?;
    let agrees = notice.tool_output == (notice.origin == Origin::Tool);
    (agrees && !notice.body.trim().is_empty()).then_some(notice)
}
