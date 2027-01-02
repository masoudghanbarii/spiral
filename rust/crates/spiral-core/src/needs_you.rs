//! spiral_core::needs_you - the flag a person or a hook raises on a work
//! item (issue #5176).
//!
//! It is not a lifecycle state and no decision reads it: it is only shown
//! and notified. The next prompt or action recorded for the item clears it,
//! so clearing is derived from the spans and never written.

use serde::Serialize;

use crate::span::{ts_key, Span};

/// The span kind of a raise.
pub const RAISED_KIND: &str = "needs_you_raised";

/// The longest reason a raise keeps.
pub const REASON_MAX_CHARS: usize = 500;

/// The raised flag of one work item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NeedsYou {
    pub reason: String,
    /// `human` or `hook`.
    pub source: String,
    pub ts: String,
}

/// Whether the span is a new prompt or action on its item. A run finishing,
/// an agent's answer and a tool call are neither.
fn clears(span: &Span) -> bool {
    match span.kind.as_str() {
        "chat_message" => matches!(
            span.attrs
                .get("message_kind")
                .and_then(|kind| kind.as_str()),
            Some("message" | "request" | "confirmation")
        ),
        "queued" | "run_started" | "agent_turn_started" | "retry_initiated" | "run_requeued"
        | "force_started" | "run_paused" | "run_resumed" | "run_cancelled" | "stop_requested"
        | "resume_requested" | "continued" | "stage_moved" | "archived" | "restored"
        | "title_renamed" | "issue_reopened" | "issue_closed" => true,
        _ => false,
    }
}

/// The flag one item's spans leave raised. Only a strictly later time
/// clears it: ingestion can append an older span late, and times are whole
/// seconds, so a hook raising as its run starts stays raised.
#[must_use]
pub fn fold(spans: &[Span]) -> Option<NeedsYou> {
    let raised = spans
        .iter()
        .filter(|span| span.kind == RAISED_KIND)
        .max_by_key(|span| ts_key(&span.ts))?;
    let raised_at = ts_key(&raised.ts);
    if spans
        .iter()
        .any(|span| clears(span) && ts_key(&span.ts) > raised_at)
    {
        return None;
    }
    let reason = raised
        .attrs
        .get("reason")
        .and_then(|reason| reason.as_str());
    Some(NeedsYou {
        reason: reason.unwrap_or_default().to_string(),
        source: raised.source.clone(),
        ts: raised.ts.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{span_id, ItemRef, Stage};
    use serde_json::{json, Value};

    fn span(minute: u8, kind: &str, attrs: Value) -> Span {
        Span::new(
            span_id("test", &format!("{minute}:{kind}")),
            format!("2026-12-01T00:{minute:02}:00Z"),
            Some(ItemRef {
                owner: "o".into(),
                repo: "r".into(),
                issue: 1,
            }),
            None,
            Stage::Run,
            kind,
            "hook",
            "3fa9c1e2b7d0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    fn raise(minute: u8) -> Span {
        span(minute, RAISED_KIND, json!({"reason": "pick one"}))
    }

    #[test]
    fn a_finished_turn_neither_raises_nor_clears() {
        let finished = [
            span(2, "run_finished", json!({})),
            span(3, "agent_exit", json!({})),
            span(4, "chat_message", json!({"message_kind": "answer"})),
        ];
        assert_eq!(fold(&finished), None);
        let mut spans = vec![raise(1)];
        spans.extend(finished);
        let flag = fold(&spans);
        assert_eq!(
            flag.map(|flag| (flag.reason, flag.source)),
            Some(("pick one".into(), "hook".into()))
        );
    }

    #[test]
    fn the_next_prompt_or_action_clears_it() {
        for next in [
            span(2, "chat_message", json!({"message_kind": "message"})),
            span(2, "run_started", json!({})),
            span(3, "retry_initiated", json!({})),
        ] {
            assert_eq!(fold(&[raise(1), next]), None);
        }
        // An older action ingested late leaves it raised.
        for minute in [1, 5] {
            let late = [raise(5), span(minute, "run_started", json!({}))];
            assert!(fold(&late).is_some());
        }
        let again = [raise(1), span(2, "run_started", json!({})), raise(3)];
        assert!(fold(&again).is_some());
    }

    #[test]
    fn a_raise_is_not_a_lifecycle_or_blocked_state() {
        let mut spans = vec![span(1, "parked", json!({"status": "parked"}))];
        let before = crate::state::fold(&spans);
        spans.push(raise(2));
        let after = crate::state::fold(&spans);
        assert_eq!(after.state, before.state);
        assert!(fold(&spans).is_some());
        assert_eq!(fold(&spans[..1]), None, "parked is not a raise");
    }
}
