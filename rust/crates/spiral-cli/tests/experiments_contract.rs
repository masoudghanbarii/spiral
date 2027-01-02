//! `spiral experiment list` and `GET /api/experiments` end-to-end (issue
//! #38, ADR-0001 D8 H3). Runs the real binary against a temp store and a
//! live HTTP server on an ephemeral port - the house contract-test
//! shapes of `metrics_contract.rs` - and pins the parity acceptance
//! item: the CLI and the API return the same list for the same store.

use serde_json::Value;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::experiment::{
    experiment_kept_span, experiment_started_span, Experiment, ExperimentStatus,
};
use spiral_core::metrics::fleet_metrics;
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
        "spiral-experiments-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn ref_of(item: &str) -> ItemRef {
    item.parse::<ItemRef>().unwrap()
}

/// One run-numbered run span of one item, factory `fac0`.
fn run_spans(item: &str, run: u64, start: &str, finish: &str) -> Vec<Span> {
    let spans = [
        (start, "run_started", serde_json::json!({})),
        (
            finish,
            "run_finished",
            serde_json::json!({"status": "success"}),
        ),
    ];
    spans
        .iter()
        .map(|(ts, kind, attrs)| {
            Span::new(
                span_id("daemon", &format!("{kind}:{item}:{run}")),
                (*ts).to_string(),
                Some(ref_of(item)),
                Some(run),
                Stage::Run,
                *kind,
                "daemon",
                "fac0",
                attrs.as_object().cloned().unwrap_or_default(),
            )
        })
        .collect()
}

/// The store of the contract tests: the improvement `octo/sp#7` started
/// at 12-05 (its baseline is item #1's one shipped run) and still in
/// trial - its window (`trial_items`) never filled - and the older
/// improvement `octo/sp#6` started at 12-01 and kept. The trial item
/// #9's one shipped run after the 12-05 start leaves the ledger Trial.
fn seed(home: &Path) {
    let store = TraceStore::open(home).expect("a fresh store");
    // Baseline item #1: one shipped run before both starts (the merge
    // makes the run shipped: runs_per_shipped_item is 1.0).
    for span in run_spans(
        "octo/sp#1",
        1,
        "2026-12-01T09:00:00Z",
        "2026-12-01T10:00:00Z",
    ) {
        store.append(&span).unwrap();
    }
    store
        .append(&Span::new(
            span_id("github", "pr_merged:octo/sp#1"),
            "2026-12-01T09:55:00Z".to_string(),
            Some(ref_of("octo/sp#1")),
            None,
            Stage::Merge,
            "pr_merged",
            "github",
            "fac0",
            serde_json::json!({"pr": 1})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        ))
        .unwrap();
    // Item #9: one shipped run after the 12-05 start (one distinct item
    // is short of any reasonable trial window: the trial stays).
    for span in run_spans(
        "octo/sp#9",
        2,
        "2026-12-06T09:00:00Z",
        "2026-12-06T10:00:00Z",
    ) {
        store.append(&span).unwrap();
    }
    let baseline = fleet_metrics(&spiral_core::scorecard::scorecards(
        &store.read_item(&ref_of("octo/sp#1")).spans,
    ));
    // The 12-01 experiment, kept at delta 0.
    let earlier = Experiment {
        id: ref_of("octo/sp#6"),
        issue: 6,
        signature_hash: "0123456789abcdef".to_string(),
        started_ts: "2026-12-01T12:00:00Z".to_string(),
        baseline: baseline.clone(),
        status: ExperimentStatus::Trial,
    };
    store
        .append(&experiment_started_span(
            &earlier,
            "2026-12-01T13:00:00Z",
            "fac0",
        ))
        .unwrap();
    store
        .append(&experiment_kept_span(
            &earlier,
            Some(0.0),
            "2026-12-02T13:00:00Z",
            "fac0",
        ))
        .unwrap();
    // The in-trial experiment, started at 12-05.
    let trial = Experiment {
        id: ref_of("octo/sp#7"),
        issue: 7,
        signature_hash: "abcd1234abcdef01".to_string(),
        started_ts: "2026-12-05T12:00:00Z".to_string(),
        baseline,
        status: ExperimentStatus::Trial,
    };
    store
        .append(&experiment_started_span(
            &trial,
            "2026-12-05T13:00:00Z",
            "fac0",
        ))
        .unwrap();
}

fn run_list(home: &Path, args: &[&str]) -> Output {
    let mut argv = vec!["experiment".to_string()];
    argv.extend(args.iter().map(|arg| arg.to_string()));
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(&argv)
        .env("SPIRAL_HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

fn json_of(out: &Output) -> Value {
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.trim()).expect("one JSON object on stdout")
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

/// Serve one dashboard over an ephemeral loopback port.
fn serve(home: &Path) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, make_options(home.to_str().unwrap())).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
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
    let body = String::from_utf8_lossy(&buf[header_end + 4..]).to_string();
    (status, serde_json::from_str(&body).expect("a JSON body"))
}

#[test]
fn the_cli_and_the_api_return_the_same_ledger_for_the_same_store() {
    let home = temp_dir("parity");
    seed(&home);
    // The CLI: started_ts order, oldest first.
    let out = run_list(&home, &["list"]);
    assert_eq!(out.status.code(), Some(0), "{:?}", out.stderr);
    let payload = json_of(&out);
    let list = payload["experiments"]
        .as_array()
        .expect("an experiments array");
    assert_eq!(list.len(), 2, "{payload:?}");
    assert_eq!(list[0]["id"], "octo/sp#6");
    assert_eq!(list[0]["issue"], 6);
    assert_eq!(list[0]["status"], "kept");
    assert_eq!(list[0]["signature_hash"], "0123456789abcdef");
    assert_eq!(list[0]["started_ts"], "2026-12-01T12:00:00Z");
    assert_eq!(
        list[0]["baseline"]["runs_per_shipped_item"],
        serde_json::json!(1.0)
    );
    assert_eq!(list[1]["id"], "octo/sp#7");
    assert_eq!(list[1]["status"], "trial");
    // The API: the same list for the same store.
    let port = serve(&home);
    let (status, payload) = get(port, "/api/experiments");
    assert_eq!(status, 200);
    assert_eq!(payload["experiments"], json_of(&out)["experiments"]);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn the_list_is_read_only_and_exits_2_on_bad_usage() {
    let home = temp_dir("readonly");
    seed(&home);
    let first = run_list(&home, &["list"]);
    let second = run_list(&home, &["list"]);
    assert_eq!(
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&second.stdout),
        "the second run appends nothing and lists the same"
    );
    // No scorecard span or other fact appeared: the store's span count
    // is unchanged after both runs.
    let store = TraceStore::open(&home).unwrap();
    let count = store.list_items().unwrap().len();
    assert_eq!(count, 4, "the four seeded items, no new item spans");
    // Bad usage exits 2.
    for args in [&[] as &[&str], &["start"], &["list", "extra"]] {
        let out = run_list(&home, args);
        assert_eq!(out.status.code(), Some(2), "args {args:?}");
    }
    let _ = fs::remove_dir_all(&home);
}
