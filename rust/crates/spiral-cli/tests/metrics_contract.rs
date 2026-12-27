//! `spiral metrics` and `GET /api/metrics` end-to-end (issue #36,
//! ADR-0001 D8.2). Runs the real binary against a temp store and a live
//! HTTP server on an ephemeral port - the house contract-test shapes of
//! `score_contract.rs` and `server_contract.rs` - and pins the parity
//! acceptance item: the CLI and the API return the same numbers for the
//! same store.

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
        "spiral-metrics-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

const A: &str = "octo/sp#7";
const B: &str = "octo/sp#8";
const FACTORY_A: &str = "aaaaaaaaaaaa";
const FACTORY_B: &str = "bbbbbbbbbbbb";

fn ref_of(item: &str) -> ItemRef {
    item.parse::<ItemRef>().unwrap()
}

/// One run-numbered span of the test item.
fn sp(item: &str, ts: &str, kind: &str, run: Option<u64>, factory: &str, attrs: Value) -> Span {
    Span::new(
        span_id("test", &format!("{item}{ts}{kind}{run:?}")),
        ts.into(),
        Some(ref_of(item)),
        run,
        Stage::Run,
        kind,
        "daemon",
        factory,
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// One runless GitHub fact - `pr_merged` inside a run's window (the id
/// seed needs a distinct kind per call), or the item's `escaped_defect`
/// marker (issue #35).
fn fact(item: &str, ts: &str, kind: &str, attrs: Value) -> Span {
    Span::new(
        span_id("github", &format!("{item}{ts}{kind}")),
        ts.into(),
        Some(ref_of(item)),
        None,
        Stage::Verify,
        kind,
        "github",
        FACTORY_A,
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// Item `octo/sp#7` (factory A): run 1 shipped green (09:00→10:00,
/// 3600 s, escaped), run 2 failed red (11:00→13:00, 7200 s), run 3 in
/// flight; item `octo/sp#8` (factory B): run 4 shipped green
/// (08:00→09:00, 3600 s) - finished before everything of #7.
fn seed(store: &TraceStore) {
    for span in [
        sp(
            A,
            "2026-12-10T09:00:00Z",
            "run_started",
            Some(1),
            FACTORY_A,
            serde_json::json!({}),
        ),
        sp(
            A,
            "2026-12-10T09:30:00Z",
            "ci_completed",
            Some(1),
            FACTORY_A,
            serde_json::json!({"conclusion": "success"}),
        ),
        sp(
            A,
            "2026-12-10T10:00:00Z",
            "run_finished",
            Some(1),
            FACTORY_A,
            serde_json::json!({"status": "success"}),
        ),
        // The merge and the escaped-defect marker are runless facts
        // inside run 1's window (ADR-0001 F6).
        fact(
            A,
            "2026-12-10T10:15:00Z",
            "pr_merged",
            serde_json::json!({"pr": 21}),
        ),
        fact(
            A,
            "2026-12-10T10:45:00Z",
            "escaped_defect",
            serde_json::json!({}),
        ),
        // Run 2 of the item: a red CI, a failed finish - and no PR.
        sp(
            A,
            "2026-12-10T11:00:00Z",
            "run_started",
            Some(2),
            FACTORY_A,
            serde_json::json!({}),
        ),
        sp(
            A,
            "2026-12-10T11:30:00Z",
            "ci_completed",
            Some(2),
            FACTORY_A,
            serde_json::json!({"conclusion": "failure"}),
        ),
        sp(
            A,
            "2026-12-10T13:00:00Z",
            "run_finished",
            Some(2),
            FACTORY_A,
            serde_json::json!({"status": "failure"}),
        ),
        // Run 3 stays in flight: a start, no finish - new factory B.
        sp(
            A,
            "2026-12-10T14:00:00Z",
            "run_started",
            Some(3),
            FACTORY_B,
            serde_json::json!({}),
        ),
        // Item B: one shipped green run under factory B.
        sp(
            B,
            "2026-12-10T08:00:00Z",
            "run_started",
            Some(4),
            FACTORY_B,
            serde_json::json!({}),
        ),
        sp(
            B,
            "2026-12-10T08:30:00Z",
            "ci_completed",
            Some(4),
            FACTORY_B,
            serde_json::json!({"conclusion": "success"}),
        ),
        sp(
            B,
            "2026-12-10T09:00:00Z",
            "run_finished",
            Some(4),
            FACTORY_B,
            serde_json::json!({"status": "success"}),
        ),
        fact(
            B,
            "2026-12-10T09:05:00Z",
            "pr_merged",
            serde_json::json!({"pr": 22}),
        ),
    ] {
        store.append(&span).unwrap();
    }
}

fn run_metrics(home: &Path, args: &[&str]) -> Output {
    let mut argv = vec!["metrics".to_string()];
    argv.extend(args.iter().map(|arg| arg.to_string()));
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(&argv)
        .env("SPIRAL_HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

fn json(out: &Output) -> Value {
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

/// Serve one dashboard over an ephemeral loopback port (the server
/// thread keeps it alive as long as the returned port is in scope).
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

/// The expected fleet over `seed`'s store: 3 finished runs of 2 items -
/// run 1 shipped (3600 s, green, escaped), run 2 failed (7200 s), run 4
/// shipped (3600 s, green). Run 3 is in flight and out of every field.
const EXPECTED: &str = r#"{
    "runs": 3, "items": 2, "items_shipped": 2,
    "first_pass_ci_rate": 0.6666666666666666,
    "verifier_pass_rate": 1.0,
    "park_rate": 0.0,
    "fail_rate": 0.3333333333333333,
    "no_change_rate": 0.0,
    "interrupted_rate": 0.0,
    "split_rate": 0.0,
    "escaped_defect_rate": 0.5,
    "runs_per_shipped_item": 1.5,
    "median_duration_s": 3600.0,
    "pool_hit_rate": null,
    "cold_start_rate": null
}"#;

fn expected_metrics() -> Value {
    serde_json::from_str(EXPECTED).unwrap()
}

#[test]
fn cli_metrics_prints_the_fleet_is_read_only_and_rejects_bad_flags() {
    let home = temp_dir("cli");
    {
        let store = TraceStore::open(&home).unwrap();
        seed(&store);
    }
    // The store's files before the command - `spiral metrics` must not
    // touch them.
    let trace = home.join("traces/octo__sp/7.jsonl");
    let before = fs::read_to_string(&trace).unwrap();

    let out = run_metrics(&home, &[]);
    assert_eq!(out.status.code(), Some(0));
    let payload = json(&out);
    assert_eq!(payload["metrics"], expected_metrics(), "fleet metrics");
    assert!(
        payload.get("by_factory").is_none(),
        "by_factory needs --by-factory"
    );
    // No span appended, unlike `spiral score`.
    assert_eq!(
        fs::read_to_string(&trace).unwrap(),
        before,
        "metrics is read-only"
    );

    // Bad flags are usage errors (exit 2).
    for bad in [
        vec!["--last"],
        vec!["--last", "xx"],
        vec!["--last=xx"],
        vec!["--bogus"],
    ] {
        let out = run_metrics(&home, &bad);
        assert_eq!(out.status.code(), Some(2), "flags {bad:?}");
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cli_by_factory_orders_versions_chronologically() {
    let home = temp_dir("cli-by-factory");
    {
        let store = TraceStore::open(&home).unwrap();
        seed(&store);
    }
    let out = run_metrics(&home, &["--by-factory"]);
    assert_eq!(out.status.code(), Some(0));
    let payload = json(&out);
    // B's earliest finished run (09:00) predates A's (10:00).
    let entries = payload["by_factory"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "one entry per factory version");
    assert_eq!(entries[0]["factory"], FACTORY_B);
    assert_eq!(entries[1]["factory"], FACTORY_A);
    // The entry shape: the factory first, then the metrics fields.
    let keys: Vec<String> = entries[0].as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys[0], "factory");
    assert_eq!(keys[1..3], ["runs", "items"][..]);
    // B: one finished shipped run (3600 s; the in-flight run 3 is out).
    assert_eq!(entries[0]["runs"], serde_json::json!(1));
    assert_eq!(entries[0]["items"], serde_json::json!(1));
    assert_eq!(entries[0]["items_shipped"], serde_json::json!(1));
    assert_eq!(entries[0]["first_pass_ci_rate"], serde_json::json!(1.0));
    assert_eq!(entries[0]["escaped_defect_rate"], serde_json::json!(0.0));
    assert_eq!(entries[0]["median_duration_s"], serde_json::json!(3600.0));
    // A: the shipped-escaped run 1 and the failed run 2.
    assert_eq!(entries[1]["runs"], serde_json::json!(2));
    assert_eq!(entries[1]["items"], serde_json::json!(1));
    assert_eq!(entries[1]["items_shipped"], serde_json::json!(1));
    assert_eq!(entries[1]["first_pass_ci_rate"], serde_json::json!(0.5));
    assert_eq!(entries[1]["escaped_defect_rate"], serde_json::json!(1.0));
    assert_eq!(entries[1]["median_duration_s"], serde_json::json!(3600.0));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cli_last_narrows_to_the_latest_items() {
    let home = temp_dir("cli-last");
    {
        let store = TraceStore::open(&home).unwrap();
        seed(&store);
    }
    // `octo/sp#7` finished last (13:00): its two finished runs are the
    // window; the still-in-flight run 3 adds nothing.
    let out = run_metrics(&home, &["--last", "1"]);
    assert_eq!(out.status.code(), Some(0));
    let payload = json(&out);
    assert_eq!(payload["metrics"]["runs"], serde_json::json!(2));
    assert_eq!(payload["metrics"]["items"], serde_json::json!(1));
    assert_eq!(payload["metrics"]["items_shipped"], serde_json::json!(1));
    assert_eq!(
        payload["metrics"]["escaped_defect_rate"],
        serde_json::json!(1.0)
    );
    assert_eq!(
        payload["metrics"]["median_duration_s"],
        serde_json::json!(3600.0)
    );
    // `--last=1` is the same flag, spelt with `=`.
    let with_eq = run_metrics(&home, &["--last=1", "--by-factory"]);
    assert_eq!(json(&with_eq)["metrics"]["runs"], serde_json::json!(2));
    let _ = fs::remove_dir_all(&home);
}

/// The GET's payload with the response envelope (issue #292) taken
/// off - the envelope is the transport's, and the CLI-vs-API parity
/// asserts the payload numbers, not the transport.
fn unsealed(payload: Value) -> Value {
    let mut exposed = payload;
    if let Value::Object(fields) = &mut exposed {
        fields.remove("schema_version");
    }
    exposed
}

/// GET /api/metrics returns `{"metrics": {...}, "by_factory": [...]}`,
/// honours `?last=<n>`, and the CLI prints the same numbers for the
/// same store (the acceptance parity item).
#[test]
fn http_metrics_matches_the_cli_for_the_same_store() {
    let home = temp_dir("http");
    {
        let store = TraceStore::open(&home).unwrap();
        seed(&store);
    }
    let port = serve(&home);
    let (status, api) = get(port, "/api/metrics");
    assert_eq!(status, 200);
    assert_eq!(api["metrics"], expected_metrics(), "the API fleet metrics");
    assert!(
        api.get("by_factory").is_some(),
        "the API always returns both"
    );
    assert_eq!(api["by_factory"].as_array().unwrap().len(), 2);

    // `?last=1` narrows the window, as on the CLI.
    let (status, api_last) = get(port, "/api/metrics?last=1");
    assert_eq!(status, 200);
    assert_eq!(api_last["metrics"]["runs"], serde_json::json!(2));
    assert_eq!(api_last["by_factory"].as_array().unwrap().len(), 1);
    assert_eq!(api_last["by_factory"][0]["factory"], FACTORY_A);

    // An unreadable `last` is no window at all.
    let (status, api_bad) = get(port, "/api/metrics?last=xx");
    assert_eq!(status, 200);
    assert_eq!(api_bad["metrics"], expected_metrics());

    // The parity acceptance item: the same store, the same numbers,
    // minus the transport's sealed envelope (issue #292).
    let out = run_metrics(&home, &["--by-factory"]);
    assert_eq!(
        json(&out),
        unsealed(api),
        "CLI --by-factory vs GET /api/metrics"
    );
    let out = run_metrics(&home, &["--by-factory", "--last", "1"]);
    assert_eq!(
        json(&out),
        unsealed(api_last),
        "CLI --last vs GET /api/metrics?last"
    );
    // The dashboard page carries the Factory metrics section.
    let page = spiral_cli::page::PAGE;
    assert!(page.contains("Factory metrics"));
    assert!(page.contains("/api/metrics"));
    let _ = fs::remove_dir_all(&home);
}

/// An empty store: every count is zero, every rate is `null`, and the
/// CLI and the API still agree.
#[test]
fn empty_store_yields_null_rates_on_both_surfaces() {
    let home = temp_dir("empty");
    let port = serve(&home);
    let (status, api) = get(port, "/api/metrics");
    assert_eq!(status, 200);
    let out = run_metrics(&home, &["--by-factory"]);
    assert_eq!(out.status.code(), Some(0));
    let cli = json(&out);
    for surface in [api.get("metrics").unwrap(), cli.get("metrics").unwrap()] {
        assert_eq!(surface["runs"], serde_json::json!(0));
        assert_eq!(surface["items"], serde_json::json!(0));
        assert_eq!(surface["items_shipped"], serde_json::json!(0));
        for rate in [
            "first_pass_ci_rate",
            "verifier_pass_rate",
            "park_rate",
            "fail_rate",
            "no_change_rate",
            "interrupted_rate",
            "split_rate",
            "escaped_defect_rate",
            "runs_per_shipped_item",
            "median_duration_s",
        ] {
            assert_eq!(surface[rate], Value::Null, "rate {rate} is null");
        }
    }
    assert_eq!(cli["by_factory"], serde_json::json!([]));
    assert_eq!(api["by_factory"], serde_json::json!([]));
    assert_eq!(cli["by_source"], serde_json::json!([]));
    assert_eq!(api["by_source"], serde_json::json!([]));
    let _ = fs::remove_dir_all(&home);
}

/// The intake-source segmentation (issue #106) is always on - no flag,
/// on both surfaces (the parity contract needs one shape). An
/// unattributed store classifies every finished run under the
/// migration's `unknown` bucket; an attributed store classifies its
/// runs under the stable `source_identity` - the rename regression's
/// key - and a pre-#106 item still lands under `unknown` next to it.
#[test]
fn by_source_is_on_both_surfaces_without_a_flag() {
    // The seeded store carries no attribution: one `unknown` bucket
    // with exactly the fleet's finished runs.
    let home = temp_dir("by-source-unknown");
    {
        let store = TraceStore::open(&home).unwrap();
        seed(&store);
    }
    let out = run_metrics(&home, &[]);
    assert_eq!(out.status.code(), Some(0));
    let cli = json(&out);
    let buckets = cli["by_source"].as_array().unwrap();
    assert_eq!(
        buckets.len(),
        1,
        "no attribution: the whole fleet is unknown"
    );
    assert_eq!(buckets[0]["source"], serde_json::json!("unknown"));
    assert_eq!(
        buckets[0]["runs"],
        serde_json::json!(3),
        "every finished run"
    );
    assert_eq!(buckets[0]["items_shipped"], serde_json::json!(2));
    // The API returns the same object for the same store.
    let port = serve(&home);
    let (status, api) = get(port, "/api/metrics");
    assert_eq!(status, 200);
    let out_factory = run_metrics(&home, &["--by-factory"]);
    assert_eq!(
        json(&out_factory),
        unsealed(api),
        "parity holds with the source dimension on"
    );
    let _ = fs::remove_dir_all(&home);

    // An attributed store: `octo/sp#7` attributed to one identity, one
    // finished; `octo/sp#8` left pre-#106.
    let home = temp_dir("by-source-mixed");
    {
        let store = TraceStore::open(&home).unwrap();
        let mut started = sp(
            A,
            "2026-12-11T08:00:00Z",
            "run_started",
            Some(7),
            FACTORY_A,
            serde_json::json!({}),
        );
        started.source_identity = Some("github-bot-42".into());
        started.source_label = Some("intake-time spelling".into());
        store.append(&started).unwrap();
        store
            .append(&sp(
                A,
                "2026-12-11T09:00:00Z",
                "run_finished",
                Some(7),
                FACTORY_A,
                serde_json::json!({"status": "success"}),
            ))
            .unwrap();
        store
            .append(&fact(
                A,
                "2026-12-11T09:05:00Z",
                "pr_merged",
                serde_json::json!({"pr": 23}),
            ))
            .unwrap();
        // A second run of the renamed automation: same identity only -
        // in flight, so it shapes no metrics.
        let mut renamed = sp(
            A,
            "2026-12-11T11:00:00Z",
            "run_started",
            Some(8),
            FACTORY_A,
            serde_json::json!({}),
        );
        renamed.source_identity = Some("github-bot-42".into());
        renamed.source_label = Some("after the rename".into());
        store.append(&renamed).unwrap();
        // A legacy item: nothing but factory and runs.
        store
            .append(&sp(
                B,
                "2026-12-11T10:00:00Z",
                "run_started",
                Some(9),
                FACTORY_B,
                serde_json::json!({}),
            ))
            .unwrap();
        store
            .append(&sp(
                B,
                "2026-12-11T10:30:00Z",
                "run_finished",
                Some(9),
                FACTORY_B,
                serde_json::json!({"status": "success"}),
            ))
            .unwrap();
        store
            .append(&fact(
                B,
                "2026-12-11T10:35:00Z",
                "pr_merged",
                serde_json::json!({"pr": 24}),
            ))
            .unwrap();
    }
    let out = run_metrics(&home, &[]);
    assert_eq!(out.status.code(), Some(0));
    let cli = json(&out);
    let buckets = cli["by_source"].as_array().unwrap();
    assert_eq!(buckets.len(), 2, "one bucket per distinct identity");
    assert_eq!(
        buckets[0]["source"],
        serde_json::json!("github-bot-42"),
        "identities first (earliest finished run ahead of unknown's)"
    );
    assert_eq!(
        buckets[0]["runs"],
        serde_json::json!(1),
        "the in-flight run is out"
    );
    assert_eq!(buckets[0]["items_shipped"], serde_json::json!(1));
    assert_eq!(buckets[1]["source"], serde_json::json!("unknown"));
    assert_eq!(
        buckets[1]["runs"],
        serde_json::json!(1),
        "the legacy item's run"
    );
    assert_eq!(buckets[1]["items_shipped"], serde_json::json!(1));
    // `--by-factory` changes nothing about the source dimension.
    let with_factory = json(&run_metrics(&home, &["--by-factory"]));
    assert_eq!(with_factory["by_source"], cli["by_source"]);
    // And the API still mirrors the CLI exactly (the parity pin) -
    // with `--by-factory` since the API's object always carries it.
    let port = serve(&home);
    let (status, api) = get(port, "/api/metrics");
    assert_eq!(status, 200);
    // The source dimension is identical on every surface shape (read
    // before the parity compare - the compare takes the payload).
    assert_eq!(api["by_source"], cli["by_source"]);
    assert_eq!(
        json(&run_metrics(&home, &["--by-factory"])),
        unsealed(api),
        "CLI (flags) vs GET /api/metrics"
    );
    let _ = fs::remove_dir_all(&home);
}
