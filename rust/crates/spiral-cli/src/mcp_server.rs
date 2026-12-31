//! `spiral mcp serve` (issue #4904): a read-only MCP server over stdio
//! for an external orchestrator. Off until `<home>/mcp-server.toml` says
//! `enabled = true`.
//!
//! The file is read again for every request, so removing a caller, a
//! scope or a resource takes effect on the next call. Scopes and the item
//! allow-list are [`Credential`]'s, the same rules the API applies. No
//! tool writes anything, and no span attribute is returned: agent and
//! chat text never crosses this surface.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Value};
use spiral_core::authz::Credential;
use spiral_core::review::{REVIEW_APPROVED, REVIEW_DISMISSED, REVIEW_REJECTED, REVIEW_REQUESTED};
use spiral_core::span::ItemRef;
use spiral_core::state::fold;
use spiral_store::trace::{spiral_home, TraceStore};

pub const USAGE: &str = "usage: spiral mcp serve --caller <id> [--home <dir>]\n\na read-only MCP server on stdin and stdout for an external orchestrator\n(tools: task_state, list_tasks, read_events, approval_status). Off until\n<home>/mcp-server.toml holds `enabled = true` and a [[caller]] with this\nid, its scopes (read:workitems, read:trace, read:reviews) and optionally\nthe resources (items) it may see (absent is all; an empty list is refused). Every call needs a correlation_id. It\ncannot submit, cancel or approve anything\n";

const CONFIG_FILE: &str = "mcp-server.toml";
const MAX_REQUEST_BYTES: u64 = 1 << 20;
const DEFAULT_LIMIT: u64 = 50;
const MAX_LIMIT: u64 = 200;
const MAX_CORRELATION_CHARS: usize = 128;

/// Tool, what it reads, the resource its scope names.
const TOOLS: [(&str, &str, &str); 4] = [
    (
        "task_state",
        "the current state of one work item",
        "workitems",
    ),
    (
        "list_tasks",
        "work items and their runs, newest first",
        "workitems",
    ),
    (
        "read_events",
        "a bounded slice of one item's event metadata",
        "trace",
    ),
    (
        "approval_status",
        "whether an item waits on a human review; read only",
        "reviews",
    ),
];

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    caller: Vec<Caller>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    id: String,
    #[serde(default)]
    scopes: Vec<String>,
    /// Absent is every item; present must name at least one.
    resources: Option<Vec<String>>,
}

/// The caller's grant as the file says it now.
fn grant(home: &Path, caller: &str) -> Result<Credential, String> {
    let path = home.join(CONFIG_FILE);
    let off = || {
        format!(
            "Spiral's MCP server is not enabled. The operator has to set enabled = true in {}.",
            path.display()
        )
    };
    let text = std::fs::read_to_string(&path).map_err(|_| off())?;
    let config: Config = toml::from_str(&text)
        .map_err(|_| format!("{} could not be read as a configuration.", path.display()))?;
    if !config.enabled {
        return Err(off());
    }
    for entry in &config.caller {
        let credential = Credential::parse(&json!({
            "id": entry.id,
            "scopes": entry.scopes,
            "resources": entry.resources.as_deref().unwrap_or_default(),
        }))?;
        if credential.id == caller {
            if entry.resources.is_some() && credential.resources.is_empty() {
                return Err(format!(
                    "The caller {caller} has an empty resources list in {}. Name the items, or remove the line to allow every item.",
                    path.display()
                ));
            }
            return Ok(credential);
        }
    }
    Err(format!(
        "The caller {caller} has no grant in {}.",
        path.display()
    ))
}

fn tool_list() -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|(name, description, _)| {
            let mut required = vec!["correlation_id"];
            if *name != "list_tasks" {
                required.push("item");
            }
            json!({
                "name": name,
                "description": description,
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "correlation_id": {"type": "string"},
                        "item": {"type": "string", "description": "owner/repo#issue"},
                        "after": {"type": "string", "description": "the last event id already seen"},
                        "limit": {"type": "integer"},
                    },
                    "required": required,
                },
            })
        })
        .collect();
    json!({ "tools": tools })
}

/// One item the grant covers. A refused item and an unknown one answer
/// alike.
fn item_of(
    store: &TraceStore,
    grant: &Credential,
    resource: &str,
    arguments: &Value,
) -> Result<(ItemRef, Vec<spiral_core::span::Span>), String> {
    let text = arguments
        .get("item")
        .and_then(Value::as_str)
        .ok_or("item is required, as owner/repo#issue")?;
    let item = ItemRef::parse(text).map_err(|e| e.to_string())?;
    let unknown = || format!("No work item {item} is visible to this caller.");
    if !grant.resource_allowed(resource, Some(&item.to_string())) {
        return Err(unknown());
    }
    let spans = store
        .read_item_strict(&item)
        .map_err(|_| "The trace store could not be read.")?
        .spans;
    if spans.is_empty() {
        return Err(unknown());
    }
    Ok((item, spans))
}

fn state_row(item: &ItemRef, spans: &[spiral_core::span::Span]) -> Value {
    let view = fold(spans);
    json!({
        "item": item.to_string(),
        "state": view.state,
        "runs": view.runs,
        "pr": view.pr,
        "updated": view.last_ts,
    })
}

fn call(home: &Path, caller: &str, name: &str, arguments: &Value) -> Result<Value, String> {
    let grant = grant(home, caller)?;
    let (_, _, resource) = TOOLS
        .iter()
        .find(|tool| tool.0 == name)
        .ok_or_else(|| format!("There is no tool {name}."))?;
    let correlation = arguments
        .get("correlation_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty() && id.chars().count() <= MAX_CORRELATION_CHARS)
        .ok_or("correlation_id is required, 1 to 128 characters")?;
    if !grant.allows("read", resource) {
        return Err(format!("This caller lacks the scope read:{resource}."));
    }
    let store =
        TraceStore::open(home.to_path_buf()).map_err(|_| "The trace store could not be opened.")?;
    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT) as usize;
    let mut answer = match name {
        "list_tasks" => {
            let mut rows = Vec::new();
            for item in store
                .list_items()
                .map_err(|_| "The trace store could not be read.")?
            {
                if grant.resource_allowed(resource, Some(&item.to_string())) {
                    let trace = store
                        .read_item_strict(&item)
                        .map_err(|_| "The trace store could not be read.")?;
                    rows.push(state_row(&item, &trace.spans));
                }
            }
            rows.sort_by(|a, b| b["updated"].as_str().cmp(&a["updated"].as_str()));
            let truncated = rows.len() > limit;
            rows.truncate(limit);
            json!({"tasks": rows, "truncated": truncated})
        }
        "task_state" => {
            let (item, spans) = item_of(&store, &grant, resource, arguments)?;
            state_row(&item, &spans)
        }
        "read_events" => {
            let (item, spans) = item_of(&store, &grant, resource, arguments)?;
            let start = match arguments.get("after").and_then(Value::as_str) {
                None => 0,
                Some(after) => spans
                    .iter()
                    .position(|span| span.id == after)
                    .map(|at| at + 1)
                    .ok_or("after names no event of this item; read again without it")?,
            };
            let events: Vec<Value> = spans
                .iter()
                .skip(start)
                .take(limit)
                .map(|span| {
                    json!({
                        "id": span.id,
                        "ts": span.ts,
                        "kind": span.kind,
                        "stage": span.stage,
                        "source": span.source,
                        "run": span.run,
                    })
                })
                .collect();
            let more = spans.len().saturating_sub(start) > events.len();
            json!({"item": item.to_string(), "events": events, "more": more})
        }
        _ => {
            let (item, spans) = item_of(&store, &grant, resource, arguments)?;
            let last = spans.iter().rev().find(|span| {
                span.source == "spiral"
                    && [
                        REVIEW_REQUESTED,
                        REVIEW_APPROVED,
                        REVIEW_REJECTED,
                        REVIEW_DISMISSED,
                    ]
                    .contains(&span.kind.as_str())
            });
            let status = match last.map(|span| span.kind.as_str()) {
                None => "none",
                Some(REVIEW_REQUESTED) => "pending",
                Some(REVIEW_APPROVED) => "approved",
                Some(REVIEW_REJECTED) => "rejected",
                Some(_) => "dismissed",
            };
            json!({"item": item.to_string(), "status": status})
        }
    };
    answer["correlation_id"] = correlation.into();
    Ok(answer)
}

/// The answer to one JSON-RPC message; `None` for a notification.
fn respond(home: &Path, caller: &str, line: &str) -> Option<Value> {
    let error = |id: Value, code: i64, message: String| {
        Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
    };
    let Ok(request) = serde_json::from_str::<Value>(line) else {
        return error(Value::Null, -32700, "parse error".into());
    };
    let id = request.get("id")?.clone();
    let params = request.get("params").cloned().unwrap_or_default();
    let result = match request.get("method").and_then(Value::as_str) {
        Some("initialize") => match grant(home, caller) {
            Err(why) => return error(id, -32000, why),
            Ok(_) => json!({
                "protocolVersion": params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "spiral", "version": env!("CARGO_PKG_VERSION")},
            }),
        },
        Some("ping") => json!({}),
        Some("tools/list") => match grant(home, caller) {
            Err(why) => return error(id, -32000, why),
            Ok(_) => tool_list(),
        },
        Some("tools/call") => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = params.get("arguments").cloned().unwrap_or_default();
            let (text, failed) = match call(home, caller, name, &arguments) {
                Ok(answer) => (answer.to_string(), false),
                Err(why) => (why, true),
            };
            json!({"content": [{"type": "text", "text": text}], "isError": failed})
        }
        _ => return error(id, -32601, "method not found".into()),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn serve(
    home: &Path,
    caller: &str,
    mut input: impl BufRead,
    mut output: impl Write,
) -> std::io::Result<()> {
    loop {
        let mut line = Vec::new();
        let read = input
            .by_ref()
            .take(MAX_REQUEST_BYTES)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        if read as u64 == MAX_REQUEST_BYTES && !line.ends_with(b"\n") {
            return Err(std::io::Error::other("a request is too large"));
        }
        let line = String::from_utf8_lossy(&line);
        if line.trim().is_empty() {
            continue;
        }
        if let Some(answer) = respond(home, caller, &line) {
            writeln!(output, "{answer}")?;
            output.flush()?;
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let mut caller = None;
    let mut home: Option<PathBuf> = None;
    let mut rest = args.iter();
    if rest.next().map(String::as_str) != Some("serve") {
        eprint!("{USAGE}");
        return 2;
    }
    while let Some(flag) = rest.next() {
        match (flag.as_str(), rest.next()) {
            ("--caller", Some(value)) => caller = Some(value.clone()),
            ("--home", Some(value)) => home = Some(PathBuf::from(value)),
            _ => {
                eprint!("{USAGE}");
                return 2;
            }
        }
    }
    let Some(caller) = caller else {
        eprint!("{USAGE}");
        return 2;
    };
    let home = home.unwrap_or_else(spiral_home);
    match serve(
        &home,
        &caller,
        std::io::stdin().lock(),
        std::io::stdout().lock(),
    ) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("spiral mcp: {why}");
            1
        }
    }
}
