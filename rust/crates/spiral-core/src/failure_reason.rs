//! spiral_core::failure_reason - why a run failed or parked (issue #5100):
//! a closed class read off the run's own spans, and a short redacted
//! excerpt of the agent's last words. The class is derived in the fold, so
//! older traces classify too and nothing delays a run's terminal record.
//!
//! Pure: takes data and returns data - no I/O, no clock (ADR-0001 D2).

use crate::span::Span;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `run_finished` attribute holding [`excerpt`]'s words.
pub const LAST_REPLY_ATTR: &str = "last_reply";

const MAX_LINES: usize = 5;
const MAX_CHARS: usize = 400;

/// Why a stopped run stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonClass {
    /// The run could not be set up: agent startup, sandbox, denial.
    Setup,
    /// The agent produced nothing usable.
    NoReply,
    /// Verification or a measured gate rejected the work.
    VerificationRejected,
    CiFailure,
    /// Merging or closing failed, after the work was accepted.
    MergeFailure,
    BudgetExhausted,
    /// Cooldown or dedupe suppression.
    Suppressed,
    /// Interrupted or cancelled.
    Interrupted,
    Unknown,
}

impl ReasonClass {
    /// The stable serialized name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::NoReply => "no_reply",
            Self::VerificationRejected => "verification_rejected",
            Self::CiFailure => "ci_failure",
            Self::MergeFailure => "merge_failure",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Suppressed => "suppressed",
            Self::Interrupted => "interrupted",
            Self::Unknown => "unknown",
        }
    }
}

fn attr<'a>(span: &'a Span, key: &str) -> Option<&'a str> {
    span.attrs.get(key).and_then(Value::as_str)
}

/// The class of one stopped run, from its chronological spans. The later
/// pipeline stage wins (merge over CI over verification over setup); no
/// evidence is `Unknown`, never a guess.
pub fn classify(spans: &[&Span]) -> ReasonClass {
    let any = |test: &dyn Fn(&Span) -> bool| spans.iter().any(|span| test(span));
    let kind = |name: &str| any(&|span| span.kind == name);
    let finish = spans.iter().rev().find(|span| span.kind == "run_finished");
    let status = finish.and_then(|span| attr(span, "status"));
    if matches!(status, Some("interrupted" | "timeout"))
        && !any(&|span| span.id.starts_with("budget_parked:"))
        || finish.is_none() && kind("agent_exit")
    {
        ReasonClass::Interrupted
    } else if any(&|span| span.id.starts_with("budget_parked:")) {
        ReasonClass::BudgetExhausted
    } else if kind("merge_refused") {
        ReasonClass::MergeFailure
    } else if any(&|span| {
        span.kind == "ci_completed" && attr(span, "conclusion") == Some("failure")
    }) {
        ReasonClass::CiFailure
    } else if any(&|span| span.kind == "verdict" && attr(span, "overall") == Some("fail"))
        || kind("anti_churn")
        || kind("diff_size_exceeded")
    {
        ReasonClass::VerificationRejected
    } else if kind("agent_startup_failed")
        || kind("sandbox_error")
        || kind("run_denied")
        || kind("plugin_denied")
        || kind("permission_denied")
    {
        ReasonClass::Setup
    } else if kind("empty_run") {
        ReasonClass::NoReply
    } else {
        ReasonClass::Unknown
    }
}

/// The agent's last words in a transcript of agent events (see
/// [`crate::agent_words`]): the newest reply or provider error. Fenced
/// blocks (command output) are dropped, secrets and paths are masked,
/// whitespace collapsed, and lines and length capped; a cut ends in `…`.
/// `None` when the agent said nothing readable.
pub fn excerpt(transcript: &str) -> Option<String> {
    transcript.lines().rev().find_map(|line| {
        let event: Value = serde_json::from_str(line).ok()?;
        let words = match event["type"].as_str()? {
            "text" => event["part"]["text"].as_str()?,
            "error" => event["error"]["message"]
                .as_str()
                .or_else(|| event["error"]["data"]["message"].as_str())?,
            _ => return None,
        };
        clean(words)
    })
}

pub(crate) fn clean(words: &str) -> Option<String> {
    let mut fenced = false;
    let lines: Vec<String> = crate::redact::redact(words)
        .lines()
        .filter(|line| {
            let fence = line.trim_start().starts_with("```");
            fenced ^= fence;
            !fence && !fenced
        })
        .map(masked)
        .filter(|line| !line.is_empty())
        .collect();
    // The end of a reply is where the agent says how it went.
    let skipped = lines.len().saturating_sub(MAX_LINES);
    let text = lines.get(skipped..)?.join("\n");
    let chars = text.chars().count();
    let tail: String = text.chars().skip(chars.saturating_sub(MAX_CHARS)).collect();
    let cut = skipped > 0 || chars > MAX_CHARS;
    (!tail.is_empty()).then(|| if cut { format!("…{tail}") } else { tail })
}

/// One already redacted line: paths masked, whitespace collapsed.
pub(crate) fn masked(line: &str) -> String {
    line.split_whitespace()
        .map(mask_path)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A word holding a filesystem path becomes `[path]`.
fn mask_path(word: &str) -> &str {
    let bare = word.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '/' && c != '~');
    let rooted = (bare.starts_with('/') && bare.len() > 1) || bare.starts_with("~/");
    let inner = [
        "=/",
        "=~/",
        "(/",
        "(~/",
        "///",
        ":/Users/",
        ":/home/",
        ":/tmp/",
        "\\Users\\",
    ];
    if rooted || inner.iter().any(|mark| word.contains(mark)) {
        "[path]"
    } else {
        word
    }
}
