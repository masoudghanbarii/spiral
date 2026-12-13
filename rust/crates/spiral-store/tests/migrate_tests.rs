//! The issue-#106 migrations against a real store (issue #106): forward
//! backfills every span without a `source_identity` with `"unknown"`,
//! reverse strips the five new fields with the data-repair semantics
//! (a forward pass → new attributed spans → reverse leaves no orphans),
//! span ids never change, the pass is idempotent, and lines that are
//! not schema spans are never rewritten (never deleted).

use spiral_core::span::{parse_line, span_id, Span, Stage};
use spiral_store::migrate::{forward, reverse};
use spiral_store::trace::TraceStore;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary store home, unique per construction, removed on drop —
/// even when the test body panics (the house shape of `trace_tests`).
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-migrate-test-{}-{}-{label}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
        ));
        TempHome { path }
    }

    fn store(&self) -> TraceStore {
        TraceStore::open(&self.path).expect("fresh store opens")
    }

    /// The item file of the test item, as the store lays it out.
    fn item_file(&self) -> PathBuf {
        self.path.join("traces").join("octo__sp").join("106.jsonl")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

const ITEM: &str = "octo/sp#106";

/// One item span, with the five #106 fields set as asked
/// (`identity`, `label`, `creator`, `origin`, `scope`).
#[allow(clippy::type_complexity)]
fn attributed_span(ts: &str, fields: [Option<&str>; 5]) -> Span {
    let mut span = Span::new(
        span_id("daemon", ts),
        ts.into(),
        Some(ITEM.parse().unwrap()),
        Some(1),
        Stage::Intake,
        "queued",
        "daemon",
        "factory0001",
        serde_json::Map::new(),
    );
    span.source_identity = fields[0].map(String::from);
    span.source_label = fields[1].map(String::from);
    span.creator_identity = fields[2].map(String::from);
    span.origin_ticket = fields[3].map(String::from);
    span.cost_scope = fields[4].map(String::from);
    span
}

/// A bare (pre-#106) span: no attribution, no scope.
fn bare_span(ts: &str) -> Span {
    attributed_span(ts, [None, None, None, None, None])
}

/// Every line of the test item file.
fn item_lines(home: &Path) -> Vec<String> {
    fs::read_to_string(home.join("traces").join("octo__sp").join("106.jsonl"))
        .expect("the item file exists")
        .lines()
        .map(str::to_string)
        .collect()
}

/// The parsed line's `source_identity` as JSON (also proves the shape).
fn json_of(line: &str) -> serde_json::Value {
    serde_json::from_str(line).expect("a JSON object line")
}

/// `key` is absent from every line.
fn assert_not_in_any_line(lines: &[String], keys: &[&str]) {
    for line in lines {
        for key in keys {
            assert!(!line.contains(key), "`{key}` orphaned in: {line}");
        }
    }
}

/// The forward pass backfills `source_identity="unknown"` on spans
/// without one, leaves already-attributed spans untouched, and keeps
/// span ids (re-ingest after a migration still dedupes to one span).
#[test]
fn forward_backfills_unknown_and_keeps_ids() {
    let home = TempHome::new("forward");
    let store = home.store();
    let attributed = attributed_span(
        "2026-12-10T09:00:00Z",
        [
            Some("github-bot-42"),
            Some("ci-bot"),
            Some("alice"),
            Some("octo/sp#42"),
            Some("workspace"),
        ],
    );
    let bare = bare_span("2026-12-10T10:00:00Z");
    store.append(&attributed).unwrap();
    store.append(&bare).unwrap();

    let report = forward(&home.path).unwrap();
    assert_eq!(report.spans, 2);
    assert_eq!(report.changed, 1, "only the bare span is backfilled");
    assert_eq!(report.parse_errors, 0);
    assert!(report.errors.is_empty());

    let lines = item_lines(&home.path);
    assert_eq!(lines.len(), 2);
    for line in &lines {
        assert!(
            line.contains(&bare.id) || line.contains(&attributed.id),
            "ids survive"
        );
    }
    let backfilled: &String = lines
        .iter()
        .find(|line| line.contains(&bare.id))
        .expect("the bare span's line is still there");
    let object = json_of(backfilled);
    assert_eq!(object["source_identity"], "unknown");
    assert!(
        object.get("source_label").is_none(),
        "creator/origin are not invented: no label either"
    );
    assert!(object.get("creator_identity").is_none());
    assert!(object.get("origin_ticket").is_none());
    assert!(object.get("cost_scope").is_none());
    // The backfilled span still parses, and its identity is unchanged.
    assert_eq!(parse_line(backfilled).unwrap().id, bare.id);

    let kept: &String = lines
        .iter()
        .find(|line| line.contains(&attributed.id))
        .expect("the attributed span's line");
    assert_eq!(json_of(kept)["source_identity"], "github-bot-42");
    assert_eq!(
        json_of(kept)["source_label"],
        "ci-bot",
        "its own spellings stay"
    );
}

/// The forward pass is idempotent: a second run over migrated data
/// changes nothing.
#[test]
fn forward_twice_reports_no_change_the_second_time() {
    let home = TempHome::new("forward-idempotent");
    home.store()
        .append(&bare_span("2026-12-10T09:00:00Z"))
        .unwrap();
    assert_eq!(forward(&home.path).unwrap().changed, 1);
    let second = forward(&home.path).unwrap();
    assert_eq!(second.spans, 1);
    assert_eq!(second.changed, 0, "already backfilled: nothing to do");
}

/// The data-repair regression of issue #106: forward first, then new
/// attributed spans arrive, then reverse runs — it completes without
/// error, strips every #106 field from every line (the backfilled
/// `unknown` included), leaves no orphan keys, every line still parses,
/// and the span count is exactly what went in.
#[test]
fn forward_then_new_spans_then_reverse_completes_without_orphans() {
    let home = TempHome::new("round-trip");
    let store = home.store();
    // Pre-#106 spans only — written by the legacy code path.
    store.append(&bare_span("2026-12-10T09:00:00Z")).unwrap();
    // The forward migration backfills them.
    assert_eq!(forward(&home.path).unwrap().changed, 1);
    // Post-#106 spans arrive after the migration (attribution live).
    for ts in ["2026-12-10T10:00:00Z", "2026-12-10T11:00:00Z"] {
        store
            .append(&attributed_span(
                ts,
                [
                    Some("github-user-7"),
                    Some("octo"),
                    Some("alice"),
                    Some("octo/sp#42"),
                    Some("item"),
                ],
            ))
            .unwrap();
    }
    assert_eq!(item_lines(&home.path).len(), 3);

    let report = reverse(&home.path).unwrap();
    assert_eq!(report.spans, 3);
    assert_eq!(report.changed, 3, "every line loses some #106 field");
    assert_eq!(report.parse_errors, 0);
    assert!(report.errors.is_empty(), "reverse completes without error");

    // No orphans: not one of the five keys anywhere.
    let lines = item_lines(&home.path);
    assert_eq!(lines.len(), 3, "no span lost, none duplicated");
    assert_not_in_any_line(
        &lines,
        &[
            "source_identity",
            "source_label",
            "creator_identity",
            "origin_ticket",
            "cost_scope",
        ],
    );
    // Every line is still a schema span, with its id unchanged.
    for line in &lines {
        parse_line(line).expect("reverse output still parses");
    }
    assert_eq!(
        home.store().read_item(&ITEM.parse().unwrap()).spans.len(),
        3
    );
    // Idempotent: a second reverse changes nothing.
    assert_eq!(reverse(&home.path).unwrap().changed, 0);
}

/// The data-repair pitfall (issue #106): lines that fail the schema
/// parse are counted and preserved byte-for-byte — a migration must
/// never delete data, only rewrite what it can prove.
#[test]
fn unparseable_lines_are_preserved_and_counted() {
    let home = TempHome::new("garbage");
    home.store()
        .append(&bare_span("2026-12-10T09:00:00Z"))
        .unwrap();
    let path = home.item_file();
    let garbage = [
        r#"{"v":1,"id":"broken","ts":"not-a-timestamp","item":null,"run":1,"stage":"build","kind":"x","source":"daemon","factory":"f","attrs":{}}"#.to_string(),
        "this is not json at all".to_string(),
    ];
    let mut content = fs::read_to_string(&path).unwrap();
    for line in &garbage {
        writeln!(content, "{line}").unwrap();
    }
    fs::write(&path, &content).unwrap();

    let report = forward(&home.path).unwrap();
    assert_eq!(report.spans, 1, "only the parseable span counts");
    assert_eq!(report.changed, 1);
    assert_eq!(report.parse_errors, 2, "both bad lines, counted");
    let lines = item_lines(&home.path);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[1], garbage[0]);
    assert_eq!(
        lines[2], garbage[1],
        "byte-for-byte preserved, never deleted"
    );
}

/// Reverse over a store that never saw #106 fields: nothing to strip,
/// every line untouched — the roll-back of a clean store is a no-op.
#[test]
fn reverse_over_a_bare_store_is_a_no_op() {
    let home = TempHome::new("reverse-noop");
    home.store()
        .append(&bare_span("2026-12-10T09:00:00Z"))
        .unwrap();
    let before = fs::read_to_string(home.item_file()).unwrap();
    let report = reverse(&home.path).unwrap();
    assert_eq!(report.spans, 1);
    assert_eq!(report.changed, 0);
    assert_eq!(report.errors, Vec::<String>::new());
    assert_eq!(
        fs::read_to_string(home.item_file()).unwrap(),
        before,
        "no rewrite at all: the file's bytes are untouched"
    );
}

/// Nothing but `traces/**.jsonl` is touched: a stray non-JSONL file
/// under `traces/` survives a pass byte-identically, and a store with
/// no traces at all migrates to an empty report rather than an error.
#[test]
fn non_jsonl_files_are_never_touched() {
    let home = TempHome::new("only-jsonl");
    home.store()
        .append(&bare_span("2026-12-10T09:00:00Z"))
        .unwrap();
    let stray = home.path.join("traces").join("notes.json");
    fs::write(&stray, "keep me\n").unwrap();
    let cursor = home.path.join("traces").join("octo__sp").join("106.cursor");
    fs::write(&cursor, "cursor=1\n").unwrap();

    let report = forward(&home.path).unwrap();
    assert_eq!(report.files, 1, "only the item file");
    assert_eq!(fs::read_to_string(&stray).unwrap(), "keep me\n");
    assert_eq!(fs::read_to_string(&cursor).unwrap(), "cursor=1\n");

    let empty = TempHome::new("empty");
    TraceStore::open(&empty.path).unwrap();
    let report = forward(&empty.path).unwrap();
    assert_eq!(report.files, 0);
    assert_eq!(report.spans, 0);
    assert_eq!(report.changed, 0);
}
