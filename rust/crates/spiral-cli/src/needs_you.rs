//! `spiral needs-you` - raise the needs-you flag on a work item (issue
//! #5176), by hand or from a hook. It appends one span and does nothing
//! else; the next prompt or action on the item clears the flag.

use std::path::{Path, PathBuf};

use spiral_core::needs_you::{RAISED_KIND, REASON_MAX_CHARS};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::{spiral_home, TraceStore};

const USAGE: &str = "usage: spiral needs-you <owner/repo#n> --reason <text> [--hook] [--home <dir>]\n\nraise the needs-you flag on a traced work item. --hook records that a hook\nraised it. The next prompt or action on the item clears it.\nExits 0 raised (one JSON line), 2 refused.";

/// The refusal exit (the CLI's usage class).
const REFUSED: i32 = 2;

/// Run the command; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    match raise(flags) {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(message) => {
            eprintln!("{message}");
            REFUSED
        }
    }
}

fn raise(flags: &[String]) -> Result<String, String> {
    let (mut item, mut reason, mut home, mut source) = (None, None, None, "human");
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--reason" => reason = Some(flags.next().ok_or(USAGE)?),
            "--home" => home = Some(PathBuf::from(flags.next().ok_or(USAGE)?)),
            "--hook" => source = "hook",
            other if item.is_none() && !other.starts_with('-') => item = Some(other),
            _ => return Err(USAGE.to_string()),
        }
    }
    let item = ItemRef::parse(item.ok_or(USAGE)?).map_err(|e| format!("needs-you: {e}"))?;
    let reason = reason.map(|reason| reason.trim()).unwrap_or_default();
    if reason.is_empty() {
        return Err("needs-you: --reason must not be empty".to_string());
    }
    let reason: String = spiral_core::redact::redact(reason)
        .chars()
        .take(REASON_MAX_CHARS)
        .collect();
    append(&home.unwrap_or_else(spiral_home), item, &reason, source)
}

fn append(home: &Path, item: ItemRef, reason: &str, source: &str) -> Result<String, String> {
    let store = TraceStore::open(home).map_err(|e| format!("needs-you: trace store: {e}"))?;
    if store.read_item(&item).spans.is_empty() {
        return Err(format!("needs-you: no trace carries {item}"));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default();
    let ts = spiral_core::lifecycle::iso(Some(now as f64)).unwrap_or_else(|| now.to_string());
    let mut attrs = serde_json::Map::new();
    attrs.insert("reason".into(), serde_json::json!(reason));
    let span = Span::new(
        span_id(source, &format!("needs-you:{item}:{ts}:{reason}")),
        ts,
        Some(item.clone()),
        None,
        Stage::Run,
        RAISED_KIND,
        source,
        "unknown",
        attrs,
    );
    store
        .append(&span)
        .map_err(|e| format!("needs-you: append: {e}"))?;
    Ok(
        serde_json::json!({"ok": true, "item": item.to_string(), "reason": reason,
            "source": source})
        .to_string(),
    )
}
