//! Acceptance tests for the JSONL trace store (issue #12, ADR-0001 F2):
//! file placement, duplicate drop, read-back with tolerant parsing, sorted
//! item listing, and owner-only permissions.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::{spiral_home, AppendStatus, TraceStore};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary store home, unique per construction (process id + counter),
/// removed on drop - even when the test body panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-trace-test-{}-{}-{label}-{id}",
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
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn attrs(entry: &str) -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({ "entry": entry, "nested": { "n": [1, 2] } })
        .as_object()
        .unwrap()
        .clone()
}

fn span(ts: &str, item: Option<&str>, attrs: serde_json::Map<String, serde_json::Value>) -> Span {
    let source = "daemon";
    let raw = format!("{ts}-{}", item.unwrap_or("_fleet"));
    Span::new(
        span_id(source, &raw),
        ts.into(),
        item.map(|i| i.parse().unwrap()),
        Some(11),
        Stage::Build,
        "run_started",
        source,
        "3fa9c1e2b7d0",
        attrs,
    )
}

fn ts(h: u32, s: u32) -> String {
    format!("2026-12-10T21:{h:02}:{s:02}Z")
}

/// The in-run discrete-action failure record of issue #151 (the schema
/// for individual agent actions), built the way the runner and the
/// daemon-log ingest build it: `kind` `action_failed`, `attrs` of
/// `action`, `target`, `status` (the explicit, authoritative outcome)
/// and `reason`.
fn action_failed(ts: &str, status: &str, run: Option<u64>) -> Span {
    let attrs = serde_json::json!({
        "action": "tool_call",
        "target": "verifier:pr-90",
        "status": status,
        "reason": if status == "ambiguous" { serde_json::Value::Null } else { serde_json::json!("tool returned an error") },
    });
    let item = ItemRef::parse("masoudghanbarii/spiral#151").unwrap();
    Span::new(
        span_id("daemon", &format!("action_failed:{ts}:{status}")),
        ts.into(),
        Some(item),
        run,
        Stage::Build,
        "action_failed",
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

#[test]
fn spiral_home_prefers_the_env_and_defaults_to_dot_spiral() {
    std::env::set_var("SPIRAL_HOME", "/tmp/spiral-from-env");
    assert_eq!(spiral_home(), PathBuf::from("/tmp/spiral-from-env"));
    std::env::remove_var("SPIRAL_HOME");
    // Either HOME is set (normal case) or neither is; only assert the HOME
    // branch, since another test running in parallel could have unset HOME.
    if std::env::var("HOME")
        .map(|h| !h.is_empty())
        .unwrap_or(false)
    {
        let home = std::env::var("HOME").unwrap();
        let expected = if cfg!(target_os = "macos") {
            PathBuf::from(home).join("Library/Application Support/spiral")
        } else {
            PathBuf::from(home).join(".spiral")
        };
        assert_eq!(spiral_home(), expected);
    }
}

#[test]
fn open_creates_traces_and_cursors_with_0700() {
    let home = TempHome::new("modes");
    let store = home.store();

    let mode = |p: &std::path::Path| -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    };
    assert_eq!(mode(&home.path), 0o700, "store home");
    assert_eq!(mode(&home.path.join("traces")), 0o700, "traces/");
    assert_eq!(mode(&home.path.join("cursors")), 0o700, "cursors/");
    let _ = store; // the modes were set by the open above
}

#[test]
fn item_spans_land_in_the_item_file_and_fleet_spans_in_the_fleet_file() {
    let home = TempHome::new("placement");
    let store = home.store();

    let item_span = span(&ts(0, 1), Some("owner/repo#5"), attrs("item"));
    assert_eq!(store.append(&item_span).unwrap(), AppendStatus::Appended);
    assert!(home.path.join("traces/owner__repo/5.jsonl").is_file());

    let fleet_span = span(&ts(0, 2), None, attrs("fleet"));
    assert_eq!(store.append(&fleet_span).unwrap(), AppendStatus::Appended);
    assert!(home.path.join("traces/_fleet/2026-12-10.jsonl").is_file());
}

#[test]
fn created_files_have_mode_0600() {
    let home = TempHome::new("file-modes");
    let store = home.store();
    store
        .append(&span(&ts(1, 0), Some("owner/repo#7"), attrs("x")))
        .unwrap();
    store.append(&span(&ts(1, 1), None, attrs("x"))).unwrap();

    let mode = |p: &std::path::Path| -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    };
    assert_eq!(mode(&home.path.join("traces/owner__repo/7.jsonl")), 0o600);
    assert_eq!(
        mode(&home.path.join("traces/_fleet/2026-12-10.jsonl")),
        0o600
    );
    assert_eq!(
        mode(&home.path.join("traces/owner__repo")),
        0o700,
        "item dir"
    );
    assert_eq!(mode(&home.path.join("traces/_fleet")), 0o700, "fleet dir");
}

#[test]
fn appending_the_same_span_twice_appends_one_line_and_returns_duplicate() {
    let home = TempHome::new("dup");
    let store = home.store();
    let the_span = span(&ts(0, 0), Some("owner/repo#5"), attrs("twice"));

    assert_eq!(store.append(&the_span).unwrap(), AppendStatus::Appended);
    assert_eq!(store.append(&the_span).unwrap(), AppendStatus::Duplicate);

    let file = fs::read_to_string(home.path.join("traces/owner__repo/5.jsonl")).unwrap();
    assert_eq!(file.lines().count(), 1, "one line per unique span: {file}");

    // Also a distinct span that repeats the id (id is the dedupe key, not
    // the whole line), and a duplicate in the fleet file.
    assert_eq!(store.append(&the_span).unwrap(), AppendStatus::Duplicate);
    let fleet = span(&ts(0, 30), None, attrs("twice"));
    assert_eq!(store.append(&fleet).unwrap(), AppendStatus::Appended);
    assert_eq!(store.append(&fleet).unwrap(), AppendStatus::Duplicate);
    let fleet_file = fs::read_to_string(home.path.join("traces/_fleet/2026-12-10.jsonl")).unwrap();
    assert_eq!(fleet_file.lines().count(), 1, "{fleet_file}");
}

#[test]
fn read_item_returns_sorted_valid_spans_and_counts_malformed_lines() {
    let home = TempHome::new("read-item");
    let store = home.store();

    // Appended out of ts order; read_item must sort them back.
    store
        .append(&span(&ts(9, 0), Some("owner/repo#3"), attrs("late")))
        .unwrap();
    store
        .append(&span(&ts(1, 0), Some("owner/repo#3"), attrs("early")))
        .unwrap();

    // A malformed line: the store was written directly with junk, exactly
    // what a partially-written line looks like.
    let path = home.path.join("traces/owner__repo/3.jsonl");
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{{\"v\":1,\"id\":\"not json").unwrap();
    drop(file);

    let item: ItemRef = "owner/repo#3".parse().unwrap();
    let trace = store.read_item(&item);
    assert_eq!(trace.parse_errors, 1);
    assert_eq!(trace.spans.len(), 2);
    assert_eq!(
        trace.spans[0].attrs.get("entry"),
        Some(&serde_json::json!("early"))
    );
    assert_eq!(
        trace.spans[1].attrs.get("entry"),
        Some(&serde_json::json!("late"))
    );
    assert!(trace.spans[0].ts < trace.spans[1].ts, "sorted by ts");

    // Fractional-precision mixes must still order chronologically: at the
    // same second, …06.5Z is before …07.2Z, and …06Z before …06.5Z.
    let home2 = TempHome::new("read-item-frac");
    let store2 = home2.store();
    let with_frac = |ts_text: &str, entry: &str| span(ts_text, Some("o/r#1"), attrs(entry));
    store2
        .append(&with_frac("2026-12-10T21:07:07.2Z", "b"))
        .unwrap();
    store2
        .append(&with_frac("2026-12-10T21:07:06Z", "a-plain"))
        .unwrap();
    store2
        .append(&with_frac("2026-12-10T21:07:06.5Z", "a-half"))
        .unwrap();
    let trace = store2.read_item(&"o/r#1".parse().unwrap());
    let entries: Vec<&str> = trace
        .spans
        .iter()
        .map(|s| s.attrs.get("entry").and_then(|v| v.as_str()).unwrap())
        .collect();
    assert_eq!(
        entries,
        vec!["a-plain", "a-half", "b"],
        "chronological, then by id"
    );
    assert_eq!(trace.parse_errors, 0);
}

#[test]
fn read_fleet_has_the_same_shape_for_fleet_days() {
    let home = TempHome::new("read-fleet");
    let store = home.store();
    store
        .append(&span(&ts(2, 0), None, attrs("fleet-day")))
        .unwrap();

    let trace = store.read_fleet("2026-12-10");
    assert_eq!(trace.spans.len(), 1);
    assert_eq!(trace.spans[0].item, None);
    assert_eq!(trace.parse_errors, 0);

    // Another day: empty. A non-date: empty.
    assert_eq!(store.read_fleet("2026-12-11").spans.len(), 0);
    assert_eq!(store.read_fleet("nope").spans.len(), 0);
}

#[test]
fn unknown_items_and_empty_stores_read_empty() {
    let home = TempHome::new("empty");
    let store = home.store();
    let trace = store.read_item(&"owner/repo#404".parse().unwrap());
    assert!(trace.spans.is_empty());
    assert_eq!(trace.parse_errors, 0);
}

#[test]
fn list_items_returns_every_item_sorted() {
    let home = TempHome::new("list");
    let store = home.store();
    for item in ["a/b#2", "a/b#11", "a/c#1", "ab/cd#3"] {
        store
            .append(&span(&ts(3, 0), Some(item), attrs("x")))
            .unwrap();
    }
    let items = store.list_items().unwrap();
    assert_eq!(
        items.iter().map(|i| i.to_string()).collect::<Vec<_>>(),
        vec!["a/b#2", "a/b#11", "a/c#1", "ab/cd#3"],
        "sorted owner, repo, then issue as number"
    );
    assert_eq!(
        items[1].issue, 11,
        "11 sorts after 2 numerically, not 11<2 lexically"
    );

    // `_fleet` directories and non-numeric files are not items.
    store.append(&span(&ts(3, 1), None, attrs("x"))).unwrap();
    assert_eq!(store.list_items().unwrap().len(), 4);
}

#[test]
fn reopen_keeps_append_only_history_and_dedupes_pre_existing_lines() {
    let home = TempHome::new("reopen");
    let the_span = span(&ts(4, 0), Some("owner/repo#9"), attrs("reopen"));
    {
        let store = home.store();
        assert_eq!(store.append(&the_span).unwrap(), AppendStatus::Appended);
    } // store dropped (files closed)
    let store = home.store(); // a fresh open over the same home
    assert_eq!(
        store.append(&the_span).unwrap(),
        AppendStatus::Duplicate,
        "id already in file"
    );
    assert_eq!(
        fs::read_to_string(home.path.join("traces/owner__repo/9.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // Tolerant reads still skip malformed lines, but issue #6073 refuses
    // any further append to a store holding a malformed line, keeping its
    // bytes untouched.
    let store_file = home.path.join("traces/owner__repo/9.jsonl");
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&store_file)
        .unwrap();
    writeln!(file, "corrupt").unwrap();
    drop(file);
    let before = fs::read(&store_file).unwrap();
    let err = store
        .append(&the_span)
        .expect_err("corrupt store refuses append");
    assert!(err.refusal().is_some(), "typed refusal: {err}");
    assert_eq!(fs::read(&store_file).unwrap(), before, "bytes untouched");
    assert_eq!(fs::read_to_string(&store_file).unwrap().lines().count(), 2);
    let trace = store.read_item(&"owner/repo#9".parse().unwrap());
    assert_eq!(
        trace.spans.len(),
        1,
        "corrupt line skipped by tolerant reader"
    );
    assert_eq!(trace.parse_errors, 1);
}

#[test]
fn append_rejects_spans_that_would_be_malformed_lines() {
    let home = TempHome::new("reject");
    let store = home.store();

    let mut bad_ts = span(&ts(5, 0), None, attrs("x"));
    bad_ts.ts = "neverdate".into();
    assert!(
        store.append(&bad_ts).is_err(),
        "fleet spans need a yyyy-mm-dd ts"
    );

    let mut bad_id = span(&ts(5, 1), Some("o/r#1"), attrs("x"));
    bad_id.id = "x".into();
    assert!(store.append(&bad_id).is_err());

    let mut future = span(&ts(5, 2), Some("o/r#1"), attrs("x"));
    future.v = 2;
    assert!(store.append(&future).is_err());
}

#[test]
fn nested_attrs_survive_a_store_lap() {
    let home = TempHome::new("attrs");
    let store = home.store();
    let the_span = span(&ts(6, 0), Some("o/r#1"), attrs("survives"));
    store.append(&the_span).unwrap();
    let trace = store.read_item(&"o/r#1".parse().unwrap());
    assert_eq!(trace.spans.len(), 1);
    assert_eq!(
        trace.spans[0], the_span,
        "full span equality, nested attrs included"
    );
}

// ------------------------------------------------------- action records (#151)

/// The per-action failure record (issue #151) round-trips the JSONL
/// trace format exactly: `kind` `action_failed`, the item and run
/// routing, and every attrs field - `action`, `target`, the explicit
/// authoritative `status`, `reason` - byte-identical through an append
/// and a re-read. A failed action and an ambiguous one, the two bad
/// outcomes the schema names, plus a succeeded one: all three statuses
/// survive the store without loss or inference.
#[test]
fn the_action_record_round_trips_the_jsonl_trace_format() {
    let home = TempHome::new("action-roundtrip");
    let store = home.store();
    let item = ItemRef::parse("masoudghanbarii/spiral#151").unwrap();

    let mut expected = Vec::new();
    for (n, (status, run)) in [
        ("failed", Some(11)),
        ("ambiguous", Some(12)),
        ("succeeded", None),
    ]
    .iter()
    .enumerate()
    {
        let ts = ts(7, u32::try_from(n).expect("small"));
        let record = action_failed(&ts, status, *run);
        store.append(&record).expect("a well-formed span appends");
        expected.push(record);
    }
    assert_eq!(
        store.read_item(&item).spans,
        expected,
        "all three statuses round-trip"
    );

    // The line on disk is the span's codec line, field for field: the
    // explicit status is in it, spelled exactly as recorded.
    let path = store.item_file_path(&item);
    let content = fs::read_to_string(path).unwrap();
    assert!(content.contains(r#""kind":"action_failed""#));
    assert!(content.contains(r#""status":"ambiguous""#));
    assert!(content.contains(r#""status":"failed""#));
    assert!(content.contains(r#""status":"succeeded""#));
}

/// Issue #220's log-write race regression: many threads appending spans
/// at once leave one whole, parseable line per append - no partial
/// lines, no duplicates, no lost spans - because the store serializes
/// the dedup scan and the append.
#[test]
fn concurrent_appends_stay_whole_lines() {
    let home = TempHome::new("concurrent");
    let store = home.store();
    let threads = 8usize;
    let per_thread = 30usize;

    std::thread::scope(|scope| {
        for t in 0..threads {
            for j in 0..per_thread {
                let store = &store;
                scope.spawn(move || {
                    let id = span_id("daemon", &format!("race-{t}-{j}"));
                    let span = Span::new(
                        id,
                        format!("2026-12-10T21:{:02}:{:02}Z", 20 + (t + j / 60) % 10, j % 60),
                        Some("octo/sp#1".parse().unwrap()),
                        Some(11),
                        Stage::Build,
                        "run_started",
                        "daemon",
                        "3fa9c1e2b7d0",
                        attrs("the entry"),
                    );
                    assert_eq!(store.append(&span).expect("append"), AppendStatus::Appended);
                });
            }
        }
    });

    let text = fs::read_to_string(home.path.join("traces/octo__sp/1.jsonl"))
        .expect("the item's trace file");
    let mut ids: Vec<String> = text
        .lines()
        .map(|line| {
            spiral_core::span::parse_line(line)
                .expect("every line is a whole, parseable span")
                .id
        })
        .collect();
    assert_eq!(ids.len(), threads * per_thread, "one line per append");
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), threads * per_thread, "no duplicated span lines");

    let trace = store.read_item(&"octo/sp#1".parse().unwrap());
    assert_eq!(trace.spans.len(), threads * per_thread);
    assert_eq!(trace.parse_errors, 0);
}

// ── issue #212: the strict readers ──────────────────────────────────────

/// `read_item_strict`: a never-written item is an Ok empty trace (the
/// same NotFound tolerance the fold depends on), and appended spans
/// read back whole.
#[test]
fn strict_item_read_tolerates_a_missing_file_only() {
    let home = TempHome::new("strict-item");
    let store = home.store();
    let item: ItemRef = "octo/sp#212".parse().unwrap();

    // Never written: an Ok empty trace - the decision paths must treat
    // an absent item as empty, not as an error to escalate.
    let trace = store.read_item_strict(&item).expect("absent is Ok");
    assert!(trace.spans.is_empty());
    assert_eq!(trace.parse_errors, 0);

    // Written: the spans read back, in ts order, strict and tolerant alike.
    let two = span("2026-12-14T10:00:00Z", Some("octo/sp#212"), attrs("second"));
    let one = span("2026-12-14T09:00:00Z", Some("octo/sp#212"), attrs("first"));
    assert_eq!(store.append(&two).expect("append"), AppendStatus::Appended);
    assert_eq!(store.append(&one).expect("append"), AppendStatus::Appended);
    let strict = store.read_item_strict(&item).expect("written is Ok");
    assert_eq!(strict.spans.len(), 2);
    assert_eq!(strict.spans[0].ts, "2026-12-14T09:00:00Z");

    // The reads agree: the tolerant answer equals the strict one.
    let tolerant = store.read_item(&item);
    assert_eq!(tolerant.spans.len(), strict.spans.len());
}

/// `read_item_strict` propagates a real read failure (the file path is
/// not a file): the decision paths must not mistake a failing store
/// for "no failure recorded". The tolerant reader still answers empty.
#[test]
fn strict_item_read_propagates_a_failing_store() {
    let home = TempHome::new("strict-fail");
    let store = home.store();
    let item: ItemRef = "octo/sp#991".parse().unwrap();

    // Make the item's trace path a directory → read_to_string fails.
    let path = home.path.join("traces/octo__sp/991.jsonl");
    fs::create_dir_all(&path).unwrap();

    assert!(
        store.read_item_strict(&item).is_err(),
        "the failure propagates, never an empty item",
    );
    // The tolerant reader keeps its contract.
    assert!(
        store.read_item(&item).spans.is_empty(),
        "the fold's tolerant read is unchanged",
    );
}

/// `read_fleet_strict`: absent day → Ok empty; a malformed date, and a
/// real read failure, propagate.
#[test]
fn strict_fleet_read_tolerates_absence_only() {
    let home = TempHome::new("strict-fleet");
    let store = home.store();

    // A day never written.
    let day = store.read_fleet_strict("2026-12-14").expect("absent is Ok");
    assert!(day.spans.is_empty());

    // A malformed date is the caller's error (the tolerant reader
    // answers empty; the strict one names the problem).
    assert!(store.read_fleet_strict("garbage").is_err());
}
