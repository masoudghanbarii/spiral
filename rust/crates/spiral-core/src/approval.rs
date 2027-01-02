//! spiral_core::approval — pure approval-gate policy and signals
//! (issue #3370, ADR-0001 D5 state fold extension).
//!
//! Rules live in `factory.toml` under `[[approval_policy]]`
//! ([`crate::factory::ApprovalRule`]). Default policy (an absent or empty
//! `approval_policy`) is allow-all, preserving full autonomy until a rule
//! opts in. Matching here is pure; waiting, notification delivery and the
//! answers file live in `spiral-exec` / `spiral-store`.

use crate::factory::{ApprovalAction, ApprovalRule};
use crate::pattern::Pattern;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Span action (and span kind) that parks a run in `awaiting-approval`.
pub const ACTION_GATE_PAUSE: &str = "gate-pause";
/// Span action (and span kind) that resumes a paused run to `building`.
pub const ACTION_GATE_RESUME: &str = "gate-resume";
/// Span action (and span kind) that fails a paused run on denial.
pub const ACTION_GATE_DENY: &str = "gate-deny";
/// Span action (and span kind) that fails a paused run when the gate
/// itself breaks (e.g. `"approval-file-lost"`).
pub const ACTION_GATE_FAILED: &str = "gate-failed";

/// Structured marker a coding agent can print to request an operator
/// approval gate (`SPIRAL_APPROVAL_REQUIRED` or a `[spiral-gate]` JSON
/// object carrying `{"gate":"approval", ...}`).
pub const APPROVAL_MARKER: &str = "SPIRAL_APPROVAL_REQUIRED";

/// Result of matching a tool-use event against the factory's rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateVerdict {
    /// Effective action (`block`, `warn`, or `allow`). Default is `allow`
    /// when no rule matches.
    pub action: ApprovalAction,
    /// Index of the rule that matched, if any.
    pub rule_index: Option<usize>,
    /// Pattern of the matching rule, if any.
    pub matched_pattern: Option<String>,
    /// Optional timeout in seconds from the matching rule.
    pub timeout_seconds: Option<u64>,
}

impl GateVerdict {
    /// Whether the event must pause the run for operator approval.
    pub fn blocks(&self) -> bool {
        self.action == ApprovalAction::Block
    }
}

/// Parse a timeout duration string (`"30s"`, `"5m"`, `"1h"`, or plain
/// integer seconds) into seconds.
pub fn parse_timeout_seconds(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let (digits, mult) = if let Some(rest) = t.strip_suffix('s') {
        (rest, 1)
    } else if let Some(rest) = t.strip_suffix('m') {
        (rest, 60)
    } else if let Some(rest) = t.strip_suffix('h') {
        (rest, 3600)
    } else {
        (t, 1)
    };
    digits
        .trim()
        .parse::<u64>()
        .ok()
        .map(|n| n.saturating_mul(mult))
}

/// Optional rule timeout in seconds (`timeout_seconds` wins over `timeout`).
pub fn rule_timeout_seconds(rule: &ApprovalRule) -> Option<u64> {
    rule.timeout_seconds
        .or_else(|| rule.timeout.as_deref().and_then(parse_timeout_seconds))
}

/// Evaluate a tool-use event's text (tool name + arguments, or serialized
/// JSON tool-use event) against `rules` in file order: first match wins.
/// An empty rule list is allow-all.
pub fn evaluate_tool_use(rules: &[ApprovalRule], event_text: &str) -> GateVerdict {
    for (idx, rule) in rules.iter().enumerate() {
        if let Ok(pattern) = Pattern::new(&rule.pattern) {
            if pattern.is_match(event_text) {
                return GateVerdict {
                    action: rule.action,
                    rule_index: Some(idx),
                    matched_pattern: Some(rule.pattern.clone()),
                    timeout_seconds: rule_timeout_seconds(rule),
                };
            }
        }
    }
    GateVerdict {
        action: ApprovalAction::Allow,
        rule_index: None,
        matched_pattern: None,
        timeout_seconds: None,
    }
}

/// Normalize a span's gate action from `kind` or `attrs.action` (accepting
/// both hyphen and underscore spellings). Returns `None` for non-gate spans.
pub fn span_gate_action(kind: &str, attrs_action: Option<&str>) -> Option<&'static str> {
    let norm = |s: &str| match s {
        "gate-pause" | "gate_pause" => Some(ACTION_GATE_PAUSE),
        "gate-resume" | "gate_resume" => Some(ACTION_GATE_RESUME),
        "gate-deny" | "gate_deny" => Some(ACTION_GATE_DENY),
        "gate-failed" | "gate_failed" => Some(ACTION_GATE_FAILED),
        _ => None,
    };
    attrs_action.and_then(norm).or_else(|| norm(kind))
}

/// True when an agent output line carries the explicit approval marker or
/// a JSON gate request (`{"type":"approval_request", ...}` or
/// `{"gate":"approval", ...}`).
pub fn is_approval_signal(line: &str) -> bool {
    if line.contains(APPROVAL_MARKER) || line.contains("[spiral-gate]") {
        return true;
    }
    if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
        if value.get("type").and_then(Value::as_str) == Some("approval_request") {
            return true;
        }
        if value.get("gate").and_then(Value::as_str) == Some("approval") {
            return true;
        }
    }
    false
}

/// Extract a flat string describing a tool-use JSON event (tool name +
/// stringified input) so policy patterns match field values like commands
/// or file paths regardless of JSON key ordering. Returns `None` if the
/// value does not look like a tool-use event.
pub fn tool_use_event_text(value: &Value) -> Option<String> {
    let obj = value.as_object()?;
    let part = obj.get("part").filter(|p| p.is_object()).unwrap_or(value);
    let kind = part
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| obj.get("type").and_then(Value::as_str))
        .unwrap_or("");
    let tool = part
        .get("tool")
        .or_else(|| part.get("name"))
        .and_then(Value::as_str);
    let input = part
        .get("input")
        .or_else(|| part.get("state").and_then(|s| s.get("input")))
        .or_else(|| part.get("arguments"));
    let is_tool = !tool.is_none() || kind == "tool_use" || kind == "tool" || kind == "tool_call";
    if !is_tool {
        return None;
    }
    let mut text = String::new();
    if let Some(t) = tool {
        text.push_str(t);
    }
    if let Some(input) = input {
        text.push(' ');
        match input {
            Value::String(s) => text.push_str(s),
            other => text.push_str(&other.to_string()),
        }
    } else if kind == "tool_use" || kind == "tool_call" {
        text.push_str(&value.to_string());
    }
    Some(text)
}

/// A mid-run gate trigger extracted from agent output (an explicit
/// approval marker, or a tool-use event matching a `block` rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateTrigger {
    pub reason: String,
    pub pattern: Option<String>,
    pub timeout_seconds: Option<u64>,
}

/// Inspect one line of agent stdout / JSONL events against the factory's
/// `approval_policy`. Returns `Some` for an explicit approval marker or a
/// `block`-action tool-use rule (run must pause to `awaiting-approval`);
/// `warn` and `allow` (and default allow-all) return `None`.
pub fn gate_trigger_from_output(rules: &[ApprovalRule], line: &str) -> Option<GateTrigger> {
    if is_approval_signal(line) {
        return Some(GateTrigger {
            reason: "agent requested operator approval".to_string(),
            pattern: None,
            timeout_seconds: None,
        });
    }
    let value = serde_json::from_str::<Value>(line.trim()).ok()?;
    let text = tool_use_event_text(&value)?;
    let verdict = evaluate_tool_use(rules, &text);
    if verdict.action == ApprovalAction::Block {
        Some(GateTrigger {
            reason: format!("tool-use matched approval rule: {}", text.trim()),
            pattern: verdict.matched_pattern,
            timeout_seconds: verdict.timeout_seconds,
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_policy_is_allow_all() {
        let v = evaluate_tool_use(&[], "bash rm -rf /");
        assert_eq!(v.action, ApprovalAction::Allow);
        assert!(!v.blocks());
    }

    #[test]
    fn first_matching_rule_wins_and_parses_timeouts() {
        let rules = vec![
            ApprovalRule {
                pattern: "rm\\s+-rf".into(),
                action: ApprovalAction::Block,
                timeout_seconds: None,
                timeout: Some("5m".into()),
            },
            ApprovalRule {
                pattern: "curl".into(),
                action: ApprovalAction::Warn,
                timeout_seconds: Some(30),
                timeout: None,
            },
        ];
        let v = evaluate_tool_use(&rules, "bash: rm -rf ./build");
        assert_eq!(v.action, ApprovalAction::Block);
        assert!(v.blocks());
        assert_eq!(v.timeout_seconds, Some(300));
        let v2 = evaluate_tool_use(&rules, "curl https://example.com");
        assert_eq!(v2.action, ApprovalAction::Warn);
        assert_eq!(v2.timeout_seconds, Some(30));
    }

    #[test]
    fn gate_signal_detection() -> Result<(), Box<dyn std::error::Error>> {
        assert!(is_approval_signal(
            "SPIRAL_APPROVAL_REQUIRED drop table users"
        ));
        assert!(is_approval_signal("{\"type\":\"approval_request\"}"));
        assert!(!is_approval_signal("normal build output"));
        let ev =
            json!({"type": "tool_use", "tool": "bash", "input": {"command": "psql DROP TABLE"}});
        let text = tool_use_event_text(&ev).ok_or("expected tool event")?;
        assert!(text.contains("DROP TABLE"));
        Ok(())
    }
}
