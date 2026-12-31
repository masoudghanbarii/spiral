//! spiral_core::run_activity - what one run is doing right now (issue #5310),
//! for a client that opens the run while it is already executing.
//!
//! The run log (`opencode run --format json`) names the agent's session but
//! records a tool call only once it has ended, so the unfinished calls are
//! read from the session's transcript. Every answer is the whole current set:
//! a client replaces what it shows with it and never appends, so a reconnect
//! cannot double argument text.

use serde::Serialize;
use serde_json::Value;

use crate::redact::{redact, redact_json};
use crate::span::ItemRef;

/// One tool call that has started and not ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnfinishedCall {
    pub call_id: String,
    pub tool: String,
    /// `streaming` while the arguments arrive, `running` once the tool runs.
    pub status: String,
    /// The arguments so far, redacted: JSON, or the raw text still arriving.
    pub arguments: String,
    pub message_id: String,
    /// The session's title, which names the work item.
    pub title: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_missing: Vec<&'static str>,
}

/// The most messages one read of a transcript asks for.
pub const MESSAGE_LIMIT: usize = 200;

/// How the tool calls in one read of a session's messages ended (issue
/// #4854). Counts only: no arguments and no output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CallSummary {
    pub succeeded: u32,
    pub failed: u32,
    /// Started and never ended, in a run or session that is over.
    pub interrupted: u32,
    /// Started and not ended. Nothing says the call is still alive.
    pub running: u32,
    /// A status this reader does not know.
    pub unknown: u32,
    pub total: u32,
    /// Messages of this run among those read.
    pub messages_read: usize,
    /// False when older messages of this run may not have been read.
    pub complete: bool,
}

/// The time one run spans, in ms: from its start up to the next run's. A
/// resumed run continues its predecessor's session, so the session alone
/// does not say whose a call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunWindow {
    pub start: u64,
    pub end: Option<u64>,
}

/// Count the calls in the same answers [`unfinished_calls`] reads, of the
/// messages created inside `window`. `ended` says the run is over. `None` when the answer is not `item`'s session or
/// holds no messages, which is not the same as no calls.
pub fn call_summary(
    item: &ItemRef,
    session: &Value,
    messages: &Value,
    ended: bool,
    window: RunWindow,
) -> Option<CallSummary> {
    let session = &session["data"];
    let messages = messages["data"].as_array()?;
    if !titled_for(item, session) {
        return None;
    }
    let over = ended || idle(session);
    let created = |message: &Value| message["time"]["created"].as_u64();
    let reaches_back = messages
        .iter()
        .filter_map(created)
        .any(|at| at < window.start);
    let of_run: Vec<&Value> = messages
        .iter()
        .filter(|message| {
            created(message)
                .is_some_and(|at| at >= window.start && window.end.is_none_or(|end| at < end))
        })
        .collect();
    let mut summary = CallSummary {
        messages_read: of_run.len(),
        // A message with no time cannot be placed in a run.
        complete: (messages.len() < MESSAGE_LIMIT || reaches_back)
            && messages.iter().all(|message| created(message).is_some()),
        ..CallSummary::default()
    };
    let parts = of_run
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten();
    for part in parts.filter(|part| part["type"] == "tool") {
        let count = match part["state"]["status"].as_str() {
            Some("completed") => &mut summary.succeeded,
            Some("error") => &mut summary.failed,
            Some("pending" | "streaming" | "running") if over => &mut summary.interrupted,
            Some("pending" | "streaming" | "running") => &mut summary.running,
            _ => &mut summary.unknown,
        };
        *count += 1;
        summary.total += 1;
    }
    Some(summary)
}

fn idle(session: &Value) -> bool {
    let time = |key: &str| session["time"][key].as_u64();
    matches!((time("idle"), time("busy")), (Some(idle), Some(busy)) if idle >= busy)
}

fn titled_for(item: &ItemRef, session: &Value) -> bool {
    session["title"] == format!("agent {}/{} #{}", item.owner, item.repo, item.issue).as_str()
}

/// The session a run log speaks for: the newest one it names (a later
/// attempt appends to the same log).
pub fn session_id<'a>(lines: impl DoubleEndedIterator<Item = &'a str>) -> Option<String> {
    lines.rev().find_map(|line| {
        let event: Value = serde_json::from_str(line).ok()?;
        let id = event.get("sessionID")?.as_str()?;
        // It goes into a request path: nothing but a plain token.
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        (!id.is_empty() && id.chars().all(plain)).then(|| id.to_string())
    })
}

/// The unfinished calls in a session's messages (`GET
/// /api/session/{id}/message`, newest first), oldest first. `session` is
/// `GET /api/session/{id}`. A session that has gone idle has none, and so has
/// one not titled as the builder titles `item`'s: run and issue numbers
/// repeat across repos, so a log's name does not prove whose session it is.
pub fn unfinished_calls(item: &ItemRef, session: &Value, messages: &Value) -> Vec<UnfinishedCall> {
    let session = &session["data"];
    if idle(session) || !titled_for(item, session) {
        return Vec::new();
    }
    let title = session["title"].as_str().unwrap_or_default().to_string();
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let mut calls = Vec::new();
    for message in list(&messages["data"]).iter().rev() {
        let message_id = message["id"].as_str().unwrap_or_default();
        for part in list(&message["content"]) {
            let state = &part["state"];
            let status = state["status"].as_str().unwrap_or_default();
            if part["type"] != "tool" || !matches!(status, "streaming" | "running") {
                continue;
            }
            let arguments = match &state["input"] {
                Value::Null => String::new(),
                // Still arriving, so not JSON yet: an escape would glue its
                // letter to a secret and hide it.
                Value::String(raw) => redact(
                    &raw.replace("\\n", " ")
                        .replace("\\r", " ")
                        .replace("\\t", " "),
                ),
                input => redact_json(input).to_string(),
            };
            let mut context_missing = Vec::new();
            if message_id.is_empty() {
                context_missing.push("message_id");
            }
            calls.push(UnfinishedCall {
                call_id: part["id"].as_str().unwrap_or_default().to_string(),
                tool: part["name"].as_str().unwrap_or_default().to_string(),
                status: status.to_string(),
                arguments,
                message_id: message_id.to_string(),
                title: title.clone(),
                context_missing,
            });
        }
    }
    calls
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn messages() -> Value {
        json!({"data": [
            {"id": "msg_2", "content": [
                {"type": "text", "text": "building"},
                {"type": "tool", "id": "c2", "name": "write",
                 "state": {"status": "streaming", "input": "{\"filePath\": \"/a"}},
            ]},
            {"id": "msg_1", "content": [
                {"type": "tool", "id": "c0", "name": "read",
                 "state": {"status": "completed", "input": {}}},
                {"type": "tool", "id": "c1", "name": "shell",
                 "state": {"status": "running", "input": {"command": "cargo test"}}},
            ]},
        ]})
    }

    fn item() -> ItemRef {
        ItemRef {
            owner: "o".into(),
            repo: "r".into(),
            issue: 1,
        }
    }

    fn session(time: Value) -> Value {
        json!({"data": {"title": "agent o/r #1", "time": time}})
    }

    const ALL: RunWindow = RunWindow {
        start: 10,
        end: None,
    };

    #[test]
    fn each_outcome_is_counted_apart_and_an_ended_run_has_no_running_call() {
        let messages = json!({"data": [{"time": {"created": 10}, "content": [
            {"type": "text", "text": "x"},
            {"type": "tool", "state": {"status": "completed"}},
            {"type": "tool", "state": {"status": "error"}},
            {"type": "tool", "state": {"status": "running"}},
            {"type": "tool", "state": {"status": "odd"}},
        ]}]});
        let live = call_summary(&item(), &session(json!({"busy": 2})), &messages, false, ALL);
        let mut expected = CallSummary {
            succeeded: 1,
            failed: 1,
            running: 1,
            unknown: 1,
            total: 4,
            messages_read: 1,
            complete: true,
            ..CallSummary::default()
        };
        assert_eq!(live, Some(expected.clone()));
        (expected.running, expected.interrupted) = (0, 1);
        for (time, ended) in [
            (json!({"busy": 2}), true),
            (json!({"idle": 3, "busy": 2}), false),
        ] {
            let over = call_summary(&item(), &session(time), &messages, ended, ALL);
            assert_eq!(over, Some(expected.clone()));
        }
    }

    #[test]
    fn a_full_page_is_partial_and_an_unread_one_is_not_zero() {
        let message = json!({"time": {"created": 10}, "content": []});
        let mut page = json!({"data": vec![message; MESSAGE_LIMIT]});
        let count = |page: &Value| call_summary(&item(), &session(json!({})), page, false, ALL);
        assert_eq!(count(&page).map(|summary| summary.complete), Some(false));
        // Reaching back past the run's start, the page holds all of it.
        page["data"][MESSAGE_LIMIT - 1]["time"]["created"] = json!(9);
        assert_eq!(count(&page).map(|summary| summary.complete), Some(true));
        assert_eq!(count(&json!({})), None);
        assert_eq!(
            call_summary(&item(), &json!({}), &page, false, ALL),
            None,
            "another session"
        );
    }

    #[test]
    fn a_resumed_session_counts_only_the_calls_of_the_run_asked_for() {
        let call = |at: u64| {
            json!({"time": {"created": at},
                   "content": [{"type": "tool", "state": {"status": "completed"}}]})
        };
        let messages = json!({"data": [call(30), call(20), call(10), call(9)]});
        for (start, end, total) in [(10, Some(30), 2), (30, None, 1)] {
            let window = RunWindow { start, end };
            let summary = call_summary(&item(), &session(json!({})), &messages, true, window);
            assert_eq!(summary.map(|summary| summary.total), Some(total));
        }
    }

    #[test]
    fn only_unfinished_calls_with_their_arguments_oldest_first() {
        let calls = unfinished_calls(&item(), &session(json!({"busy": 2})), &messages());
        let seen: Vec<_> = calls
            .iter()
            .map(|c| (c.call_id.as_str(), c.arguments.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("c1", r#"{"command":"cargo test"}"#),
                ("c2", r#"{"filePath": "/a"#)
            ]
        );
        assert_eq!(calls[0].message_id, "msg_1");
        assert!(calls[0].context_missing.is_empty());
    }

    #[test]
    fn missing_context_is_named_and_an_idle_session_has_no_calls() {
        let unnamed = json!({"data": [{"content": messages()["data"][1]["content"]}]});
        let calls = unfinished_calls(&item(), &session(json!({})), &unnamed);
        assert_eq!(calls[0].context_missing, ["message_id"]);
        let idle = session(json!({"busy": 2, "idle": 3}));
        assert!(unfinished_calls(&item(), &idle, &messages()).is_empty());
    }

    #[test]
    fn a_session_of_another_repo_or_of_none_has_no_calls() {
        for title in [
            json!("agent o/other #1"),
            json!("agent o/r #12"),
            Value::Null,
        ] {
            let session = json!({"data": {"title": title}});
            assert!(unfinished_calls(&item(), &session, &messages()).is_empty());
        }
    }

    #[test]
    fn a_secret_behind_an_escape_is_redacted() {
        let secret = "sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6";
        for input in [
            json!({"command": format!("a\n{secret}\t{secret}")}),
            json!(format!(r#"{{"command": "a\n{secret}\r{secret}\t{secret}"#)),
        ] {
            let messages = json!({"data": [{"id": "m", "content": [{"type": "tool",
                "state": {"status": "running", "input": input}}]}]});
            let calls = unfinished_calls(&item(), &session(json!({})), &messages);
            assert!(!calls[0].arguments.contains("Q1w2E3r4"), "{calls:?}");
            assert!(calls[0].arguments.contains("[REDACTED]"), "{calls:?}");
        }
    }

    #[test]
    fn the_newest_plain_session_id_wins() {
        let log = [
            "# run 1 header",
            r#"{"sessionID":"ses_old"}"#,
            r#"{"sessionID":"ses_new"}"#,
            r#"{"sessionID":"../x"}"#,
            "noise",
        ];
        assert_eq!(session_id(log.into_iter()).as_deref(), Some("ses_new"));
        assert_eq!(session_id(["noise"].into_iter()), None);
    }
}
