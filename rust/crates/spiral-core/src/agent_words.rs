//! What an agent says while it works, in the one shape the window's cards read
//! (issue #3999). That shape is OpenCode's: the others' events are put into it.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::harness::Program;

/// Reads one agent's output, line by line.
#[derive(Debug, Clone, PartialEq)]
pub struct Words {
    program: Program,
    /// Tools Claude Code called that have not answered yet.
    open: BTreeMap<String, (String, Value)>,
    /// All a custom agent said: its lines are one answer.
    plain: String,
}

impl Words {
    pub fn of(program: Program) -> Words {
        Words {
            program,
            open: BTreeMap::new(),
            plain: String::new(),
        }
    }

    /// The events in one line of output.
    pub fn hear(&mut self, line: &str) -> Vec<String> {
        match self.program {
            Program::OpenCode => return vec![line.to_string()],
            Program::Custom => {
                self.plain.push_str(line);
                self.plain.push('\n');
                return Vec::new();
            }
            Program::Claude | Program::Codex => {}
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let events = match self.program {
            Program::Claude => self.claude(&event),
            _ => codex(&event),
        };
        events.iter().map(Value::to_string).collect()
    }

    /// What is left to say once the agent ended.
    pub fn end(&mut self) -> Vec<String> {
        let text = std::mem::take(&mut self.plain);
        match text.trim().is_empty() {
            true => Vec::new(),
            false => vec![said(text.trim()).to_string()],
        }
    }

    fn claude(&mut self, event: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        if let Some(session) = event["session_id"].as_str() {
            out.push(json!({ "type": "session", "sessionID": session, "part": {} }));
        }
        if event["type"] == "result" && event["is_error"] == true {
            let why = [&event["result"], &event["subtype"]];
            let why = why.into_iter().filter_map(Value::as_str);
            let why = why.into_iter().find(|why| !why.is_empty());
            out.push(failed(why));
        }
        let parts = event["message"]["content"].as_array();
        for part in parts.into_iter().flatten() {
            let id = |key: &str| part[key].as_str().unwrap_or_default().to_string();
            match part["type"].as_str() {
                Some("text") if event["type"] == "assistant" => {
                    out.push(said(part["text"].as_str().unwrap_or_default()));
                }
                Some("tool_use") => {
                    let mut input = part["input"].clone();
                    if let Some(path) = part["input"].get("file_path") {
                        input["filePath"] = path.clone();
                    }
                    let name = id("name").to_lowercase();
                    self.open.insert(id("id"), (name, input));
                }
                Some("tool_result") => {
                    let Some((tool, input)) = self.open.remove(&id("tool_use_id")) else {
                        continue;
                    };
                    let bad = part["is_error"] == true;
                    out.push(ran(&tool, input, &text_of(&part["content"]), bad, None));
                }
                _ => {}
            }
        }
        out
    }
}

fn codex(event: &Value) -> Vec<Value> {
    let item = &event["item"];
    let text = |key: &str| item[key].as_str().unwrap_or_default();
    let one = match (event["type"].as_str(), item["type"].as_str()) {
        (Some("thread.started"), _) => {
            json!({ "type": "session", "sessionID": event["thread_id"], "part": {} })
        }
        (Some("turn.failed"), _) => failed(event["error"]["message"].as_str()),
        (Some("item.completed"), Some("agent_message")) => said(text("text")),
        (Some("item.completed"), Some("command_execution")) => {
            let input = json!({ "command": item["command"] });
            let exit = item["exit_code"].as_i64();
            let bad = item["status"] == "failed";
            ran("bash", input, text("aggregated_output"), bad, exit)
        }
        (Some("item.completed"), Some("file_change")) => {
            let paths = item["changes"].as_array().into_iter().flatten();
            let paths: Vec<&str> = paths.filter_map(|one| one["path"].as_str()).collect();
            let input = json!({ "path": paths.first() });
            ran(
                "edit",
                input,
                &paths.join("\n"),
                item["status"] == "failed",
                None,
            )
        }
        _ => return Vec::new(),
    };
    vec![one]
}

fn said(text: &str) -> Value {
    json!({ "type": "text", "part": { "type": "text", "text": text } })
}

fn failed(why: Option<&str>) -> Value {
    json!({ "type": "error", "error": { "message": why.unwrap_or("It failed.") } })
}

fn ran(tool: &str, input: Value, output: &str, bad: bool, exit: Option<i64>) -> Value {
    json!({ "type": "tool_use", "part": { "type": "tool", "tool": tool, "state": {
        "status": if bad { "error" } else { "completed" },
        "input": input,
        "output": output,
        "metadata": { "exit": exit },
    } } })
}

/// A tool's answer: a text, or a list of parts.
fn text_of(content: &Value) -> String {
    let parts = content.as_array().into_iter().flatten();
    let parts: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
    content
        .as_str()
        .map_or_else(|| parts.join("\n"), str::to_string)
}
