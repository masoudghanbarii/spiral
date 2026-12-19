//! RunType — the run's origin kind, rendered as a human label (issue #289).
//!
//! The run detail view must never guess a run's type from a shared field
//! (command id, command text, or any other value two different origins can
//! produce the same one). Two runs dispatched by different triggers — a
//! schedule tick and a manual click, or a fresh run and a retry of the
//! same command — carry the same command identifier, and labelling them
//! from that shared field silently mislabels one of them. RunType is the
//! dedicated discriminator: it is set where the run is *created* (the
//! trigger path), never inferred downstream.
//!
//! Pure domain data — takes data, returns data (ADR-0001 D2).

use serde::{Deserialize, Serialize};
use std::fmt;

/// Where a run's dispatch came from. Set at creation time by the trigger
/// path; the run detail view renders [`RunType::label`] verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunType {
    /// Dispatched by the scheduler on a cron/interval tick.
    Schedule,
    /// Dispatched by a person (dashboard click, CLI invocation).
    Manual,
    /// Dispatched as a retry of a previous run (retry button, re-run).
    Retry,
    /// Dispatched by the fallback path when the primary trigger failed
    /// over (see `run_lifecycle`'s fallback concept).
    Fallback,
}

impl RunType {
    /// The human-readable label the run detail view renders next to the
    /// run timeline. One label per variant, fixed vocabulary — the UI must
    /// not synthesise labels from other run fields.
    pub fn label(self) -> &'static str {
        match self {
            RunType::Schedule => "Scheduled",
            RunType::Manual => "Manual",
            RunType::Retry => "Retry",
            RunType::Fallback => "Fallback",
        }
    }

    /// The stable machine spelling (`"schedule"`, `"manual"`, `"retry"`,
    /// `"fallback"`) used on the wire and in stored records.
    pub fn as_str(self) -> &'static str {
        match self {
            RunType::Schedule => "schedule",
            RunType::Manual => "manual",
            RunType::Retry => "retry",
            RunType::Fallback => "fallback",
        }
    }

    /// Parse the wire spelling. Unknown strings are rejected rather than
    /// guessed at — a run with an unrecognised origin renders no badge
    /// instead of a wrong one.
    pub fn parse(s: &str) -> Option<RunType> {
        match s.trim() {
            "schedule" => Some(RunType::Schedule),
            "manual" => Some(RunType::Manual),
            "retry" => Some(RunType::Retry),
            "fallback" => Some(RunType::Fallback),
            _ => None,
        }
    }
}

impl fmt::Display for RunType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_stable_and_distinct() {
        assert_eq!(RunType::Schedule.label(), "Scheduled");
        assert_eq!(RunType::Manual.label(), "Manual");
        assert_eq!(RunType::Retry.label(), "Retry");
        assert_eq!(RunType::Fallback.label(), "Fallback");
        // Pitfall regression (issue #289): labels must never collide —
        // two origins sharing a command id must render distinct labels.
        let all = [
            RunType::Schedule,
            RunType::Manual,
            RunType::Retry,
            RunType::Fallback,
        ];
        let mut labels: Vec<&str> = all.iter().map(|t| t.label()).collect();
        labels.sort_unstable();
        let before = labels.len();
        labels.dedup();
        assert_eq!(labels.len(), before, "RunType labels must be distinct");
    }

    #[test]
    fn parse_round_trips_every_variant() {
        for t in [
            RunType::Schedule,
            RunType::Manual,
            RunType::Retry,
            RunType::Fallback,
        ] {
            assert_eq!(RunType::parse(t.as_str()), Some(t));
        }
        assert_eq!(RunType::parse("nonsense"), None);
        assert_eq!(RunType::parse(""), None);
    }

    #[test]
    fn same_command_id_different_origin_renders_distinct_labels() {
        // Pitfall regression (issue #289, acceptance criterion 2): two runs
        // that share a command identifier — a scheduled dispatch and a
        // manual click on the same command — must render distinct labels.
        // The discriminator is RunType itself, never the shared field.
        struct FakeRun {
            command_id: &'static str,
            run_type: RunType,
        }
        let scheduled = FakeRun {
            command_id: "cmd-42",
            run_type: RunType::Schedule,
        };
        let manual = FakeRun {
            command_id: "cmd-42",
            run_type: RunType::Manual,
        };
        assert_eq!(
            scheduled.command_id, manual.command_id,
            "the shared field must actually collide for this to be a test"
        );
        assert_ne!(
            scheduled.run_type.label(),
            manual.run_type.label(),
            "same command id, different origin -> different label"
        );
    }

    #[test]
    fn wire_spelling_is_snake_case() {
        let json = serde_json::to_string(&RunType::Fallback).unwrap();
        assert_eq!(json, "\"fallback\"");
        let back: RunType = serde_json::from_str("\"retry\"").unwrap();
        assert_eq!(back, RunType::Retry);
    }
}
