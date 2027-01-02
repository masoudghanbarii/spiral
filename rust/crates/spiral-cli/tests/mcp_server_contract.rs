//! `spiral mcp serve` (issue #4904) against the real binary.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use spiral_core::span::{ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;

type Outcome = Result<(), Box<dyn std::error::Error>>;

fn home(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("spiral-mcp-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let store = TraceStore::open(dir.clone())?;
    for item in ["o/r#1", "o/r#2"] {
        let mut attrs = serde_json::Map::new();
        attrs.insert("text".into(), json!("agent words that stay inside"));
        store.append(&Span::new(
            spiral_core::span::span_id("test", item),
            "2026-01-01T00:00:00Z".into(),
            Some(ItemRef::parse(item)?),
            Some(1),
            Stage::Build,
            "queued",
            "spiral",
            "abc",
            attrs,
        ))?;
    }
    Ok(dir)
}

fn grant(home: &Path, scopes: &str) -> std::io::Result<()> {
    std::fs::write(
        home.join("mcp-server.toml"),
        format!("enabled = true\n[[caller]]\nid = \"orc\"\nscopes = [{scopes}]\nresources = [\"o/r#1\"]\n"),
    )
}

fn call(id: u64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
           "params": {"name": name, "arguments": arguments}})
}

#[test]
fn reads_are_scoped_revocable_and_cannot_approve() -> Outcome {
    let dir = home("scoped")?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["mcp", "serve", "--caller", "orc", "--home"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or("no stdin")?;
    let mut output = BufReader::new(child.stdout.take().ok_or("no stdout")?);
    let mut ask = |request: Value| -> Result<Value, Box<dyn std::error::Error>> {
        writeln!(input, "{request}")?;
        let mut line = String::new();
        output.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    };
    let text = |answer: &Value| {
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});

    // Off by default, and it says how to turn it on.
    let off = ask(initialize.clone())?;
    assert!(off["error"]["message"]
        .as_str()
        .is_some_and(|m| m.contains("enabled = true")));

    grant(&dir, "\"read:workitems\", \"read:trace\"")?;
    assert!(ask(initialize)?["result"]["serverInfo"].is_object());

    let listed = text(&ask(call(2, "list_tasks", json!({"correlation_id": "c"})))?);
    assert!(listed.contains("o/r#1") && !listed.contains("o/r#2"));
    let events = text(&ask(call(
        3,
        "read_events",
        json!({"correlation_id": "c", "item": "o/r#1"}),
    ))?);
    assert!(events.contains("queued") && !events.contains("stay inside"));
    for (id, arguments) in [
        (4, json!({"correlation_id": "c", "item": "o/r#2"})),
        (5, json!({"item": "o/r#1"})),
    ] {
        assert_eq!(
            ask(call(id, "task_state", arguments))?["result"]["isError"],
            true
        );
    }
    // No scope for reviews, and no tool that grants anything.
    let one = json!({"correlation_id": "c", "item": "o/r#1"});
    assert!(text(&ask(call(6, "approval_status", one.clone()))?).contains("read:reviews"));
    assert_eq!(
        ask(call(7, "approve", one.clone()))?["result"]["isError"],
        true
    );

    // A list that names nothing, or is mistyped, refuses; it never widens.
    for (id, line) in [
        (20, "resources = []"),
        (21, "resources = [\"\"]"),
        (22, "resources = \"o/r#1\""),
        (23, "resource = [\"o/r#1\"]"),
    ] {
        std::fs::write(
            dir.join("mcp-server.toml"),
            format!(
                "enabled = true\n[[caller]]\nid = \"orc\"\nscopes = [\"read:workitems\"]\n{line}\n"
            ),
        )?;
        let answer = ask(call(id, "list_tasks", json!({"correlation_id": "c"})))?;
        assert_eq!(answer["result"]["isError"], true, "{line}");
    }

    grant(&dir, "")?;
    assert_eq!(ask(call(8, "task_state", one))?["result"]["isError"], true);

    drop(input);
    assert!(child.wait()?.success());
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
