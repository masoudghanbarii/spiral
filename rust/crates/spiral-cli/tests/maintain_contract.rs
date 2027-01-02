//! The `spiral maintain` contract (issue #4680): the subcommand runs one
//! bounded pass over the store, prints the outcome as one JSON line,
//! records the scheduler's next cadence in `maintenance.json`, and its
//! usage edge is the same structured shape every command has.

use std::process::{Command, Output};
use std::time::Duration;

fn home_dir(name: &str) -> std::path::PathBuf {
    let base = std::env::temp_dir().join(format!(
        "spiral-maintain-cli-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos() as u64)
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&base);
    match std::fs::create_dir_all(&base) {
        Ok(()) => base,
        Err(e) => panic!("the test home creates: {e}"),
    }
}

fn run(args: &[&str]) -> Output {
    match Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(args)
        .output()
    {
        Ok(out) => out,
        Err(e) => panic!("the spiral binary runs: {e}"),
    }
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap_or(-1)
}

/// A store with one delivered item whose file carries fold-redundant
/// noise, built through the store's own append path.
fn seeded_home(name: &str) -> std::path::PathBuf {
    let dir = home_dir(name);
    let store = match spiral_store::trace::TraceStore::open(&dir) {
        Ok(store) => store,
        Err(e) => panic!("the store opens: {e}"),
    };
    let item = match spiral_core::span::ItemRef::parse("octo/work#4680") {
        Ok(item) => item,
        Err(e) => panic!("the item parses: {e}"),
    };
    let mk = |minute: u32, kind: &str, salt: &str| {
        spiral_core::span::Span::new(
            spiral_core::span::span_id("test", &format!("{name}:{kind}:{minute}:{salt}")),
            format!("2026-12-20T10:{minute:02}:00Z"),
            Some(item.clone()),
            Some(1),
            spiral_core::span::Stage::Merge,
            kind,
            "daemon",
            "3fa9c1e2b7d0",
            serde_json::Map::new(),
        )
    };
    for (minute, kind, salt) in [
        (0, "event_seen", "a"),
        (0, "event_seen", "b"),
        (14, "pr_merged", "r1"),
        (20, "deploy_healthy", "r1"),
        (20, "event_seen", "late"),
    ] {
        assert!(
            store.append(&mk(minute, kind, salt)).is_ok(),
            "the span appends"
        );
    }
    dir
}

#[test]
fn help_renders_the_maintain_entry() {
    let out = run(&["help", "maintain"]);
    assert_eq!(code(&out), 0);
    let body = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(body.contains("maintain"), "the entry names the command");
    assert!(
        body.contains("category: diagnostics"),
        "the entry names its category: {body}"
    );
}

#[test]
fn bad_usage_exits_two_with_the_usage_text() {
    let out = run(&["maintain", "--budget-secs", "nonsense"]);
    assert_eq!(code(&out), 2);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("usage: spiral maintain"),
        "the usage text answers a bad flag"
    );
    let out = run(&["maintain", "loose"]);
    assert_eq!(code(&out), 2);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unrecognized flag: loose"),
        "a positional lands as the unknown-flag edge"
    );
}

#[test]
fn a_pass_prints_its_outcome_and_records_the_scheduler() {
    let dir = seeded_home("pass");
    let home_value = dir.to_string_lossy().into_owned();
    let out = run(&["maintain", "--home", &home_value, "--budget-secs", "30"]);
    assert_eq!(code(&out), 0, "a pass is exit 0: {:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let parsed: serde_json::Value = match serde_json::from_str(stdout.trim()) {
        Ok(value) => value,
        Err(e) => panic!("the outcome is one JSON line: {e} in {stdout}"),
    };
    assert_eq!(
        parsed["cap_hit"].as_bool(),
        Some(false),
        "a small store fits the budget"
    );
    assert_eq!(
        parsed["items_compacted"].as_u64(),
        Some(1),
        "the delivered file compacts"
    );
    assert!(
        parsed["spans_dropped"].as_u64().unwrap_or(0) >= 1,
        "the noise drops"
    );
    assert!(parsed["bytes_reclaimed"].as_u64().unwrap_or(0) > 0);
    // The scheduler record rides the same pass.
    let state = spiral_store::trace_maintenance::read_state(&dir);
    let outcome = state.scheduler.last_outcome.unwrap_or_default();
    assert_eq!(
        outcome.items_compacted, 1,
        "the state file recorded the pass"
    );
    assert_eq!(state.scheduler.consecutive_capped, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_budget_caps_the_pass_and_starts_the_backoff() {
    let dir = seeded_home("capped");
    let home_value = dir.to_string_lossy().into_owned();
    let out = run(&["maintain", "--home", &home_value, "--budget-secs", "0"]);
    assert_eq!(
        code(&out),
        0,
        "a capped pass is still a pass: {:?}",
        out.stderr
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let parsed: serde_json::Value = match serde_json::from_str(stdout.trim()) {
        Ok(value) => value,
        Err(e) => panic!("the outcome is one JSON line: {e} in {stdout}"),
    };
    assert_eq!(
        parsed["cap_hit"].as_bool(),
        Some(true),
        "a zero budget caps immediately"
    );
    assert_eq!(
        parsed["items_compacted"].as_u64(),
        Some(0),
        "nothing rewrote at the cap"
    );
    let state = spiral_store::trace_maintenance::read_state(&dir);
    assert_eq!(state.scheduler.consecutive_capped, 1, "the backoff starts");
    let span_ms = state
        .scheduler
        .last_outcome
        .map(|o| state.scheduler.next_due_ms - o.started_ms)
        .unwrap_or(0);
    assert!(
        span_ms >= 0 && span_ms < 120_000 + Duration::from_secs(5).as_millis() as i64,
        "the first cap's interval is about the doubled base: {span_ms}ms"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
