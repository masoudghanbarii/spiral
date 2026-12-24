//! spiral_core::intent — the task-intent classifier for the intake fast
//! path (issue #169). The intake currently judges every admitted event
//! the same: run the triage → build → verify → merge lifecycle. But a
//! share of incoming items needs no code change at all — a health-check
//! ping, a question, a status query — and running those through the
//! full pipeline burns a run, a model and a reviewer on nothing.
//!
//! The classifier reads exactly what the queued material carries —
//! the issue title, the issue body, a triggering comment's body and
//! the issue's label names — and returns the item's [`TaskIntent`].
//! It is deliberately conservative: an ambiguous item is
//! [`TaskIntent::CodeChange`], the default the full pipeline exists
//! for, so the fast path only ever takes items that are unmistakably
//! asking for no work:
//!
//!   * [`TaskIntent::HealthCheck`] — the item's whole content is a
//!     liveness probe (`ping`, `health check`, `heartbeat`, …), with
//!     no code-change verb anywhere in it;
//!   * [`TaskIntent::Informational`] — the item asks a question or
//!     carries an explicit informational prefix — a question mark is
//!     the one punctuation a probe never needs, but every question
//!     has. A body that reads like a spec (an acceptance-criteria
//!     checklist or a code fence) is a change request even when the
//!     title asks a question;
//!   * [`TaskIntent::CodeChange`] — everything else, unchanged
//!     pipeline.
//!
//! A dedicated label wins outright (`health-check`, `question`, …):
//! the operator labelled it, the classifier does not second-guess a
//! human. "Add a health-check endpoint" stays a change request — the
//! code-change verb decides, the words inside it never do.
//!
//! All matching is over lowercased, alphanumeric tokens: a substring
//! match would misread "shipping" as a ping and "important" as porting
//! work. Pure: takes strings, returns an enum — no I/O, no clock, no
//! spawning (ADR-0001 D2).

use serde::{Deserialize, Serialize};

/// The task intents the intake distinguishes (issue #169). Serialised
/// snake_case — the same spelling the fast-path span's `attrs.intent`
/// carries, and the fold later surfaces on the item view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskIntent {
    /// A liveness probe: the item asks "are you there", needs no work,
    /// and resolves on the fast path.
    HealthCheck,
    /// A question or status query: no code modification, resolved with
    /// an informational response on the fast path.
    Informational,
    /// A code-change request: the full pipeline, exactly as before.
    CodeChange,
}

impl TaskIntent {
    /// The snake_case spelling the spans and the API carry.
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskIntent::HealthCheck => "health_check",
            TaskIntent::Informational => "informational",
            TaskIntent::CodeChange => "code_change",
        }
    }

    /// The snake_case spelling back — `None` for any other text (the
    /// fold leaves an unreadable spelling alone, never invents one).
    pub fn parse_name(text: &str) -> Option<TaskIntent> {
        match text {
            "health_check" => Some(TaskIntent::HealthCheck),
            "informational" => Some(TaskIntent::Informational),
            "code_change" => Some(TaskIntent::CodeChange),
            _ => None,
        }
    }

    /// Whether the intent takes the fast path: the implementation
    /// pipeline never needs to run.
    pub fn is_fast_path(&self) -> bool {
        !matches!(self, TaskIntent::CodeChange)
    }

    /// The resolution note the fast-path span records (issue #169):
    /// one line that says what happened to the item and why nothing
    /// was built. Empty for [`TaskIntent::CodeChange`], which has no
    /// fast path to note.
    pub fn response(&self) -> &'static str {
        match self {
            TaskIntent::HealthCheck => {
                "pong — the pipeline is receiving events; this health \
                 check was resolved without a build job (the fast path)."
            }
            TaskIntent::Informational => {
                "answered as an informational request — the item was \
                 read; no code was changed and no build job was queued \
                 (the fast path)."
            }
            TaskIntent::CodeChange => "",
        }
    }
}

/// The exact label spellings that pin an intent outright (issue #169):
/// a human named the intent, the classifier trusts the label. A
/// `bug` label beside it never matters — only these exact names do.
pub const HEALTH_CHECK_LABELS: &[&str] = &["health-check", "health check", "healthcheck", "ping"];
pub const INFORMATIONAL_LABELS: &[&str] = &[
    "question",
    "informational",
    "information-only",
    "information only",
    "no-code-change",
    "no code change",
];

/// The code-change verb stems (issue #169): a token starting with one
/// of these makes the item a change request whatever else it says —
/// "add a health-check endpoint" is work, not a probe. Stems, not
/// words: `add` matches `adds`/`added`/`adding` too.
pub const CODE_CHANGE_VERB_STEMS: &[&str] = &[
    "add",
    "backport",
    "build",
    "chang",
    "creat",
    "delet",
    "extend",
    "fix",
    "implement",
    "introduc",
    "migrat",
    "modifi",
    "patch",
    "refactor",
    "remov",
    "rework",
    "revamp",
    "ship",
    "updat",
    "upgrad",
    "wire",
    "writ",
];

/// The liveness-probe tokens and phrases (issue #169), matched over
/// the lowercased text: whole tokens for the probe words, substrings
/// for the multi-word phrases.
pub const HEALTH_CHECK_TOKENS: &[&str] = &[
    "heartbeat",
    "healthcheck",
    "liveness",
    "ping",
    "pings",
    "pinging",
];
pub const HEALTH_CHECK_PHRASES: &[&str] = &[
    "are you alive",
    "are you there",
    "connectivity check",
    "health check",
    "health-check",
];

/// The informational prefixes and the question punctuation (issue
/// #169).
pub const INFORMATIONAL_PREFIXES: &[&str] = &[
    "information request:",
    "informational:",
    "no code change requested:",
    "q:",
    "question:",
    "status query:",
    "status?",
];

/// The item's lowercased alphanumeric tokens — the unit every
/// token-level match works over.
fn tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_string())
        .collect()
}

/// The item's content is a liveness probe iff one of these markers
/// appears: a probe token, or a phrase substring.
pub fn is_health_check_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    let words = tokens(text);
    words
        .iter()
        .any(|token| HEALTH_CHECK_TOKENS.iter().any(|marker| token == marker))
        || HEALTH_CHECK_PHRASES
            .iter()
            .any(|phrase| lower.contains(phrase))
}

/// The item asks a question or states it is informational: an explicit
/// prefix, or a question mark somewhere in the text.
pub fn is_informational_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    INFORMATIONAL_PREFIXES
        .iter()
        .any(|prefix| lower.contains(prefix))
        || lower.contains('?')
}

/// The body-of-work markers: an acceptance-criteria checklist or a
/// code fence means the item is a spec — a question mark in prose
/// around one never makes it a question.
pub fn looks_like_spec(texts: &[&str]) -> bool {
    texts
        .iter()
        .any(|text| text.contains("- [") || text.contains("```"))
}

/// Whether any word of the text starts with a code-change verb stem.
pub fn has_code_change_verb(text: &str) -> bool {
    tokens(text).iter().any(|token| {
        CODE_CHANGE_VERB_STEMS
            .iter()
            .any(|stem| token.starts_with(stem))
    })
}

/// The label's pinned intent, if the label names one: the lowercased
/// label and its hyphen-normalised spelling against the exact
/// intent-label lists.
fn pinned_intent(label: &str) -> Option<TaskIntent> {
    let lower = label.to_lowercase();
    let normalized = lower.replace('-', " ");
    for (markers, intent) in [
        (HEALTH_CHECK_LABELS, TaskIntent::HealthCheck),
        (INFORMATIONAL_LABELS, TaskIntent::Informational),
    ] {
        if markers
            .iter()
            .any(|marker| *marker == lower || *marker == normalized)
        {
            return Some(intent);
        }
    }
    None
}

/// Classify one item by its title, body, triggering comment and labels
/// (issue #169). The order is: an exact intent label wins; then any
/// code-change stem, checklist or code fence sends the item to the
/// full pipeline; then the health-check markers; then the question
/// markers; then the default. Empty text has no intent of its own and
/// stays [`TaskIntent::CodeChange`].
pub fn classify(title: &str, body: &str, comment: &str, labels: &[&str]) -> TaskIntent {
    let texts = [title, body, comment];
    if let Some(pinned) = labels.iter().find_map(|label| pinned_intent(label)) {
        return pinned;
    }
    if looks_like_spec(&texts) {
        return TaskIntent::CodeChange;
    }
    if texts.iter().any(|text| has_code_change_verb(text)) {
        return TaskIntent::CodeChange;
    }
    if texts.iter().any(|text| is_health_check_text(text)) {
        return TaskIntent::HealthCheck;
    }
    if texts.iter().any(|text| is_informational_text(text)) {
        return TaskIntent::Informational;
    }
    TaskIntent::CodeChange
}

/// The item's intent straight off a webhook payload (issue #169): the
/// issue's title, body and label names as the event body carries
/// them, plus a triggering comment's body when the event has one.
/// The classifier's inputs live here; the verdict rules stay in
/// [`classify`].
pub fn classify_payload(payload: &serde_json::Value) -> TaskIntent {
    use serde_json::Value;
    let issue = payload.get("issue");
    let title = issue
        .and_then(|issue| issue.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let body = issue
        .and_then(|issue| issue.get("body"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let comment = payload
        .get("comment")
        .and_then(|comment| comment.get("body"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let labels: Vec<&str> = issue
        .and_then(|issue| issue.get("labels"))
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| label.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    classify(title, body, comment, &labels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_ping_is_a_health_check() {
        assert_eq!(classify("ping", "", "", &[]), TaskIntent::HealthCheck);
        assert_eq!(
            classify("are you there?", "just checking the stream", "", &[]),
            TaskIntent::HealthCheck
        );
        assert_eq!(
            classify("health check", "regular heartbeat probe", "", &[]),
            TaskIntent::HealthCheck
        );
    }

    #[test]
    fn a_question_is_informational() {
        assert_eq!(
            classify(
                "How does the release gate work?",
                "reading the docs left me unsure about quiet_minutes",
                "",
                &[]
            ),
            TaskIntent::Informational
        );
        assert_eq!(
            classify("Status?", "did the last run merge?", "", &[]),
            TaskIntent::Informational
        );
        assert_eq!(
            classify(
                "Docs unclear",
                "question: where do spans land in v0.3?",
                "",
                &[]
            ),
            TaskIntent::Informational
        );
    }

    #[test]
    fn a_change_request_stays_a_change_request() {
        assert_eq!(
            classify(
                "Add health-check endpoint",
                "add a /health endpoint to the serve command.",
                "",
                &[]
            ),
            TaskIntent::CodeChange
        );
        assert_eq!(
            classify(
                "Ping monitor",
                "ping the monitor and add the result to the board",
                "",
                &[]
            ),
            TaskIntent::CodeChange
        );
        assert_eq!(
            classify("What is this?", "- [ ] answer\n- [ ] ship it", "", &[]),
            TaskIntent::CodeChange
        );
        assert_eq!(
            classify("Something?", "```\ncode fence means a spec\n```", "", &[]),
            TaskIntent::CodeChange
        );
        assert_eq!(classify("", "", "", &[]), TaskIntent::CodeChange);
        assert_eq!(
            classify("the quality capture", "see title", "refactor it", &[]),
            TaskIntent::CodeChange,
            "a triggering comment's verb counts too"
        );
    }

    #[test]
    fn lookalike_words_never_flip_the_intent() {
        assert_eq!(
            classify("shipping", "the release is important to us", "", &[]),
            TaskIntent::CodeChange,
            "'shipping' holds a 'ping', 'important' holds a 'port' — \
             token matching must not read either"
        );
        assert_eq!(
            classify("shipping note", "no verbs here", "", &[]),
            TaskIntent::CodeChange
        );
    }

    #[test]
    fn an_exact_label_wins_over_the_text() {
        assert_eq!(
            classify("Add health-check endpoint", "add it", "", &["health-check"]),
            TaskIntent::HealthCheck
        );
        assert_eq!(
            classify("Fix the merge gate", "fix", "", &["question"]),
            TaskIntent::Informational
        );
        assert_eq!(
            classify("Add it", "add", "", &["Bug"]),
            TaskIntent::CodeChange,
            "a label that names no intent pins nothing"
        );
    }

    #[test]
    fn the_spellings_round_trip() {
        for intent in [
            TaskIntent::HealthCheck,
            TaskIntent::Informational,
            TaskIntent::CodeChange,
        ] {
            assert_eq!(TaskIntent::parse_name(intent.as_str()), Some(intent));
        }
        assert_eq!(TaskIntent::parse_name("ping"), None);
        assert_eq!(TaskIntent::parse_name("HEALTH_CHECK"), None);
    }

    #[test]
    fn the_fast_path_takes_only_the_no_work_intents() {
        assert!(TaskIntent::HealthCheck.is_fast_path());
        assert!(TaskIntent::Informational.is_fast_path());
        assert!(!TaskIntent::CodeChange.is_fast_path());
        assert!(TaskIntent::HealthCheck.response().contains("pong"));
        assert!(TaskIntent::CodeChange.response().is_empty());
    }

    #[test]
    fn the_payload_reader_feeds_the_classifier() {
        let payload: serde_json::Value = serde_json::json!({
            "issue": {
                "number": 1,
                "title": "ping",
                "body": "",
                "labels": [{"name": "bug"}],
            },
            "action": "opened",
        });
        assert_eq!(classify_payload(&payload), TaskIntent::HealthCheck);
        let commented: serde_json::Value = serde_json::json!({
            "issue": {"number": 2, "title": "the gate", "body": "", "labels": []},
            "comment": {"body": "question: how quiet is quiet_minutes?"},
        });
        assert_eq!(classify_payload(&commented), TaskIntent::Informational);
    }
}
