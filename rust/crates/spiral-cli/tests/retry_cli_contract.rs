//! The `spiral retry` contract (issue #3706): the command line's retry-of
//! surface. Argument discipline is the subject - presence and blankness are
//! separate facts, a blank `--retry-of` is refused before any store I/O, a
//! well-formed but unknown reference is a distinct refusal that starts
//! nothing, and a resolvable failed run re-queues through the same pure
//! verdicts the HTTP endpoint runs. A missing reference stays a usage
//! error: the flag's absence leaves the store untouched.

use serde_json::Value;
use spiral_core::span::{ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

/// A unique temp home per test.
fn temp_home(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-retry-cli-{}-{label}-{id}",
        std::process::id() as u64 + (id as u64) * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Run `spiral retry <args>` with `SPIRAL_HOME`/`HOME` at `home`.
fn spiral(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["retry"].iter().chain(args.iter()))
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

/// One seeded span (the contract fixtures' shape).
fn span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        spiral_core::span::span_id("daemon", &format!("{item}{ts}{kind}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// A home that traces only an unrelated item: any other reference is
/// unresolvable.
fn empty_home(label: &str) -> PathBuf {
    let home = temp_home(label);
    let store = TraceStore::open(&home).unwrap();
    store
        .append(&span(
            "masoudghanbarii/other#1",
            Some(7),
            "2026-12-23T21:00:00Z",
            "queued",
            serde_json::json!({}),
        ))
        .unwrap();
    home
}

/// A home whose fixture item carries one failed attempt of run 51.
fn failed_run_home(label: &str) -> PathBuf {
    let home = temp_home(label);
    let store = TraceStore::open(&home).unwrap();
    let item = "masoudghanbarii/spiral#115";
    for (ts, kind, attrs) in [
        ("2026-12-10T21:00:00Z", "queued", serde_json::json!({})),
        ("2026-12-10T21:30:00Z", "run_started", serde_json::json!({})),
        (
            "2026-12-10T21:40:00Z",
            "run_finished",
            serde_json::json!({"status": "failed"}),
        ),
    ] {
        store
            .append(&span(item, Some(51), ts, kind, attrs))
            .unwrap();
    }
    home
}

/// The store's total span count: what a dispatch or a lookup side effect
/// would move. The refusals must leave it exactly where it was.
fn trace_span_count(home: &Path) -> usize {
    TraceStore::open(home)
        .unwrap()
        .read_all_items()
        .unwrap()
        .traces
        .values()
        .map(|t| t.spans.len())
        .sum()
}

#[test]
fn an_empty_retry_of_value_is_refused_before_any_store_io() {
    let home = empty_home("empty-ref");
    let before = trace_span_count(&home);
    let out = spiral(&home, &["--retry-of", "", "--home", home.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    let message = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        message.contains("blank"),
        "the refusal names the blank value: {message}"
    );
    assert_eq!(
        before,
        trace_span_count(&home),
        "a blank reference dispatched nothing"
    );
}

#[test]
fn a_whitespace_only_value_is_refused_exactly_like_the_empty_one() {
    let home = empty_home("ws-ref");
    let before = trace_span_count(&home);
    let out = spiral(
        &home,
        &["--retry-of", "   ", "--home", home.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(2));
    let message = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(message.contains("blank"));
    assert_eq!(before, trace_span_count(&home));
}

#[test]
fn an_absent_reference_is_a_usage_error_that_opens_nothing() {
    let home = temp_home("absent-ref");
    let before = trace_span_count(&home);
    let out = spiral(&home, &["--home", home.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    let message = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(message.contains("--retry-of"));
    assert_eq!(before, trace_span_count(&home));
}

#[test]
fn an_unknown_item_reference_is_a_distinct_refusal_that_starts_nothing() {
    let home = empty_home("unknown-item");
    let before = trace_span_count(&home);
    let out = spiral(
        &home,
        &[
            "--retry-of",
            "masoudghanbarii/spiral#404",
            "--home",
            home.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    let message = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        message.contains("unknown reference"),
        "the unknown refusal is its own class: {message}"
    );
    assert_eq!(before, trace_span_count(&home));
}

#[test]
fn an_unknown_run_number_is_the_same_distinct_refusal() {
    let home = empty_home("unknown-run");
    let before = trace_span_count(&home);
    let out = spiral(
        &home,
        &["--retry-of", "999", "--home", home.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown reference"));
    assert_eq!(before, trace_span_count(&home));
}

#[test]
fn a_non_reference_value_is_a_usage_error_named_at_the_flag() {
    let home = empty_home("banana");
    let out = spiral(
        &home,
        &["--retry-of", "banana", "--home", home.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&out.stderr).to_string().is_empty());
}

#[test]
fn a_valid_item_reference_requeues_the_failed_run() {
    let home = failed_run_home("valid-item");
    let out = spiral(
        &home,
        &[
            "--retry-of",
            "masoudghanbarii/spiral#115",
            "--home",
            home.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "an accepted retry exits 0");
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let accepted: Value = serde_json::from_str(&text).expect("one JSON line on stdout");
    assert_eq!(accepted["ok"], serde_json::json!(true));
    assert_eq!(
        accepted["item"],
        serde_json::json!("masoudghanbarii/spiral#115")
    );
    assert_eq!(accepted["of_run"], serde_json::json!(51));

    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&"masoudghanbarii/spiral#115".parse::<ItemRef>().unwrap());
    let retries: Vec<&Span> = trace
        .spans
        .iter()
        .filter(|s| s.kind == spiral_core::retry::RETRY_KIND)
        .collect();
    assert_eq!(retries.len(), 1, "one restart signal appended");
    assert_eq!(retries[0].attrs.get("of_run"), Some(&serde_json::json!(51)));
    assert_eq!(
        retries[0].run, None,
        "the retry span is the restart signal, not an attempt"
    );
}

#[test]
fn a_bare_run_reference_resolves_through_the_run_started_span() {
    let home = failed_run_home("valid-run");
    let out = spiral(
        &home,
        &["--retry-of", "51", "--home", home.to_str().unwrap()],
    );
    assert!(out.status.success(), "the run number resolves to its item");
    let accepted: Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim())
        .expect("one JSON line on stdout");
    assert_eq!(
        accepted["item"],
        serde_json::json!("masoudghanbarii/spiral#115")
    );
    assert_eq!(accepted["of_run"], serde_json::json!(51));
}
