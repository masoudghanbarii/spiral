//! `spiral ci review` (issue #4973) against the real binary, from a file.

use std::process::Command;

use serde_json::{json, Value};
use spiral_core::span::ItemRef;
use spiral_store::trace::TraceStore;

type Outcome = Result<(), Box<dyn std::error::Error>>;

#[test]
fn authorized_text_is_redacted_and_the_trace_records_the_round() -> Outcome {
    let dir = std::env::temp_dir().join(format!("spiral-review-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let token = format!("ghp_{}", "a1B2".repeat(9));
    let user = json!({"login": "ann", "type": "User"});
    std::fs::write(
        dir.join("feedback.json"),
        json!({
            "reviews": [],
            "inline": [{"id": 5, "user": user, "path": "a.rs",
                        "body": format!("@fixbot use {token}"),
                        "created_at": "2026-01-01T00:00:00Z"}],
            "conversation": [],
            "head_at": "2025-12-31T00:00:00Z",
        })
        .to_string(),
    )?;
    let gate = dir.join("gate.toml");
    std::fs::write(
        &gate,
        "enabled = true\nmention = \"fixbot\"\nauthorizers = [\"ann\"]\n",
    )?;
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_spiral"))
            .args(["ci", "review", "--item", "o/r#1", "--pr", "7", "--record"])
            .arg("--input")
            .arg(dir.join("feedback.json"))
            .arg("--gate")
            .arg(&gate)
            .arg("--store")
            .arg(dir.join("store"))
            .output()
    };
    let out = run()?;
    let line = String::from_utf8(out.stdout)?;
    let answer: Value = serde_json::from_str(&line)?;
    assert_eq!(answer["decision"], "authorized", "{line}");
    assert!(!line.contains(&token));
    let spans = TraceStore::open(dir.join("store"))?
        .read_item_strict(&ItemRef::parse("o/r#1")?)?
        .spans;
    assert!(spans.iter().any(|s| s.kind == "review_fix_authorized"));

    // A gate that cannot be parsed refuses, never defaults.
    std::fs::write(&gate, "enabled = maybe")?;
    assert_eq!(run()?.status.code(), Some(1));
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
