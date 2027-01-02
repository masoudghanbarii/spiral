//! spiral_core::failure_cause - the line that says why a command failed
//! (issue #4988): read off a failed step's output, past the progress, the
//! hints and the lines that only name the step.
//!
//! Pure: takes data and returns data - no I/O, no clock (ADR-0001 D2).

use crate::span::Span;
use serde_json::Value;

const MAX_CHARS: usize = 200;

const MARKS: [&str; 10] = [
    "error",
    "fatal",
    "panicked",
    "failed",
    "exception",
    "denied",
    "not found",
    "no such file",
    "✘",
    "✗",
];

/// Lines that say a step failed, not what failed it.
const GENERIC: [&str; 13] = [
    "hook failed",
    "hook declined",
    "exit code",
    "exit status",
    "exited with",
    "command failed",
    "could not compile",
    "aborting due to",
    "test failed, to rerun",
    "test result:",
    "failed to push",
    "process completed",
    "make: ***",
];

fn noise(line: &str, lower: &str) -> bool {
    // Hints, quoted text and locale warnings.
    line.starts_with("hint:")
        || line.starts_with('>')
        || line.starts_with('|')
        || lower.contains("setlocale")
        || lower.contains("setting locale")
        || lower.starts_with("perl: warning")
        // Progress that passed.
        || lower.ends_with("... ok")
        || lower.ends_with("passed")
        || lower.starts_with('✓')
        || lower.starts_with('✔')
        || lower.starts_with("0 errors")
}

fn masked(words: &str) -> String {
    // Redacted whole, before anything is cut.
    crate::failure_reason::masked(&crate::redact::redact(words))
}

/// The newest line of `output` that names a failure of its own; `None` when
/// no line does.
pub fn select(output: &str) -> Option<&str> {
    output.lines().rev().map(str::trim).find(|line| {
        let lower = line.to_lowercase();
        !noise(line, &lower)
            && !GENERIC.iter().any(|words| lower.contains(words))
            // A line that is one of the words alone says nothing either.
            && MARKS.iter().any(|mark| lower.contains(mark) && lower.trim_end_matches([':', '.', '!']) != *mark)
    })
}

/// [`select`], fit to keep: secrets and rooted paths masked, and cut short.
pub fn cause_line(output: &str) -> Option<String> {
    let words = masked(select(output)?);
    Some(match words.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!("{}…", words.get(..cut)?),
        None => words,
    })
}

/// The cause of one run's newest failed action, from the output its
/// `reason` carries. Says so when that output names none; `None` when no
/// action failed.
pub fn failure_cause(spans: &[&Span]) -> Option<String> {
    let span = spans.iter().rev().find(|span| {
        span.kind == "action_failed"
            && span.attrs.get("status").and_then(Value::as_str) == Some("failed")
    })?;
    let reason = span.attrs.get("reason").and_then(Value::as_str);
    Some(reason.and_then(cause_line).unwrap_or_else(|| {
        let step = crate::failed_step::step_of_attrs(&span.attrs);
        let step = step
            .as_deref()
            .map(masked)
            .unwrap_or_else(|| "action".into());
        format!("unknown cause: no cause line in the output of {step}")
    }))
}
