//! `spiral score` and `GET /api/scorecards` end-to-end (issue #17,
//! ADR-0001 F7). Runs the real binary against a temp store; the server
//! tests use live HTTP round-trips on ephemeral ports - the house
//! contract-test shapes of `ingest_contract.rs` and `server_contract.rs`.

use serde_json::Value;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; cleaned up by each test's own remove_dir_all.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-score-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

const ITEM: &str = "octo/sp#5";
const FACTORY: &str = "3fa9c1e2b7d0";

/// One span of the test item, run-numbered or runless (a github fact).
fn sp(item: &str, ts: &str, kind: &str, run: Option<u64>, attrs: Value) -> Span {
    Span::new(
        span_id("test", &format!("{item}{ts}{kind}{run:?}")),
        ts.into(),
        Some(item.parse::<ItemRef>().unwrap()),
        run,
        Stage::Run,
        kind,
        "daemon",
        FACTORY,
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn fact(item: &str, ts: &str, kind: &str, attrs: Value) -> Span {
    Span::new(
        span_id("github", &format!("{item}{ts}{kind}")),
        ts.into(),
        Some(item.parse::<ItemRef>().unwrap()),
        None,
        Stage::Verify,
        kind,
        "github",
        FACTORY,
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// Item `octo/sp#5`: run 1 in flight, run 2 answered, run 3 shipped
/// through a runless `pr_merged` in its window.
fn seed_item(store: &TraceStore) {
    let item = ITEM;
    // Run 1 (open - no scorecard span may be appended for it).
    store
        .append(&sp(
            item,
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(1),
            Value::Object(serde_json::Map::new()),
        ))
        .unwrap();
    // Run 2: answered (finished success, no PR).
    store
        .append(&sp(
            item,
            "2026-12-10T10:00:00Z",
            "run_started",
            Some(2),
            Value::Object(serde_json::Map::new()),
        ))
        .unwrap();
    store
        .append(&sp(
            item,
            "2026-12-10T11:00:00Z",
            "run_finished",
            Some(2),
            serde_json::json!({"status": "success"}),
        ))
        .unwrap();
    // Run 3: shipped - the merge is a runless fact inside the window.
    store
        .append(&sp(
            item,
            "2026-12-10T12:00:00Z",
            "run_started",
            Some(3),
            Value::Object(serde_json::Map::new()),
        ))
        .unwrap();
    store
        .append(&sp(
            item,
            "2026-12-10T13:00:00Z",
            "run_finished",
            Some(3),
            serde_json::json!({"status": "success"}),
        ))
        .unwrap();
    store
        .append(&fact(
            item,
            "2026-12-10T13:30:00Z",
            "pr_merged",
            serde_json::json!({"pr": 21}),
        ))
        .unwrap();
}

fn run_score(home: &PathBuf, item: Option<&str>) -> Output {
    let mut args = vec!["score".to_string()];
    if let Some(item) = item {
        args.push("--item".to_string());
        args.push(item.to_string());
    }
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(&args)
        .env("SPIRAL_HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

fn lines(stdout: &Output) -> Vec<Value> {
    let text = String::from_utf8_lossy(&stdout.stdout);
    text.lines()
        .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
        .collect()
}

/// `spiral score` prints one JSON line per scorecard, appends a
/// `scorecard` span per finished run (not in flight), and running it
/// again appends nothing (the acceptance item).
#[test]
fn score_prints_lines_records_spans_and_is_idempotent() {
    let home = temp_dir("cli");
    {
        let store = TraceStore::open(&home).unwrap();
        seed_item(&store);
    }

    // First pass: one line per scorecard, in run_started order.
    let first = run_score(&home, Some(ITEM));
    assert_eq!(first.status.code(), Some(0));
    let cards = lines(&first);
    assert_eq!(cards.len(), 3, "one line per run with a run_started");
    assert_eq!(cards[0]["run"], serde_json::json!(1));
    assert_eq!(cards[0]["outcome"], serde_json::json!("in_flight"));
    assert_eq!(cards[0]["duration_s"], serde_json::json!(null));
    assert_eq!(cards[0]["item"], serde_json::json!(ITEM));
    assert_eq!(cards[1]["run"], serde_json::json!(2));
    assert_eq!(cards[1]["outcome"], serde_json::json!("answered"));
    assert_eq!(cards[1]["duration_s"], serde_json::json!(3600.0));
    assert_eq!(
        cards[2]["outcome"],
        serde_json::json!("shipped"),
        "the runless merge lands in run 3's window"
    );
    assert_eq!(
        cards[2]["finished_ts"],
        serde_json::json!("2026-12-10T13:00:00Z")
    );
    // The spec order of the fields on the line (issue #217: the
    // classification rides right beside the outcome).
    let keys: Vec<String> = cards[2].as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        vec![
            "item",
            "run",
            "factory",
            "model",
            "agent",
            "turn",
            "fallbacks",
            "ci_runs",
            "ci_red",
            "first_pass_ci",
            "verdicts_failed",
            "action_failures",
            "action_ambiguous",
            // Per-run attachment isolation signal (issue #1720): both
            // counts always serialize (`#[serde(default)]`), right after
            // the action failure counts.
            "cross_run_attachment_attempts",
            "attachment_shadow_attempts",
            "duration_s",
            "time_to_green_s",
            "outcome",
            "classification",
            "finished_ts",
            "escaped",
            // The SDK-reached marker (issue #190): the bool always
            // serializes (plain serde default); the two model Options
            // are skipped when absent, so the marker is the only new
            // key this fixture's model-less runs grow.
            "reached_sdk",
            // The context-usage meter (issue #295): the fills serialize
            // as `null` when the meter recorded nothing (this
            // fixture's runs), the count as `0` - the old cards'
            // posture, never a refusal.
            "peak_context_fill",
            "final_context_fill",
            "compaction_count",
            // The result-delivery fold (issue #1966): the three counts
            // serialize as `0` when the run's folds recorded nothing
            // (this fixture's runs) - the pre-#1966 posture, never a
            // refusal.
            "delivered_payload_bytes",
            "wake_fold_count",
            "digest_count",
            // The desktop lifecycle (issue #1561): the two cost figures
            // serialize as `0` when the run provisioned no desktop
            // (this fixture's runs) - the pre-#1561 posture, never a
            // refusal. `desktop_id` is an Option skipped when absent.
            "desktop_disk_bytes",
            "desktop_boot_seconds",
        ]
    );
    // The pinned ownership (issue #210) rides in the new columns: the
    // fixture's runs carry no pin, so both read null - the unpinned
    // posture's spelling.
    assert_eq!(cards[2]["agent"], serde_json::json!(null));
    assert_eq!(cards[2]["turn"], serde_json::json!(null));
    assert_eq!(cards[2]["reached_sdk"], serde_json::json!(false));
    // The meter-less runs read the pre-#295 shape (issue #295): the
    // fills null, the count 0.
    assert_eq!(cards[2]["peak_context_fill"], serde_json::json!(null));
    assert_eq!(cards[2]["final_context_fill"], serde_json::json!(null));
    assert_eq!(cards[2]["compaction_count"], serde_json::json!(0));
    // The in-flight card's classification is spelled out beside it.
    assert_eq!(
        cards[0]["classification"],
        serde_json::json!({"is_failure": false, "is_terminal": false, "category": "in_progress"})
    );

    // The store now holds one `scorecard` span per finished run (runs 2
    // and 3; the in-flight run 1 leaves none).
    let trace_path = home.join("traces/octo__sp/5.jsonl");
    let count_scorecards = || -> usize {
        fs::read_to_string(&trace_path)
            .unwrap()
            .lines()
            .filter(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()
                    .and_then(|span| span.get("kind").and_then(Value::as_str).map(str::to_string))
                    .as_deref()
                    == Some("scorecard")
            })
            .count()
    };
    assert_eq!(count_scorecards(), 2, "one span per finished run");
    // The span shape: stage improve, source spiral, the spec id, attrs
    // set to the scorecard, the finished ts.
    let spans: Vec<Value> = fs::read_to_string(&trace_path)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|span| span["kind"] == "scorecard")
        .collect();
    let recorded = &spans[0];
    assert_eq!(recorded["stage"], serde_json::json!("improve"));
    assert_eq!(recorded["source"], serde_json::json!("spiral"));
    assert_eq!(recorded["item"], serde_json::json!(ITEM));
    assert_eq!(recorded["run"], serde_json::json!(2));
    assert_eq!(recorded["ts"], serde_json::json!("2026-12-10T11:00:00Z"));
    assert_eq!(recorded["attrs"]["outcome"], serde_json::json!("answered"));
    let expected_id = spiral_core::span::span_id(
        "spiral",
        &format!("scorecard:{ITEM}:2:2026-12-10T11:00:00Z"),
    );
    assert_eq!(recorded["id"], serde_json::json!(expected_id));

    // Second pass: the same lines, and nothing appended.
    let second = run_score(&home, Some(ITEM));
    assert_eq!(lines(&second).len(), 3);
    assert_eq!(count_scorecards(), 2, "running again appends nothing");
    let _ = fs::remove_dir_all(&home);
}

/// Without `--item`, every item of the store is scored; `--item`
/// narrows the run to one, and a bad ref is a usage error (exit 2).
#[test]
fn score_covers_all_items_and_rejects_bad_refs() {
    let home = temp_dir("cli-all");
    {
        let store = TraceStore::open(&home).unwrap();
        seed_item(&store);
        let other = "octo/sp#9";
        store
            .append(&sp(
                other,
                "2026-12-10T09:00:00Z",
                "run_started",
                Some(4),
                Value::Object(serde_json::Map::new()),
            ))
            .unwrap();
        store
            .append(&sp(
                other,
                "2026-12-10T09:30:00Z",
                "run_finished",
                Some(4),
                serde_json::json!({"status": "success"}),
            ))
            .unwrap();
    }
    let all = run_score(&home, None);
    assert_eq!(all.status.code(), Some(0));
    let cards = lines(&all);
    assert_eq!(cards.len(), 4, "three runs of #5 plus run 4 of #9");
    assert_eq!(cards[3]["item"], serde_json::json!("octo/sp#9"));
    assert_eq!(cards[3]["outcome"], serde_json::json!("answered"));
    // `--item` narrows to one item.
    let one = run_score(&home, Some("octo/sp#9"));
    let one_cards = lines(&one);
    assert_eq!(one_cards.len(), 1);
    assert_eq!(one_cards[0]["run"], serde_json::json!(4));
    // A bad ref is a usage error: exit 2, nothing scored.
    let bad = run_score(&home, Some("octo/sp"));
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("item"));
    let _ = fs::remove_dir_all(&home);
}

fn make_options(home: &str) -> Options {
    Options {
        client_dir: String::new(),
        auth_token: String::new(),
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: String::new(),
        logs_dir: String::new(),
        daemon_log: String::new(),
        daemon_dir: String::new(),
        daemon_dir_hint: String::new(),
        observability: String::new(),
        home: home.to_string(),
        factory_root: String::new(),
        requested_port: 0,
    }
}

fn get(port: u16, path: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let status: u16 = String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let payload: Value = serde_json::from_slice(&buf[header_end + 4..]).unwrap();
    (status, payload)
}

fn serve(home: &Path) -> (u16, PathBuf) {
    let httpd = AgentDashboard::new("127.0.0.1", 0, make_options(home.to_str().unwrap())).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    let home = home.to_path_buf();
    (port, home)
}

/// `GET /api/scorecards` on an empty store: `{"scorecards": []}`, the
/// spec shape plus the response envelope's version stamp (issue #292)
/// the payload keys, envelope aside, are exactly the spec's.
#[test]
fn scorecards_api_empty_store_is_exactly_the_empty_shape() {
    let home = temp_dir("api-empty");
    let (port, home) = serve(&home);
    let (status, payload) = get(port, "/api/scorecards");
    assert_eq!(status, 200);
    let mut keys: Vec<String> = payload.as_object().unwrap().keys().cloned().collect();
    keys.retain(|key| key != "schema_version");
    assert_eq!(keys, vec!["scorecards"]);
    assert!(payload["scorecards"].as_array().unwrap().is_empty());
    let _ = fs::remove_dir_all(&home);
}

/// `GET /api/scorecards` lists finished runs only, newest first
/// (in-flight runs never appear).
#[test]
fn scorecards_api_lists_finished_runs_newest_first() {
    let home = temp_dir("api-order");
    {
        let store = TraceStore::open(&home).unwrap();
        seed_item(&store);
    }
    let (port, home) = serve(&home);
    let (status, payload) = get(port, "/api/scorecards");
    assert_eq!(status, 200);
    let cards = payload["scorecards"].as_array().unwrap();
    assert_eq!(cards.len(), 2, "the in-flight run 1 is not listed");
    assert_eq!(cards[0]["run"], serde_json::json!(3));
    assert_eq!(
        cards[0]["finished_ts"],
        serde_json::json!("2026-12-10T13:00:00Z")
    );
    assert_eq!(cards[1]["run"], serde_json::json!(2));
    assert_eq!(
        cards[1]["finished_ts"],
        serde_json::json!("2026-12-10T11:00:00Z")
    );
    // The dashboard page renders the scorecards section.
    let page: String = {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        write!(stream, "GET / HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        String::from_utf8_lossy(&buf).to_string()
    };
    assert!(page.contains("Run scorecards"));
    assert!(page.contains("/api/scorecards"));
    let _ = fs::remove_dir_all(&home);
}

/// `GET /api/scorecards` returns at most 100 entries, newest first -
/// 105 finished runs (of one item) drop the 5 oldest.
#[test]
fn scorecards_api_caps_at_100_newest_first() {
    let home = temp_dir("api-cap");
    {
        let _store = TraceStore::open(&home).unwrap();
        let item = "octo/sp#7";
        fs::create_dir_all(home.join("traces/octo__sp")).unwrap();
        // 105 runs, 5 minutes apart, started at 08:00 in minute steps
        // large enough to keep the order obvious; writes go straight to
        // the item file (append-shaped like a real store read-back).
        let mut lines = String::new();
        for run in 1..=105u64 {
            let minute = (run - 1) * 5;
            let hh = 8 + minute / 60;
            let mm = minute % 60;
            lines.push_str(
                &serde_json::to_string(&sp(
                    item,
                    &format!("2026-12-10T{hh:02}:{mm:02}:00Z"),
                    "run_started",
                    Some(run),
                    Value::Object(serde_json::Map::new()),
                ))
                .unwrap(),
            );
            lines.push('\n');
            lines.push_str(
                &serde_json::to_string(&sp(
                    item,
                    &format!("2026-12-10T{hh:02}:{mm:02}:30Z"),
                    "run_finished",
                    Some(run),
                    serde_json::json!({"status": "success"}),
                ))
                .unwrap(),
            );
            lines.push('\n');
        }
        fs::write(home.join("traces/octo__sp/7.jsonl"), lines).unwrap();
    }
    let (port, home) = serve(&home);
    let (status, payload) = get(port, "/api/scorecards");
    assert_eq!(status, 200);
    let cards = payload["scorecards"].as_array().unwrap();
    assert_eq!(cards.len(), 100);
    // Newest first: the 105th run leads, the first run is cut.
    assert_eq!(cards[0]["run"], serde_json::json!(105));
    assert_eq!(cards[99]["run"], serde_json::json!(6));
    let runs: Vec<u64> = cards.iter().map(|c| c["run"].as_u64().unwrap()).collect();
    assert!(
        runs.windows(2).all(|w| w[0] > w[1]),
        "strictly newest first (descending)"
    );
    let _ = fs::remove_dir_all(&home);
}

// --- The context-usage meter (issue #295) --------------------------------

/// The recorded context metering of run 2: the 12000→4000 compaction
/// drop the issue's fixture names (the writer emits the event span),
/// with the observations and one condenser-role reading around them.
fn seed_context_meter(store: &TraceStore) {
    use spiral_core::context_usage::{
        context_compacted_span, context_usage_span, ContextCompacted, ContextUsageRole,
        ContextUsageSnapshot,
    };
    let item: ItemRef = ITEM.parse().unwrap();
    let snapshots: [(u64, &str, u64, ContextUsageRole); 4] = [
        (2, "2026-12-10T10:10:00Z", 12000, ContextUsageRole::Agent),
        (2, "2026-12-10T10:15:00Z", 8000, ContextUsageRole::Condenser),
        (2, "2026-12-10T10:20:00Z", 4000, ContextUsageRole::Agent),
        (2, "2026-12-10T10:25:00Z", 5000, ContextUsageRole::Agent),
    ];
    for (run, ts, tokens, role) in snapshots {
        store
            .append(&context_usage_span(
                &item,
                run,
                &ContextUsageSnapshot::new("default", tokens, ts, role),
                FACTORY,
            ))
            .unwrap();
    }
    store
        .append(&context_compacted_span(
            &item,
            2,
            &ContextCompacted {
                bucket_key: "default".into(),
                role: ContextUsageRole::Agent,
                before_tokens: 12000,
                after_tokens: 4000,
                dropped_tokens: 8000,
            },
            "2026-12-10T10:21:00Z",
            FACTORY,
        ))
        .unwrap();
}

/// The meter's readings ride the whole pipeline (issue #295): the
/// `spiral score` line carries `peak`/`final`/count - the peak the
/// 12000 observation, the final the most recently active agent-role
/// reading (5000, not the 8000 the condenser reading would pin), the
/// count the recorded event - and `GET /api/scorecards` names the
/// same three, so the dashboard's run row and the API agree.
#[test]
fn score_and_api_carry_the_context_meter_readings() {
    let home = temp_dir("api-meter");
    {
        let store = TraceStore::open(&home).unwrap();
        seed_item(&store);
        seed_context_meter(&store);
    }
    let out = run_score(&home, Some(ITEM));
    assert_eq!(out.status.code(), Some(0));
    let cards = lines(&out);
    let run2 = cards
        .iter()
        .find(|card| card["run"] == serde_json::json!(2))
        .unwrap();
    assert_eq!(run2["peak_context_fill"], serde_json::json!(12000));
    assert_eq!(run2["final_context_fill"], serde_json::json!(5000));
    assert_eq!(run2["compaction_count"], serde_json::json!(1));

    let (port, home) = serve(&home);
    let (status, payload) = get(port, "/api/scorecards");
    assert_eq!(status, 200);
    let rows = payload["scorecards"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| row["run"] == serde_json::json!(2))
        .unwrap();
    assert_eq!(row["peak_context_fill"], serde_json::json!(12000));
    assert_eq!(row["final_context_fill"], serde_json::json!(5000));
    assert_eq!(row["compaction_count"], serde_json::json!(1));
    // The dashboard page renders the meter's columns with the table.
    let page: String = {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        write!(stream, "GET / HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        String::from_utf8_lossy(&buf).to_string()
    };
    assert!(page.contains("final / peak ctx"));
    assert!(page.contains("compactions"));
    let _ = fs::remove_dir_all(&home);
}
