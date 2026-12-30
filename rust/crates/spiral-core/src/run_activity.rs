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

use crate::redact::redact;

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
    /// The session's title; `None` is named in `context_missing`.
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_missing: Vec<&'static str>,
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
/// `GET /api/session/{id}`. A session that has gone idle has none.
pub fn unfinished_calls(session: &Value, messages: &Value) -> Vec<UnfinishedCall> {
    let session = &session["data"];
    let time = |key: &str| session["time"][key].as_u64();
    if matches!((time("idle"), time("busy")), (Some(idle), Some(busy)) if idle >= busy) {
        return Vec::new();
    }
    let title = session["title"].as_str().filter(|title| !title.is_empty());
    let title = title.map(redact);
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
                Value::String(raw) => redact(raw),
                input => redact(&input.to_string()),
            };
            let mut context_missing = Vec::new();
            if message_id.is_empty() {
                context_missing.push("message_id");
            }
            if title.is_none() {
                context_missing.push("title");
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

    #[test]
    fn only_unfinished_calls_with_their_arguments_oldest_first() {
        let session = json!({"data": {"title": "agent o/r #1", "time": {"busy": 2}}});
        let calls = unfinished_calls(&session, &messages());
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
        let untitled = json!({"data": {}});
        let calls = unfinished_calls(&untitled, &messages());
        assert_eq!(calls[0].context_missing, ["title"]);
        let idle = json!({"data": {"time": {"busy": 2, "idle": 3}}});
        assert!(unfinished_calls(&idle, &messages()).is_empty());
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
