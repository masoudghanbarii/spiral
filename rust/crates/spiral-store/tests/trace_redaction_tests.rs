//! Persisted-store invariants for trace summary redaction (issue #3341).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map};
use spiral_core::credits::{CreditScope, CreditState, UsageCredit};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::trace_redaction::{redact_span_summary, UNKNOWN_TOOL};
use spiral_store::credit_ledger::CreditLedgerStore;
use spiral_store::trace::TraceStore;
use tempfile::tempdir;

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if !dir.exists() {
            continue;
        }
        for entry in fs::read_dir(&dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let bytes = fs::read(&path).expect("read file bytes");
                files.insert(path, bytes);
            }
        }
    }
    files
}

fn tool_span(id_seed: &str, item: &ItemRef, tool: &str, title: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("tool".to_string(), json!(tool));
    attrs.insert("title".to_string(), json!(title));
    attrs.insert("input".to_string(), json!({"path": "/Users/alice/.env"}));
    attrs.insert("output".to_string(), json!("SECRET_ENV_VALUE=1"));
    Span::new(
        span_id("trace-redaction-store", id_seed),
        "2027-01-02T03:04:05Z".to_string(),
        Some(item.clone()),
        Some(7),
        Stage::Build,
        "tool_call",
        "runtime",
        "abcdef012345",
        attrs,
    )
}

#[test]
fn pitfall4_stored_jsonl_spans_and_cost_records_are_never_mutated() {
    let dir = tempdir().expect("tempdir");
    let store = TraceStore::open(dir.path()).expect("trace store");
    let credits = CreditLedgerStore::open(dir.path()).expect("credit store");

    let item = ItemRef::parse("masoudghanbarii/spiral#3341").unwrap();
    let spans = vec![
        tool_span(
            "s1",
            &item,
            "file_read",
            r#"file_read(path="/Users/alice/.env", token="leak-me")"#,
        ),
        tool_span(
            "s2",
            &item,
            "custom_tool(arg=/private/path)",
            "custom_tool(arg=/private/path) secret=shhh",
        ),
    ];
    for sp in &spans {
        store.append(sp).expect("append span");
    }

    // Persist cost/credit accounting records beside the trace store.
    let credit = UsageCredit {
        id: "credit-3341".to_string(),
        amount: 500,
        granted_at: "2027-01-01T00:00:00Z".to_string(),
        expires_at: "2027-02-01T00:00:00Z".to_string(),
        source: "run-billing".to_string(),
        state: CreditState::Redeemed,
        redeemed_by: Some(7),
        scope: CreditScope::All,
    };
    credits.append(&credit).expect("append credit");

    let item_file = store.item_file_path(&item);
    assert!(item_file.exists(), "span JSONL file must exist");
    let cost_file = dir.path().join("credits").join("credit-3341.jsonl");
    assert!(cost_file.exists(), "cost/credit JSONL file must exist");

    // Snapshot every stored file byte-for-byte before the redaction pass.
    let files_before = snapshot_tree(store.home());
    let jsonl_before = fs::read(&item_file).unwrap();
    let cost_before = fs::read(&cost_file).unwrap();
    let ledger_before = credits.read_all().expect("read ledger before");

    // Assemble and redact the provider-bound summary from store reads.
    let trace = store.read_item(&item);
    let before_spans = trace.spans.clone();
    let summary = redact_span_summary(&trace.spans);
    let _handoff_payload = serde_json::to_string(&summary).expect("serialize handoff");

    // Snapshot every stored file byte-for-byte after the redaction pass.
    let files_after = snapshot_tree(store.home());
    assert_eq!(
        files_before, files_after,
        "stored files changed during redaction"
    );
    assert_eq!(
        fs::read(&item_file).unwrap(),
        jsonl_before,
        "span JSONL mutated"
    );
    assert_eq!(
        fs::read(&cost_file).unwrap(),
        cost_before,
        "cost record mutated"
    );
    let ledger_after = credits.read_all().expect("read ledger after");
    assert_eq!(ledger_before, ledger_after, "in-memory cost ledger changed");
    assert_eq!(trace.spans, before_spans, "read spans mutated in memory");
}

#[test]
fn item_ids_from_redacted_summary_resolve_in_trace_store() {
    let dir = tempdir().expect("tempdir");
    let store = TraceStore::open(dir.path()).expect("trace store");
    let item = ItemRef::parse("masoudghanbarii/spiral#3341").unwrap();

    let sp1 = tool_span(
        "r1",
        &item,
        "shell_exec",
        "shell_exec ls -la /Users/alice/private",
    );
    let sp2 = tool_span(
        "r2",
        &item,
        "non_allowlisted_tool",
        "non_allowlisted_tool x=1",
    );
    store.append(&sp1).unwrap();
    store.append(&sp2).unwrap();

    let stored = store.read_item(&item).spans;
    let summary = redact_span_summary(&stored);
    assert_eq!(summary.len(), 2);

    for entry in &summary {
        // The preserved item ID resolves straight back to the trace store's item file.
        let parsed = ItemRef::parse(&entry.item_id).expect("item_id is a valid ItemRef");
        assert_eq!(parsed, item);
        let full = store.read_item(&parsed);
        assert!(
            full.spans
                .iter()
                .any(|span| span.item.as_ref() == Some(&item)
                    && full
                        .spans
                        .iter()
                        .any(|s| s.id == span.id && s.kind == "tool_call")),
            "full detail resolvable for {}",
            entry.item_id
        );
        // Allowlisted or "unknown" tool names only.
        assert!(entry.tool_name == "shell_exec" || entry.tool_name == UNKNOWN_TOOL);
    }

    assert_eq!(summary[0].tool_name, "shell_exec");
    assert_eq!(summary[0].title, "shell_exec");
    assert_eq!(summary[1].tool_name, UNKNOWN_TOOL);
}
