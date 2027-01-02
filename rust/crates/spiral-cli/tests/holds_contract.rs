//! Child results held for a parent paused on a usage limit (issue
//! #4686), over the two surfaces an operator reads: the work-items
//! payload the dashboard renders and the `spiral holds` command.

use serde_json::{json, Value};
use spiral_cli::holds;
use spiral_cli::serve::workitems_payload;
use spiral_core::quota::{wait_span, QuotaExhausted, RetryCheckpoint};
use spiral_core::quota_hold::{held_children, held_span, settled_span, FinishedChild};
use spiral_core::runner::run_finished_span;
use spiral_core::span::{ItemRef, Span, Stage};
use spiral_store::retry_store::RetryStore;
use spiral_store::trace::TraceStore;
use std::path::PathBuf;

const TOKEN: &str = "qr-0123456789abcdef";
const TS: &str = "2026-12-27T10:00:00Z";

fn item(number: u64) -> ItemRef {
    ItemRef::parse(&format!("octo/spiral#{number}")).expect("the item")
}

/// One paused parent (`#1`) holding one finished child (`#2`), and a
/// bystander (`#3`). `reset` is what the provider said.
fn paused_home(label: &str, reset: Option<u64>) -> (PathBuf, TraceStore, RetryCheckpoint) {
    let home = std::env::temp_dir().join(format!("spiral-holds-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let store = TraceStore::open(&home).expect("the store");
    let signal = QuotaExhausted {
        model: "alpha".into(),
        provider: "alpha".into(),
        marker: "insufficient_quota",
        reset_hint_seconds: reset,
    };
    let record = RetryCheckpoint::open(
        &item(1),
        7,
        TOKEN.into(),
        1,
        &signal,
        &[],
        None,
        None,
        900,
        ("2026-12-27T10:15:00Z".into(), 9_000_000_000.0),
        ("2026-12-27T10:45:00Z".into(), 9_000_001_800.0),
        TS,
    );
    RetryStore::open(&home)
        .expect("the retry store")
        .save(&record)
        .expect("the record");
    let started = |number: u64, run: u64| {
        Span::new(
            spiral_core::span::span_id("test", &format!("{number}:{run}")),
            TS.into(),
            Some(item(number)),
            Some(run),
            Stage::Build,
            "run_started",
            "spiral",
            "test",
            serde_json::Map::new(),
        )
    };
    let child = FinishedChild {
        item: item(2),
        run: 8,
        status: "success".into(),
        summary: "done".into(),
    };
    for span in [
        started(1, 7),
        started(2, 8),
        started(3, 9),
        wait_span(&item(1), 7, &record, TS, "test"),
        held_span(&item(1), &record, &child, TS, "test"),
        run_finished_span(8, "success", None, None, None, None, 1.0, TS, "test"),
    ] {
        store.append(&span).expect("the span");
    }
    (home, store, record)
}

fn row(payload: &Value, number: u64) -> Value {
    let name = json!(item(number).to_string());
    payload["items"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["item"] == name))
        .cloned()
        .expect("the row")
}

#[test]
fn the_projection_reports_a_finished_child_as_held_until_it_is_delivered() {
    let (home, store, record) = paused_home("projection", Some(900));
    let path = home.to_string_lossy().into_owned();
    // Twice: the second poll answers from the per-item cache.
    for _ in 0..2 {
        let payload = workitems_payload(&path);
        let parent = row(&payload, 1);
        assert_eq!(parent["quota_pause"]["state"], json!("until_reset"));
        // A usage limit waits on the clock, not a person (issue #4877).
        assert_eq!(parent["activity_tier"], json!("idle"));
        assert_eq!(parent["quota_pause"]["held"], json!(1));
        assert_eq!(
            parent["quota_pause"]["reset_at"],
            json!("2026-12-27T10:15:00Z")
        );
        assert_eq!(parent["held_children"][0]["state"], json!("held"));
        assert_eq!(row(&payload, 2)["result_delivery"], json!("held"));
        assert_eq!(row(&payload, 3).get("result_delivery"), None);
    }
    // The parent's trace alone changes; the child's row follows.
    let holds = held_children(&store.read_item(&item(1)).spans);
    let settled = settled_span(&item(1), &record, &holds, 10, TS, "test");
    store.append(&settled).expect("the digest");
    let payload = workitems_payload(&path);
    assert_eq!(
        row(&payload, 1)["held_children"][0]["state"],
        json!("delivered")
    );
    assert_eq!(row(&payload, 2).get("result_delivery"), None);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_holds_command_lists_waits_and_records_requests() {
    let (home, _store, _record) = paused_home("command", None);
    let listed = holds::list(&home).expect("the listing");
    assert_eq!(listed["holds"][0]["token"], json!(TOKEN));
    // No reset time was named: a state of its own, claiming none.
    assert_eq!(listed["holds"][0]["pause"]["state"], json!("no_reset"));
    assert_eq!(listed["holds"][0]["pause"].get("reset_at"), None);
    assert_eq!(listed["holds"][0]["held"][0]["child_run"], json!(8));

    let read = || {
        let retries = RetryStore::open(&home).expect("the retry store");
        retries.load(TOKEN).expect("reads").expect("exists")
    };
    holds::request(&home, "confirm", TOKEN, 100.0).expect("confirmed");
    assert!(read().confirmed_at.is_some());
    assert_eq!(read().deadline_epoch, 9_000_001_800.0, "never shortened");
    assert_eq!(
        read().reset_at_epoch,
        9_000_000_000.0,
        "confirm keeps the time"
    );
    holds::request(&home, "resume", TOKEN, 100.0).expect("resumed");
    assert_eq!(read().reset_at_epoch, 100.0, "resume makes the wait due");
    let pause = holds::list(&home).unwrap_or_default()["holds"][0]["pause"].clone();
    assert_eq!(pause["next_attempt_at"], json!(read().reset_at));
    holds::request(&home, "cancel", TOKEN, 100.0).expect("cancelled");
    assert!(read().cancel_requested_at.is_some());

    // An answer near the deadline outlives a busy runner.
    let late = 9_000_001_700.0;
    holds::request(&home, "confirm", TOKEN, late).expect("confirmed");
    assert_eq!(read().deadline_epoch, late + 86_400.0);

    for stranger in ["qr-ffff", "../retry/qr-0123456789abcdef", ""] {
        assert!(holds::request(&home, "confirm", stranger, 100.0).is_err());
    }
    let run = |words: &[&str]| holds::run(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
    assert_eq!(run(&["confirm"]), 2);
    assert_eq!(run(&["list", "--home"]), 2);
    let _ = std::fs::remove_dir_all(&home);
}

/// The dashboard's script parses: one bad quote and no pill, table or
/// button of the page works. Checked by node where the machine has it.
#[test]
fn the_dashboard_script_parses() {
    let page = spiral_cli::page::PAGE;
    assert!(page.trim_start().starts_with("<!doctype html>"));
    let script = page
        .split_once("<script>")
        .and_then(|(_, rest)| rest.split_once("</script>"))
        .map(|(script, _)| script)
        .unwrap_or_default();
    assert!(script.contains("function holdPill(it)"));
    assert!(
        script.contains(r#""'":'&#39;'}[c]"#),
        "the escape map is closed"
    );
    let file = std::env::temp_dir().join(format!("spiral-page-{}.js", std::process::id()));
    std::fs::write(&file, script).expect("the script");
    match std::process::Command::new("node")
        .arg("--check")
        .arg(&file)
        .output()
    {
        Ok(out) => assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(_) => eprintln!("node is not installed: the syntax check was skipped"),
    }
    let _ = std::fs::remove_file(&file);
}

#[test]
fn an_unreadable_trace_is_named_and_the_other_items_still_settle(
) -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::temp_dir().join(format!("spiral-unreadable-{}", std::process::id()));
    let dir = home.join("traces").join("octo__sp");
    // A directory where the file belongs: the read fails, the listing does not.
    std::fs::create_dir_all(dir.join("1.jsonl"))?;
    std::fs::write(dir.join("2.jsonl"), "not json\n")?;
    let payload = workitems_payload(&home.to_string_lossy());
    std::fs::remove_dir_all(&home)?;
    assert_eq!(
        payload["unreadable_items"],
        serde_json::json!(["octo/sp#1"])
    );
    assert_eq!(payload["parse_errors"], 1, "{payload}");
    assert!(payload.get("error").is_none(), "{payload}");
    Ok(())
}
