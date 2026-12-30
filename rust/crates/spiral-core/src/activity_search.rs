//! spiral_core::activity_search - the activity list of a work item and the
//! search over it (issue #5183).
//!
//! [`entry`] is the one visibility decision: the dashboard's list renders
//! what it returns and the search matches what it returns, so nothing the
//! list does not show (a chat reply's body, a raw attribute) can be found.
//! Nothing is stored: every answer is rebuilt from the spans.

use serde::Serialize;
use serde_json::Value;

use crate::redact::redact;
use crate::span::{ts_key, Span};

/// The most matches one search answers with, newest first.
pub const MAX_MATCHES: usize = 200;

/// The most characters of a note a row shows, cut after redaction so a
/// secret is never left half and unrecognised.
pub const NOTE_MAX_CHARS: usize = 2000;

/// One row of the activity list, as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub item: String,
    pub ts: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    /// The span's status, outcome and reason, redacted.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl Entry {
    /// The row's text. The time is left out: the list shows it relative to
    /// the reader's clock.
    fn text(&self) -> String {
        let run = self.run.map(|run| format!("run {run}"));
        [Some(self.kind.as_str()), run.as_deref(), Some(&self.note)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The row one span puts in its item's list; `None` for a fleet-level span,
/// which is in no item's list.
#[must_use]
pub fn entry(span: &Span) -> Option<Entry> {
    let note = ["status", "outcome", "reason"]
        .iter()
        .filter_map(|name| match span.attrs.get(*name)? {
            Value::Null | Value::Bool(false) => None,
            Value::String(text) => (!text.is_empty()).then(|| text.clone()),
            other => Some(other.to_string()),
        })
        .collect::<Vec<_>>()
        .join(" · ");
    Some(Entry {
        item: span.item.as_ref()?.to_string(),
        ts: span.ts.clone(),
        kind: span.kind.clone(),
        run: span.run,
        note: redact(&note).chars().take(NOTE_MAX_CHARS).collect(),
    })
}

/// The entries whose shown text holds `query` (case-insensitive), newest
/// first, at most [`MAX_MATCHES`]; the flag says some were left out.
#[must_use]
pub fn search<'a>(spans: impl Iterator<Item = &'a Span>, query: &str) -> (Vec<Entry>, bool) {
    let needle = query.to_lowercase();
    let mut found: Vec<Entry> = spans
        .filter_map(entry)
        .filter(|entry| entry.text().to_lowercase().contains(&needle))
        .collect();
    found.sort_by_key(|entry| std::cmp::Reverse(ts_key(&entry.ts)));
    let truncated = found.len() > MAX_MATCHES;
    found.truncate(MAX_MATCHES);
    (found, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{span_id, ItemRef, Stage};
    use serde_json::json;

    fn span(ts: &str, kind: &str, attrs: Value) -> Span {
        Span::new(
            span_id("test", &format!("{ts}:{kind}")),
            ts.into(),
            Some(ItemRef {
                owner: "o".into(),
                repo: "r".into(),
                issue: 1,
            }),
            Some(4),
            Stage::Run,
            kind,
            "test",
            "3fa9c1e2b7d0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    fn hits(spans: &[Span], query: &str) -> Vec<String> {
        search(spans.iter(), query)
            .0
            .into_iter()
            .map(|entry| entry.kind)
            .collect()
    }

    #[test]
    fn a_reply_body_the_list_does_not_show_is_not_found() {
        let spans = [span(
            "2026-12-01T00:00:00Z",
            "chat_message",
            json!({"message_kind": "answer", "text": "the hidden reply"}),
        )];
        assert!(hits(&spans, "hidden reply").is_empty());
        assert_eq!(hits(&spans, "chat_message"), ["chat_message"]);
    }

    #[test]
    fn raw_stored_text_that_does_not_render_is_not_found() {
        let spans = [span(
            "2026-12-01T00:00:00Z",
            "run_finished",
            json!({"outcome": "failed", "log": "raw-only.log", "reason": ""}),
        )];
        for raw in ["raw-only", "\"outcome\"", "3fa9c1e2b7d0", "2026-12-01"] {
            assert!(hits(&spans, raw).is_empty(), "{raw}");
        }
        assert_eq!(hits(&spans, "FAILED"), ["run_finished"]);
        assert_eq!(hits(&spans, "run 4"), ["run_finished"]);
    }

    #[test]
    fn a_long_note_is_cut() {
        let long = [span(
            "2026-12-01T00:00:00Z",
            "parked",
            json!({"reason": "x ".repeat(NOTE_MAX_CHARS)}),
        )];
        let kept = long.first().and_then(entry).map(|row| row.note.len());
        assert_eq!(kept, Some(NOTE_MAX_CHARS));
    }

    #[test]
    fn placeholder_like_words_stay_searchable() {
        let spans = [span(
            "2026-12-01T00:00:00Z",
            "parked",
            json!({"reason": "TODO placeholder [hidden] value"}),
        )];
        for word in ["placeholder", "[hidden]", "todo"] {
            assert_eq!(hits(&spans, word), ["parked"], "{word}");
        }
    }

    #[test]
    fn matches_are_newest_first_bounded_and_the_same_on_every_rebuild() {
        let spans: Vec<Span> = (0..=MAX_MATCHES)
            .map(|n| {
                let ts = format!("2026-12-01T00:{:02}:{:02}Z", n / 60, n % 60);
                span(&ts, "queued", json!({}))
            })
            .collect();
        let (found, truncated) = search(spans.iter(), "queued");
        assert!(truncated);
        assert_eq!(found.len(), MAX_MATCHES);
        assert_eq!(found[0].ts, "2026-12-01T00:03:20Z");
        let stored: Vec<Span> = spans
            .iter()
            .filter_map(|span| serde_json::to_string(span).ok())
            .filter_map(|line| serde_json::from_str(&line).ok())
            .collect();
        assert_eq!(search(stored.iter(), "queued"), (found, truncated));
    }
}
