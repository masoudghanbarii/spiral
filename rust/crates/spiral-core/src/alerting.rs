//! spiral_core::alerting - repeat and escalating alerts for a question
//! nobody answers (issue #5169).
//!
//! The wait is read from the spans: the item is `AwaitingInput` and a
//! `checkpoint` question has no end. Its start is the question's own
//! timestamp, so a restart or a missed alert never resets the clock. The
//! first alert is the `needs_input` notification (issue #5155); this adds
//! one per elapsed interval, and past `[alerting] escalate_after` of them
//! the escalation target hears too. A quota pause is not such a question.
//!
//! Pure: the caller hands in the spans and the clock (ADR-0001 D2).

use serde::{Deserialize, Serialize};

use crate::factory::Alerting;
use crate::notifications::{is_pending_question, QUESTION_LIMIT};
use crate::span::Span;
use crate::state::ItemState;

/// The most repeat alerts one watcher tick sends; the rest wait a tick.
pub const MAX_ALERTS_PER_TICK: usize = 5;

/// One outstanding wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    /// The question span's id: the wait's identity.
    pub id: String,
    /// When the wait began (the question span's timestamp).
    pub since: String,
    /// What it waits on, redacted and bounded.
    pub reason: String,
}

/// The wait an item in `state` has open, if any: its newest pending
/// question.
#[must_use]
pub fn open_wait(state: Option<ItemState>, spans: &[Span]) -> Option<Wait> {
    if state != Some(ItemState::AwaitingInput) {
        return None;
    }
    let question = spans
        .iter()
        .rfind(|span| is_pending_question(span, spans))?;
    let words = question
        .attrs
        .get("question")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("the agent named no question");
    Some(Wait {
        id: question.id.clone(),
        since: question.ts.clone(),
        reason: crate::redact::redact(words)
            .chars()
            .take(QUESTION_LIMIT)
            .collect(),
    })
}

/// The repeat that is current for a wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Due {
    /// Which interval this is, from 1.
    pub repeat: u64,
    /// Whether the escalation target hears it too.
    pub escalate: bool,
}

/// What is due at `now` (epoch seconds). `None` while disabled, inside
/// the first interval, or when the start is unreadable. Intervals that
/// passed unseen are not replayed: only the current one is due.
#[must_use]
pub fn due(config: &Alerting, wait: &Wait, now: i64) -> Option<Due> {
    if !config.enabled || config.repeat_minutes == 0 {
        return None;
    }
    let waited = u64::try_from(now - crate::watch::ts_epoch(&wait.since)?).ok()?;
    let repeat = waited / config.repeat_minutes.saturating_mul(60);
    (repeat > 0).then_some(Due {
        repeat,
        escalate: repeat > config.escalate_after,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn span(ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
        Span::new(
            crate::span::span_id("daemon", &format!("{ts}:{kind}")),
            ts.into(),
            None,
            Some(1),
            crate::span::Stage::Run,
            kind,
            "daemon",
            "v",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    fn config() -> Alerting {
        Alerting {
            enabled: true,
            repeat_minutes: 10,
            escalate_after: 2,
            escalate_to: "owner@example.com".into(),
        }
    }

    fn asked() -> Vec<Span> {
        vec![span(
            "2026-12-30T10:00:00Z",
            "checkpoint",
            json!({"token": "cp-1", "question": "Which region?"}),
        )]
    }

    const START: i64 = 1_798_624_800;

    #[test]
    fn a_long_wait_repeats_per_interval_and_then_escalates() {
        let spans = asked();
        let wait = open_wait(Some(ItemState::AwaitingInput), &spans);
        assert_eq!(
            wait.as_ref().map(|w| (w.since.as_str(), w.reason.as_str())),
            Some(("2026-12-30T10:00:00Z", "Which region?"))
        );
        let at = |minutes: i64| {
            wait.as_ref()
                .and_then(|w| due(&config(), w, START + minutes * 60))
                .map(|d| (d.repeat, d.escalate))
        };
        assert_eq!(at(9), None);
        assert_eq!(at(10), Some((1, false)));
        assert_eq!(at(20), Some((2, false)));
        assert_eq!(at(30), Some((3, true)));
        // Nothing before was seen: the clock still runs from the start.
        assert_eq!(at(600), Some((60, true)));
    }

    #[test]
    fn disabled_or_answered_waits_are_silent() {
        let mut spans = asked();
        let wait = open_wait(Some(ItemState::AwaitingInput), &spans);
        let off = Alerting {
            enabled: false,
            ..config()
        };
        assert_eq!(wait.and_then(|w| due(&off, &w, START + 3600)), None);
        assert_eq!(open_wait(Some(ItemState::Building), &spans), None);
        spans.push(span(
            "2026-12-30T10:05:00Z",
            "checkpoint_resumed",
            json!({"token": "cp-1"}),
        ));
        assert_eq!(open_wait(Some(ItemState::AwaitingInput), &spans), None);
    }
}
