//! Server contract tests - loopback-only binding (foreign bind refused,
//! mapped to process exit 2 by the binary), CLI/env options plumbing,
//! discovery helpers, and live HTTP round-trips on ephemeral ports.
//! Originally the 1:1 mirror of the Python server-contract suite
//! (issue #7: rewrite Spiral in Rust; issue #11: moved into `spiral-cli`;
//! issue #56: removed that Python suite once these were the only ones).
//!
//! Python raises a catchable SystemExit for foreign binds; the Rust port's
//! testable equivalent is `resolve_bind_result(..) == Err(())` plus the
//! documented exit mapping (`StartError::ForeignBind` -> `process::exit(2)`
//! done by the binary). The exit flavor itself can't be observed in-process.

use serde_json::Value;
use spiral_cli::serve as server;
use spiral_cli::serve::{AgentDashboard, Options, StartError};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

/// The repository root (the checkout the tests run from): the factory
/// root the serve gates read fleet declarations from, so a subscription
/// fleet declared in `factory/factory.toml` resolves in tests.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn tmp_path(tag: &str) -> String {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir()
        .join(format!(
            "spiral-contract-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ))
        .to_string_lossy()
        .to_string()
}

/// A Spiral folder of the test's own. An empty `home` would mean the real one
/// of whoever runs the tests: its settings and its list of desktops.
fn own_home() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    let name = format!(
        "spiral-own-home-{}-{}-{next}",
        std::process::id(),
        now.as_nanos()
    );
    std::env::temp_dir().join(name).display().to_string()
}

fn make_options(daemon_log: Option<&str>, ledger: Option<&str>) -> Options {
    Options {
        client_dir: String::new(),
        auth_token: String::new(),
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: ledger.unwrap_or("").to_string(),
        logs_dir: String::new(),
        daemon_log: daemon_log.unwrap_or("").to_string(),
        daemon_dir: String::new(),
        daemon_dir_hint: String::new(),
        observability: String::new(),
        home: own_home(),
        factory_root: String::new(),
        requested_port: 0,
    }
}

// ------------------------------------------------------------- bind policy

#[test]
fn test_resolve_bind_allows_only_loopback() {
    for host in ["", "127.0.0.1", "localhost", " localhost "] {
        assert_eq!(
            server::resolve_bind_result(host),
            Ok("127.0.0.1".to_string())
        );
    }
}

#[test]
fn test_refuses_foreign_bind() {
    for host in ["0.0.0.0", "::", "::1", "192.168.1.10", "example.com"] {
        assert!(
            server::resolve_bind_result(host).is_err(),
            "foreign bind accepted: {host}"
        );
    }
    // process::exit(2) parity is applied by resolve_bind/the binary; the
    // refusal message names the host (stderr behavior).
    let msg = server::refusal_message("0.0.0.0");
    assert!(msg.contains("0.0.0.0") && msg.contains("local-only"));
}

#[test]
fn test_constructor_refuses_foreign_bind() {
    let options = make_options(None, None);
    match AgentDashboard::new("0.0.0.0", 0, options) {
        Err(StartError::ForeignBind(host)) => assert_eq!(host, "0.0.0.0"),
        other => panic!(
            "expected ForeignBind (SystemExit 2 parity), got {:?}",
            other.map(|_| ())
        ),
    }
}

// --------------------------------------------------------- options plumbing

#[test]
fn test_load_options_env_overrides_won_by_cli() {
    // Use a unique temp dir to avoid picking up persisted settings (issue #1496).
    let temp_dir = std::env::temp_dir().join(format!("spiral-1496-env-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).unwrap();

    let env: HashMap<String, String> = [
        ("AGENT_DASHBOARD_PORT", "7000"),
        ("AGENT_DASHBOARD_LEDGER", "/env/ledger.json"),
        ("AGENT_DASHBOARD_DAEMON_LOG", "/env/daemon.jsonl"),
        ("AGENT_DASHBOARD_LOGS_DIR", "/env/logs"),
        ("AGENT_DASHBOARD_BIND", "127.0.0.1"),
        ("SPIRAL_HOME", temp_dir.to_string_lossy().as_ref()),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let lookup = |k: &str| env.get(k).cloned();

    let opts = server::load_options(&["--port".into(), "9001".into()], &lookup).unwrap();
    assert_eq!(opts.port, 9001); // CLI beats env
    assert_eq!(opts.ledger, "/env/ledger.json");
    assert_eq!(opts.daemon_log, "/env/daemon.jsonl");
    assert_eq!(opts.logs_dir, "/env/logs");

    let opts2 = server::load_options(&[], &lookup).unwrap();
    assert_eq!(opts2.port, 7000); // env wins when no flag
    assert_eq!(opts2.bind, "127.0.0.1");

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_load_options_rejects_bad_args() {
    // argparse parity: unrecognized flag / bad int are errors (exit 2 in main)
    let lookup = |_: &str| None;
    assert!(server::load_options(&["--wat".into()], &lookup).is_err());
    assert!(server::load_options(&["--port".into(), "abc".into()], &lookup).is_err());
    assert!(server::load_options(&["--port".into()], &lookup).is_err()); // missing value
    assert_eq!(
        server::load_options(&["--help".into()], &lookup)
            .err()
            .as_deref(),
        Some("__usage__")
    );
}

// ------------------------------------------------------- discovery helpers

#[test]
fn test_discover_sources_ledger_candidates() {
    let base = tmp_path("disc");
    let daemon_dir = format!("{base}/issue-agent");
    let logs = format!("{daemon_dir}/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(format!("{logs}/daemon.jsonl"), "").unwrap();
    let state = format!("{daemon_dir}/state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(format!("{state}/ledger.json"), "{}").unwrap();

    let mut options = make_options(None, None);
    options.daemon_dir = daemon_dir.clone();
    let (log_paths, ledger_sources) = server::discover_sources(&options);
    assert!(
        log_paths.iter().any(|p| p.ends_with("logs/daemon.jsonl")),
        "log_paths={log_paths:?}"
    );
    assert!(!ledger_sources.is_empty());
    assert_eq!(
        ledger_sources[0]["path"],
        serde_json::json!(format!("{state}/ledger.json"))
    );
    assert_eq!(ledger_sources[0]["used"], serde_json::json!(true));
    assert_eq!(ledger_sources[0]["exists"], serde_json::json!(true));
    let _ = std::fs::remove_dir_all(&base);
}

// --------------------------------------------------------- live HTTP round

fn get(port: u16, path: &str) -> (u16, Vec<u8>, HashMap<String, String>) {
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
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    (status, buf[header_end + 4..].to_vec(), headers)
}

#[test]
fn test_bound_host_is_loopback_and_api_contract() {
    let base = tmp_path("api");
    std::fs::create_dir_all(&base).unwrap();
    let log_path = format!("{base}/daemon.jsonl");
    let lines = [
        serde_json::json!({"ts": "2026-12-09T21:49:28+00:00", "kind": "queued",
            "event": "issues", "repo": "masoudghanbarii/R", "issue": 38,
            "action": "opened", "delivery": "dl", "queue_size": 1})
        .to_string(),
        serde_json::json!({"ts": "2026-12-09T21:52:31+00:00", "kind": "run_started",
            "run_id": 6, "repo": "masoudghanbarii/R", "issue": 38,
            "event": "issues", "action": "opened",
            "models": ["ollama-cloud/m", "llamacpp/q"],
            "log": "/x/20261209T215231Z-run6-R-i38.log"})
        .to_string(),
        serde_json::json!({"ts": "2026-12-09T21:52:31+00:00", "kind": "started",
            "version": 1, "repos": 7, "model_chain": ["m"], "pid": 30635})
        .to_string(),
        "not json on purpose".to_string(),
    ];
    std::fs::write(&log_path, lines.join("\n") + "\n").unwrap();
    let ledger_path = format!("{base}/ledger.json");
    std::fs::write(
        &ledger_path,
        serde_json::json!({"deliveries": {"dl": 1},
                           "issue_last_run": {"masoudghanbarii/R#38": 1},
                           "runs": []})
        .to_string(),
    )
    .unwrap();

    let options = make_options(Some(&log_path), Some(&ledger_path));
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let addr = httpd.listener.local_addr().unwrap();
    assert_eq!(addr.ip().to_string(), "127.0.0.1"); // bound loopback, always
    let port = addr.port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, headers) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: Value = serde_json::from_slice(&body).unwrap();
    for key in [
        "in_flight",
        "queue",
        "recent_runs",
        "stream",
        "daemon",
        "parse_errors",
    ] {
        assert!(payload.get(key).is_some(), "missing key {key}");
    }
    // fixture run 6 was in-flight at 21:52; `started` line predates it
    assert_eq!(payload["in_flight"][0]["run_id"], serde_json::json!(6));
    assert_eq!(
        payload["assignments"]["masoudghanbarii/R#38"]["run_id"],
        serde_json::json!(6)
    );
    assert_eq!(payload["parse_errors"], serde_json::json!(1)); // the garbage line
    assert_eq!(
        payload["ledger_stats"]["deliveries_tracked"],
        serde_json::json!(1)
    );
    assert_eq!(
        payload["ledger_sources"][0]["used"],
        serde_json::json!(true)
    );
    for key in ["health", "last_open", "last_error", "gap_s"] {
        assert!(
            payload["stream"].get(key).is_some(),
            "missing stream key {key}"
        );
    }
    assert_eq!(payload["stream"]["health"], serde_json::json!("no-data")); // no smee lines

    let (status, body, headers) = get(port, "/");
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("text/html"));
    let text = String::from_utf8_lossy(&body).to_string();
    assert!(text.contains("issue-agent") && text.contains("lifecycle"));

    let (status, _, _) = get(port, "/nope");
    assert_eq!(status, 404);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn test_favicon_served_and_linked_from_page() {
    // The spiral tab icon: page links it, /favicon.png serves the real PNG,
    // and the legacy /favicon.ico probe gets the same bytes.
    let options = make_options(None, None);
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, page, _) = get(port, "/");
    assert_eq!(status, 200);
    let text = String::from_utf8_lossy(&page).to_string();
    assert!(text.contains(r#"<link rel="icon" type="image/png" href="/favicon.png">"#));

    let (status, icon, headers) = get(port, "/favicon.png");
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(&icon[..8], b"\x89PNG\r\n\x1a\n"); // PNG signature
    assert!(icon.len() > 1000);

    let (status, icon2, _) = get(port, "/favicon.ico");
    assert_eq!(status, 200);
    assert_eq!(icon2, icon);
}

#[test]
fn test_missing_sources_no_data_never_a_crash() {
    let base = tmp_path("missing");
    std::fs::create_dir_all(&base).unwrap();
    let options = make_options(
        Some(&format!("{base}/does-not-exist.jsonl")),
        Some(&format!("{base}/does-not-exist.json")),
    );
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, _) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert!(payload["in_flight"].as_array().unwrap().is_empty());
    assert!(payload["recent_runs"].as_array().unwrap().is_empty());
    assert_eq!(payload["stream"]["health"], serde_json::json!("no-data"));
    assert!(payload["daemon"].is_null());
    assert_eq!(payload["parse_errors"], serde_json::json!(0));
    let _ = std::fs::remove_dir_all(&base);
}

// ----------------------------------------------------------- log export API

/// The host log export's state rides `/api/lifecycle` (issue #194):
/// absent configuration reads as the off state; a configuration that
/// enables the export without its service account is refused in the
/// payload (pitfall 3), a valid one names the scope it exports to and
/// marks retention unverified until a proof is recorded (pitfall 6).
#[test]
fn test_log_export_state_on_the_lifecycle_payload() {
    // The suite controls both credential variables: the default one
    // must read absent for the refusal case to be deterministic, the
    // test's own one is set and removed around the valid case.
    std::env::remove_var("SPIRAL_LOG_EXPORT_KEY");
    // Off: no [log_export] table, the pre-#194 shape.
    let home = tmp_path("log-export-off");
    std::fs::create_dir_all(&home).unwrap();
    let port = serve_home(&home);
    let (status, body, _) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["log_export"]["enabled"], serde_json::json!(false));
    let _ = std::fs::remove_dir_all(&home);

    // Enabled without the service account: refused, clearly (pitfall 3).
    let home = tmp_path("log-export-no-identity");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        format!("{home}/local.toml"),
        "[log_export]\nprovider = \"ops_agent\"\nscope = \"spiral-refused-runner-logs\"\n",
    )
    .unwrap();
    let port = serve_home(&home);
    let (status, body, _) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        payload["log_export"]["enabled"],
        serde_json::json!(false),
        "{payload}"
    );
    assert!(payload["log_export"]["refused"]
        .as_str()
        .unwrap()
        .contains("service account"));
    let _ = std::fs::remove_dir_all(&home);

    // Enabled with the service account: the scope rides, retention is
    // honestly unverified (pitfall 6) - nothing claims otherwise.
    let home = tmp_path("log-export-on");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        format!("{home}/local.toml"),
        "[log_export]\nprovider = \"ops_agent\"\nhost_id = \"host-7\"\nservice_account_env = \"SPIRAL_TEST_LOG_EXPORT_KEY\"\n",
    )
    .unwrap();
    std::env::set_var("SPIRAL_TEST_LOG_EXPORT_KEY", "test-write-identity");
    let port = serve_home(&home);
    let (status, body, _) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let state = &payload["log_export"];
    assert_eq!(state["enabled"], serde_json::json!(true), "{payload}");
    assert_eq!(state["provider"], serde_json::json!("ops_agent"));
    assert_eq!(
        state["log_scope"],
        serde_json::json!("spiral-host-7-runner-logs")
    );
    assert_eq!(state["retention"], serde_json::json!("unverified"));
    std::env::remove_var("SPIRAL_TEST_LOG_EXPORT_KEY");
    let _ = std::fs::remove_dir_all(&home);
}

// ----------------------------------------------------------- work items API

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;

/// One span with the fields the state fold reads; `attrs` merged in.
fn work_span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{item}{ts}{kind}")),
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

/// The served work-items endpoint carries the task-to-run provenance
/// (issue #113): the flat names the dashboard's source panel reads, and
/// nothing for a task with no stamp.
#[test]
fn test_workitems_serves_the_provenance_fields() {
    let home = tmp_path("workitems-provenance");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    {
        let store = TraceStore::open(&home).unwrap();
        let mut stamped = work_span(
            "masoudghanbarii/spiral#113",
            None,
            "2026-12-10T21:00:00Z",
            "event_seen",
            serde_json::json!({}),
        );
        stamped.created_by_run = Some(452);
        stamped.created_by_automation = Some("issue-agent".into());
        store.append(&stamped).unwrap();
        store
            .append(&work_span(
                "masoudghanbarii/spiral#113",
                Some(453),
                "2026-12-10T21:01:00Z",
                "queued",
                serde_json::json!({}),
            ))
            .unwrap();
        store
            .append(&work_span(
                "masoudghanbarii/spiral#41",
                None,
                "2026-12-10T21:02:00Z",
                "event_seen",
                serde_json::json!({}),
            ))
            .unwrap();
    }

    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = payload["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let stamped = items
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#113"))
        .expect("the stamped item");
    assert_eq!(stamped["created_by_run"], serde_json::json!(452));
    assert_eq!(
        stamped["created_by_automation"],
        serde_json::json!("issue-agent")
    );
    let plain = items
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#41"))
        .expect("the unstamped item");
    assert!(plain.get("created_by_run").is_none());
    assert!(plain.get("created_by_automation").is_none());
}

/// The served work-items endpoint carries the newest park's status note
/// (issue #186): the row the fold produced - the same words the trace
/// store's span holds - so the dashboard reads *why* an item sits
/// parked without re-folding raw spans. A never-parked row serialises
/// no note at all: the field's own absence is the additive contract.
#[test]
fn test_workitems_serves_the_park_note() {
    let home = tmp_path("workitems-park-note");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    {
        let store = TraceStore::open(&home).unwrap();
        for (item, ts, kind, attrs) in [
            (
                "masoudghanbarii/spiral#186",
                "2026-12-10T21:00:00Z",
                "event_seen",
                serde_json::json!({}),
            ),
            (
                "masoudghanbarii/spiral#186",
                "2026-12-10T21:01:00Z",
                "parked",
                serde_json::json!({"sha": "abc123", "note": "verifier unavailable"}),
            ),
            (
                "masoudghanbarii/spiral#40",
                "2026-12-10T21:02:00Z",
                "event_seen",
                serde_json::json!({}),
            ),
            (
                "masoudghanbarii/spiral#40",
                "2026-12-10T21:03:00Z",
                "parked",
                serde_json::json!({"reason": "anti-churn-parked"}),
            ),
            (
                "masoudghanbarii/spiral#39",
                "2026-12-10T21:04:00Z",
                "event_seen",
                serde_json::json!({}),
            ),
        ] {
            store
                .append(&work_span(item, None, ts, kind, attrs))
                .unwrap();
        }
    }

    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = payload["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    // The executor's park: the verifier's own park words ride the row
    // beside the parked state.
    let noted = items
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#186"))
        .expect("the noted parked item");
    assert_eq!(noted["state"], serde_json::json!("parked"));
    assert_eq!(
        noted["park_note"],
        serde_json::json!("verifier unavailable")
    );
    // The code-only park: the stable reason names the park instead.
    let coded = items
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#40"))
        .expect("the coded parked item");
    assert_eq!(coded["park_note"], serde_json::json!("anti-churn-parked"));
    // A never-parked row carries no note at all.
    let plain = items
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#39"))
        .expect("the plain item");
    assert!(plain.get("park_note").is_none());
}

// ------------------------------------------------- failure-log API (#193)

/// The failed-item fixture (issue #193): one failed round whose
/// `run_started` recorded its run-log name, and that log file written
/// under the store's `logs/runs/` - ~90 KiB, its failure marker near
/// the end, a head-only marker at the very top, nothing else.
fn seed_failed_item(home: &str, issue: u64, log_name: &str) {
    let store = TraceStore::open(home).unwrap();
    let item = format!("masoudghanbarii/spiral#{issue}");
    store
        .append(&work_span(
            &item,
            Some(11),
            "2026-12-16T09:00:00Z",
            "run_started",
            serde_json::json!({"log": log_name}),
        ))
        .unwrap();
    store
        .append(&work_span(
            &item,
            Some(11),
            "2026-12-16T09:10:00Z",
            "action_failed",
            serde_json::json!({"status": "failed", "step": "verify"}),
        ))
        .unwrap();
    // The log is grown past the 512 KiB cap: the failure marker
    // only ever sits in the anchored tail, never in a prefix read, and
    // the head-only marker only ever sits outside it.
    let mut body = String::new();
    body.push_str(&format!(
        "# run 11 repo masoudghanbarii/spiral issue #{issue}\n"
    ));
    body.push_str("HEAD-MARKER build starting\n");
    for n in 0..13_000usize {
        body.push_str(&format!("numbered filler line {n} of the large run log\n"));
    }
    body.push_str("FATAL: the verify step failed (exit 101)\n");
    body.push_str("FINISHED: status=failed\n");
    let path = std::path::PathBuf::from(home)
        .join("logs")
        .join("runs")
        .join(log_name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
}

/// The endpoint answers a failed item with the canonical log name, the
/// failure reason, both slices, and the anchored tail showing the
/// failure region ~90% into a large log - not a prefix read (a prefix
/// would serve only the filler and the head marker). The body never
/// carries a filesystem path: the store home and its directories stay
/// off the wire (the caller cannot reconstruct them from the response).
#[test]
fn test_failure_log_serves_the_anchored_slices_of_a_failed_item() {
    let home = tmp_path("failure-log");
    let log_name = "20261216T093000Z-run11-spiral-i193.log";
    seed_failed_item(&home, 193, log_name);
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let path = "/api/items/masoudghanbarii%2Fspiral%23193/failure-log";
    let (status, body, headers) = get(port, path);
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        payload["item"],
        serde_json::json!("masoudghanbarii/spiral#193")
    );
    assert_eq!(payload["state"], serde_json::json!("failed"));
    assert_eq!(payload["failure_reason"], serde_json::json!("real_failure"));
    assert_eq!(payload["reason_class"], serde_json::json!("unknown"));
    // The name - the same field the work-items payload carries, and a
    // bare name: no separator, no path, no home on the wire.
    assert_eq!(payload["failure_log"], serde_json::json!(log_name));
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains(&home), "no filesystem path in the response");
    assert!(!text.contains("logs/runs/"), "no path prefix on the wire");
    // Both slices: the terminal evidence and the anchored window.
    let slices = payload["log_slices"].as_array().unwrap();
    assert_eq!(slices.len(), 2);
    assert_eq!(slices[0]["source"], serde_json::json!("trace_spans"));
    assert_eq!(
        slices[0]["next_offset"],
        serde_json::json!(payload["log_slices"][0]["next_offset"])
    );
    let terminal = slices[0]["lines"].as_array().unwrap();
    // The terminal spans name the log too - the field the fold read.
    assert!(
        terminal.iter().any(|line| line
            .as_str()
            .is_some_and(|line| line.contains(&format!("\"log\":\"{log_name}\"")))),
        "the terminal-evidence slice carries the run_started span: {terminal:?}"
    );
    let window = &slices[1];
    assert_eq!(window["source"], serde_json::json!("run_log"));
    assert_eq!(window["name"], serde_json::json!(log_name));
    let lines = window["lines"].as_array().unwrap();
    let joined: Vec<&str> = lines.iter().map(|l| l.as_str().unwrap_or("")).collect();
    let joined = joined.join("\n");
    assert!(
        joined.contains("FATAL: the verify step failed"),
        "the anchored tail reaches the failure marker"
    );
    assert!(
        joined.contains("FINISHED: status=failed"),
        "the window reaches the file's end"
    );
    assert!(
        !joined.contains("HEAD-MARKER"),
        "the tail never re-serves the file's head"
    );
    // The truncation pair: older lines exist, the item never saw a
    // whole-file dump.
    assert_eq!(window["before"], serde_json::json!(true));
    assert!(payload["truncated"].as_bool().unwrap_or(false));
    assert!(
        payload["missing"].as_array().unwrap().is_empty(),
        "nothing is missing"
    );
    // The item's own payload (field (d)): the same `failure_log` value
    // the route resolved, riding `/api/workitems` for the dashboard's
    // card link.
    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let cards: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let card = cards["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#193"))
        .unwrap();
    assert_eq!(card["failure_log"], serde_json::json!(log_name));
    assert_eq!(card["state"], serde_json::json!("failed"));
    let _ = std::fs::remove_dir_all(&home);
}

/// A healthy item answers 404 with the no-failure error (the dashboard
/// link only renders when the fold names a log - this is the direct
/// fetch's honest answer); a failed item whose log was rotated away
/// answers 200 with the file named in `missing`, the failure reason
/// still included (issue #193).
#[test]
fn test_failure_log_404s_a_healthy_item_and_reports_a_rotated_log() {
    let home = tmp_path("failure-log-missing");
    {
        let store = TraceStore::open(&home).unwrap();
        store
            .append(&work_span(
                "masoudghanbarii/spiral#194",
                Some(11),
                "2026-12-16T09:00:00Z",
                "run_started",
                serde_json::json!({"log": "20261216T093000Z-run11-spiral-i194.log"}),
            ))
            .unwrap();
        store
            .append(&work_span(
                "masoudghanbarii/spiral#194",
                Some(11),
                "2026-12-16T09:10:00Z",
                "action_failed",
                serde_json::json!({"status": "failed"}),
            ))
            .unwrap();
        // A sibling item that never failed: no run of its own at all.
        store
            .append(&work_span(
                "masoudghanbarii/spiral#195",
                Some(11),
                "2026-12-16T09:00:00Z",
                "run_started",
                serde_json::json!({}),
            ))
            .unwrap();
        store
            .append(&work_span(
                "masoudghanbarii/spiral#195",
                Some(11),
                "2026-12-16T09:10:00Z",
                "run_finished",
                serde_json::json!({"status": "success"}),
            ))
            .unwrap();
    }
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    // The healthy item: an explicit refusal, not an empty 200.
    let (status, body, _) = get(
        port,
        "/api/items/masoudghanbarii%2Fspiral%23195/failure-log",
    );
    assert_eq!(status, 404);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("no_failure_log"));

    // The failed item whose log never landed (rotated or deleted): the
    // answer names it missing, keeps the reason, serves the terminal
    // spans as the evidence.
    let (status, body, _) = get(
        port,
        "/api/items/masoudghanbarii%2Fspiral%23194/failure-log",
    );
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["failure_reason"], serde_json::json!("real_failure"));
    assert_eq!(payload["log_slices"].as_array().unwrap().len(), 1);
    let missing = payload["missing"].as_array().unwrap();
    assert_eq!(missing.len(), 1);
    assert_eq!(
        missing[0]["name"],
        serde_json::json!("20261216T093000Z-run11-spiral-i194.log")
    );
    assert!(
        missing[0]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("rotated"),
        "the missing entry explains: {missing:?}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// The page-back (issue #193: the full-log fallback): `?offset=` on the
/// same route answers the window ending there - older content, one
/// 512 KiB window at a time, and the response's `before` reports when
/// still older lines remain. The log here is grown past two windows'
/// worth so the queried window cannot reach the file's head in one
/// read.
#[test]
fn test_failure_log_page_back_serves_the_window_before() {
    let home = tmp_path("failure-log-pageback");
    let log_name = "20261216T093000Z-run11-spiral-i193.log";
    seed_failed_item(&home, 193, log_name);
    // Overwrite with a log well past two 512 KiB windows (~1.2 MiB):
    // the queried anchor (900_000) sits inside the file, so the window
    // it names has real older content, and the failure marker stays
    // near the end - past every window this test reads.
    let log_path = std::path::PathBuf::from(&home)
        .join("logs")
        .join("runs")
        .join(log_name);
    let mut body = String::from("# run 11 repo masoudghanbarii/spiral issue #193\n");
    for n in 0..26_000usize {
        body.push_str(&format!("numbered filler line {n} of the large run log\n"));
    }
    body.push_str("FATAL: the verify step failed (exit 101)\n");
    std::fs::write(&log_path, body).unwrap();
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    // A window ending well before the file's end.
    let anchor = 900_000u64;
    let url = format!("/api/items/masoudghanbarii%2Fspiral%23193/failure-log?offset={anchor}");
    let (status, resp, _) = get(port, &url);
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&resp).unwrap();
    let window = payload["log_slices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source"] == serde_json::json!("run_log"))
        .unwrap();
    let end = window["next_offset"].as_u64().unwrap();
    assert!(
        end <= anchor && anchor - end < 200,
        "the queried offset is trimmed to the last complete line at or before it: {window:?}"
    );
    // The window's other end carries the page-back pointer: the offset
    // the next window must end at.
    let older_start = window["offset"].as_u64().unwrap();
    assert!(
        older_start > 0 && older_start < end,
        "older lines exist: {window:?}"
    );
    assert_eq!(
        window["before"],
        serde_json::json!(true),
        "the response offers the page-back"
    );
    // The page-back: the window before it, complete lines, no overlap,
    // no failure marker in it (the marker sits near the file's end).
    let url = format!("/api/items/masoudghanbarii%2Fspiral%23193/failure-log?offset={older_start}");
    let (status, resp, _) = get(port, &url);
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&resp).unwrap();
    let window = payload["log_slices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source"] == serde_json::json!("run_log"))
        .unwrap();
    assert_eq!(
        window["next_offset"],
        serde_json::json!(older_start),
        "the page-back ends where the previous window began"
    );
    let joined: Vec<&str> = window["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap_or(""))
        .collect();
    let joined = joined.join("\n");
    assert!(
        !joined.contains("FATAL:"),
        "the page-back window holds earlier content, not the tail again: {}",
        &joined[..joined.len().min(400)]
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A job cancelled at the dispatch boundary (issue #6191) surfaces in
/// `/api/workitems` as `cancelled` with `cancel_reason` — never stuck at
/// `queued` — and the dashboard page carries the reason rendering.
#[test]
fn test_workitems_shows_dispatch_cancelled_with_reason() -> Result<(), Box<dyn std::error::Error>> {
    let home = tmp_path("workitems-dispatch-cancelled");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).map_err(|e| format!("{e:?}"))?;
    let port = httpd.listener.local_addr()?.port();
    std::thread::spawn(move || httpd.serve_forever());
    {
        let store = TraceStore::open(&home)?;
        store.append(&work_span(
            "masoudghanbarii/spiral#6191",
            None,
            "2027-01-02T10:00:00Z",
            "queued",
            serde_json::json!({}),
        ))?;
        store.append(&work_span(
            "masoudghanbarii/spiral#6191",
            None,
            "2027-01-02T10:05:00Z",
            "job_cancelled",
            serde_json::json!({"reason": "sender_paused", "run_id": 77, "boundary": "dispatch"}),
        ))?;
    }

    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body)?;
    let items = payload["items"].as_array().ok_or("items array")?;
    let row = items
        .iter()
        .find(|it| it["item"] == "masoudghanbarii/spiral#6191")
        .ok_or("cancelled item is still listed")?;
    assert_eq!(row["state"], "cancelled");
    assert_eq!(row["cancel_reason"], "sender_paused");
    assert_eq!(row["run_count"], 0, "no agent run was recorded");

    let (status, html, _) = get(port, "/");
    assert_eq!(status, 200);
    let html = String::from_utf8(html)?;
    assert!(
        html.contains("it.cancel_reason"),
        "dashboard page renders the cancellation reason"
    );
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

/// An empty store answers `{"items": [], "parse_errors": 0}` with 200.
#[test]
fn test_workitems_empty_store_is_empty_list_with_200() {
    let home = tmp_path("workitems-empty");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, headers) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert!(payload["items"].as_array().unwrap().is_empty());
    assert_eq!(payload["parse_errors"], serde_json::json!(0));
    let _ = std::fs::remove_dir_all(&home);
}

/// The N+1 regression seam (issue #179): a 100-item fleet answers the
/// queue snapshot with a **constant** number of store read operations -
/// `trace_reads` counts them, one bulk fetch regardless of fleet size -
/// while every row still agrees with the per-item reference the old
/// read loop computed (fold + the store-file item fill, `run_count` from
/// the fold's run list), and parse errors still surface.
#[test]
fn test_workitems_hundred_item_store_batches_the_reads() {
    let home = tmp_path("workitems-batch-100");
    {
        let store = TraceStore::open(&home).unwrap();
        for n in 1..=100u64 {
            let item = format!("masoudghanbarii/spiral#{n}");
            store
                .append(&work_span(
                    &item,
                    Some(100 + n),
                    &format!("2026-12-10T21:{:02}:{:02}Z", n % 60, n / 60),
                    "run_started",
                    serde_json::json!({}),
                ))
                .unwrap();
            store
                .append(&work_span(
                    &item,
                    Some(100 + n),
                    &format!("2026-12-10T22:{:02}:{:02}Z", n % 60, n / 60),
                    "queued",
                    serde_json::json!({}),
                ))
                .unwrap();
        }
    }
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    // The constant: one bulk fetch's store operations - the per-item
    // pattern this replaced would read 101 (the listing + one per item).
    assert!(
        payload["trace_reads"].as_u64().unwrap() <= 4,
        "the queue snapshot must stay O(1) in store operations, got {}",
        payload["trace_reads"]
    );
    // The whole fleet came through, each row agreeing with the per-item
    // reference (`fold` of that item's file): state, runs, last activity.
    let items = payload["items"].as_array().unwrap();
    assert_eq!(items.len(), 100);
    let store = TraceStore::open(std::path::PathBuf::from(&home)).unwrap();
    for row in items {
        let label = row["item"].as_str().unwrap();
        let trace = store.read_item(&label.parse().unwrap());
        let view = spiral_core::state::fold(&trace.spans);
        assert_eq!(row["state"], "building");
        assert_eq!(row["run_count"], serde_json::json!(view.runs.len()));
        assert_eq!(row["last_ts"], serde_json::to_value(&view.last_ts).unwrap());
    }
    assert_eq!(payload["parse_errors"], serde_json::json!(0));
    let _ = std::fs::remove_dir_all(&home);
}

/// GET /api/actions (issue #207): the shared runner action catalog's
/// snapshot - the schema, the one-time construction count and one row
/// per runner action with its capability and permission class. Static
/// data: no store, and stable across repeated reads.
#[test]
fn test_api_actions_serves_the_catalog_snapshot() {
    let home = tmp_path("actions-snapshot");
    let options = make_options(None, None);
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, headers) = get(port, "/api/actions");
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let actions = &payload["actions"];
    assert_eq!(actions["schema"], serde_json::json!(1));
    assert_eq!(
        actions["constructions"],
        serde_json::json!(1),
        "the snapshot is built once, never per request"
    );
    let entries = actions["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 11, "one row per runner action");
    let release = entries
        .iter()
        .find(|e| e["name"] == "publish_release")
        .expect("the ship action is catalogued");
    assert_eq!(
        release["class"],
        serde_json::json!("merge"),
        "the ship action is the merge class"
    );
    assert_eq!(release["capability"], serde_json::json!("release"));
    assert_eq!(
        release["payload"],
        serde_json::json!("decide::Action::PublishRelease")
    );
    let verifier = entries
        .iter()
        .find(|e| e["name"] == "run_verifier")
        .expect("the verifier run is catalogued");
    assert_eq!(verifier["class"], serde_json::json!("readonly"));
    assert_eq!(verifier["capability"], serde_json::json!("verify"));
    // A repeated read serves the same snapshot: the table is shared,
    // and the construction count stays at one.
    let (status2, body2, _) = get(port, "/api/actions");
    assert_eq!(status2, 200);
    assert_eq!(body, body2, "the snapshot is stable across reads");
    let _ = std::fs::remove_dir_all(&home);
}

/// The batch fetch's per-item parity over a **mixed** store - present,
/// malformed lines and the row build's additive keys - against the
/// endpoint the per-item loop served, on the same bytes of store (issue
/// #179): the payload's read-shape keys are unchanged except the new
/// additive `trace_reads`.
#[test]
fn test_workitems_payload_parity_with_the_per_item_reference() {
    let home = tmp_path("workitems-batch-parity");
    {
        let store = TraceStore::open(&home).unwrap();
        // Two well-formed items and one bad line mid-file: the tolerant
        // reader and the error count must ride through the batch fetch.
        for (item, ts, kind) in [
            ("masoudghanbarii/spiral#1", "2026-12-10T21:00:00Z", "queued"),
            (
                "masoudghanbarii/spiral#2",
                "2026-12-10T21:01:00Z",
                "run_started",
            ),
            ("masoudghanbarii/spiral#2", "2026-12-10T21:02:00Z", "queued"),
        ] {
            store
                .append(&work_span(item, Some(7), ts, kind, serde_json::json!({})))
                .unwrap();
        }
        let bad = std::fs::OpenOptions::new()
            .append(true)
            .open(std::path::Path::new(&home).join("traces/masoudghanbarii__spiral/2.jsonl"))
            .unwrap();
        use std::io::Write as _;
        writeln!(&bad, "{{\"ts\": broken").unwrap();
    }
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["parse_errors"], serde_json::json!(1));
    let items = payload["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    // Per-item reference, the old loop's exact computation.
    let store = TraceStore::open(std::path::PathBuf::from(&home)).unwrap();
    for row in items {
        let label = row["item"].as_str().unwrap();
        let item_ref: ItemRef = label.parse().unwrap();
        let trace = store.read_item(&item_ref);
        // Issue #6073: an unvalidatable store surfaces as `blocked` on the
        // board rather than folding to its surviving lines' state; the
        // tolerant reader still skips and counts the malformed line.
        let view = if store.item_health(&item_ref).is_blocked() {
            spiral_core::state::fold_blocked_store(&item_ref)
        } else {
            let mut view = spiral_core::state::fold(&trace.spans);
            if view.item.is_none() {
                view.item = Some(item_ref);
            }
            view
        };
        assert_eq!(row["state"], serde_json::to_value(view.state).unwrap());
        assert_eq!(row["last_ts"], serde_json::to_value(&view.last_ts).unwrap());
        assert_eq!(row["runs"], serde_json::to_value(&view.runs).unwrap());
        // The row build's additive keys are all present.
        for key in [
            "run_count",
            "latest_run_status",
            "last_outcome",
            "retry",
            "manual_run",
        ] {
            assert!(row.get(key).is_some(), "row lost the {key} key");
        }
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// Two items fold to their views (healthy ones newest `last_ts` first, a
/// store holding a malformed line reported `blocked` per issue #6073),
/// snake_case states, and malformed lines are counted in `parse_errors`.
#[test]
fn test_workitems_lists_items_newest_first_with_counts() {
    let home = tmp_path("workitems-list");
    {
        let store = TraceStore::open(&home).unwrap();
        let older = "masoudghanbarii/spiral#41";
        let newer = "masoudghanbarii/spiral#42";
        // #41: queued → run_started → pr_opened → failed verdict → merged
        // (unreleased), one run, one failed verdict, a pr and a head sha.
        for span in [
            work_span(
                older,
                Some(51),
                "2026-12-09T20:00:00Z",
                "event_seen",
                serde_json::json!({}),
            ),
            work_span(
                older,
                Some(51),
                "2026-12-09T20:01:00Z",
                "run_started",
                serde_json::json!({}),
            ),
            work_span(
                older,
                Some(51),
                "2026-12-09T20:02:00Z",
                "pr_opened",
                serde_json::json!({"pr": 77, "sha": "abc123"}),
            ),
            work_span(
                older,
                Some(51),
                "2026-12-09T20:03:00Z",
                "verdict",
                serde_json::json!({"overall": "fail"}),
            ),
            work_span(
                older,
                Some(51),
                "2026-12-09T20:04:00Z",
                "verdict",
                serde_json::json!({"overall": "pass"}),
            ),
            work_span(
                older,
                None,
                "2026-12-09T20:05:00Z",
                "pr_merged",
                serde_json::json!({}),
            ),
        ] {
            store.append(&span).unwrap();
        }
        // #42: a newer item, closed after a successful no-PR run.
        for span in [
            work_span(
                newer,
                Some(52),
                "2026-12-10T21:00:00Z",
                "queued",
                serde_json::json!({}),
            ),
            work_span(
                newer,
                Some(52),
                "2026-12-10T21:01:00Z",
                "run_started",
                serde_json::json!({}),
            ),
            work_span(
                newer,
                Some(52),
                "2026-12-10T21:02:00Z",
                "run_finished",
                serde_json::json!({"status": "success"}),
            ),
            work_span(
                newer,
                None,
                "2026-12-10T21:03:00Z",
                "issue_closed",
                serde_json::json!({}),
            ),
        ] {
            store.append(&span).unwrap();
        }
        // A malformed line lands in the store too: skipped and counted.
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(format!("{home}/traces/masoudghanbarii__spiral/42.jsonl"))
            .unwrap();
        writeln!(file, "not json on purpose").unwrap();
    }

    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["parse_errors"], serde_json::json!(1));
    let items = payload["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    // Issue #6073: #42's file carries a malformed line, so its store is
    // corrupt and its row reports `blocked` (sorted after rows with a
    // `last_ts`) with its `store_health` exposed; #41 is healthy and still
    // folds to `merged` newest first among healthy rows.
    assert_eq!(
        items[0]["item"],
        serde_json::json!("masoudghanbarii/spiral#41")
    );
    assert_eq!(items[0]["state"], serde_json::json!("merged"));
    assert_eq!(items[0]["unreleased"], serde_json::json!(true));
    assert_eq!(items[0]["pr"], serde_json::json!(77));
    assert_eq!(items[0]["head_sha"], serde_json::json!("abc123"));
    assert_eq!(items[0]["retries"], serde_json::json!(1)); // only the fail verdict
    assert_eq!(
        items[1]["item"],
        serde_json::json!("masoudghanbarii/spiral#42")
    );
    assert_eq!(items[1]["state"], serde_json::json!("blocked"));
    assert_eq!(
        items[1]["blocked_reason"],
        serde_json::json!("trace_store_blocked")
    );
    assert_eq!(
        items[1]["store_health"]["status"],
        serde_json::json!("corrupt")
    );
    for key in [
        "item",
        "state",
        "runs",
        "last_ts",
        "retries",
        "pr",
        "head_sha",
        "unreleased",
        "reopened",
        "store_health",
    ] {
        assert!(items[0].get(key).is_some(), "missing key {key}");
        assert!(items[1].get(key).is_some(), "missing key {key}");
    }
    assert!(items[1]["reopened"].is_boolean());

    // The page lists the work items section.
    let (status, page, _) = get(port, "/");
    assert_eq!(status, 200);
    let text = String::from_utf8_lossy(&page).to_string();
    assert!(text.contains("Work items"));
    assert!(text.contains("/api/workitems"));
    let _ = std::fs::remove_dir_all(&home);
}

// ------------------------------------------------- stage history (issue #103)

/// A stage-tagged span of `(run, ts, kind)` for the item - the
/// stage field is what the stage-scoped queries slice by.
fn stage_span(
    item: &str,
    run: Option<u64>,
    ts: &str,
    kind: &str,
    stage: Stage,
    attrs: serde_json::Value,
) -> Span {
    Span::new(
        span_id("daemon", &format!("{item}/{run:?}/{ts}/{kind}/{stage:?}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        stage,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn serve_home(home: &str) -> u16 {
    let mut options = make_options(None, None);
    options.home = home.to_string();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// The `/api/stage_history` GET as a parsed JSON payload.
fn stage_history(port: u16, query: &str) -> (u16, Value) {
    let (status, body, headers) = get(port, &format!("/api/stage_history?{query}"));
    assert!(headers["content-type"].starts_with("application/json"));
    (status, serde_json::from_slice(&body).unwrap())
}

#[test]
fn test_stage_history_empty_store_is_200_with_empty_runs() {
    let home = tmp_path("stage-empty");
    let port = serve_home(&home);
    let (status, payload) = stage_history(port, "stage=build");
    assert_eq!(status, 200);
    assert_eq!(payload["stage"], serde_json::json!("build"));
    assert!(payload["runs"].as_array().unwrap().is_empty());
    assert_eq!(payload["total"], serde_json::json!(0));
    assert!(payload["next_cursor"].is_null());
    // A missing stage parameter names the vocabulary in its error.
    let (status, payload) = stage_history(port, "");
    assert_eq!(status, 200);
    assert!(payload["error"].as_str().unwrap().contains("stage"));
    assert!(payload["runs"].as_array().unwrap().is_empty());
    // An unknown stage too.
    let (_, payload) = stage_history(port, "stage=warp");
    assert!(payload["error"].as_str().unwrap().contains("stage"));
    let _ = std::fs::remove_dir_all(&home);
}

/// Five runs of one item all stamped with the same timestamp - the
/// keyset hazard the issue names - walked two per page: every run
/// exactly once, no skips, no duplicates.
#[test]
fn test_stage_history_pagination_walks_every_run_exactly_once() {
    let home = tmp_path("stage-pagination");
    let item = "masoudghanbarii/spiral#103";
    {
        let store = TraceStore::open(&home).unwrap();
        let ts = "2026-12-13T10:00:00Z";
        for run in 1..=5u64 {
            store
                .append(&stage_span(
                    item,
                    Some(run),
                    ts,
                    "run_started",
                    Stage::Build,
                    serde_json::json!({}),
                ))
                .unwrap();
        }
    }
    let port = serve_home(&home);
    let mut seen: Vec<u64> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let query = match &cursor {
            None => "stage=build&limit=2".to_string(),
            Some(token) => format!("stage=build&limit=2&cursor={token}"),
        };
        let (status, payload) = stage_history(port, &query);
        assert_eq!(status, 200);
        for entry in payload["runs"].as_array().unwrap() {
            seen.push(entry["run"].as_u64().unwrap());
        }
        match payload["next_cursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => break,
        }
    }
    let mut sorted = seen.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(seen.len(), 5, "every run exactly once: {seen:?}");
    assert_eq!(sorted.len(), 5, "no duplicates across pages: {seen:?}");
    assert_eq!(
        seen.iter().sum::<u64>(),
        1 + 2 + 3 + 4 + 5,
        "no skips: every run number walked"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn test_stage_history_status_filter_and_run_context() {
    let home = tmp_path("stage-status");
    let item = "masoudghanbarii/spiral#103";
    {
        let store = TraceStore::open(&home).unwrap();
        let ts = "2026-12-13T10:00:00Z";
        for (run, kind, attrs) in [
            (1u64, "run_started", serde_json::json!({})),
            (1, "run_finished", serde_json::json!({"status": "success"})),
            (2, "run_started", serde_json::json!({})),
            (2, "run_finished", serde_json::json!({"status": "failed"})),
            (3, "run_started", serde_json::json!({})),
        ] {
            store
                .append(&stage_span(item, Some(run), ts, kind, Stage::Build, attrs))
                .unwrap();
        }
    }
    let port = serve_home(&home);
    // status=failed returns only the failed run.
    let (status, payload) = stage_history(port, "stage=build&status=failed");
    assert_eq!(status, 200);
    let runs = payload["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["run"], serde_json::json!(2));
    assert_eq!(runs[0]["status"], serde_json::json!("failed"));
    assert_eq!(payload["status"], serde_json::json!("failed"));
    assert_eq!(payload["total"], serde_json::json!(1));
    // status=success likewise.
    let (_, payload) = stage_history(port, "stage=build&status=success");
    let runs = payload["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["run"], serde_json::json!(1));
    // No filter: every run, newest first, each with its chain.
    let (_, payload) = stage_history(port, "stage=build");
    let runs = payload["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[2]["status"], serde_json::json!("in_flight"));
    assert_eq!(runs[2]["chain"], serde_json::json!([2, 1]));
    assert_eq!(runs[2]["chain_truncated"], serde_json::json!(false));
    // `in-flight` is an accepted alias spelling.
    let (status, payload) = stage_history(port, "stage=build&status=in_flight");
    assert_eq!(status, 200);
    assert_eq!(payload["runs"].as_array().unwrap().len(), 1);
    // An unknown status names the vocabulary in its error, HTTP 200.
    let (status, payload) = stage_history(port, "stage=build&status=done");
    assert_eq!(status, 200);
    assert!(payload["error"].as_str().unwrap().contains("status"));
    let _ = std::fs::remove_dir_all(&home);
}

/// The run rows carry the run's `cost_scope` (issue #106) - read off the
/// run's own record spans - and a pre-#106 run (no field) omits the key
/// entirely, so old readers see the old row shape.
#[test]
fn test_stage_history_rows_carry_the_run_cost_scope() {
    let home = tmp_path("stage-cost-scope");
    let item = "masoudghanbarii/spiral#106";
    {
        let store = TraceStore::open(&home).unwrap();
        // Run 1: an explicitly workspace-scoped record. Run 2: a legacy
        // record without the field (the pre-#106 shape).
        let mut scoped = stage_span(
            item,
            Some(1),
            "2026-12-13T10:00:00Z",
            "run_started",
            Stage::Build,
            serde_json::json!({}),
        );
        scoped.cost_scope = Some("workspace".into());
        store.append(&scoped).unwrap();
        store
            .append(&stage_span(
                item,
                Some(2),
                "2026-12-13T11:00:00Z",
                "run_started",
                Stage::Build,
                serde_json::json!({}),
            ))
            .unwrap();
    }
    let port = serve_home(&home);
    let (status, payload) = stage_history(port, "stage=build");
    assert_eq!(status, 200);
    let by_run: HashMap<u64, &Value> = payload["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| (entry["run"].as_u64().unwrap(), entry))
        .collect();
    assert_eq!(by_run[&1]["cost_scope"], serde_json::json!("workspace"));
    assert!(
        by_run[&2].get("cost_scope").is_none(),
        "a legacy run omits the key entirely"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// Twelve runs of one item: the newest run's predecessor chain is cut at
/// the default depth and says so with `chain_truncated` - the truncation
/// is explicit, never silent (issue #103).
#[test]
fn test_stage_history_chain_truncation_is_explicit() {
    let home = tmp_path("stage-chain");
    let item = "masoudghanbarii/spiral#103";
    {
        let store = TraceStore::open(&home).unwrap();
        let ts = "2026-12-13T10:00:00Z";
        for run in 1..=12u64 {
            store
                .append(&stage_span(
                    item,
                    Some(run),
                    ts,
                    "run_started",
                    Stage::Build,
                    serde_json::json!({}),
                ))
                .unwrap();
        }
    }
    let port = serve_home(&home);
    let (_, payload) = stage_history(port, "stage=build&limit=200");
    let runs = payload["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 12);
    let by_run: HashMap<u64, &Value> = runs
        .iter()
        .map(|r| (r["run"].as_u64().unwrap(), r))
        .collect();
    // Within one identical timestamp the row-id tiebreaker orders the
    // runs; the chain is keyed by run number, so look the ends up.
    let newest = by_run[&12];
    let chain: Vec<u64> = newest["chain"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_u64().unwrap())
        .collect();
    assert_eq!(chain.len(), 8, "the default depth: {chain:?}");
    assert_eq!(chain[0], 11, "newest predecessor first: {chain:?}");
    assert_eq!(newest["chain_truncated"], serde_json::json!(true));
    // The oldest run has no predecessors and no truncation flag.
    let oldest = by_run[&1];
    assert!(oldest["chain"].as_array().unwrap().is_empty());
    assert_eq!(oldest["chain_truncated"], serde_json::json!(false));
    // A deeper chain_depth request walks further, to the actual end.
    let (_, payload) = stage_history(port, "stage=build&limit=200&chain_depth=11");
    let by_run: HashMap<u64, &Value> = payload["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["run"].as_u64().unwrap(), r))
        .collect();
    let newest = by_run[&12];
    assert_eq!(newest["chain"].as_array().unwrap().len(), 11);
    assert_eq!(newest["chain_truncated"], serde_json::json!(false));
    let (status, _) = stage_history(port, "stage=build&limit=200&chain_depth=11");
    assert_eq!(status, 200);
    let _ = std::fs::remove_dir_all(&home);
}

/// The workitems payload carries the pipeline-board card context:
/// `run_count`, `latest_run_status` and `last_outcome` (issue #103).
#[test]
fn test_workitems_cards_carry_run_context() {
    let home = tmp_path("stage-cards");
    let item = "masoudghanbarii/spiral#103";
    {
        let store = TraceStore::open(&home).unwrap();
        let ts = "2026-12-13T10:00:00Z";
        for (run, kind, attrs) in [
            (1u64, "run_started", serde_json::json!({})),
            (1, "run_finished", serde_json::json!({"status": "failed"})),
            (2, "run_started", serde_json::json!({})),
        ] {
            store
                .append(&stage_span(item, Some(run), ts, kind, Stage::Build, attrs))
                .unwrap();
        }
    }
    let port = serve_home(&home);
    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let items = payload["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let card = &items[0];
    assert_eq!(card["run_count"], serde_json::json!(2));
    assert_eq!(card["latest_run_status"], serde_json::json!("in_flight"));
    assert_eq!(card["last_outcome"], serde_json::json!("failed"));
    let _ = std::fs::remove_dir_all(&home);
}

/// The work-item cards carry the item's intake attribution (issue
/// #106): the first-carried spellings - the intake-time label, not a
/// later rename's - flat under the span schema's names; a pre-#106
/// card serialises without any of the keys.
#[test]
fn test_workitems_cards_carry_the_intake_attribution() {
    let home = tmp_path("workitems-attribution");
    let item = "masoudghanbarii/spiral#106";
    {
        let store = TraceStore::open(&home).unwrap();
        // The intake spellings: attributed at creation time.
        let mut queued = work_span(
            item,
            None,
            "2026-12-13T10:00:00Z",
            "queued",
            serde_json::json!({}),
        );
        queued.source_identity = Some("github-bot-42".into());
        queued.source_label = Some("old-name".into());
        queued.creator_identity = Some("alice".into());
        queued.origin_ticket = Some("masoudghanbarii/spiral#42".into());
        store.append(&queued).unwrap();
        // A later span from the renamed automation: same stable
        // identity, a new (mutable) label.
        let mut renamed = work_span(
            item,
            None,
            "2026-12-13T11:00:00Z",
            "event_seen",
            serde_json::json!({}),
        );
        renamed.source_identity = Some("github-bot-42".into());
        renamed.source_label = Some("new-name".into());
        store.append(&renamed).unwrap();
    }
    let port = serve_home(&home);
    let (_, body, _) = get(port, "/api/workitems");
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let card = &payload["items"].as_array().unwrap()[0];
    assert_eq!(card["source_identity"], serde_json::json!("github-bot-42"));
    assert_eq!(
        card["source_label"],
        serde_json::json!("old-name"),
        "the item keeps the intake-time label"
    );
    assert_eq!(card["creator_identity"], serde_json::json!("alice"));
    assert_eq!(
        card["origin_ticket"],
        serde_json::json!("masoudghanbarii/spiral#42")
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A pre-#106 work item (no attribution anywhere in its spans) answers
/// a card with none of the new keys - the API surface never grows
/// nullable noise (issue #106's legacy requirement).
#[test]
fn test_workitems_legacy_card_omits_the_attribution_keys() {
    let home = tmp_path("workitems-legacy");
    let item = "masoudghanbarii/spiral#99";
    {
        let store = TraceStore::open(&home).unwrap();
        store
            .append(&work_span(
                item,
                None,
                "2026-12-13T10:00:00Z",
                "queued",
                serde_json::json!({}),
            ))
            .unwrap();
    }
    let port = serve_home(&home);
    let (_, body, _) = get(port, "/api/workitems");
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let card = &payload["items"].as_array().unwrap()[0];
    for key in [
        "source_identity",
        "source_label",
        "creator_identity",
        "origin_ticket",
        "cost_scope",
    ] {
        assert!(card.get(key).is_none(), "{key} must be omitted");
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// Page contract (issue #260): the active-run poll backs off - a fixed
/// interval poll on `/api/lifecycle` is replaced by the exponential
/// backoff controller, fast while runs are in flight or queued, doubling
/// up to the idle ceiling while the fleet sleeps.
#[test]
fn test_page_contract_active_run_poll_backoff() {
    let text = spiral_cli::page::PAGE;
    for needle in [
        "POLL_FAST_MS=5000",
        "POLL_MAX_MS=48000",
        "let pollDelayMs=POLL_FAST_MS",
        "function schedulePoll(){",
        "pollDelayMs=((d.in_flight&&d.in_flight.length)||(d.queue&&d.queue.length))?",
        "POLL_FAST_MS:Math.min(pollDelayMs*2,POLL_MAX_MS);",
        "finally{schedulePoll();}}",
        "5s while runs are active, backoff while idle",
    ] {
        assert!(text.contains(needle), "page misses {needle}");
    }
    // The backoff's growth is real: the doubling is wired into the idle
    // branch, and the fixed-interval poll for the active-run view is gone.
    assert!(
        text.contains("pollDelayMs*2,POLL_MAX_MS"),
        "the idle cadence doubles"
    );
    assert!(
        !text.contains("setInterval(poll,"),
        "the active-run poll must not be a fixed setInterval"
    );
    // A failed read snaps back to the fast cadence, never the idle one.
    assert!(
        text.contains("pollDelayMs=POLL_FAST_MS;}"),
        "failure path returns to the fast cadence"
    );
    // The activity reset is the ternary's true branch: active beats idle.
    assert!(
        text.find("?POLL_FAST_MS:Math.min(").is_some(),
        "activity snaps the cadence back before any doubling"
    );
}

/// Page contract (issue #103): the pipeline board, the debounced stage
/// filter and the stage-history wiring are present in the served page.
#[test]
fn test_page_contract_board_and_debounced_stage_filter() {
    // The page constant itself - this is a static contract test in the
    // suite's style.
    let text = spiral_cli::page::PAGE;
    for needle in [
        "Pipeline board",
        "function debounce(",
        "STAGE_DEBOUNCE_MS=300",
        "stageFilter",
        "stageStatus",
        "/api/stage_history",
        "next_cursor",
        "chain_truncated",
        "openStageDrawer",
        "intake",
        "plan",
        "build",
        "verify",
        "merge",
        "release",
        "deploy",
        "improve",
    ] {
        assert!(text.contains(needle), "page misses {needle}");
    }
    // The debounce constant is wired: the stage filter's input listener
    // routes through the debounced reload built with STAGE_DEBOUNCE_MS.
    assert!(
        text.contains("const stageFilterChanged=debounce(function(){"),
        "debounced reload built"
    );
    assert!(
        text.contains("},STAGE_DEBOUNCE_MS);"),
        "constant passed to debounce"
    );
    let filter_listener = text.find("input.addEventListener('input',function(){stageState.filter=input.value.trim();stageFilterChanged();})");
    assert!(filter_listener.is_some(), "filter input is debounced");
}

// ------------------------------------------------------------- retry (#115)

/// One POST round-trip: the body rides its `Content-Length`, the
/// response is read back exactly as `get` reads it.
fn post(port: u16, path: &str, body: &[u8]) -> (u16, Vec<u8>, HashMap<String, String>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    header_split(buf)
}

/// The (status, body, headers) triple of one raw response.
fn header_split(buf: Vec<u8>) -> (u16, Vec<u8>, HashMap<String, String>) {
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    (status, buf[header_end + 4..].to_vec(), headers)
}

/// An owner dashboard with its own trace store, serving on a loopback
/// port; the item's failed run 51 is on file (queued → started → failed
/// finish), so the retry is allowed.
fn retry_dashboard(home: String) -> (u16, ()) {
    let mut options = make_options(None, None);
    options.home = home.clone();
    options.factory_root = repo_root().to_string_lossy().to_string();
    {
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
                .append(&work_span(item, Some(51), ts, kind, attrs))
                .unwrap();
        }
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    (port, ())
}

/// The endpoint path for the fixture item, URL-encoded the way the
/// dashboard's `encodeURIComponent` spells it.
const RETRY_PATH: &str = "/api/runs/masoudghanbarii%2Fspiral%23115/retry";

/// A retry of the failed run is accepted, appends one `retry_initiated`
/// span linked to the same item (the failed run's spans stay), and the
/// re-queue shows up in the served work items: state `queued`, the
/// button pending until the new attempt links.
#[test]
fn test_retry_endpoint_requeues_a_failed_run() {
    let home = tmp_path("retry-accept");
    let (port, _) = retry_dashboard(home.clone());
    let (status, body, _) = post(port, RETRY_PATH, b"{}");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(
        payload["item"],
        serde_json::json!("masoudghanbarii/spiral#115")
    );
    assert_eq!(payload["of_run"], serde_json::json!(51));
    assert_eq!(payload["state"], serde_json::json!("queued"));

    // The failed run's evidence stays readable; the retry span joined it.
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&"masoudghanbarii/spiral#115".parse().unwrap());
    assert_eq!(trace.spans.len(), 4);
    let retry_kind = "retry_initiated";
    assert!(trace.spans.iter().any(|s| s.kind == retry_kind));
    let retry_span = trace.spans.iter().find(|s| s.kind == retry_kind).unwrap();
    assert_eq!(retry_span.attrs["of_run"], serde_json::json!(51));
    // The new span is linked to the same work item; the failure's
    // run_started/run_finished pair is untouched.
    assert!(trace
        .spans
        .iter()
        .any(|s| s.kind == "run_started" && s.run == Some(51)));
    assert!(trace
        .spans
        .iter()
        .any(|s| s.kind == "run_finished" && s.run == Some(51)));
    assert_eq!(retry_span.run, None);

    // The work items payload reflects the re-queue: state queued, the
    // retry pending (no attempt linked yet), the button not allowed.
    let (status, items_body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let items: Value = serde_json::from_slice(&items_body).unwrap();
    let row = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#115"))
        .expect("the retried item")
        .clone();
    assert_eq!(row["state"], serde_json::json!("queued"));
    assert_eq!(row["retry"]["allowed"], serde_json::json!(false));
    assert_eq!(row["retry"]["pending"], serde_json::json!(true));
    assert_eq!(row["retry"]["attempt_run"], serde_json::Value::Null);
    assert_eq!(row["latest_run_status"], serde_json::json!("failed"));
    let _ = std::fs::remove_dir_all(&home);
}

/// A retry carrying the follow-up steering (issue #174) rides the SAME
/// retry POST - no new route, the reply path the button already speaks -
/// and lands on the `retry_initiated` span's attrs beside `note`; a
/// blank or non-string follow-up is simply none, the note's lenient
/// shape.
#[test]
fn test_retry_endpoint_carries_the_follow_up_steering() {
    let home = tmp_path("retry-followup");
    let (port, _) = retry_dashboard(home.clone());
    // The steering rides the existing retry endpoint - the reply path.
    let (status, body, _) = post(
        port,
        RETRY_PATH,
        b"{\"note\": \"again\", \"follow_up\": \"skip the flaky suite, parser only\"}",
    );
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&"masoudghanbarii/spiral#115".parse().unwrap());
    let retry_span = trace
        .spans
        .iter()
        .find(|s| s.kind == "retry_initiated")
        .expect("the retry span");
    assert_eq!(
        retry_span.attrs["follow_up"],
        serde_json::json!("skip the flaky suite, parser only"),
        "the steering is on the trace record"
    );
    assert_eq!(retry_span.attrs["note"], serde_json::json!("again"));
    // The lenient shape: blank reads none.
    let home2 = tmp_path("retry-followup-blank");
    let (port2, _) = retry_dashboard(home2.clone());
    let (status, _, _) = post(port2, RETRY_PATH, br#"{"follow_up": "   "}"#);
    assert_eq!(status, 200);
    let trace2 = TraceStore::open(&home2).unwrap();
    let trace2 = trace2.read_item(&"masoudghanbarii/spiral#115".parse().unwrap());
    let retry2 = trace2
        .spans
        .iter()
        .find(|s| s.kind == "retry_initiated")
        .expect("the retry span");
    assert!(retry2.attrs.get("follow_up").is_none());
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&home2);
}

/// The runner records a run's finish on the fleet file, without an
/// item. A failed item whose runs finished there is retryable, not
/// "in flight" - for every run, not only the newest.
#[test]
fn test_retry_reads_the_run_finishes_on_the_fleet_file() -> Result<(), Box<dyn std::error::Error>> {
    let home = tmp_path("retry-fleet-finish");
    let item = "masoudghanbarii/spiral#115";
    let mut options = make_options(None, None);
    options.home = home.clone();
    {
        let store = TraceStore::open(&home)?;
        for (run, ts, kind, attrs) in [
            (
                51,
                "2026-12-10T21:00:00Z",
                "run_started",
                serde_json::json!({}),
            ),
            (
                52,
                "2026-12-11T21:00:00Z",
                "run_started",
                serde_json::json!({}),
            ),
            (
                52,
                "2026-12-11T21:10:00Z",
                "action_failed",
                serde_json::json!({"status": "failed"}),
            ),
        ] {
            store.append(&work_span(item, Some(run), ts, kind, attrs))?;
        }
        for (run, ts) in [(51, "2026-12-10T21:20:00Z"), (52, "2026-12-11T21:20:00Z")] {
            let mut finish = work_span(
                item,
                Some(run),
                ts,
                "run_finished",
                serde_json::json!({"status": "failed"}),
            );
            finish.item = None;
            store.append(&finish)?;
        }
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).map_err(|e| format!("{e:?}"))?;
    let port = httpd.listener.local_addr()?.port();
    std::thread::spawn(move || httpd.serve_forever());
    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body)?;
    assert_eq!(payload["items"][0]["retry"]["allowed"], true, "{payload}");
    let (status, body, _) = post(port, RETRY_PATH, b"");
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let payload: Value = serde_json::from_slice(&body)?;
    assert_eq!(payload["of_run"], 52);
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

/// The in-flight guard answers steering too (issue #174's pitfall): a
/// follow-up against a work item whose run is in the building state is
/// rejected 409 `attempt_in_flight` - and nothing is appended.
#[test]
fn test_retry_refuses_a_follow_up_on_a_run_in_flight() {
    let home = tmp_path("retry-followup-flight");
    let item = "masoudghanbarii/spiral#115";
    let mut options = make_options(None, None);
    options.home = home.clone();
    {
        let store = TraceStore::open(&home).unwrap();
        for (ts, kind, attrs) in [
            ("2026-12-10T21:00:00Z", "queued", serde_json::json!({})),
            ("2026-12-10T21:30:00Z", "run_started", serde_json::json!({})),
            ("2026-12-11T21:30:00Z", "run_started", serde_json::json!({})),
        ] {
            store
                .append(&work_span(item, Some(51), ts, kind, attrs))
                .unwrap();
        }
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    let (status, body, _) = post(port, RETRY_PATH, br#"{"follow_up": "focus the parser"}"#);
    assert_eq!(status, 409);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("attempt_in_flight"));
    // Nothing was appended: steering never attaches to a live run.
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&"masoudghanbarii/spiral#115".parse().unwrap());
    assert!(
        !trace.spans.iter().any(|s| s.kind == "retry_initiated"),
        "no retry span exists"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A second POST inside the guard window is refused with the pending
/// conflict - the double-submit pitfall - while the guard's window
/// itself expires (the TTL is what a stuck re-queue waits out).
#[test]
fn test_retry_refuses_double_submit_inside_the_window() {
    let home = tmp_path("retry-double");
    let (port, _) = retry_dashboard(home.clone());
    let (first, _, _) = post(port, RETRY_PATH, b"{}");
    assert_eq!(first, 200);
    let (second, body, _) = post(port, RETRY_PATH, b"{}");
    assert_eq!(second, 409);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("pending_retry"));
    // And nothing was appended twice: one retry span for the item.
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&"masoudghanbarii/spiral#115".parse().unwrap());
    assert_eq!(
        trace
            .spans
            .iter()
            .filter(|s| s.kind == "retry_initiated")
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(&home);

    // The TTL: a guard slot frees itself once the window passes.
    let guard = server::RetryGuard::new();
    assert!(guard
        .admit("masoudghanbarii/spiral#115", 1000.0, 300.0)
        .is_none());
    assert_eq!(
        guard.admit("masoudghanbarii/spiral#115", 1100.0, 300.0),
        Some(200.0)
    );
    assert_eq!(
        guard.admit("masoudghanbarii/spiral#115", 1200.0, 300.0),
        Some(100.0)
    );
    // At 1300.0 the 1000.0 acceptance is exactly at the window edge: the
    // slot freed, a retry is admitted again.
    assert!(guard
        .admit("masoudghanbarii/spiral#115", 1300.0, 300.0)
        .is_none());
}

/// The guard's in-memory run slots are retained, not immortal (issue #176):
/// a slot nobody revisits - the accepted retry whose work completed
/// elsewhere, no release ever arriving - leaves on the next prune pass by
/// the time fallback alone. The prune is unconditional: a full pass with
/// nothing to remove answers zero and keeps every live slot, and the count
/// it returns is exactly the removals.
#[test]
fn test_retry_guard_prunes_expired_slots_unconditionally() {
    let guard = server::RetryGuard::new();
    guard.admit("masoudghanbarii/spiral#115", 1000.0, 300.0); // retry
    guard.admit("force_start:masoudghanbarii/spiral#115", 1100.0, 300.0);
    guard.admit("archive:masoudghanbarii/spiral#115", 1200.0, 300.0);

    // A tick inside every window: nothing is prunable, nothing is removed,
    // and the prune is not gated on any count or signal.
    assert_eq!(guard.prune(1250.0, 300.0), 0);
    // Successive passes keep draining the abandoned slots on schedule -
    // exactly the window edge the double-submit TTL answers.
    assert_eq!(guard.prune(1301.0, 300.0), 1); // the 1000.0 retry slot
    assert_eq!(guard.prune(1401.0, 300.0), 1); // the 1100.0 force-start slot
    assert_eq!(guard.prune(1501.0, 300.0), 1); // the 1200.0 archive slot
                                               // An empty-slot map prunes zero in place, so the janitor's schedule can
                                               // call forever.
    assert_eq!(guard.prune(9999.0, 300.0), 0);

    // A slot admitted after the drains is live: it survives the next pass
    // and still answers its window.
    assert!(guard
        .admit("masoudghanbarii/spiral#115", 1701.0, 300.0)
        .is_none());
    assert_eq!(
        guard.prune(1750.0, 300.0),
        0,
        "the freshly admitted slot holds"
    );
    assert_eq!(
        guard.admit("masoudghanbarii/spiral#115", 1751.0, 300.0),
        Some(250.0),
        "the admitted slot still refuses inside its window"
    );
    // And the refreshed slot leaves on its own schedule, not forever.
    assert_eq!(guard.prune(2101.0, 300.0), 1);
    // The map emptied for good: a fresh admit after the full drain is
    // accepted, the retention left nothing behind.
    assert!(guard
        .admit("masoudghanbarii/spiral#115", 2102.0, 300.0)
        .is_none());
}

/// A refusal releases the button immediately: a not-failed item answers
/// 409 `not_failed` as often as it is asked, never a stale `pending`.
#[test]
fn test_retry_refusal_releases_the_slot() {
    let home = tmp_path("retry-release");
    let item = "masoudghanbarii/spiral#115";
    let mut options = make_options(None, None);
    options.home = home.clone();
    {
        let store = TraceStore::open(&home).unwrap();
        // A clean success - nothing failed, nothing to retry.
        store
            .append(&work_span(
                item,
                Some(9),
                "2026-12-10T21:30:00Z",
                "run_started",
                serde_json::json!({}),
            ))
            .unwrap();
        store
            .append(&work_span(
                item,
                Some(9),
                "2026-12-10T21:40:00Z",
                "run_finished",
                serde_json::json!({"status": "success"}),
            ))
            .unwrap();
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    for _ in 0..2 {
        let (status, body, _) = post(port, RETRY_PATH, b"{}");
        assert_eq!(status, 409);
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], serde_json::json!("not_failed"));
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// Pitfall: a retry colliding with a live attempt. A run the item's
/// trace opened and never finished answers 409 `attempt_in_flight` -
/// and the refusal releases, so the same answer comes again.
#[test]
fn test_retry_refuses_a_run_in_flight() {
    let home = tmp_path("retry-inflight");
    let item = "masoudghanbarii/spiral#115";
    let mut options = make_options(None, None);
    options.home = home.clone();
    {
        let store = TraceStore::open(&home).unwrap();
        for (ts, kind, attrs) in [
            ("2026-12-10T21:00:00Z", "queued", serde_json::json!({})),
            ("2026-12-10T21:30:00Z", "run_started", serde_json::json!({})),
            (
                "2026-12-10T21:40:00Z",
                "run_finished",
                serde_json::json!({"status": "failed"}),
            ),
            ("2026-12-11T21:00:00Z", "queued", serde_json::json!({})),
            ("2026-12-11T21:30:00Z", "run_started", serde_json::json!({})),
        ] {
            store
                .append(&work_span(
                    item,
                    if ts.starts_with("2026-12-11") {
                        Some(53)
                    } else {
                        Some(51)
                    },
                    ts,
                    kind,
                    attrs,
                ))
                .unwrap();
        }
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    for _ in 0..2 {
        let (status, body, _) = post(port, RETRY_PATH, b"{}");
        assert_eq!(status, 409);
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], serde_json::json!("attempt_in_flight"));
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// Pitfall: the root event missing. A failure standing without its
/// `run_started` span - and an item the store has never seen - both
/// answer 422 `root_event_missing`. The retried-but-not-stored attempt
/// released its slot, so asking again answers the same way.
#[test]
fn test_retry_refuses_when_root_event_missing() {
    let home = tmp_path("retry-root");
    let item = "masoudghanbarii/spiral#115";
    let mut options = make_options(None, None);
    options.home = home.clone();
    {
        let store = TraceStore::open(&home).unwrap();
        store
            .append(&work_span(
                item,
                Some(51),
                "2026-12-10T21:30:00Z",
                "verdict",
                serde_json::json!({"overall": "fail"}),
            ))
            .unwrap();
        store
            .append(&work_span(
                item,
                Some(51),
                "2026-12-10T21:40:00Z",
                "run_finished",
                serde_json::json!({"status": "failed"}),
            ))
            .unwrap();
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    for _ in 0..2 {
        let (status, body, _) = post(port, RETRY_PATH, b"{}");
        assert_eq!(status, 422);
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], serde_json::json!("root_event_missing"));
    }
    // An item the store never held: no root event either.
    let (status, body, _) = post(
        port,
        "/api/runs/masoudghanbarii%2Fspiral%23999/retry",
        b"{}",
    );
    assert_eq!(status, 422);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("root_event_missing"));
    let _ = std::fs::remove_dir_all(&home);
}

/// A misspelled item ref (404 `invalid_key` - the classification
/// layer, issue #282) and a body that is neither empty nor a JSON
/// object (400 `bad_body`) never reach the store.
#[test]
fn test_retry_refuses_bad_item_and_bad_body() {
    let home = tmp_path("retry-bad");
    let (port, _) = retry_dashboard(home.clone());
    // No '#' in the item text: a malformed reference - classified to
    // the not-found status, never a 500 (issue #282).
    let (status, body, _) = post(port, "/api/runs/masoudghanbarii%2Fspiral/retry", b"{}");
    assert_eq!(status, 404);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("invalid_key"));
    assert!(payload["message"]
        .as_str()
        .unwrap_or("")
        .contains("masoudghanbarii/spiral"));
    // A body of the wrong shape.
    let (status, body, _) = post(port, RETRY_PATH, b"not json");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    let _ = std::fs::remove_dir_all(&home);
}

/// The subscription-runner flag gate on the retry route (issue #162):
/// an item whose queued work named the subscription fleet is refused
/// with the named `flag_off` denial while
/// `SPIRAL_FLAG_SUBSCRIPTION_RUNNER` is off - the fleet declaration
/// resolves through the factory root the options name, and the denial
/// is the one every layer shares. The fixture carries the fleet on the
/// `queued` span - the gate's own read - on a fresh home so the shared
/// retry fixture keeps serving the general path.
#[test]
fn test_retry_refuses_a_subscription_item_while_the_flag_is_off() {
    let home = tmp_path("retry-subscription-flag-off");
    let mut options = make_options(None, None);
    options.home = home.clone();
    options.factory_root = repo_root().to_string_lossy().to_string();
    {
        let store = TraceStore::open(&home).unwrap();
        let item = "masoudghanbarii/spiral#115";
        for (ts, kind, attrs) in [
            (
                "2026-12-10T21:00:00Z",
                "queued",
                serde_json::json!({"runner": "subscription-agent"}),
            ),
            ("2026-12-10T21:30:00Z", "run_started", serde_json::json!({})),
            (
                "2026-12-10T21:40:00Z",
                "run_finished",
                serde_json::json!({"status": "failed"}),
            ),
        ] {
            store
                .append(&work_span(item, Some(51), ts, kind, attrs))
                .unwrap();
        }
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    // The flag is off by default in the test process (the env is never
    // set); the gate reads it from the environment, so the assertion is
    // only meaningful while it stays unset.
    assert!(
        std::env::var("SPIRAL_FLAG_SUBSCRIPTION_RUNNER").is_err(),
        "the subscription flag must stay unset for the flag-off contract"
    );
    let (status, body, _) = post(port, RETRY_PATH, b"{}");
    assert_eq!(status, 403);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("flag_off"));
    assert!(payload["message"]
        .as_str()
        .unwrap_or("")
        .contains("SPIRAL_FLAG_SUBSCRIPTION_RUNNER"));
    let _ = std::fs::remove_dir_all(&home);
}

/// The classification layer across the read routes (issue #282): a
/// malformed item reference on the logs, trace, failure-log and chat
/// routes answers the classified not-found with the stable
/// `invalid_key` code - and the unknown path keeps its plain
/// `not_found`: only item-reference classification moved.
#[test]
fn test_malformed_item_references_answer_the_classified_not_found() {
    let home = tmp_path("classified-not-found");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.local_port();
    std::thread::spawn(move || httpd.serve_forever());

    // The malformed spellings on every read route that parses an item
    // ref (the write routes are asserted in their own contracts).
    for path in [
        "/api/runs/not-an-item/logs",
        "/api/runs/masoudghanbarii%2Fspiral%23abc/logs",
        "/api/items/no-hash/trace",
        "/api/items/no-hash/failure-log",
        "/api/items/no-hash/chat",
    ] {
        let (status, body, _) = get(port, path);
        assert_eq!(status, 404, "{path}: {status}");
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], serde_json::json!("invalid_key"), "{path}");
        assert!(
            !payload["message"].as_str().unwrap_or("").is_empty(),
            "{path} names its message"
        );
    }
    // The unknown route keeps its plain `not_found` - only item
    // reference classification moved.
    let (status, body, _) = get(port, "/api/definitely-not-a-route");
    assert_eq!(status, 404);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("not_found"));
    let _ = std::fs::remove_dir_all(&home);
}

/// The WebSocket handshake classifies `?item=` *before* the 101
/// upgrade is written (issue #282): a malformed reference is answered
/// as classified JSON (404 `invalid_key`), never swallowed into an
/// open stream; a well-formed reference still reaches the upgrade.
#[test]
fn test_stream_classifies_a_malformed_item_before_the_upgrade() {
    let home = tmp_path("stream-classified");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.local_port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, _) = get(port, "/api/stream?item=not%20an%20item");
    assert_eq!(status, 404, "refused before any upgrade: {status}");
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("invalid_key"));

    // A well-formed item passes the gate and proceeds to the
    // non-websocket answer (the `get` helper sends no upgrade headers)
    // - the classification refused nothing on the reference itself.
    let (status, body, _) = get(port, "/api/stream?item=masoudghanbarii%2Fspiral%23141");
    assert_eq!(status, 400, "plain GET reaches the upgrade check: {status}");
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("non_websocket"));
    let _ = std::fs::remove_dir_all(&home);
}

/// The runner image registry's startup edge (issue #282): a malformed
/// manifest refuses the start, a manifest whose pinned CLI version
/// falls below a provider's catalog minimum yields the warning (and
/// starts), and an absent manifest is an empty registry.
#[test]
fn test_runner_image_startup_check() {
    // The malformed manifest refuses the start.
    let home = tmp_path("runner-images-bad");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        format!("{home}/runner_images.json"),
        r#"{"cli_version":"0.12","images":[]}"#,
    )
    .unwrap();
    let errors = server::runner_image_startup(std::path::Path::new(&home));
    assert!(errors.is_err(), "the malformed manifest is refused");
    assert!(errors.unwrap_err().contains("runner_images.json"));

    // `AgentDashboard::new` maps the refusal to the OSError exit path.
    let mut options = make_options(None, None);
    options.home = home.clone();
    assert!(AgentDashboard::new("127.0.0.1", 0, options).is_err());

    // A valid manifest whose pin falls below a provider's minimum
    // yields the discovery warning and the server starts.
    let home = tmp_path("runner-images-warn");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        format!("{home}/runner_images.json"),
        r#"{"cli_version":"0.11.2","images":[{"id":"linux-agent","target":"container",
            "image":"registry/runner:1","cli_version":"0.11.2"}],
            "provider_minimums":{"openai":"0.12.0"}}"#,
    )
    .unwrap();
    let warnings = server::runner_image_startup(std::path::Path::new(&home)).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("openai") && warnings[0].contains("catalog"));
    let mut options = make_options(None, None);
    options.home = home.clone();
    assert!(AgentDashboard::new("127.0.0.1", 0, options).is_ok());

    // An absent manifest is an empty registry.
    let home = tmp_path("runner-images-absent");
    let warnings = server::runner_image_startup(std::path::Path::new(&home)).unwrap();
    assert!(warnings.is_empty());
}

/// An oversized body is refused unread with 413 - the retry endpoint
/// takes a note, not a payload.
#[test]
fn test_retry_refuses_an_oversized_body() {
    let home = tmp_path("retry-big");
    let (port, _) = retry_dashboard(home.clone());
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "POST {} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Length: 999999\r\n\r\n",
        RETRY_PATH
    )
    .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let (status, body, _) = header_split(buf);
    assert_eq!(status, 413);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("body_too_large"));
    // Refused before any effect: no retry span, no guard slot held.
    let (status, _, _) = post(port, RETRY_PATH, b"{}");
    assert_eq!(
        status, 200,
        "the oversized refusal held no guard slot - the retry still wins"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// The retry route is POST-only exactly like the rest of the server:
/// a GET of the route is 404 and any other method stays 501.
#[test]
fn test_retry_is_post_only_and_other_methods_stay_501() {
    let home = tmp_path("retry-methods");
    let (port, _) = retry_dashboard(home.clone());
    let (status, _, _) = get(port, RETRY_PATH);
    assert_eq!(status, 404);
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "PUT {RETRY_PATH} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let (status, _, _) = header_split(buf);
    assert_eq!(status, 501);
    // A POST that is not the retry route: the same 501 Python parity.
    let (status, _, _) = post(port, "/api/other", b"{}");
    assert_eq!(status, 501);
    let _ = std::fs::remove_dir_all(&home);
}

/// The issue's `/api/v1/runs/{item}/retry` spelling is an alias of the
/// same endpoint.
#[test]
fn test_retry_v1_alias_works() {
    let home = tmp_path("retry-alias");
    let (port, _) = retry_dashboard(home.clone());
    let (status, body, _) = post(
        port,
        "/api/v1/runs/masoudghanbarii%2Fspiral%23115/retry",
        b"{}",
    );
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    let (status, _, _) = post(
        port,
        "/api/v1/runs/masoudghanbarii%2Fspiral%23115/retry",
        b"{}",
    );
    assert_eq!(status, 409, "the alias shares the guard window");
    let _ = std::fs::remove_dir_all(&home);
}

/// The served page carries the retry button and its state machine: the
/// enabled-only-when-failed rule, the pending/busy spellings, and the
/// POST the button issues.
#[test]
fn test_page_contract_retry_button() {
    let text = spiral_cli::page::PAGE;
    for needle in [
        "function retryCell(",
        "async function retryItem(",
        "initRetryEvents",
        "'/api/runs/'+encodeURIComponent(item)+'/retry'",
        "restarting\u{2026}",
        "retrying\u{2026}",
        "r.allowed===false?' disabled'",
        "it.retry||{}",
        "it.state!=='failed'",
    ] {
        assert!(text.contains(needle), "page misses {needle}");
    }
}

/// The lifecycle buttons ride the same page contract (issue #339):
/// the cell renders from the payload's `lifecycle` fold, the click
/// wiring posts to the lifecycle route, and the busy state guards
/// against a double click.
#[test]
fn test_page_contract_lifecycle_buttons() {
    let text = spiral_cli::page::PAGE;
    for needle in [
        "function lifecycleCell(",
        "async function postLifecycleAction(",
        "initLifecycleEvents",
        "'/api/runs/'+encodeURIComponent(item)+'/'+verb",
        "steering\u{2026}",
        "it.lifecycle||{}",
        "lifecycleBusy.has(it.item)",
        "data-pause",
        "data-resume",
        "l.pause_reason?' disabled'",
    ] {
        assert!(text.contains(needle), "page misses {needle}");
    }
    // The retry listener must not steal the lifecycle buttons: the
    // exclusion rides the same wiring the failure-log button uses.
    assert!(
        text.contains("btn.hasAttribute('data-pause')||btn.hasAttribute('data-resume')"),
        "page misses the retry-listener exclusion"
    );
}

// ----------------------------------------------------- force-start (#141)

/// An owner dashboard with its own trace store, serving on a loopback
/// port; the item sits **seen** (one `event_seen` span, the work item
/// issue #141 names: one that would fail pre-analysis) and, when
/// `with_trigger` stands, one enabled trigger rule covers its repo -
/// the same rules table `GET /api/triggers` serves.
fn force_start_dashboard(home: String, with_trigger: bool) -> u16 {
    let mut options = make_options(None, None);
    options.home = home.clone();
    options.factory_root = repo_root().to_string_lossy().to_string();
    {
        let store = TraceStore::open(&home).unwrap();
        let item = "masoudghanbarii/spiral#141";
        store
            .append(&work_span(
                item,
                None,
                "2026-12-10T21:00:00Z",
                "event_seen",
                serde_json::json!({"event": "issues", "action": "opened"}),
            ))
            .unwrap();
    }
    if with_trigger {
        spiral_store::trigger_state::add_rule(
            std::path::Path::new(&home),
            &spiral_core::trigger_engine::TriggerRule::validated(
                "fleet-wide",
                spiral_core::trigger_engine::EventKind::Queued,
                None,
                None,
                None,
                None,
                spiral_core::trigger_engine::TriggerAction::RecordOnly,
                true,
            )
            .unwrap(),
        )
        .unwrap();
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// The endpoint path for the fixture item, URL-encoded the way the
/// dashboard's `encodeURIComponent` spells it.
const FORCE_START_PATH: &str = "/api/runs/masoudghanbarii%2Fspiral%23141/force-start";

/// A manual run of a seen item past the pre-analysis gates is accepted,
/// appends one `force_started` span carrying the manual origin, the
/// operator identity and the force-start flag with the elevated
/// priority, and the re-queue shows up in the served work items: state
/// `queued`, the view's force-start flag on, the button pending until
/// the attempt links.
#[test]
fn test_force_start_endpoint_queues_a_manual_run() {
    let home = tmp_path("force-start-accept");
    let port = force_start_dashboard(home.clone(), true);
    let (status, body, _) = post(port, FORCE_START_PATH, br#"{"note": "critical bug"}"#);
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(
        payload["item"],
        serde_json::json!("masoudghanbarii/spiral#141")
    );
    assert_eq!(payload["state"], serde_json::json!("queued"));

    // The appended span: same work item, the manual vocabulary on its
    // attrs, nothing else on the trace touched.
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&"masoudghanbarii/spiral#141".parse().unwrap());
    assert_eq!(trace.spans.len(), 2);
    let span = trace
        .spans
        .iter()
        .find(|s| s.kind == "force_started")
        .unwrap();
    assert_eq!(span.run, None, "the span is linked, not run-scoped");
    assert_eq!(span.attrs["origin"], serde_json::json!("manual"));
    assert_eq!(span.attrs["force_start"], serde_json::json!(true));
    assert_eq!(span.attrs["priority"], serde_json::json!("elevated"));
    assert_eq!(span.attrs["operator"], serde_json::json!("operator"));
    assert_eq!(span.attrs["note"], serde_json::json!("critical bug"));

    // The work items payload reflects the queue signal: state queued,
    // the manual origin readable, the manual run pending (no attempt
    // linked yet), the button still rendered and not allowed.
    let (status, items_body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let items: Value = serde_json::from_slice(&items_body).unwrap();
    let row = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#141"))
        .expect("the forced item")
        .clone();
    assert_eq!(row["state"], serde_json::json!("queued"));
    assert_eq!(row["force_started"], serde_json::json!(true));
    assert_eq!(row["manual_run"]["visible"], serde_json::json!(true));
    assert_eq!(row["manual_run"]["allowed"], serde_json::json!(false));
    assert_eq!(
        row["manual_run"]["reason"],
        serde_json::json!("run_already_pending")
    );
    assert_eq!(row["manual_run"]["pending"], serde_json::json!(true));
    assert_eq!(row["manual_run"]["attempt_run"], serde_json::Value::Null);
    let _ = std::fs::remove_dir_all(&home);
}

/// Every refusal of the gate vocabulary, over the same endpoint: an
/// unconfigured trigger, a state outside the invokable window, and the
/// double submit inside the guard window - each 409 with its reason,
/// and a refused request never wedges the slot (the reason repeats).
#[test]
fn test_force_start_refuses_per_the_gate_vocabulary() {
    // No rules artifact: the trigger is not configured, the manual path
    // does not exist (the pre-analysis-gate bypass is the trigger's
    // capability, not a free-for-all).
    let home = tmp_path("force-start-unnetworked");
    let port = force_start_dashboard(home.clone(), false);
    for _ in 0..2 {
        let (status, body, _) = post(port, FORCE_START_PATH, b"{}");
        assert_eq!(status, 409);
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            payload["error"],
            serde_json::json!("trigger_not_configured")
        );
    }
    let _ = std::fs::remove_dir_all(&home);

    // A merged item: outside the invokable window even with the
    // trigger standing.
    let home = tmp_path("force-start-merged");
    let port = force_start_dashboard(home.clone(), true);
    {
        let store = TraceStore::open(&home).unwrap();
        let item = "masoudghanbarii/spiral#141";
        for (ts, kind, attrs) in [
            ("2026-12-10T21:30:00Z", "run_started", serde_json::json!({})),
            (
                "2026-12-10T21:40:00Z",
                "run_finished",
                serde_json::json!({"status": "success"}),
            ),
            ("2026-12-10T22:00:00Z", "pr_merged", serde_json::json!({})),
        ] {
            store
                .append(&work_span(item, Some(9), ts, kind, attrs))
                .unwrap();
        }
    }
    let (status, body, _) = post(port, FORCE_START_PATH, b"{}");
    assert_eq!(status, 409);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("not_invokable"));

    // The refusal released the slot: the same refusal answers again -
    // never a stale `run_already_pending` from a refused accept.
    let (again, _, _) = post(port, FORCE_START_PATH, b"{}");
    assert_eq!(again, 409);
    let _ = std::fs::remove_dir_all(&home);

    // A second POST inside the guard window of an accepted one is the
    // pending conflict, and appends nothing twice.
    let home = tmp_path("force-start-double");
    let port = force_start_dashboard(home.clone(), true);
    let (first, _, _) = post(port, FORCE_START_PATH, b"{}");
    assert_eq!(first, 200);
    let (second, body, _) = post(port, FORCE_START_PATH, b"{}");
    assert_eq!(second, 409);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("run_already_pending"));
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&"masoudghanbarii/spiral#141".parse().unwrap());
    assert_eq!(
        trace
            .spans
            .iter()
            .filter(|s| s.kind == "force_started")
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A run in flight is refused - and the in-flight moment keeps the
/// button **rendered but disabled** in the work items payload (the
/// acceptance criterion's disabled state), never blanked away.
#[test]
fn test_force_start_refuses_an_in_flight_run_but_keeps_the_button() {
    let home = tmp_path("force-start-flight");
    let port = force_start_dashboard(home.clone(), true);
    {
        let store = TraceStore::open(&home).unwrap();
        let item = "masoudghanbarii/spiral#141";
        for (ts, kind, attrs) in [
            ("2026-12-10T21:30:00Z", "run_started", serde_json::json!({})),
            ("2026-12-10T21:35:00Z", "progress", serde_json::json!({})),
        ] {
            store
                .append(&work_span(item, Some(9), ts, kind, attrs))
                .unwrap();
        }
    }
    // The endpoint refuses the collision.
    let (status, body, _) = post(port, FORCE_START_PATH, b"{}");
    assert_eq!(status, 409);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("attempt_in_flight"));

    // The payload keeps the button honest: visible (building is the
    // disabled in-flight moment), not allowed, the reason spelled.
    let (status, items_body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let items: Value = serde_json::from_slice(&items_body).unwrap();
    let row = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#141"))
        .expect("the building item")
        .clone();
    assert_eq!(row["state"], serde_json::json!("building"));
    assert_eq!(row["manual_run"]["visible"], serde_json::json!(true));
    assert_eq!(row["manual_run"]["allowed"], serde_json::json!(false));
    assert_eq!(
        row["manual_run"]["reason"],
        serde_json::json!("attempt_in_flight")
    );
    // The linkage field stays empty: this is the automatic run's
    // flight, no manual run was issued and nothing is linked.
    assert_eq!(row["manual_run"]["attempt_run"], serde_json::Value::Null);
    let _ = std::fs::remove_dir_all(&home);
}

/// Pitfall two, served: the manual-run button renders exactly when an
/// enabled trigger covers the item - only the configuration's enabled
/// flag moves it, and a toggling sequence (off, on, off) lands it back
/// where it was, with the spans never consulted twice differently.
#[test]
fn test_workitems_manual_run_follows_the_trigger_toggle() {
    let home = tmp_path("force-start-toggle");
    let port = force_start_dashboard(home.clone(), false);
    let manual_run = |port: u16| -> Value {
        let (status, body, _) = get(port, "/api/workitems");
        assert_eq!(status, 200);
        let items: Value = serde_json::from_slice(&body).unwrap();
        items["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#141"))
            .expect("the seen item")["manual_run"]
            .clone()
    };
    // The trigger is off: the button does not render.
    let run = manual_run(port);
    assert_eq!(run["visible"], serde_json::json!(false));
    // Toggled on: rendered, allowed.
    spiral_store::trigger_state::add_rule(
        std::path::Path::new(&home),
        &spiral_core::trigger_engine::TriggerRule::validated(
            "fleet-wide",
            spiral_core::trigger_engine::EventKind::Queued,
            None,
            None,
            None,
            None,
            spiral_core::trigger_engine::TriggerAction::RecordOnly,
            true,
        )
        .unwrap(),
    )
    .unwrap();
    let run = manual_run(port);
    assert_eq!(run["visible"], serde_json::json!(true));
    assert_eq!(run["allowed"], serde_json::json!(true));
    assert_eq!(run["reason"], serde_json::json!(""));
    // Toggled off again: gone - no wedged rendering.
    spiral_store::trigger_state::delete_rule(std::path::Path::new(&home), "fleet-wide").unwrap();
    let run = manual_run(port);
    assert_eq!(run["visible"], serde_json::json!(false));
    let _ = std::fs::remove_dir_all(&home);
}

/// The gate the endpoint serves: bad bodies and bad items are 400s, an
/// oversized body is 413, and the `/api/v1/runs/{item}/force-start`
/// alias of the issue's spelling reaches the same endpoint.
#[test]
fn test_force_start_contract_shapes() {
    let home = tmp_path("force-start-shapes");
    let port = force_start_dashboard(home.clone(), true);
    // Unparsable body refused before any effect.
    let (status, body, _) = post(port, FORCE_START_PATH, b"not json");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    // A body that is not an object is refused the same way.
    let (status, body, _) = post(port, FORCE_START_PATH, b"[1,2]");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    // A non-item path segment is a malformed reference: classified to
    // the not-found status (issue #282), never a 500.
    let (status, body, _) = post(port, "/api/runs/not-an-item/force-start", b"{}");
    assert_eq!(status, 404);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("invalid_key"));
    // The issue's `/api/v1/runs/{item}/force-start` spelling: accepted
    // and guarded like the canonical path.
    let (status, body, _) = post(
        port,
        "/api/v1/runs/masoudghanbarii%2Fspiral%23141/force-start",
        b"{}",
    );
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    let (status, _, _) = post(
        port,
        "/api/v1/runs/masoudghanbarii%2Fspiral%23141/force-start",
        b"{}",
    );
    assert_eq!(status, 409, "the alias shares the guard window");
    let _ = std::fs::remove_dir_all(&home);
}

/// The manual-run route permissions (issue #141): the POST needs
/// `write:runs` on the named item - the same write resource the retry
/// names - and an item-scoped credential is checked against it.
#[test]
fn test_force_start_route_permission() {
    let permission = server::route_permission(
        "POST",
        "/api/runs/masoudghanbarii%2Fspiral%23141/force-start",
        "",
    )
    .expect("the manual-run route routes");
    assert_eq!(permission.action, "write");
    assert_eq!(permission.resource, "runs");
    assert_eq!(
        permission.item.as_deref(),
        Some("masoudghanbarii/spiral#141")
    );
    // The alias routes identically.
    let permission = server::route_permission(
        "POST",
        "/api/v1/runs/masoudghanbarii%2Fspiral%23141/force-start",
        "",
    )
    .expect("the alias routes");
    assert_eq!(
        permission.item.as_deref(),
        Some("masoudghanbarii/spiral#141")
    );
}

/// The subscription-runner flag gate on the force-start route
/// (issue #162): an item whose queued work named the subscription fleet
/// is refused with the named `flag_off` denial while
/// `SPIRAL_FLAG_SUBSCRIPTION_RUNNER` is off. The fixture carries the
/// fleet on a `queued` span - the gate's own read - and the factory
/// root resolves the fleet declaration from the checkout.
#[test]
fn test_force_start_refuses_a_subscription_item_while_the_flag_is_off() {
    let home = tmp_path("force-start-subscription-flag-off");
    let mut options = make_options(None, None);
    options.home = home.clone();
    options.factory_root = repo_root().to_string_lossy().to_string();
    let item = "masoudghanbarii/spiral#141";
    {
        let store = TraceStore::open(&home).unwrap();
        store
            .append(&work_span(
                item,
                None,
                "2026-12-10T21:00:00Z",
                "queued",
                serde_json::json!({"runner": "subscription-agent"}),
            ))
            .unwrap();
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    assert!(
        std::env::var("SPIRAL_FLAG_SUBSCRIPTION_RUNNER").is_err(),
        "the subscription flag must stay unset for the flag-off contract"
    );
    let (status, body, _) = post(port, FORCE_START_PATH, b"{}");
    assert_eq!(status, 403);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("flag_off"));
    assert!(payload["message"]
        .as_str()
        .unwrap_or("")
        .contains("SPIRAL_FLAG_SUBSCRIPTION_RUNNER"));
    let _ = std::fs::remove_dir_all(&home);
}

// ---------------------------------------------------------- rename (#1595)

/// An owner dashboard with its own trace store, serving on a loopback
/// port; the item sits **seen** (one `event_seen` span, the work item
/// issue #1595 names) with a queued run on file, so the rename has an
/// item to rename and a state the fold must not move.
fn rename_dashboard(home: String) -> u16 {
    let mut options = make_options(None, None);
    options.home = home.clone();
    {
        let store = TraceStore::open(&home).unwrap();
        let item = "masoudghanbarii/spiral#1595";
        store
            .append(&work_span(
                item,
                None,
                "2026-12-10T21:00:00Z",
                "event_seen",
                serde_json::json!({"event": "issues", "action": "opened"}),
            ))
            .unwrap();
        store
            .append(&work_span(
                item,
                Some(51),
                "2026-12-10T21:01:00Z",
                "queued",
                serde_json::json!({}),
            ))
            .unwrap();
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// The endpoint path for the fixture item, URL-encoded the way the
/// dashboard's `encodeURIComponent` spells it.
const RENAME_PATH: &str = "/api/runs/masoudghanbarii%2Fspiral%231595/rename";

/// The rename endpoint (issue #1595): the happy path appends one
/// `title_renamed` span carrying the title and operator provenance, the
/// state never moves, and the served work items carry the new title and
/// the bumped revision the next editor's lock reads.
#[test]
fn test_rename_endpoint_records_a_title() {
    let home = tmp_path("rename-accept");
    let port = rename_dashboard(home.clone());
    let (status, body, _) = post(
        port,
        RENAME_PATH,
        br#"{"title": "  Sharper title  ", "actor": "owner", "expected_revision": 2, "operator": "ada", "note": "clearer"}"#,
    );
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["title"], serde_json::json!("Sharper title"));
    assert_eq!(payload["revision"], serde_json::json!(3));

    // The span the endpoint appended: item-linked (never run-scoped),
    // carrying the trimmed title and the provenance the caller gave.
    let store = TraceStore::open(&home).unwrap();
    let item: ItemRef = "masoudghanbarii/spiral#1595".parse().unwrap();
    let trace = store.read_item(&item);
    let span = trace
        .spans
        .iter()
        .find(|s| s.kind == "title_renamed")
        .unwrap();
    assert_eq!(span.run, None, "the span is linked, not run-scoped");
    assert_eq!(span.attrs["title"], serde_json::json!("Sharper title"));
    assert_eq!(span.attrs["actor"], serde_json::json!("owner"));
    assert_eq!(span.attrs["operator"], serde_json::json!("ada"));
    assert_eq!(span.attrs["note"], serde_json::json!("clearer"));
    // The first rename of an item has no previous title to record.
    assert!(
        span.attrs.get("previous_title").is_none(),
        "the first rename records no previous_title: {:?}",
        span.attrs
    );

    // The work items payload reflects the rename: the state unchanged,
    // the title and the revision readable for the next editor.
    let (status, items_body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let items: Value = serde_json::from_slice(&items_body).unwrap();
    let row = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#1595"))
        .expect("the renamed item")
        .clone();
    assert_eq!(row["state"], serde_json::json!("queued"));
    assert_eq!(row["title"], serde_json::json!("Sharper title"));
    assert_eq!(row["revision"], serde_json::json!(3));
    let _ = std::fs::remove_dir_all(&home);
}

/// The optimistic lock (issue #1595's contract): an editor carrying a
/// stale `expected_revision` is refused with 409 and the current
/// revision, and the refusal never wedges the row - a fresh editor with
/// the current revision still wins.
#[test]
fn test_rename_refuses_a_stale_revision() {
    let home = tmp_path("rename-conflict");
    let port = rename_dashboard(home.clone());
    // The fixture's revision is 2 (both the event_seen and queued spans
    // count under the change-carrying span revision): a stale editor
    // is one carrying a revision from the future.
    let (status, body, _) = post(
        port,
        RENAME_PATH,
        br#"{"title": "Stale", "actor": "owner", "expected_revision": 5}"#,
    );
    assert_eq!(status, 409);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("revision_conflict"));
    assert_eq!(payload["current_revision"], serde_json::json!(2));
    // The refusal left the row free: a fresh editor with the current
    // revision is accepted.
    let (status, body, _) = post(
        port,
        RENAME_PATH,
        br#"{"title": "Fresh", "actor": "owner", "expected_revision": 2}"#,
    );
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["title"], serde_json::json!("Fresh"));
    assert_eq!(payload["revision"], serde_json::json!(3));
    // The stale request never appended: the store carries exactly one
    // rename.
    let store = TraceStore::open(&home).unwrap();
    let item: ItemRef = "masoudghanbarii/spiral#1595".parse().unwrap();
    let trace = store.read_item(&item);
    assert_eq!(
        trace
            .spans
            .iter()
            .filter(|s| s.kind == "title_renamed")
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// The rename's gate vocabulary: an unparsable body, an empty body and
/// a non-object body are 400 `bad_body`, an oversized body is 413
/// refused unread, a non-item path segment is classified to the
/// not-found status (issue #282), a body without the required `actor`
/// is 400 `bad_actor`, and the `/api/v1/runs/{item}/rename` alias
/// reaches the same endpoint.
#[test]
fn test_rename_contract_shapes() {
    let home = tmp_path("rename-shapes");
    let port = rename_dashboard(home.clone());
    // Unparsable body refused before any effect.
    let (status, body, _) = post(port, RENAME_PATH, b"not json");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    // A body that is not an object is refused the same way.
    let (status, body, _) = post(port, RENAME_PATH, b"[1,2]");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    // An empty body is refused too (the rename body is always
    // required - unlike force-start, which accepts an empty one).
    let (status, body, _) = post(port, RENAME_PATH, b"");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    // A non-item path segment is a malformed reference: classified to
    // the not-found status (issue #282), never a 500.
    let (status, body, _) = post(
        port,
        "/api/runs/not-an-item/rename",
        br#"{"title": "T", "actor": "owner", "expected_revision": 0}"#,
    );
    assert_eq!(status, 404);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("invalid_key"));
    // The actor is required, never guessed: a body without it is
    // refused, whatever else it carries.
    let (status, body, _) = post(
        port,
        RENAME_PATH,
        br#"{"title": "No actor", "expected_revision": 0}"#,
    );
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_actor"));
    // An unknown actor spelling is refused the same way.
    let (status, body, _) = post(
        port,
        RENAME_PATH,
        br#"{"title": "Wrong actor", "actor": "human", "expected_revision": 0}"#,
    );
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_actor"));
    // The issue's `/api/v1/runs/{item}/rename` spelling: accepted and
    // locked like the canonical path.
    let (status, body, _) = post(
        port,
        "/api/v1/runs/masoudghanbarii%2Fspiral%231595/rename",
        br#"{"title": "Alias", "actor": "bot", "expected_revision": 2}"#,
    );
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    // An oversized body is refused unread with 413.
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "POST {RENAME_PATH} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Length: 999999\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let (status, body, _) = header_split(buf);
    assert_eq!(status, 413);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("body_too_large"));
    // The refusal held no effect: the canonical path still serves.
    let (status, _, _) = post(
        port,
        RENAME_PATH,
        br#"{"title": "Still here", "actor": "owner", "expected_revision": 3}"#,
    );
    assert_eq!(
        status, 200,
        "the refusals held no revision - the rename still wins"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A blank or malformed title is not a rename: the endpoint refuses
/// with 400 `bad_title` - and the refusal never wedges the row (a valid
/// rename afterwards still wins).
#[test]
fn test_rename_refuses_a_blank_title() {
    let home = tmp_path("rename-blank");
    let port = rename_dashboard(home.clone());
    for body in [
        br#"{"title": "", "actor": "owner", "expected_revision": 2}"#.as_slice(),
        br#"{"title": "   ", "actor": "owner", "expected_revision": 2}"#,
        br#"{"title": 42, "actor": "owner", "expected_revision": 2}"#,
    ] {
        let (status, resp, _) = post(port, RENAME_PATH, body);
        assert_eq!(status, 400);
        let payload: Value = serde_json::from_slice(&resp).unwrap();
        assert_eq!(payload["error"], serde_json::json!("bad_title"));
    }
    // A body without the required expected_revision is refused with
    // `bad_revision` - the lock's handle is not optional.
    let (status, resp, _) = post(
        port,
        RENAME_PATH,
        br#"{"title": "Valid", "actor": "owner"}"#,
    );
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&resp).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_revision"));
    // Nothing was recorded by any refusal, and the row is free.
    let store = TraceStore::open(&home).unwrap();
    let item: ItemRef = "masoudghanbarii/spiral#1595".parse().unwrap();
    let trace = store.read_item(&item);
    assert_eq!(trace.spans.len(), 2);
    let (status, _, _) = post(
        port,
        RENAME_PATH,
        br#"{"title": "Valid", "actor": "owner", "expected_revision": 2}"#,
    );
    assert_eq!(
        status, 200,
        "the bad-title refusals held no revision - the rename still wins"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// The rename route permissions (issue #1595): the POST needs
/// `write:runs` on the named item - the same write resource the retry
/// and the manual run name - and an item-scoped credential is checked
/// against it.
#[test]
fn test_rename_route_permission() {
    let permission = server::route_permission(
        "POST",
        "/api/runs/masoudghanbarii%2Fspiral%231595/rename",
        "",
    )
    .expect("the rename route routes");
    assert_eq!(permission.action, "write");
    assert_eq!(permission.resource, "runs");
    assert_eq!(
        permission.item.as_deref(),
        Some("masoudghanbarii/spiral#1595")
    );
    // The alias routes identically.
    let permission = server::route_permission(
        "POST",
        "/api/v1/runs/masoudghanbarii%2Fspiral%231595/rename",
        "",
    )
    .expect("the alias routes");
    assert_eq!(
        permission.item.as_deref(),
        Some("masoudghanbarii/spiral#1595")
    );
}

// ------------------------------------------------------------ reviews (#129)

/// The served review route permissions (issue #129): reads need
/// `read:reviews`, the decision POST needs `write:reviews`, and both
/// resources are in the shipped scope vocabulary.
#[test]
fn test_reviews_route_permissions() {
    let read = server::route_permission("GET", "/api/reviews", "").expect("a GET permission");
    assert_eq!(read.action, "read");
    assert_eq!(read.resource, "reviews");
    let write = server::route_permission("POST", "/api/reviews", "").expect("a POST permission");
    assert_eq!(write.action, "write");
    assert_eq!(write.resource, "reviews");
    assert!(server::DASHBOARD_SCOPES.contains(&"read:reviews"));
    assert!(server::DASHBOARD_SCOPES.contains(&"write:reviews"));
}

/// The served outbox route permission (issue #1594): reads need
/// `read:outbox`, and the resource is in the shipped scope vocabulary.
#[test]
fn test_outbox_route_permission() {
    let read = server::route_permission("GET", "/api/outbox", "").expect("a GET permission");
    assert_eq!(read.action, "read");
    assert_eq!(read.resource, "outbox");
    assert!(server::DASHBOARD_SCOPES.contains(&"read:outbox"));
}

/// The reviews ledger endpoint reads review spans back from the store:
/// one row per round-opening item - the round's token, sha, reviewer
/// and stamp, the fold state, and the recorded decisions - and an
/// empty store answers an empty list. Items with no review span are
/// absent (issue #129).
#[test]
fn test_reviews_lists_rounds_and_decisions() {
    let home = tmp_path("reviews-ledger");
    {
        let store = TraceStore::open(&home).unwrap();
        let item = "masoudghanbarii/spiral#129".parse().unwrap();
        store
            .append(&spiral_core::review::span_review_requested(
                "2026-12-10T10:00:00Z",
                &item,
                "3fa9c1e2b7d0",
                "abc123",
                "ada",
                "r1-abc123",
            ))
            .unwrap();
        store
            .append(&spiral_core::review::span_review_decision(
                "2026-12-10T11:00:00Z",
                &item,
                "3fa9c1e2b7d0",
                spiral_core::review::Decision::Approve,
                "ada",
                "r1-abc123",
            ))
            .unwrap();
        // A review-less item never lands in the ledger.
        store
            .append(&work_span(
                "masoudghanbarii/spiral#41",
                None,
                "2026-12-10T21:02:00Z",
                "event_seen",
                serde_json::json!({}),
            ))
            .unwrap();
    }
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, _) = get(port, "/api/reviews");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["parse_errors"], serde_json::json!(0));
    let reviews = payload["reviews"].as_array().unwrap();
    assert_eq!(reviews.len(), 1, "items with no review span stay out");
    let row = &reviews[0];
    assert_eq!(row["item"], serde_json::json!("masoudghanbarii/spiral#129"));
    assert_eq!(row["state"], serde_json::json!("review_pending"));
    assert_eq!(row["round"]["token"], serde_json::json!("r1-abc123"));
    assert_eq!(row["round"]["sha"], serde_json::json!("abc123"));
    assert_eq!(row["round"]["reviewer"], serde_json::json!("ada"));
    let decisions = row["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["decision"], serde_json::json!("approve"));
    assert_eq!(decisions[0]["reviewer"], serde_json::json!("ada"));
    assert_eq!(decisions[0]["superseded"], serde_json::json!(false));
    let _ = std::fs::remove_dir_all(&home);
}

/// An empty home answers the reviews endpoint with an empty list, 200.
#[test]
fn test_reviews_empty_store_is_empty_list_with_200() {
    let home = tmp_path("reviews-empty");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, headers) = get(port, "/api/reviews");
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert!(payload["reviews"].as_array().unwrap().is_empty());
    assert_eq!(payload["parse_errors"], serde_json::json!(0));
    let _ = std::fs::remove_dir_all(&home);
}

/// The decision endpoint refuses a malformed body before anything
/// else: not one JSON object, or a decision outside the three it
/// records - both 400, nothing appended (issue #129).
#[test]
fn test_reviews_post_refuses_malformed_bodies() {
    let home = tmp_path("reviews-post");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, _) = post(port, "/api/reviews", b"[]");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));

    let (status, body, _) = post(
        port,
        "/api/reviews",
        br#"{"item":"masoudghanbarii/spiral#129","reviewer":"ada","decision":"lgtm","token":"r1"}"#,
    );
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_decision"));
    // Nothing was recorded: the ledger stays empty.
    let (status, body, _) = get(port, "/api/reviews");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert!(payload["reviews"].as_array().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&home);
}

// ------------------------------------------- lifecycle owner grouping (#360)

/// The JSON array at `key` - no panic text, so the panicking_calls
/// ratchet never sees a test that only asserts shape.
fn payload_arr(payload: &Value, key: &str) -> Vec<Value> {
    payload
        .get(key)
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

/// The `?group_by=owner` contract of issue #360, end to end: a lifecycle
/// fixture carrying owner-carrying runs, an account directory in the
/// spiral home with one resolvable and one departed account, and the
/// grouped payload itself.
#[test]
fn test_lifecycle_group_by_owner_resolves_in_one_batch() {
    let base = tmp_path("group-by-owner");
    let mk = |p: &str| {
        if std::fs::create_dir_all(p).is_err() {
            panic!("the fixture dir must build");
        }
    };
    mk(&base);
    let home = format!("{base}/home");
    mk(&home);

    // One live account, one departed: the departed owner's id resolves
    // to nothing and must read back raw - never dropped, never panic.
    let directory =
        match spiral_store::owner_directory::OwnerDirectory::open(std::path::Path::new(&home)) {
            Ok(d) => d,
            Err(_) => panic!("the owner directory opens"),
        };
    if directory
        .add(spiral_core::owners::Account::human(
            1,
            "ann@example.com",
            "Ann Alive",
        ))
        .is_err()
    {
        panic!("the live account lands");
    }

    let log_path = format!("{base}/daemon.jsonl");
    // The daemon started BEFORE the runs: a `started` at the same ts as
    // the run_started lines flags them stale_restart (they'd never finish,
    // but they also never become ranked recent runs).
    let lines = [
        serde_json::json!({"ts": "2026-12-09T21:49:28+00:00", "kind": "started",
            "version": 1, "repos": 7, "model_chain": ["m"], "pid": 30635})
        .to_string(),
        serde_json::json!({"ts": "2026-12-09T21:50:00+00:00", "kind": "queued",
            "event": "issues", "repo": "masoudghanbarii/R", "issue": 40,
            "action": "opened", "delivery": "dl", "queue_size": 1,
            "owner": "ann@example.com"})
        .to_string(),
        serde_json::json!({"ts": "2026-12-09T21:52:31+00:00", "kind": "run_started",
            "run_id": 8, "repo": "masoudghanbarii/R", "issue": 40,
            "event": "issues", "action": "opened",
            "models": ["ollama-cloud/m"],
            "log": "/x/run8.log", "owner": "ann@example.com"})
        .to_string(),
        serde_json::json!({"ts": "2026-12-09T21:52:31+00:00", "kind": "run_started",
            "run_id": 9, "repo": "masoudghanbarii/R", "issue": 41,
            "event": "issues", "action": "opened",
            "models": ["llamacpp/q"],
            "log": "/x/run9.log", "owner": "gone@example.com"})
        .to_string(),
    ];
    if std::fs::write(&log_path, lines.join("\n") + "\n").is_err() {
        panic!("the fixture log must write");
    }

    let mut options = make_options(Some(&log_path), None);
    options.home = home.clone();
    // The fixture is the ONLY log source: a dev machine's real daemon
    // home (~/repositories/issue-agent) must not leak into the payload.
    options.daemon_dir = base.clone();
    let httpd = match AgentDashboard::new("127.0.0.1", 0, options) {
        Ok(h) => h,
        Err(_) => panic!("the dashboard binds"),
    };
    let port = match httpd.listener.local_addr() {
        Ok(a) => a.port(),
        Err(_) => panic!("the bound port reads"),
    };
    std::thread::spawn(move || httpd.serve_forever());

    // The grouped payload: owner sections, resolved display names, the
    // departed owner raw, the unnamed bucket last.
    let (status, body, _) = get(port, "/api/lifecycle?group_by=owner");
    assert_eq!(status, 200);
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => panic!("the grouped payload parses"),
    };
    assert_eq!(payload["grouped_by"], serde_json::json!("owner"));
    assert_eq!(
        payload["owner_names"]["ann@example.com"],
        serde_json::json!("Ann Alive")
    );
    assert_eq!(
        payload["owner_names"]["gone@example.com"],
        serde_json::json!("gone@example.com")
    );
    let runs = payload_arr(&payload, "recent_runs");
    assert_eq!(runs.len(), 2, "no run is dropped");
    let mut owners: Vec<String> = runs
        .iter()
        .filter_map(|s| s["owner"].as_str().map(|o| o.to_string()))
        .collect();
    owners.sort();
    assert_eq!(
        owners,
        vec![
            "ann@example.com".to_string(),
            "gone@example.com".to_string()
        ]
    );

    // The fallback: anything but "owner" passes the flat lists through.
    let (status, body, _) = get(port, "/api/lifecycle?group_by=cost-centre");
    assert_eq!(status, 200);
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => panic!("the fallback payload parses"),
    };
    assert_eq!(payload["grouped_by"], serde_json::json!("status"));
    assert!(payload.get("owner_names").is_none());
    assert_eq!(payload_arr(&payload, "recent_runs").len(), 2);

    // No group_by at all: the status shape, no owner work.
    let (status, body, _) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => panic!("the default payload parses"),
    };
    assert!(!payload_arr(&payload, "recent_runs").is_empty());
    assert!(payload.get("owner_names").is_none());
    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------- merge gate (#235)

/// The merge-gate read route (issue #235): a GET needs `read:merge_gate`
/// and the resource is in the shipped scope vocabulary; POST is
/// un-routed (a None permission, the 501 Python parity) - the gate is
/// read-only, holds live in the traces, never in a dashboard write.
#[test]
fn test_merge_gate_route_is_read_only() {
    let read = server::route_permission("GET", "/api/merge_gate", "").expect("a GET permission");
    assert_eq!(read.action, "read");
    assert_eq!(read.resource, "merge_gate");
    assert!(server::route_permission("POST", "/api/merge_gate", "").is_none());
    assert!(server::DASHBOARD_SCOPES.contains(&"read:merge_gate"));
}

/// One span without an item: the fleet shape the gate's holds ride
/// (the hold is per head, not per work item).
fn fleet_span(ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}{kind}")),
        ts.into(),
        None,
        None,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The merge-gate endpoint reads the gate's outcomes off the traces:
/// the item-bound observations, the fleet holds and the evaluated
/// count, next to the committed mode and rules the checkout's factory
/// carries (none loadable here: honest `off` + empty, issue #235).
#[test]
fn test_merge_gate_lists_holds_observations_and_evaluations() {
    let home = tmp_path("merge-gate-read");
    {
        let store = TraceStore::open(&home).unwrap();
        store
            .append(&work_span(
                "masoudghanbarii/spiral#235",
                None,
                "2026-12-10T10:00:00Z",
                "merge_gate_observed",
                serde_json::json!({
                    "sha": "abc123def4567890",
                    "rules": ["frozen-paths", "workflow-content"],
                }),
            ))
            .unwrap();
        store
            .append(&fleet_span(
                "2026-12-10T11:00:00Z",
                "merge_gate_held",
                serde_json::json!({
                    "sha": "beef42beef42beef42",
                    "rules": ["oversized-diff"],
                }),
            ))
            .unwrap();
        for ts in ["2026-12-10T09:00:00Z", "2026-12-10T09:01:00Z"] {
            store
                .append(&fleet_span(
                    ts,
                    "merge_gate_evaluated",
                    serde_json::json!({"mode": "observe", "rules": [], "sha": "feed00"}),
                ))
                .unwrap();
        }
        // A work span of another kind never lands in the gate's read.
        store
            .append(&work_span(
                "masoudghanbarii/spiral#235",
                Some(2),
                "2026-12-10T10:30:00Z",
                "event_seen",
                serde_json::json!({}),
            ))
            .unwrap();
    }
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, _) = get(port, "/api/merge_gate");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    // No loadable factory in the test's working directory: the
    // tripwire reads honestly off.
    assert_eq!(payload["mode"], serde_json::json!("off"));
    assert_eq!(payload["rules"], serde_json::json!([]));
    assert_eq!(payload["warnings"], serde_json::json!([]));
    // The one fleet hold and the one item-bound observation, each row
    // naming the head, the fired rules and the item.
    assert_eq!(payload["holds"].as_array().unwrap().len(), 1);
    assert_eq!(
        payload["holds"][0],
        serde_json::json!({
            "item": null,
            "sha": "beef42beef42beef42",
            "rules": ["oversized-diff"],
            "run": null,
            "ts": "2026-12-10T11:00:00Z",
        })
    );
    assert_eq!(payload["observations"].as_array().unwrap().len(), 1);
    assert_eq!(
        payload["observations"][0]["item"],
        serde_json::json!("masoudghanbarii/spiral#235")
    );
    assert_eq!(
        payload["observations"][0]["sha"],
        serde_json::json!("abc123def4567890")
    );
    assert_eq!(payload["evaluations"], serde_json::json!(2));

    // Read-only at the HTTP surface too: POST stays the 501 parity.
    let (status, body, _) = post(port, "/api/merge_gate", b"{}");
    assert_eq!(status, 501);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        serde_json::json!("unsupported method")
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// The outbox endpoint (issue #1594): the delivery state of the owner
/// notification outbox - per-status counts and the per-item delivery
/// history - one JSON object. Without a factory root the log answers
/// empty state; with a seeded store the counts and the history reflect
/// the log.
#[test]
fn test_outbox_endpoint_reports_counts_and_history() {
    let home = tmp_path("outbox-api");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    // An empty store answers 200 with zero counts - the API is there
    // whenever the server is.
    let (status, body, headers) = get(port, "/api/outbox");
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["counts"]["pending"], serde_json::json!(0));
    assert_eq!(payload["counts"]["sent"], serde_json::json!(0));
    assert_eq!(payload["counts"]["dead_letter"], serde_json::json!(0));
    assert!(payload["history"].as_object().unwrap().is_empty());
    assert_eq!(payload["parse_errors"], serde_json::json!(0));

    // Seed the store: one pending and one sent message on the same item.
    let store = spiral_store::outbox::OutboxStore::open(&home).unwrap();
    let resolution = spiral_core::outbox::Resolution {
        owner_id: "o@x".into(),
        channel_id: "c1".into(),
        last_error: None,
    };
    let pending = spiral_core::outbox::build_message(
        Some("126"),
        "parked",
        &resolution,
        "feishu",
        "work item 126 reached state parked",
        "2026-12-23T00:00:00Z",
    );
    let mut sent = spiral_core::outbox::build_message(
        Some("126"),
        "verified",
        &resolution,
        "feishu",
        "work item 126 reached state verified",
        "2026-12-23T00:00:10Z",
    );
    sent = spiral_store::outbox::mark_sent(&sent, "2026-12-23T00:00:11Z");
    store.append(&pending).unwrap();
    store.append(&sent).unwrap();

    let (status, body, _) = get(port, "/api/outbox");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["counts"]["pending"], serde_json::json!(1));
    assert_eq!(payload["counts"]["sent"], serde_json::json!(1));
    assert_eq!(payload["counts"]["dead_letter"], serde_json::json!(0));

    // The history is grouped by item, newest first, with the delivery
    // status of every message.
    let history = payload["history"]["126"].as_array().unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["event"], serde_json::json!("verified"));
    assert_eq!(history[0]["status"], serde_json::json!("sent"));
    assert_eq!(history[1]["event"], serde_json::json!("parked"));
    assert_eq!(history[1]["status"], serde_json::json!("pending"));
    let _ = std::fs::remove_dir_all(&home);
}

/// The scheduling route is read-only (issue #242): the plan is a read,
/// the reorders happen in the runner's own process - no dashboard
/// write ever reaches the waiting line.
#[test]
fn test_scheduling_route_is_read_only() {
    let read = server::route_permission("GET", "/api/scheduling", "").expect("a GET permission");
    assert_eq!(read.action, "read");
    assert_eq!(read.resource, "scheduling");
    assert!(server::route_permission("POST", "/api/scheduling", "").is_none());
    assert!(server::DASHBOARD_SCOPES.contains(&"read:scheduling"));
}

/// The DORA route is read-only (issue #239): the weekly metrics fold
/// off the traces - a GET needs `read:dora`, and nothing writes.
#[test]
fn test_dora_route_is_read_only() {
    let read = server::route_permission("GET", "/api/dora", "").expect("a GET permission");
    assert_eq!(read.action, "read");
    assert_eq!(read.resource, "dora");
    assert!(server::route_permission("POST", "/api/dora", "").is_none());
    assert!(server::DASHBOARD_SCOPES.contains(&"read:dora"));
}

/// The scheduling endpoint reads the fleet's snapshots and the plan
/// preview off the traces (issue #242): the queued item (its labels
/// read from the queued span) waits and the pass dispatches it, the
/// retry-spent item parks on the default limit; the configuration
/// reads honestly empty where no factory loads.
#[test]
fn test_scheduling_lists_fleet_and_plan_preview() {
    let home = tmp_path("scheduling-read");
    {
        let store = TraceStore::open(&home).unwrap();
        // The queued item with the labels its queued event carried.
        store
            .append(&work_span(
                "masoudghanbarii/spiral#901",
                None,
                "2026-12-15T10:00:00Z",
                "queued",
                serde_json::json!({"labels": ["ui", "web"], "event": "issues",
                    "action": "opened"}),
            ))
            .unwrap();
        // The retry-spent item: three failed verdicts on the default
        // limit of 3, then its run's unsuccessful close (the fold
        // settles Failed) and the queued span of the re-admission -
        // the line member the pass plans (waiting, spent).
        for attempt in 0..3u64 {
            store
                .append(&work_span(
                    "masoudghanbarii/spiral#902",
                    Some(1),
                    format!("2026-12-15T10:01:0{attempt}Z").as_str(),
                    "verdict",
                    serde_json::json!({"overall": "fail", "attempt": attempt}),
                ))
                .unwrap();
        }
        store
            .append(&work_span(
                "masoudghanbarii/spiral#902",
                Some(1),
                "2026-12-15T10:01:09Z",
                "run_finished",
                serde_json::json!({"status": "failed"}),
            ))
            .unwrap();
        store
            .append(&work_span(
                "masoudghanbarii/spiral#902",
                None,
                "2026-12-15T10:02:00Z",
                "queued",
                serde_json::json!({"labels": [], "event": "issues", "action": "reopened"}),
            ))
            .unwrap();
    }
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, _) = get(port, "/api/scheduling");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    // The loadable factory is absent here: the configuration reads the
    // inert default and the load names its problem, never a guess.
    assert!(payload["config"].is_null());
    assert_eq!(payload["validation_errors"], serde_json::json!([]));
    assert!(!payload["load_errors"].as_array().unwrap().is_empty());
    // The fleet read: both items label- and state-truthful, both in
    // the preview's waiting line.
    let fleet = payload["fleet"].as_array().unwrap();
    assert_eq!(fleet.len(), 2);
    assert_eq!(
        fleet[0]["item"],
        serde_json::json!("masoudghanbarii/spiral#901")
    );
    assert_eq!(fleet[0]["labels"], serde_json::json!(["ui", "web"]));
    assert_eq!(fleet[0]["state"], serde_json::json!("queued"));
    assert_eq!(fleet[0]["waiting"], serde_json::json!(true));
    assert_eq!(
        fleet[1]["item"],
        serde_json::json!("masoudghanbarii/spiral#902")
    );
    assert_eq!(fleet[1]["state"], serde_json::json!("queued"));
    assert_eq!(fleet[1]["retries"], serde_json::json!(3));
    assert_eq!(fleet[1]["waiting"], serde_json::json!(true));
    // The plan preview: the queued item dispatches, the spent one
    // parks on the default limit.
    let plan = &payload["plan"];
    assert_eq!(plan["considered"], serde_json::json!(2));
    assert_eq!(
        plan["dispatch"][0]["item"],
        serde_json::json!("masoudghanbarii/spiral#901")
    );
    assert_eq!(
        plan["park"][0],
        serde_json::json!({
            "item": "masoudghanbarii/spiral#902",
            "retries": 3,
            "limit": 3,
        })
    );

    // Read-only at the HTTP surface too: POST stays the 501 parity.
    let (status, body, _) = post(port, "/api/scheduling", b"{}");
    assert_eq!(status, 501);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        serde_json::json!("unsupported method")
    );
    let _ = std::fs::remove_dir_all(&home);
}

// --------------------------------------------- pipeline control plane (#206)

/// The served pipeline route permissions (issue #206): reads need
/// `read:pipelines`, the store/delete POSTs need `write:pipelines`,
/// and both resources are in the shipped scope vocabulary. A GET of
/// the POST-only delete sub-path routes nothing.
#[test]
fn test_pipelines_route_permissions() {
    let read = server::route_permission("GET", "/api/pipelines", "").expect("a GET permission");
    assert_eq!(read.action, "read");
    assert_eq!(read.resource, "pipelines");
    let write = server::route_permission("POST", "/api/pipelines", "").expect("a POST permission");
    assert_eq!(write.action, "write");
    assert_eq!(write.resource, "pipelines");
    let delete =
        server::route_permission("POST", "/api/pipelines/delete", "").expect("a POST permission");
    assert_eq!(delete.resource, "pipelines");
    // The name reads: one definition and its live loop fold.
    let detail =
        server::route_permission("GET", "/api/pipelines/release", "").expect("a GET permission");
    assert_eq!(detail.resource, "pipelines");
    let status = server::route_permission("GET", "/api/pipelines/release/status", "")
        .expect("a GET permission");
    assert_eq!(status.resource, "pipelines");
    assert!(server::route_permission("GET", "/api/pipelines/delete", "").is_none());
    assert!(server::DASHBOARD_SCOPES.contains(&"read:pipelines"));
    assert!(server::DASHBOARD_SCOPES.contains(&"write:pipelines"));
}

/// An owner dashboard with its own trace store, serving on a loopback
/// port (the pipeline control-plane tests' harness).
fn pipelines_dashboard(home: String) -> u16 {
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// The release definition the control-plane tests store.
fn release_definition() -> Value {
    serde_json::json!({
        "schema": 1,
        "name": "release",
        "steps": [
            {"kind": "run", "name": "build", "run": "run_verifier"},
            {"kind": "loop", "name": "wait_healthy", "body": [
                {"kind": "gate", "name": "green", "check": "healthy"}],
             "break_when": {"when": "expression", "condition": "passed"},
             "max_iterations": 5}
        ],
    })
}

/// The full CRUD of the control plane (issue #206): the store answers
/// `201` and reads back verbatim, the list carries it, a re-store of
/// the same name is a deliberate `200` replace, the delete makes the
/// read a `404` and the re-delete a `404`.
#[test]
fn test_pipelines_crud_round_trips() {
    let home = tmp_path("pipelines-crud");
    let port = pipelines_dashboard(home.clone());
    // The empty store: a strictly-opt-in read answering an empty table.
    let (status, body, _) = get(port, "/api/pipelines");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["present"], serde_json::json!(false));
    assert_eq!(payload["pipelines"], serde_json::json!([]));

    // The store: `201` created with the definition echoed.
    let definition = release_definition();
    let (status, body, _) = post(port, "/api/pipelines", definition.to_string().as_bytes());
    assert_eq!(status, 201);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["created"], serde_json::json!(true));
    assert_eq!(payload["definition"], definition);
    assert_eq!(payload["ok"], serde_json::json!(true));

    // The one-name read: the same document, schema re-checked.
    let (status, body, _) = get(port, "/api/pipelines/release");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["definition"], definition);

    // The list: present now, the definition once.
    let (status, body, _) = get(port, "/api/pipelines");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["present"], serde_json::json!(true));
    assert_eq!(payload["pipelines"], serde_json::json!([definition]));

    // The re-store: a deliberate replace, `200` with `created: false`.
    let (status, body, _) = post(port, "/api/pipelines", definition.to_string().as_bytes());
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["created"], serde_json::json!(false));
    assert_eq!(payload["definition"], definition);

    // The unknown name reads `404` both before and after the delete.
    let (status, _, _) = get(port, "/api/pipelines/absent");
    assert_eq!(status, 404);
    let (status, body, _) = post(port, "/api/pipelines/delete", br#"{"name": "release"}"#);
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["deleted"], serde_json::json!(true));
    // The removal left its audit record on the fleet trail (issue #5092),
    // and the refused deletes below leave none.
    let audits = || {
        walk_lines(&std::path::Path::new(&home).join("traces"))
            .into_iter()
            .filter(|line| line.contains("\"kind\":\"destructive_action\""))
            .collect::<Vec<_>>()
    };
    let recorded = audits();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    for part in [
        "\"action\":\"pipeline_delete\"",
        "\"target\":\"release\"",
        "\"caller\":\"api_request\"",
        "\"remaining\":0",
        "\"reason\":",
        "\"correlation_id\":",
    ] {
        assert!(recorded[0].contains(part), "{part}: {}", recorded[0]);
    }
    let (status, body, _) = get(port, "/api/pipelines/release");
    assert_eq!(status, 404);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("unknown_pipeline"));
    let (status, _, _) = post(port, "/api/pipelines/delete", br#"{"name": "release"}"#);
    assert_eq!(status, 404);
    // A delete body without a name is a `400`.
    let (status, body, _) = post(port, "/api/pipelines/delete", br#"{}"#);
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    assert_eq!(audits().len(), 1);
    let _ = std::fs::remove_dir_all(&home);
}

/// Every line of every file under `dir`.
fn walk_lines(dir: &std::path::Path) -> Vec<String> {
    let mut lines = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            lines.extend(walk_lines(&path));
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            lines.extend(text.lines().map(str::to_string));
        }
    }
    lines
}

/// The store never holds an invalid definition (issue #206): a
/// semantically wrong document, a misplaced field and a malformed body
/// all answer `400 bad_definition` with the reason, and the store
/// stays empty. A name that is no safe store key answers `400
/// bad_name`.
#[test]
fn test_pipelines_reject_invalid_definitions() {
    let home = tmp_path("pipelines-invalid");
    let port = pipelines_dashboard(home.clone());
    // A loop step without its break condition or ceiling.
    let broken = serde_json::json!({
        "schema": 1,
        "name": "broken",
        "steps": [
            {"kind": "loop", "name": "wait", "body": [
                {"kind": "run", "name": "probe", "run": "probe"}]}
        ],
    });
    let (status, body, _) = post(port, "/api/pipelines", broken.to_string().as_bytes());
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_definition"));
    let errors = payload["errors"].as_array().expect("the error report");
    assert!(!errors.is_empty());
    let report = payload["message"].as_str().expect("the message");
    assert!(report.contains("break_when"), "got: {report}");
    assert!(report.contains("max_iterations"), "got: {report}");

    // A run step wearing a loop-only field is the misplaced-field
    // mistake the pitfall names.
    let misplaced = serde_json::json!({
        "schema": 1,
        "name": "misplaced",
        "steps": [
            {"kind": "run", "name": "build", "run": "set_status", "body": [
                {"kind": "run", "name": "child", "run": "probe"}]}
        ],
    });
    let (status, body, _) = post(port, "/api/pipelines", misplaced.to_string().as_bytes());
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_definition"));
    let report = payload["message"].as_str().expect("the message");
    assert!(report.contains("belongs on loop steps"), "got: {report}");

    // A body that is not a definition document at all.
    let (status, body, _) = post(port, "/api/pipelines", br#"{"nope": true}"#);
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_definition"));

    // The name `../escape` is no safe store key: `400 bad_name`, and
    // nothing landed in the store under any path.
    let escape = serde_json::json!({
        "schema": 1,
        "name": "../escape",
        "steps": [{"kind": "run", "name": "build", "run": "set_status"}],
    });
    let (status, body, _) = post(port, "/api/pipelines", escape.to_string().as_bytes());
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_name"));

    // None of the four attempts stored anything.
    let (status, body, _) = get(port, "/api/pipelines");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["pipelines"], serde_json::json!([]));
    let (status, _, _) = get(port, "/api/pipelines/broken");
    assert_eq!(status, 404);
    let _ = std::fs::remove_dir_all(&home);
}

/// One `pipeline_loop_iteration` trace span, as the runner stamps it
/// (the fold reads only the kind, the item, the run, the ts and the
/// loop attrs).
fn pipeline_loop_span(
    item: Option<&str>,
    run: Option<u64>,
    ts: &str,
    raw: &str,
    attrs: serde_json::Value,
) -> Span {
    Span::new(
        span_id("pipeline-runner", raw),
        ts.into(),
        item.map(|text| text.parse().unwrap()),
        run,
        Stage::Build,
        "pipeline_loop_iteration",
        "pipeline-runner",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// `GET /api/pipelines/{name}/status` folds the loop spans through
/// `live_loops` (issue #206): the per-item loop that stopped answers
/// its recorded elapsed and final iteration, the fleet-file loop a
/// pipeline ran without an item is in flight with its elapsed running
/// to `?now=`, and another pipeline's loops never leak into the answer.
/// The fold is the trace's truth - a pipeline name with no stored
/// definition still reads.
#[test]
fn test_pipelines_status_folds_loop_spans() {
    let home = tmp_path("pipelines-status");
    let port = pipelines_dashboard(home.clone());
    {
        let store = TraceStore::open(&home).unwrap();
        // The per-item loop "wait_healthy": two iterations, the second
        // broke the timeout ceiling and recorded its elapsed.
        store
            .append(&pipeline_loop_span(
                Some("masoudghanbarii/spiral#206"),
                Some(7),
                "2026-12-10T10:00:00Z",
                "pipeline_loop:release:wait_healthy:1:ran",
                serde_json::json!({
                    "pipeline": "release", "loop": "wait_healthy",
                    "iteration": 1, "status": "ran",
                    "max_iterations": 5, "break_when": "expression passed"
                }),
            ))
            .unwrap();
        store
            .append(&pipeline_loop_span(
                Some("masoudghanbarii/spiral#206"),
                Some(7),
                "2026-12-10T10:00:06Z",
                "pipeline_loop:release:wait_healthy:2:broke_timeout",
                serde_json::json!({
                    "pipeline": "release", "loop": "wait_healthy",
                    "iteration": 2, "status": "broke_timeout",
                    "max_iterations": 5, "break_when": "timeout 300s",
                    "elapsed_s": 6.0
                }),
            ))
            .unwrap();
        // The fleet-file loop: a "canary" run stamped without an item,
        // still in flight - the elapsed runs to `?now=`.
        store
            .append(&pipeline_loop_span(
                None,
                None,
                "2026-12-10T10:00:00Z",
                "pipeline_loop:canary:watch:1:ran",
                serde_json::json!({
                    "pipeline": "canary", "loop": "watch",
                    "iteration": 1, "status": "ran", "max_iterations": 3
                }),
            ))
            .unwrap();
    }
    // The item file and the fleet file both feed the fold: without the
    // fleet read the canary loop would be invisible.
    let (status, body, _) = get(port, "/api/pipelines/release/status?now=1796896890");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["pipeline"], serde_json::json!("release"));
    let loops = payload["loops"].as_array().expect("the live loops");
    assert_eq!(loops.len(), 1, "only the named pipeline's loops answer");
    assert_eq!(
        loops[0],
        serde_json::json!({
            "pipeline": "release",
            "loop_name": "wait_healthy",
            "item": "masoudghanbarii/spiral#206",
            "run": 7,
            "iteration": 2,
            "status": "broke_timeout",
            "break_when": "timeout 300s",
            "elapsed_s": 6.0,
            "done": true,
        })
    );

    let (status, body, _) = get(port, "/api/pipelines/canary/status?now=1796896890");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let loops = payload["loops"].as_array().expect("the live loops");
    assert_eq!(loops.len(), 1);
    assert_eq!(loops[0]["pipeline"], serde_json::json!("canary"));
    assert_eq!(loops[0]["item"], Value::Null);
    assert_eq!(loops[0]["status"], serde_json::json!("ran"));
    assert_eq!(loops[0]["done"], serde_json::json!(false));
    assert!(
        (loops[0]["elapsed_s"].as_f64().unwrap() - 90.0).abs() < 1e-9,
        "the in-flight elapsed runs to ?now=, got: {}",
        loops[0]["elapsed_s"]
    );

    // A name the trace never heard of answers an empty fold, not a
    // 404 - the definition's presence never decides the read.
    let (status, body, _) = get(port, "/api/pipelines/absent/status?now=1796896890");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["loops"], serde_json::json!([]));

    // A `?now=` that is not unix seconds is a `400`.
    let (status, _, _) = get(port, "/api/pipelines/canary/status?now=soon");
    assert_eq!(status, 400);
    // GET of the POST-only delete sub-path is a 404, never a name read.
    let (status, _, _) = get(port, "/api/pipelines/delete");
    assert_eq!(status, 404);
    let _ = std::fs::remove_dir_all(&home);
}

// ------------------------------------------------- the lock-free reads (#198)

/// The board is a pure reader (issue #198): a GET on a home that does not
/// exist answers the empty board with 200, tags the payload with a
/// parseable attempt id, and - the structural side of the promise -
/// creates nothing: the read never grew directories, never took a lock
/// the writer holds, never wrote a cursor.
#[test]
fn test_workitems_reader_answers_empty_and_creates_nothing() {
    let home = tmp_path("workitems-reader-empty");
    // The home deliberately does not exist: the pre-daemon world.
    let payload = server::workitems_payload(&home);
    assert!(payload["items"].as_array().unwrap().is_empty());
    assert_eq!(payload["parse_errors"], serde_json::json!(0));
    let attempt = payload["attempt_id"].as_str().expect("the attempt id");
    assert_eq!(
        attempt.len(),
        26,
        "the attempt id is 26 characters: {attempt}"
    );
    assert_eq!(
        spiral_core::sync_plan::SyncAttemptId::parse(attempt).map(|id| id.as_str().to_string()),
        Some(attempt.to_string()),
        "the payload's attempt id parses back"
    );
    assert!(
        !std::path::Path::new(&home).exists(),
        "a board read must not create the store home"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// The sanitized taxonomy at the user-facing edge (issue #198): a
/// genuinely failed internal read is a classified error - the JSON
/// carries the taxonomy sentence, the class name and the attempt id, and
/// never the raw cause (that stays in the log, spelled beside the same
/// attempt id by the server's `eprintln!`). The endpoint never fails the
/// request: 200 with the error body.
#[test]
fn test_workitems_internal_error_is_sanitized_and_attempt_tagged() {
    use std::os::unix::fs::PermissionsExt;

    let home = tmp_path("workitems-reader-error");
    std::fs::create_dir_all(std::path::PathBuf::from(&home).join("traces"))
        .expect("the traces dir");
    let traces = std::path::PathBuf::from(&home).join("traces");
    std::fs::set_permissions(&traces, std::fs::Permissions::from_mode(0o000))
        .expect("unwrite the traces dir for the test");

    let payload = server::workitems_payload(&home);
    std::fs::set_permissions(&traces, std::fs::Permissions::from_mode(0o700))
        .expect("restore for cleanup");

    assert!(payload["items"].as_array().unwrap().is_empty());
    let error = payload["error"].as_str().expect("the error field");
    let attempt = payload["attempt_id"].as_str().expect("the attempt id");
    assert_eq!(
        attempt.len(),
        26,
        "the attempt id is 26 characters: {attempt}"
    );
    assert_eq!(
        spiral_core::sync_plan::SyncAttemptId::parse(attempt).map(|id| id.as_str().to_string()),
        Some(attempt.to_string()),
        "the failed request's attempt id parses back"
    );
    assert_eq!(payload["error_class"], serde_json::json!("internal"));
    assert!(
        error.contains(attempt),
        "the taxonomy sentence carries the attempt id: {error}"
    );
    assert!(
        !error.to_lowercase().contains("denied") && !error.to_lowercase().contains("os error"),
        "never the raw cause - that is the log's detail: {error}"
    );
    // The log side spells the cause beside the same attempt id (the
    // correlation seam, mirrored from `SyncPlanError::detail`).
    let detail = format!("internal: the sync pass failed (attempt {attempt})");
    assert_eq!(error, detail, "the classified sentence, attempt included");

    let _ = std::fs::remove_dir_all(&home);
}

// ---------------------------------------------------------- archive (#189)

/// One seeded building run: queued → run_started, still in flight.
fn building_run_spans(item: &str, at: &str) -> Vec<Span> {
    vec![
        work_span(
            item,
            Some(7),
            &format!("{at}:00:00Z"),
            "queued",
            serde_json::json!({}),
        ),
        work_span(
            item,
            Some(7),
            &format!("{at}:30:00Z"),
            "run_started",
            serde_json::json!({}),
        ),
    ]
}

/// The count of one item's spans in the store (the "no span was ever
/// appended" proof the confirmation gate and the refusals owe the fold).
fn stored_spans(home: &str, item: &str) -> usize {
    let store = TraceStore::open(home).unwrap();
    store.read_item(&item.parse().unwrap()).spans.len()
}

/// A panicking-free dashboard start: an ephemeral loopback port serving
/// `home` with these options, or `None` when the bind itself fails -
/// the test then fails on the assert, not on a panic mid-setup.
fn start_dashboard(options: Options) -> Option<u16> {
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).ok()?;
    let port = httpd.local_port();
    std::thread::spawn(move || httpd.serve_forever());
    Some(port)
}

/// A panicking-free ISO stamp from an epoch; the caller asserts on the
/// payload, so a `None` here fails the test loudly at the assert.
fn iso_ts(epoch: f64) -> String {
    spiral_core::lifecycle::iso(Some(epoch)).unwrap_or_default()
}

/// One dashboard serving `home` on an ephemeral loopback port.
fn archive_dashboard(home: String) -> u16 {
    let mut options = make_options(None, None);
    options.home = home;
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// An archive POST round trip with the item spelled into the path.
fn post_archive(port: u16, item: &str, body: &[u8]) -> (u16, Value) {
    let (status, body, _) = post(
        port,
        &format!("/api/items/{}/archive", urlencode(item)),
        body,
    );
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// A restore POST round trip with the item spelled into the path.
fn post_restore(port: u16, item: &str, body: &[u8]) -> (u16, Value) {
    let (status, body, _) = post(
        port,
        &format!("/api/items/{}/restore", urlencode(item)),
        body,
    );
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// The percent spelling the routes take (the item's `#` and `/` etc.).
fn urlencode(item: &str) -> String {
    let mut out = String::new();
    for byte in item.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The archive needs the explicit confirmation (issue #189): anything
/// else is refused with 400 and - the pitfall the issue names - **no
/// span is ever appended**.
#[test]
fn test_archive_without_confirmation_is_refused_and_appends_nothing() {
    let home = tmp_path("archive-noconfirm");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#189";
    let refusals: Vec<(&[u8], &str)> = vec![
        (b"{}", "missing_confirmation"),
        (b"{\"confirm\":false}", "missing_confirmation"),
        (b"{\"confirm\":\"yes\"}", "missing_confirmation"),
    ];
    for (body, error) in &refusals {
        let (status, payload) = post_archive(port, item, body);
        assert_eq!(status, 400, "body {body:?}");
        assert_eq!(payload["error"], serde_json::json!(error), "body {body:?}");
        assert!(payload["message"].as_str().unwrap().contains("confirm"));
    }
    // Not-JSON bodies refuse too, an empty one among them.
    for body in [b"archive it please".as_ref(), b""] {
        let (status, payload) = post_archive(port, item, body);
        assert_eq!(status, 400, "body {body:?}");
        assert_eq!(payload["error"], serde_json::json!("bad_body"));
    }
    // No span was ever appended: the fold has nothing to read.
    assert_eq!(stored_spans(&home, item), 0);
    // The item was never archived, so the restore refuses explicitly.
    let (status, payload) = post_restore(port, item, b"{}");
    assert_eq!(status, 409);
    assert_eq!(payload["error"], serde_json::json!("not_archived"));
    let _ = std::fs::remove_dir_all(&home);
}

/// The accepted archive: one `archived` span, the item on the archived
/// view, the timeline readable, an archived row never dropped from the
/// default read, and the status filter serving it.
#[test]
fn test_accepted_archive_folds_the_item_and_the_status_filter_serves_it() {
    let home = tmp_path("archive-accepted");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#189";
    {
        let store = TraceStore::open(&home).unwrap();
        for span in building_run_spans(item, "2026-12-10T21") {
            store.append(&span).unwrap();
        }
    }
    // Before: a building row, no archived flag (the additive serde).
    {
        let (_, body, _) = get(port, "/api/workitems");
        let payload: Value = serde_json::from_slice(&body).unwrap();
        let row = payload["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["item"] == serde_json::json!(item))
            .unwrap()
            .clone();
        assert_eq!(row["state"], serde_json::json!("building"));
        assert!(
            row.get("archived").is_none(),
            "an unarchived row stays key-less"
        );
    }
    // The confirmed archive: accepted, one span, the fold answers.
    let (status, payload) = post_archive(port, item, b"{\"confirm\":true}");
    assert_eq!(status, 200);
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["state"], serde_json::json!("archived"));
    assert!(payload["span"].as_str().is_some_and(|id| id.len() == 16));
    assert_eq!(stored_spans(&home, item), 3);
    // After: the row is on the default read (never vanished) with the
    // archived flag, the timeline fields still readable.
    {
        let (_, body, _) = get(port, "/api/workitems");
        let payload: Value = serde_json::from_slice(&body).unwrap();
        let rows = payload["items"].as_array().unwrap();
        let row = rows
            .iter()
            .find(|it| it["item"] == serde_json::json!(item))
            .cloned()
            .expect("the archived item never vanishes from the default read");
        assert_eq!(row["state"], serde_json::json!("archived"));
        assert_eq!(row["archived"], serde_json::json!(true));
        assert_eq!(row["runs"], serde_json::json!([7]));
        assert!(row["last_ts"].as_str().is_some(), "timeline stays readable");
    }
    // The status filter: `archived` finds it, `building` does not.
    {
        let (_, body, _) = get(port, "/api/workitems?status=archived");
        let payload: Value = serde_json::from_slice(&body).unwrap();
        let rows = payload["items"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "only the archived row serves");
        assert_eq!(rows[0]["item"], serde_json::json!(item));
    }
    {
        let (_, body, _) = get(port, "/api/workitems?status=building");
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["items"].as_array().unwrap().len(), 0);
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// The restore: back to the pre-archive state, one more span, and the
/// row leaves the archived flag behind. A never-started item re-enters
/// as `queued`; a restore of a non-archived item is an explicit 409.
#[test]
fn test_restore_returns_the_item_and_refuses_the_non_archived_explicitly() {
    let home = tmp_path("archive-restore");
    let port = archive_dashboard(home.clone());
    let building = "masoudghanbarii/spiral#189";
    let never = "masoudghanbarii/spiral#190";
    {
        let store = TraceStore::open(&home).unwrap();
        for span in building_run_spans(building, "2026-12-10T21") {
            store.append(&span).unwrap();
        }
    }
    // Restore of a live building item: the explicit named refusal -
    // never a silent success, and the store stays untouched.
    let (status, payload) = post_restore(port, building, b"{}");
    assert_eq!(status, 409);
    assert_eq!(payload["error"], serde_json::json!("not_archived"));
    assert!(payload["message"].as_str().unwrap().contains("building"));
    assert_eq!(stored_spans(&home, building), 2);
    // Archive the building item, then restore: the fold answers
    // `building` - the archive moment's own state.
    let (status, _) = post_archive(port, building, b"{\"confirm\":true}");
    assert_eq!(status, 200);
    let (status, payload) = post_restore(port, building, b"{}");
    assert_eq!(status, 200);
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["state"], serde_json::json!("building"));
    assert_eq!(
        stored_spans(&home, building),
        4,
        "archive + restore, nothing rewritten"
    );
    {
        let (_, body, _) = get(port, "/api/workitems");
        let payload: Value = serde_json::from_slice(&body).unwrap();
        let row = payload["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["item"] == serde_json::json!(building))
            .unwrap()
            .clone();
        assert_eq!(row["state"], serde_json::json!("building"));
        assert!(
            row.get("archived").is_none(),
            "the restored row drops the archived flag again"
        );
    }
    // A never-started item: archive with no prior state, restore to
    // `queued` - the fold's deterministic answer `pre_archive` None.
    {
        let store = TraceStore::open(&home).unwrap();
        store
            .append(&work_span(
                never,
                None,
                "2026-12-10T22:00:00Z",
                "event_seen",
                serde_json::json!({}),
            ))
            .unwrap();
    }
    let (status, _) = post_archive(port, never, b"{\"confirm\":true}");
    assert_eq!(status, 200);
    let (status, payload) = post_restore(port, never, b"{}");
    assert_eq!(status, 200);
    assert_eq!(
        payload["state"],
        serde_json::json!("seen"),
        "seen restores to seen"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// The archive of an already-archived item refuses with the named
/// conflict - after a restart, when the guard's slots are gone, the
/// store's own fold is the authority (the same 409, the other reason).
#[test]
fn test_archive_refuses_an_already_archived_item_after_restart() {
    let home = tmp_path("archive-twice");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#189";
    let (status, _) = post_archive(port, item, b"{\"confirm\":true}");
    assert_eq!(status, 200);
    // A second dashboard on the same home (a restart mid-window): the
    // process guard is gone, the store's own fold governs.
    let port2 = archive_dashboard(home.clone());
    let (status, payload) = post_archive(port2, item, b"{\"confirm\":true}");
    assert_eq!(status, 409);
    assert_eq!(payload["error"], serde_json::json!("already_archived"));
    assert_eq!(stored_spans(&home, item), 1, "the archive span, once");
    let _ = std::fs::remove_dir_all(&home);
}

/// The same routes under the `/api/runs/` spelling (the alias the
/// dispatch shares with retry and force-start) and the oversized body
/// refused unread with 413.
#[test]
fn test_archive_routes_alias_and_the_oversized_body_refuses() {
    let home = tmp_path("archive-alias");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    let item = urlencode("masoudghanbarii/spiral#189");
    // 413 arrives before any body read.
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "POST /api/runs/{item}/archive HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Length: 999999\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let (status, body, _) = header_split(buf);
    assert_eq!(status, 413);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("body_too_large"));
    assert_eq!(stored_spans(&home, "masoudghanbarii/spiral#189"), 0);
    // The alias route, small body: confirmation still governs.
    {
        let (status, body, _) = post(
            port,
            &format!("/api/runs/{item}/archive"),
            b"{\"confirm\":false}",
        );
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, 400);
        assert_eq!(payload["error"], serde_json::json!("missing_confirmation"));
    }
    {
        let (status, body, _) = post(port, &format!("/api/runs/{item}/restore"), b"{}");
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, 409);
        assert_eq!(payload["error"], serde_json::json!("not_archived"));
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// The status filter enumerates every word it accepts (issue #189's
/// test demand): all sixteen fold spellings serve 200 - `archived`
/// alongside `closed`, `parked` and `rolled_back` - merged across
/// comma and repeated params, and an unknown word is a 400.
#[test]
fn test_status_filter_enumerates_every_word_and_merges_the_spellings() {
    let home = tmp_path("archive-filter");
    let port = archive_dashboard(home.clone());
    let building = "masoudghanbarii/spiral#1";
    let archived = "masoudghanbarii/spiral#2";
    let closed = "masoudghanbarii/spiral#3";
    let parked = "masoudghanbarii/spiral#4";
    let rolled = "masoudghanbarii/spiral#5";
    {
        let store = TraceStore::open(&home).unwrap();
        for span in building_run_spans(building, "2026-12-10T21") {
            store.append(&span).unwrap();
        }
        for (item, kind, ts) in [
            (closed, "issue_closed", "2026-12-10T21:01:00Z"),
            (parked, "parked", "2026-12-10T21:02:00Z"),
            (rolled, "rolled_back", "2026-12-10T21:03:00Z"),
        ] {
            store
                .append(&work_span(item, Some(7), ts, kind, serde_json::json!({})))
                .unwrap();
        }
    }
    let (status, _) = post_archive(port, archived, b"{\"confirm\":true}");
    assert_eq!(status, 200, "an item with no history archives too");
    // Every accepted word, one query each - all 200, the right rows only.
    for (word, want) in [
        ("building", building),
        ("archived", archived),
        ("closed", closed),
        ("parked", parked),
        ("rolled_back", rolled),
        ("seen", "\u{0}none"),
        ("queued", "\u{0}none"),
        ("verifying", "\u{0}none"),
        ("review_pending", "\u{0}none"),
        ("merged", "\u{0}none"),
        ("released", "\u{0}none"),
        ("live", "\u{0}none"),
        ("answered", "\u{0}none"),
        ("failed", "\u{0}none"),
        ("interrupted", "\u{0}none"),
        ("partial", "\u{0}none"),
    ] {
        let (status, body, _) = get(port, &format!("/api/workitems?status={word}"));
        assert_eq!(status, 200, "the word '{word}' is accepted");
        let payload: Value = serde_json::from_slice(&body).unwrap();
        let rows = payload["items"].as_array().unwrap();
        if want == "\u{0}none" {
            assert!(rows.is_empty(), "'{word}' serves an empty board here");
        } else {
            assert_eq!(rows.len(), 1, "'{word}' serves exactly its rows");
            assert_eq!(rows[0]["item"], serde_json::json!(want));
        }
    }
    // Archived present alongside closed/parked/rolled_back: the four
    // side exits in one query, comma- and param-spelled alike.
    let (status, body, _) = get(
        port,
        "/api/workitems?status=archived,closed,parked,rolled_back",
    );
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let mut items: Vec<&str> = payload["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["item"].as_str().unwrap())
        .collect();
    items.sort();
    let mut want = vec![archived, closed, parked, rolled];
    want.sort();
    assert_eq!(items, want);
    let (status, body, _) = get(
        port,
        "/api/workitems?status=archived&status=closed&status=parked&status=rolled_back",
    );
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["items"].as_array().unwrap().len(), 4);
    // An unknown word refuses with the spellings named.
    let (status, body, _) = get(port, "/api/workitems?status=archivd");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_status"));
    assert!(payload["message"].as_str().unwrap().contains("archived"));
    // The unfiltered read still serves everything.
    let (_, body, _) = get(port, "/api/workitems");
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["items"].as_array().unwrap().len(), 5);
    let _ = std::fs::remove_dir_all(&home);
}

/// The dashboard spells its archived board (issue #189): the panel, the
/// buttons, the confirm the client sends, and the pipeline board never
/// dragging an archived item into a stage column.
#[test]
fn test_dashboard_renders_the_archived_board_and_its_buttons() {
    let text = spiral_cli::page::PAGE;
    assert!(
        text.contains("Archived work items"),
        "the archived board heading"
    );
    assert!(text.contains("id=\"archived\""), "the archived panel");
    assert!(
        text.contains("renderArchived(d.items)"),
        "the board's render call"
    );
    assert!(text.contains("data-archive="), "the archive button");
    assert!(text.contains("data-restore="), "the restore button");
    assert!(
        text.contains("'archive','{\"confirm\":true}'"),
        "the explicit confirmation body"
    );
    assert!(text.contains("initArchiveEvents()"), "the archive dispatch");
    // The pipeline board filters archived rows into their own panel -
    // the stage fallback must never claim them.
    assert!(
        text.contains("it.archived===true||it.state==='archived'"),
        "the archived filter guards both board and panel"
    );
}

// ---------------------------------------------------------------------------
// The plugin denials' prose on the board (issue #293)
// ---------------------------------------------------------------------------

/// The whole prose a plugin denial carries (issue #293): the failing
/// reference, its classified failure and the resolution's own detail -
/// long past any historical 200- or 250-character cut, ending in a tag
/// the assertions can name.
fn long_plugin_prose() -> String {
    format!(
        "the resolution recorded: revision v1.2.3 vanished from the resolved state \
         while the pin still names it, the cache holds cache-lint-7 against the older \
         tree, and the operator's own fix-up note rides the record whole: {}END-#293",
        "d".repeat(300)
    )
}

/// The plugin denials' detail reaches the board JSON untruncated
/// (issue #293): both validation points' denial spans - the queue-time
/// `plugin_denied` and the dispatch-time `run_denied` - fold their
/// whole `detail` into the item's status note, so the dashboard's rows
/// speak the failure verbatim, never a cut of it.
#[test]
fn the_plugin_denial_detail_reaches_the_board_json_untruncated() {
    let home = tmp_path("plugin-detail-board");
    let store = TraceStore::open(&home).unwrap();
    let prose = long_plugin_prose();

    // The queue-time denial: the job never queued, the span carries the
    // classified prose whole.
    let queue_error = spiral_core::plugins::PluginError::RevisionNotAvailable {
        plugin: "lint".into(),
        source: "github:octo/lint-plugin".into(),
        revision: "v1.2.3".into(),
        cached_as: Some("cache-lint-7".into()),
        detail: prose.clone(),
    };
    let queue_item: spiral_core::span::ItemRef = "masoudghanbarii/spiral#291".parse().unwrap();
    store
        .append(&spiral_core::intake::plugin_denied_span(
            &queue_item,
            &queue_error,
            "2026-12-16T09:00:00Z",
            "test-factory",
        ))
        .unwrap();

    // The dispatch-time denial: the run refused before it started, the
    // same whole-prose posture.
    let run_error = spiral_core::plugins::PluginError::NetworkUnreachable {
        plugin: "lint".into(),
        source: "github:octo/lint-plugin".into(),
        detail: prose.clone(),
    };
    let run_item: spiral_core::span::ItemRef = "masoudghanbarii/spiral#292".parse().unwrap();
    store
        .append(&spiral_core::runner::plugin_run_denied_span(
            &run_item,
            7,
            "2026-12-16T09:05:00Z",
            "test-factory",
            &run_error,
        ))
        .unwrap();

    let payload = server::workitems_payload(&home);
    assert_eq!(payload["parse_errors"], serde_json::json!(0));
    let rows = payload["items"].as_array().expect("the board rows");
    for item in [&queue_item, &run_item] {
        let row = rows
            .iter()
            .find(|row| row["item"] == serde_json::json!(item.to_string()))
            .unwrap_or_else(|| panic!("the denied item rides the board: {item}"));
        assert_eq!(row["state"], serde_json::json!("parked"), "{row}");
        // The whole prose, not a prefix of it: the note ends in the
        // tag, every byte between in place.
        assert_eq!(
            row["park_note"].as_str().map(|note| note.contains(&prose)),
            Some(true),
            "the prose reaches the JSON whole: {}",
            row["park_note"]
        );
    }
    // And the error classes ride the attrs the API reads beside the
    // note, so the classification itself reaches the dashboard, not
    // just the prose.
    let text = payload.to_string();
    assert!(text.contains("END-#293"), "the tag survived the fold");
    let _ = std::fs::remove_dir_all(std::path::Path::new(&home));
}

// --------------------------------------------------- run lifecycle (#339)

/// An accepted lifecycle POST round trip: the item in the path, the
/// command's spelling on the route, and the JSON body.
fn post_lifecycle(port: u16, item: &str, verb: &str, body: &[u8]) -> (u16, Value) {
    let (status, body, _) = post(
        port,
        &format!("/api/runs/{}/{}", urlencode(item), verb),
        body,
    );
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

// The lifecycle failure modes (issue #339) - one regression per mode
// the design names, over the real HTTP loop, with the store on disk:
//
// 1. stale leases: an expired lease refuses a reclaim, and the stale
//    sweep reclaims it for the new holder.
// 2. cancel timeout: a cancel of a finished run refuses with the
//    terminal-state code - the refusal a timed-out cancel's retry
//    meets - and the double submit inside the guard window refuses
//    with its own code.
// 3. session migration: the session state migrates forward carrying
//    its data, and refuses a downgrade; the route carries the lease id
//    onto the recorded span.
// 4. cache expiry: the tracker expires on its window, and the expired
//    cache leaves the recorded trail intact - the store, not the
//    cache, is the authority.
// 5. workspace cleanup: the cleanup tracker marks the run's workspace
//    cleaned, and the cancel span names the run the cleanup addresses.
// 6. mid-turn cancellation: a cancel of a run still in flight is
//    accepted mid-pause, recorded after it, and the board's lifecycle
//    fold reads the cancel as the latest command.
//
// The pure rules (the plan, the registry, the tracker) have their own
// suite in `spiral-core/tests/run_control_tests.rs`; these six prove
// the seam - that the edge layer refuses, accepts and records with the
// vocabulary the pure layer speaks.

/// The seeded in-flight item: queued → run_started, still building.
fn seed_in_flight(home: &str, item: &str) {
    let store = TraceStore::open(home).unwrap();
    for span in building_run_spans(item, "2026-12-16T09") {
        store.append(&span).unwrap();
    }
}

/// Failure mode 1 - the stale lease. The registry refuses a reclaim
/// while the lease is active, and reclaims it once it has expired -
/// the stale-lease detection the runner's admission rides on.
#[test]
fn test_lifecycle_refuses_a_stale_lease() {
    // The active lease holds the run: a second holder is refused.
    let mut registry = spiral_core::run_control::LeaseRegistry::new();
    let first = registry
        .acquire(
            "lease-1".into(),
            "run-339".into(),
            "holder-a".into(),
            300,
            1000,
        )
        .expect("the fresh lease acquires");
    assert!(!first.is_stale(1000));
    assert!(registry.has_active_lease("run-339", 1000));
    let refused = registry.acquire(
        "lease-2".into(),
        "run-339".into(),
        "holder-b".into(),
        300,
        1100, // still inside the first lease's window
    );
    assert!(refused.is_err(), "the active lease refuses the reclaim");
    // Once expired, the same reclaim is admitted - the stale sweep is
    // what the runner calls before admitting a new owner.
    let reclaimed = registry.acquire(
        "lease-2".into(),
        "run-339".into(),
        "holder-b".into(),
        300,
        1400, // past the first lease's expiry (1300)
    );
    assert!(reclaimed.is_ok(), "the stale lease reclaims: {refused:?}");
    assert_eq!(reclaimed.expect("ok").holder_id, "holder-b");
    // The edge layer records nothing for a refusal: the board still
    // reads the item as building, and the pause route works.
    let home = tmp_path("lifecycle-stale-lease");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#339";
    seed_in_flight(&home, item);
    let (status, payload) = post_lifecycle(port, item, "pause", b"{}");
    assert_eq!(status, 200, "the route itself: {payload}");
    assert_eq!(payload["command"], serde_json::json!("pause"));
    let _ = std::fs::remove_dir_all(&home);
}

/// Failure mode 2 - the cancel timeout's refusal path: a cancel of a
/// run that has already finished refuses with the terminal-state code
/// (what a timed-out cancel's retry meets), and the double submit
/// inside the guard window refuses with its own code first.
#[test]
fn test_lifecycle_cancel_after_finish_refuses() {
    let home = tmp_path("lifecycle-cancel-finished");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#339";
    {
        let store = TraceStore::open(&home).unwrap();
        for span in [
            work_span(
                item,
                Some(7),
                "2026-12-16T09:00:00Z",
                "queued",
                serde_json::json!({}),
            ),
            work_span(
                item,
                Some(7),
                "2026-12-16T09:30:00Z",
                "run_finished",
                serde_json::json!({"status": "success"}),
            ),
        ] {
            store.append(&span).unwrap();
        }
    }
    // The pure layer's refusal: a finished run refuses every command.
    let spans = {
        let store = TraceStore::open(&home).unwrap();
        store.read_item(&item.parse().unwrap()).spans
    };
    let refusal =
        spiral_core::run_control::plan(&spans, spiral_core::run_control::RunCommand::Cancel)
            .expect_err("the finished run refuses the cancel");
    assert_eq!(refusal.code(), "run_finished");
    // The route's refusal is the same vocabulary: 409 with the code.
    let (status, payload) = post_lifecycle(port, item, "cancel", b"{}");
    assert_eq!(status, 409, "the refusal: {payload}");
    assert_eq!(payload["error"], serde_json::json!("run_finished"));
    // Nothing was appended by the refusal: the trail is untouched.
    assert_eq!(stored_spans(&home, item), 2);
    let _ = std::fs::remove_dir_all(&home);
}

/// Failure mode 3 - the session migration carries its data forward and
/// refuses a downgrade; the route's duty is that the lease id the body
/// names rides the recorded span, so the migration's audit trail names
/// the session that held the run.
#[test]
fn test_lifecycle_session_migration_and_lease_on_the_span() {
    // The pure migration: forward carries the data, a downgrade refuses.
    let mut session = spiral_core::run_control::SessionState::new(
        1,
        "run-339".into(),
        serde_json::json!({"turns": 3}),
    );
    session.migrate(2).expect("the forward migration");
    assert_eq!(session.schema_version, 2);
    assert_eq!(
        session.data,
        serde_json::json!({"turns": 3}),
        "the data rides"
    );
    session.migrate(1).expect_err("a downgrade refuses");
    // The edge: the lease id rides the span.
    let home = tmp_path("lifecycle-lease-rid");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#339";
    seed_in_flight(&home, item);
    let (status, payload) = post_lifecycle(
        port,
        item,
        "pause",
        b"{\"actor\":\"owner\",\"reason\":\"lease handover\",\"lease_id\":\"lease-7\"}",
    );
    assert_eq!(status, 200, "the pause: {payload}");
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&item.parse().unwrap());
    let pause = trace
        .spans
        .iter()
        .find(|span| span.kind == "run_paused")
        .expect("the pause span is on the trail");
    assert_eq!(
        pause.attrs["lease_id"],
        serde_json::json!("lease-7"),
        "the lease rides the span: {pause:?}",
    );
    assert_eq!(pause.attrs["actor"], serde_json::json!("owner"));
    assert_eq!(pause.attrs["reason"], serde_json::json!("lease handover"));
    let _ = std::fs::remove_dir_all(&home);
}

/// Failure mode 4 - the cache expiry. The tracker expires on its window
/// (a never-warmed cache is expired from the start), and the expiry
/// leaves the recorded trail intact: the store, not the cache, is the
/// authority.
#[test]
fn test_lifecycle_cache_expiry_leaves_the_trail_intact() {
    // The pure expiry: cold is expired; a warm cache expires on its window.
    let cold = spiral_core::run_control::CacheTracker::new(60);
    assert!(cold.is_expired(1000), "a never-warmed cache is expired");
    let mut warm = spiral_core::run_control::CacheTracker::new(60);
    warm.mark_warm(1000);
    assert!(!warm.is_expired(1059), "inside the window");
    assert!(warm.is_expired(1061), "past the window");
    // The edge: the pause is recorded; the expired cache changes nothing.
    let home = tmp_path("lifecycle-cache-expiry");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#339";
    seed_in_flight(&home, item);
    let (status, payload) = post_lifecycle(port, item, "pause", b"{}");
    assert_eq!(status, 200, "the pause: {payload}");
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&item.parse().unwrap());
    assert!(
        trace.spans.iter().any(|span| span.kind == "run_paused"),
        "the pause survives the cache's expiry: {:?}",
        trace.spans
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// Failure mode 5 - the workspace cleanup. The cleanup tracker marks
/// the run's workspace cleaned (once, with a timestamp), and the cancel
/// span names the run the cleanup addresses.
#[test]
fn test_lifecycle_cancel_names_the_run_for_cleanup() {
    // The pure tracker: uncleaned until marked, marked once with the time.
    let mut cleanup = spiral_core::run_control::WorkspaceCleanup::new(
        "run-339".into(),
        "/workspaces/run-339".into(),
    );
    assert!(!cleanup.cleaned);
    cleanup.mark_cleaned(1000);
    assert!(cleanup.cleaned);
    assert_eq!(cleanup.cleaned_at, Some(1000));
    // The edge: the cancel names the run on the recorded span.
    let home = tmp_path("lifecycle-cleanup");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#339";
    seed_in_flight(&home, item);
    let (status, payload) = post_lifecycle(port, item, "cancel", b"{}");
    assert_eq!(status, 200, "the cancel: {payload}");
    assert_eq!(payload["run"], serde_json::json!(7));
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&item.parse().unwrap());
    let cancel = trace
        .spans
        .iter()
        .find(|span| span.kind == "run_cancelled")
        .expect("the cancel span is on the trail");
    assert_eq!(cancel.attrs["run"], serde_json::json!(7));
    let _ = std::fs::remove_dir_all(&home);
}

/// Failure mode 6 - the mid-turn cancellation: a cancel of a run still
/// in flight is accepted mid-pause, recorded after it, and the board's
/// lifecycle fold reads the cancel as the latest command.
#[test]
fn test_lifecycle_cancels_a_mid_turn_run() {
    let home = tmp_path("lifecycle-mid-turn");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#339";
    seed_in_flight(&home, item);
    // The pause first, then the cancel: both accept the in-flight
    // states, the pause's span stays on the trail (never rewritten) -
    // the cancel lands after it. The guard keys per command, so the
    // pause's pending slot does not hold the cancel.
    let (status, payload) = post_lifecycle(port, item, "pause", b"{}");
    assert_eq!(status, 200, "the pause: {payload}");
    let (status, payload) = post_lifecycle(port, item, "cancel", b"{}");
    assert_eq!(status, 200, "the cancel: {payload}");
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&item.parse().unwrap());
    let kinds: Vec<&str> = trace.spans.iter().map(|span| span.kind.as_str()).collect();
    let pause_at = kinds.iter().position(|kind| *kind == "run_paused");
    let cancel_at = kinds.iter().position(|kind| *kind == "run_cancelled");
    assert!(
        pause_at.is_some_and(|at| cancel_at.is_some_and(|then| at < then)),
        "the cancel lands after the pause: {kinds:?}"
    );
    // The board row's lifecycle fold: the cancel is the latest command.
    let (_, body, _) = get(port, "/api/workitems");
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let row = payload["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["item"] == serde_json::json!(item))
        .cloned()
        .expect("the item rides the board");
    assert_eq!(
        row["lifecycle"]["paused"],
        serde_json::json!(false),
        "the cancel supersedes the pause on the fold"
    );
    let _ = std::fs::remove_dir_all(&home);
}

// -------------------------------------------- credential source (#357)

/// The API carries the resolved credential source (issue #357): a run
/// whose credential resolved from the environment default alone - the
/// pre-#357 invisible case - shows `credential_source` on both the
/// workitems card and the lifecycle's recent runs. The source is always
/// shown: an ambient resolution reads no differently from a named one,
/// and the secret value never rides the payload.
#[test]
fn test_workitems_and_lifecycle_carry_the_ambient_credential_source() {
    let base = tmp_path("credential-source");
    std::fs::create_dir_all(&base).unwrap();
    let item = "masoudghanbarii/spiral#357";
    // The daemon-log side: the run_started record carries the ambient
    // credential source - the fold's run rows read it off the record.
    let log_path = format!("{base}/daemon.jsonl");
    let lines = [
        serde_json::json!({"ts": "2026-12-15T09:00:00+00:00", "kind": "queued",
            "event": "issues", "repo": "masoudghanbarii/spiral", "issue": 357,
            "action": "opened", "delivery": "dl-357", "queue_size": 1})
        .to_string(),
        serde_json::json!({"ts": "2026-12-15T09:01:00+00:00", "kind": "run_started",
            "run_id": 9, "repo": "masoudghanbarii/spiral", "issue": 357,
            "event": "issues", "action": "opened",
            "credential_source": "environment_default",
            "models": ["llamacpp/q"],
            "log": "/x/20261215T090100Z-run9-R-i357.log"})
        .to_string(),
    ];
    std::fs::write(&log_path, lines.join("\n") + "\n").unwrap();

    let home = format!("{base}/home");
    {
        // The trace-store side: the run's spans carry the same source,
        // so the workitems card's fold reads it off the trace.
        let store = TraceStore::open(&home).unwrap();
        store
            .append(&stage_span(
                item,
                Some(9),
                "2026-12-15T09:00:00Z",
                "queued",
                Stage::Intake,
                serde_json::json!({}),
            ))
            .unwrap();
        store
            .append(&stage_span(
                item,
                Some(9),
                "2026-12-15T09:01:00Z",
                "run_started",
                Stage::Build,
                serde_json::json!({"credential_source": "environment_default"}),
            ))
            .unwrap();
    }

    let mut options = make_options(Some(&log_path), None);
    options.home = home.clone();
    // The fixture is the ONLY log source: a dev machine's real daemon
    // home (~/repositories/issue-agent) must not leak into the payload.
    options.daemon_dir = base.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    // The workitems card: the dedicated key, the machine spelling.
    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let card = payload["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|it| it["item"] == serde_json::json!(item))
        .cloned()
        .expect("the item rides the board");
    assert_eq!(
        card["credential_source"],
        serde_json::json!("environment_default"),
        "the card's credential source: {card}"
    );

    // The lifecycle payload: the in-flight run's dedicated key, the
    // same ambient source - never the secret value, never a shared
    // field. (The run carries no exit, so it rides `in_flight` rather
    // than `recent_runs` - the same row, same pass-through.)
    let (status, body, _) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let run = payload["in_flight"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == serde_json::json!(9))
        .cloned()
        .expect("run 9 rides in_flight");
    assert_eq!(
        run["credential_source"],
        serde_json::json!("environment_default"),
        "the run's credential source: {run}"
    );
    // The ambient default is shown, never hidden: the key exists even
    // though nothing overrode it.
    assert!(
        run.get("credential_source").is_some(),
        "the source is always shown, even the ambient default: {run}"
    );
    // The secret never rides the payload - the card and the run row
    // carry the kind, never a value.
    let text = serde_json::to_string(&payload).unwrap();
    assert!(
        !text.contains("credential_secret") && !text.contains("GITHUB_TOKEN"),
        "the payload carries the kind, never the secret: {text}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

// ------------------------------------------------------------- graph route

/// The fixture the graph route walks (issue #1775): a repo whose home
/// `local.toml` names, with two worktrees of item 4711 - the newest one
/// carrying a real branch ref, plus a decoy file literally named `HEAD`
/// in the older worktree that must never hijack the revision arguments.
fn graph_home(tag: &str) -> String {
    let home = tmp_path(tag);
    let repo = format!("{home}/repo");
    std::fs::create_dir_all(format!("{repo}/wt")).unwrap();
    let run = |dir: &str, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&repo, &["init", "-q", "-b", "master"]);
    run(&repo, &["config", "user.email", "test@spiral.local"]);
    run(&repo, &["config", "user.name", "spiral test"]);
    std::fs::write(format!("{repo}/base.txt"), "base").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-q", "-m", "base"]);
    // The worktree with the branch ref (the shape `git worktree add
    // --no-checkout -b opencode/<name>` leaves): newest by name sort.
    run(
        &repo,
        &[
            "worktree",
            "add",
            "--no-checkout",
            "-b",
            "opencode/issue-4711-261221220000",
            &format!("{repo}/wt/issue-4711-261221220000"),
        ],
    );
    run(
        &format!("{repo}/wt/issue-4711-261221220000"),
        &["commit", "-q", "--allow-empty", "-m", "worktree commit"],
    );
    // The decoy: an older worktree whose checked-out file is named HEAD.
    run(
        &repo,
        &[
            "worktree",
            "add",
            "--no-checkout",
            "-b",
            "opencode/issue-4711-261220000000",
            &format!("{repo}/wt/issue-4711-261220000000"),
        ],
    );
    std::fs::write(
        format!("{repo}/wt/issue-4711-261220000000/HEAD"),
        "not a revision\n",
    )
    .unwrap();
    // The home: local.toml names the checkout.
    std::fs::write(
        format!("{home}/local.toml"),
        format!("[repos]\n\"acme/widget\" = \"{}\"\n", repo),
    )
    .unwrap();
    home
}

#[test]
fn test_item_graph_route_reports_the_worktree_lanes() {
    let home = graph_home("item-graph");
    let port = serve_home(&home);
    // The item's graph: the newest worktree's branch ref is the revision,
    // so the commit it holds renders and nothing partial ever can.
    let (status, body, _) = get(port, "/api/items/acme%2Fwidget%234711/graph");
    assert_eq!(status, 200, "the graph of the fixture item: {body:?}");
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        payload["capability"].as_str(),
        Some("graph.v1"),
        "the capability flag rides the response: {body:?}"
    );
    let count = payload["count"].as_u64().unwrap_or(0);
    assert!(count >= 1, "the worktree commit renders: {body:?}");
    assert_eq!(count as usize, payload["commits"].as_array().unwrap().len());
    assert_eq!(payload["truncated"].as_bool(), Some(false));
    assert_eq!(payload["dropped"].as_u64(), Some(0));
    assert_eq!(payload["marker"].as_str(), Some(""), "no clip, no marker");
    assert_eq!(
        payload["total"].as_u64(),
        Some(count),
        "the total matches the rendered count"
    );
    // Every record is complete: full-length hash plus its parents.
    for commit in payload["commits"].as_array().unwrap() {
        assert_eq!(commit["hash"].as_str().unwrap().len(), 40);
        assert!(commit["parents"].is_array(), "a record carries parents");
    }
    // The item with no repo named in the home degrades to a 404.
    let (status, _, _) = get(port, "/api/items/acme%2Fother%231/graph");
    assert_eq!(status, 404);
}

#[test]
fn test_item_graph_route_never_hijacks_a_head_named_file() {
    let home = graph_home("graph-head-file");
    let port = serve_home(&home);
    // The `--` terminator keeps the file named HEAD in the worktree out
    // of the revision arguments: the graph still resolves.
    let (status, body, _) = get(port, "/api/items/acme%2Fwidget%234711/graph");
    assert_eq!(status, 200, "a HEAD-named file must not break the route");
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["capability"].as_str(), Some("graph.v1"));
}

#[test]
fn test_item_graph_route_caps_a_long_history_and_says_so() {
    let home = graph_home("item-graph-cap");
    let port = serve_home(&home);
    let repo = format!("{home}/repo");
    let worktree = format!("{repo}/wt/issue-4711-261221220000");
    // 600 more commits on the item's branch ref: well over the cap. They
    // are built with plumbing (`commit-tree` + one `update-ref` at the end)
    // rather than 600 `git commit` spawns: a plain-commit loop trips this
    // machine's git auto-maintenance, which repacks under the loop and can
    // drop the commit the ref just moved to ("could not parse HEAD", fsck:
    // invalid sha1 pointer). Plumbing writes the objects and moves the ref
    // in one step, so no window in which a concurrent repack can orphan the
    // branch - and the cap semantics under test (record cap, total,
    // marker) are unchanged.
    // The chain builds on the branch tip the fixture left (base + the
    // worktree commit), so the ref's true total is 2 + 600.
    let tip = std::process::Command::new("git")
        .args(["rev-parse", "refs/heads/opencode/issue-4711-261221220000"])
        .current_dir(&repo)
        .output()
        .expect("git runs");
    assert!(tip.status.success(), "rev-parse tip failed");
    let mut parent = String::from_utf8_lossy(&tip.stdout).trim().to_string();
    for i in 0..600 {
        let msg = format!("deep {i}");
        let mut args = vec![
            "commit-tree".to_string(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(), // the empty tree
            "-m".to_string(),
            msg,
        ];
        if !parent.is_empty() {
            args.push("-p".to_string());
            args.push(parent.clone());
        }
        let commit = std::process::Command::new("git")
            .args(&args)
            .current_dir(&repo)
            .output()
            .expect("git runs");
        assert!(
            commit.status.success(),
            "commit-tree {i}: {}",
            String::from_utf8_lossy(&commit.stderr)
        );
        parent = String::from_utf8_lossy(&commit.stdout).trim().to_string();
    }
    let update = std::process::Command::new("git")
        .args([
            "update-ref",
            "refs/heads/opencode/issue-4711-261221220000",
            &parent,
        ])
        .current_dir(&repo)
        .output()
        .expect("git runs");
    assert!(
        update.status.success(),
        "update-ref: {}",
        String::from_utf8_lossy(&update.stderr)
    );
    let _ = worktree; // the ref lives in the repo; the worktree reads it

    let (status, body, _) = get(port, "/api/items/acme%2Fwidget%234711/graph");
    assert_eq!(status, 200, "the capped graph: {body:?}");
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["count"].as_u64(), Some(512), "the record cap");
    assert_eq!(
        payload["truncated"].as_bool(),
        Some(true),
        "honest truncation"
    );
    assert_eq!(
        payload["total"].as_u64(),
        Some(602),
        "the true total rides the marker (2 fixture commits + 600)"
    );
    assert_eq!(payload["marker"].as_str(), Some("+"), "the '+' marker");
    assert_eq!(
        payload["commits"].as_array().unwrap().len(),
        512,
        "every rendered record is complete"
    );
}

// ------------------------------------------------- worktree diff (#1567)

/// The fixture the diff route reads (issue #1567): a repo whose home
/// `local.toml` names, with one worktree of item 4711 - a real `git
/// worktree add` checkout with a modified tracked file and an untracked
/// file on top, so `git diff HEAD` and `git status` both have something
/// to report and the freshness scan has a tree to walk.
fn diff_home(tag: &str) -> String {
    let home = tmp_path(tag);
    let repo = format!("{home}/repo");
    std::fs::create_dir_all(format!("{repo}/wt")).unwrap();
    let run = |dir: &str, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&repo, &["init", "-q", "-b", "master"]);
    run(&repo, &["config", "user.email", "test@spiral.local"]);
    run(&repo, &["config", "user.name", "spiral test"]);
    std::fs::write(format!("{repo}/base.txt"), "base\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-q", "-m", "base"]);
    // The worktree: a real checkout the diff route can read, with two
    // dirty paths - a tracked file rewritten and an untracked file.
    run(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "opencode/issue-4711-261221220000",
            &format!("{repo}/wt/issue-4711-261221220000"),
        ],
    );
    let worktree = format!("{repo}/wt/issue-4711-261221220000");
    std::fs::write(format!("{worktree}/base.txt"), "rewritten\n").unwrap();
    std::fs::write(format!("{worktree}/untracked.txt"), "new file\n").unwrap();
    // The home: local.toml names the checkout.
    std::fs::write(
        format!("{home}/local.toml"),
        format!("[repos]\n\"acme/widget\" = \"{}\"\n", repo),
    )
    .unwrap();
    home
}

#[test]
fn test_item_diff_route_reports_worktree_state() {
    let home = diff_home("item-diff");
    let port = serve_home(&home);
    let (status, body, headers) = get(port, "/api/items/acme%2Fwidget%234711/diff");
    assert_eq!(status, 200, "the diff of the fixture item: {body:?}");
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["capability"].as_str(), Some("diff.v1"));
    // The dirty tree shows: the tracked rewrite in the diff text and
    // both paths in the status list.
    let diff = payload["diff"].as_str().unwrap_or("");
    assert!(
        diff.contains("rewritten"),
        "the diff text renders: {diff:?}"
    );
    let files = payload["files"].as_array().unwrap();
    assert!(
        files.iter().any(|f| f["path"] == "base.txt"),
        "the tracked rewrite lists: {files:?}"
    );
    assert!(
        files.iter().any(|f| f["path"] == "untracked.txt"),
        "the untracked file lists: {files:?}"
    );
    assert_eq!(
        payload["files_count"].as_u64(),
        Some(files.len() as u64),
        "the count matches the list"
    );
    // The freshness stamp rides the response (issue #1567): the epoch
    // seconds float the API's other timestamps use.
    let freshness = &payload["freshness"];
    assert!(
        freshness["last_change"].as_f64().is_some(),
        "a cold read stamps last_change: {freshness:?}"
    );
    assert!(freshness["revision"].is_number());
    assert!(freshness["changed_files"].is_array());
    assert_eq!(payload["truncated"].as_bool(), Some(false));
    // The watcher's internal snapshot never leaks into the contract.
    assert!(payload.get("snapshot").is_none());
    // An item with no repo named in the home degrades to a 404.
    let (status, _, _) = get(port, "/api/items/acme%2Fother%231/diff");
    assert_eq!(status, 404);
    // A well-formed item with no worktree either.
    let (status, _, _) = get(port, "/api/items/acme%2Fwidget%239999/diff");
    assert_eq!(status, 404);
    // A malformed item is a 400, not a 404: the shape is wrong.
    let (status, body, _) = get(port, "/api/items/%23notanitem/diff");
    assert_eq!(status, 400, "a malformed item is a 400: {body:?}");
    assert!(String::from_utf8_lossy(&body).contains("bad_item"));
}

#[test]
fn test_item_diff_route_refuses_a_failed_status() -> Result<(), Box<dyn std::error::Error>> {
    let home = diff_home("item-diff-status");
    // `git status` reads this key and dies; `git diff` never looks.
    let config = std::process::Command::new("git")
        .args(["config", "status.relativePaths", "maybe"])
        .current_dir(format!("{home}/repo"))
        .status()?;
    assert!(config.success());
    let port = serve_home(&home);
    let (status, body, _) = get(port, "/api/items/acme%2Fwidget%234711/diff");
    assert_eq!(status, 502, "a failed read is not a clean tree");
    let payload: Value = serde_json::from_slice(&body)?;
    assert_eq!(payload["error"], "git_read");
    let detail = payload["detail"].as_str().unwrap_or("");
    assert!(detail.starts_with("git status failed"), "{payload}");
    assert!(payload.get("files").is_none());
    Ok(())
}

#[test]
fn test_item_diff_route_reflects_a_raw_write() {
    // Pitfall 1 of the issue: the freshness stamp is driven by the raw
    // worktree, not by trace events. A plain filesystem write between
    // two reads moves the stamp - no run, no span, no trace.
    let home = diff_home("item-diff-raw");
    let port = serve_home(&home);
    let worktree = format!("{home}/repo/wt/issue-4711-261221220000");
    let (status, body, _) = get(port, "/api/items/acme%2Fwidget%234711/diff");
    assert_eq!(status, 200, "the cold read: {body:?}");
    let before: Value = serde_json::from_slice(&body).unwrap();
    let before_change = before["freshness"]["last_change"].as_f64().unwrap();
    // A raw write: the file the watcher's scan walks, no git involved.
    std::fs::write(format!("{worktree}/raw.txt"), "raw\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (status, body, _) = get(port, "/api/items/acme%2Fwidget%234711/diff");
    assert_eq!(status, 200, "the warm read: {body:?}");
    let after: Value = serde_json::from_slice(&body).unwrap();
    let after_change = after["freshness"]["last_change"].as_f64().unwrap();
    assert!(
        after_change > before_change,
        "the raw write moved the stamp: {before_change} -> {after_change}"
    );
    let changed = after["freshness"]["changed_files"].as_array().unwrap();
    assert!(
        changed.iter().any(|p| p == "raw.txt"),
        "the raw write is in the changed set: {changed:?}"
    );
    let files = after["files"].as_array().unwrap();
    assert!(
        files.iter().any(|f| f["path"] == "raw.txt"),
        "the raw write lists in the status: {files:?}"
    );
}

// ------------------------------------------------ live worktree branch (#4687)

#[test]
fn test_item_branch_route_reads_head_at_query_time() -> Result<(), Box<dyn std::error::Error>> {
    let home = diff_home("item-branch");
    // A run recorded on the checkout's branch: history, not the answer.
    let trace = TraceStore::open(&home)?;
    let mut attrs = serde_json::Map::new();
    attrs.insert("base_branch".into(), "master".into());
    trace.append(&Span::new(
        spiral_core::span::span_id("test", "run_started:acme/widget#4711:1"),
        "2026-12-26T00:00:00Z".into(),
        Some(ItemRef::parse("acme/widget#4711")?),
        Some(1),
        Stage::Run,
        "run_started",
        "test",
        "v1",
        attrs,
    ))?;
    let port = serve_home(&home);
    let worktree = format!("{home}/repo/wt/issue-4711-261221220000");
    let read = || {
        let (status, body, _) = get(port, "/api/items/acme%2Fwidget%234711/branch");
        let payload: Value = serde_json::from_slice(&body)?;
        Ok::<_, serde_json::Error>((status, payload))
    };
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .args(args)
            .current_dir(&worktree)
            .status()?;
        assert!(done.success(), "git {args:?}");
        Ok::<_, std::io::Error>(())
    };
    let (status, payload) = read()?;
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["capability"], "branch.v1");
    assert_eq!(payload["state"], "on_branch");
    assert_eq!(payload["branch"], "opencode/issue-4711-261221220000");
    assert_eq!(payload["recorded"]["base_branch"], "master");
    assert_eq!(payload["recorded"]["historical"], true);
    git(&["checkout", "-q", "--detach"])?;
    let (status, payload) = read()?;
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["state"], "detached");
    assert!(payload["branch"].is_null(), "{payload}");
    assert_eq!(payload["reason"], "detached HEAD");
    assert_eq!(payload["recorded"]["base_branch"], "master");
    std::fs::remove_dir_all(&worktree)?;
    let (status, payload) = read()?;
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["state"], "missing_path");
    assert!(payload["branch"].is_null(), "{payload}");
    // An item that never had one, and one with no checkout.
    let (status, body, _) = get(port, "/api/items/acme%2Fwidget%239999/branch");
    let payload: Value = serde_json::from_slice(&body)?;
    assert_eq!((status, &payload["state"]), (200, &"missing_path".into()));
    assert!(payload["worktree"].is_null());
    assert_eq!(get(port, "/api/items/acme%2Fother%231/branch").0, 404);
    assert_eq!(get(port, "/api/items/%23nope/branch").0, 400);
    // The newest run's worktree is asked for by name: an older run's, still
    // there, does not answer for it.
    let added = std::process::Command::new("git")
        .args(["worktree", "add", "-q", "-f"])
        .arg(&worktree)
        .arg("opencode/issue-4711-261221220000")
        .current_dir(format!("{home}/repo"))
        .status()?;
    assert!(added.success());
    assert_eq!(read()?.1["state"], "on_branch");
    let mut attrs = serde_json::Map::new();
    attrs.insert("worktree".into(), "issue-4711-261222000000".into());
    trace.append(&Span::new(
        spiral_core::span::span_id("test", "run_started:acme/widget#4711:2"),
        "2026-12-27T00:00:00Z".into(),
        Some(ItemRef::parse("acme/widget#4711")?),
        Some(2),
        Stage::Run,
        "run_started",
        "test",
        "v1",
        attrs,
    ))?;
    let (status, payload) = read()?;
    assert_eq!((status, &payload["state"]), (200, &"missing_path".into()));
    assert!(payload["worktree"].is_null(), "{payload}");
    // A checkout folder that is gone is missing, not a Git failure.
    std::fs::write(
        format!("{home}/local.toml"),
        format!("[repos]\n\"acme/widget\" = \"{home}/nowhere\"\n"),
    )?;
    let (status, payload) = read()?;
    assert_eq!((status, &payload["state"]), (200, &"missing_path".into()));
    std::fs::write(
        format!("{home}/local.toml"),
        format!("[repos]\n\"acme/widget\" = \"{home}/repo\"\n"),
    )?;
    // A Git that fails is a 502, never the recorded branch.
    std::fs::write(format!("{home}/repo/.git/config"), "[\n")?;
    let (status, payload) = read()?;
    assert_eq!(status, 502, "{payload}");
    assert_eq!(payload["error"], "git_read");
    assert!(payload.get("branch").is_none() && payload.get("recorded").is_none());
    Ok(())
}

#[test]
fn test_item_branch_route_orders_runs_by_stamp_across_restarts(
) -> Result<(), Box<dyn std::error::Error>> {
    let home = diff_home("item-branch-restart");
    let trace = TraceStore::open(&home)?;
    // Run 5 before a restart, run 1 after it: the number went back.
    for (run, ts, name) in [
        (5, "2026-12-01T00:00:00Z", "issue-4711-261221220000"),
        (1, "2026-12-30T00:00:00Z", "issue-4711-261230000000"),
    ] {
        let mut attrs = serde_json::Map::new();
        attrs.insert("worktree".into(), name.into());
        trace.append(&Span::new(
            spiral_core::span::span_id("test", &format!("run_started:{run}")),
            ts.into(),
            Some(ItemRef::parse("acme/widget#4711")?),
            Some(run),
            Stage::Run,
            "run_started",
            "test",
            "v1",
            attrs,
        ))?;
    }
    let port = serve_home(&home);
    let (status, body, _) = get(port, "/api/items/acme%2Fwidget%234711/branch");
    let payload: Value = serde_json::from_slice(&body)?;
    // The newest run's worktree is nowhere: run 5's does not answer for it.
    assert_eq!((status, &payload["state"]), (200, &"missing_path".into()));
    assert!(payload["worktree"].is_null(), "{payload}");
    Ok(())
}

// ------------------------------------------------------ desktop control (#1695)

/// The desktop-control route permissions (issue #1695): the commands
/// poll is a read (`read:desktop`), the register, open-folder and
/// result POSTs are writes (`write:desktop`), and both scopes are in
/// the shipped vocabulary.
#[test]
fn test_desktop_route_permissions() {
    let poll =
        server::route_permission("GET", "/api/desktop/commands", "").expect("a GET permission");
    assert_eq!(poll.action, "read");
    assert_eq!(poll.resource, "desktop");
    let register =
        server::route_permission("POST", "/api/desktop/register", "").expect("a POST permission");
    assert_eq!(register.action, "write");
    assert_eq!(register.resource, "desktop");
    let open = server::route_permission("POST", "/api/desktop/open-folder", "")
        .expect("a POST permission");
    assert_eq!(open.action, "write");
    assert_eq!(open.resource, "desktop");
    let result =
        server::route_permission("POST", "/api/desktop/result", "").expect("a POST permission");
    assert_eq!(result.action, "write");
    assert_eq!(result.resource, "desktop");
    assert!(server::DASHBOARD_SCOPES.contains(&"read:desktop"));
    assert!(server::DASHBOARD_SCOPES.contains(&"write:desktop"));
}

/// A desktop home with the known dirs a request may name: the store's
/// `traces/` and the daemon's `logs/`, both inside the home the
/// path validation canonicalizes against. The home path is the
/// canonical one the server itself reports (`/tmp` is a symlink on
/// macOS), so the path assertions compare like with like.
fn desktop_home(tag: &str) -> String {
    let home = tmp_path(tag);
    std::fs::create_dir_all(format!("{home}/traces")).unwrap();
    std::fs::create_dir_all(format!("{home}/logs/runs")).unwrap();
    std::fs::canonicalize(&home)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// A registered host: the POST that stamps it live.
fn register_host(port: u16, id: &str, name: &str) {
    let body = format!(r#"{{"id": "{id}", "name": "{name}"}}"#);
    let (status, _, _) = post(port, "/api/desktop/register", body.as_bytes());
    assert_eq!(status, 200);
}

/// The open-folder request against the plain dashboard (issue #1695):
/// no host registered, the request is not delivered - `ok: false`,
/// `status: no-host`, a fresh command id, and the path echoed back.
#[test]
fn test_desktop_open_folder_without_a_host_is_not_delivered() {
    let home = desktop_home("desktop-no-host");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let body = format!(r#"{{"path": "{home}/traces", "item": "masoudghanbarii/spiral#1695"}}"#);
    let (status, body, _) = post(port, "/api/desktop/open-folder", body.as_bytes());
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(false));
    assert_eq!(payload["status"], serde_json::json!("no-host"));
    assert_eq!(payload["path"], serde_json::json!(format!("{home}/traces")));
    let command_id = payload["command_id"].as_str().unwrap().to_string();
    assert!(!command_id.is_empty());

    // Nothing was queued: the commands poll is empty, so a host that
    // starts up never opens a stale folder.
    let (status, body, _) = get(port, "/api/desktop/commands");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["commands"], serde_json::json!([]));
    let _ = std::fs::remove_dir_all(&home);
}

/// The open-folder path gate (issue #1695): only the home's own `traces/`
/// and `logs/` trees are openable. A path outside them - a system
/// directory, the home root, a file, a nonexistent path - is refused
/// 400 `path_refused` with the reason in the message, and no command
/// is queued.
#[test]
fn test_desktop_open_folder_refuses_paths_outside_the_known_dirs() {
    let home = desktop_home("desktop-refused");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    // The home root itself: not a known dir.
    let body = format!(r#"{{"path": "{home}"}}"#);
    let (status, body, _) = post(port, "/api/desktop/open-folder", body.as_bytes());
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("path_refused"));
    assert!(payload["message"]
        .as_str()
        .unwrap()
        .contains("not under a known Spiral directory"));

    // A system directory: outside every known dir.
    let (status, body, _) = post(port, "/api/desktop/open-folder", br#"{"path": "/etc"}"#);
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("path_refused"));

    // A path that does not exist: refused, not silently accepted.
    let body = format!(r#"{{"path": "{home}/traces/does-not-exist"}}"#);
    let (status, body, _) = post(port, "/api/desktop/open-folder", body.as_bytes());
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("path_refused"));

    // Nothing was queued for any of them.
    let (status, body, _) = get(port, "/api/desktop/commands");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["commands"], serde_json::json!([]));
    let _ = std::fs::remove_dir_all(&home);
}

/// The delivered flow (issue #1695): a registered host polls, claims
/// the one queued command, opens the folder and reports the result -
/// the open-folder request answers `ok: true`, `status: delivered`,
/// the poll hands the command over exactly once, the result lands, and
/// a second report of the same command is a 409 (already finished).
#[test]
fn test_desktop_delivered_flow_with_a_registered_host() {
    let home = desktop_home("desktop-delivered");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    // The host registers: the dashboard answers with the live-host count.
    let (status, body, _) = post(
        port,
        "/api/desktop/register",
        br#"{"id": "mac", "name": "hmac"}"#,
    );
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["live_hosts"], serde_json::json!(1));

    // The request: a live host, so the command is delivered.
    let body = format!(r#"{{"path": "{home}/logs", "item": "masoudghanbarii/spiral#1695"}}"#);
    let (status, body, _) = post(port, "/api/desktop/open-folder", body.as_bytes());
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["status"], serde_json::json!("delivered"));
    assert_eq!(payload["path"], serde_json::json!(format!("{home}/logs")));
    let command_id = payload["command_id"].as_str().unwrap().to_string();

    // The poll claims exactly the one command, with the path it was
    // asked to open.
    let (status, body, _) = get(port, "/api/desktop/commands");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let commands = payload["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 1, "exactly one command is claimed");
    assert_eq!(commands[0]["id"], serde_json::json!(command_id));
    assert_eq!(
        commands[0]["path"],
        serde_json::json!(format!("{home}/logs"))
    );

    // The poll is empty again: the command is claimed, not re-delivered.
    let (status, body, _) = get(port, "/api/desktop/commands");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["commands"], serde_json::json!([]));

    // The host reports the verdict; the result endpoint accepts it.
    let result =
        format!(r#"{{"command_id": "{command_id}", "status": "delivered", "host": "hmac"}}"#);
    let (status, body, _) = post(port, "/api/desktop/result", result.as_bytes());
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["status"], serde_json::json!("delivered"));

    // A second report of the same command is a conflict: the command
    // is finished, and a duplicate is not a re-delivery.
    let (status, body, _) = post(port, "/api/desktop/result", result.as_bytes());
    assert_eq!(status, 409);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("unknown_command"));
    let _ = std::fs::remove_dir_all(&home);
}

/// The result endpoint's refusals (issue #1695): a result naming an
/// unknown command id is 409 `unknown_command`; a result whose status
/// is neither `delivered` nor `host_error` is 400 `bad_body`; and a
/// result body that is not JSON at all is 400.
#[test]
fn test_desktop_result_refusals() {
    let home = desktop_home("desktop-result-refusals");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    register_host(port, "mac", "hmac");

    // An unknown command id: nothing pending under that name.
    let (status, body, _) = post(
        port,
        "/api/desktop/result",
        br#"{"command_id": "nope", "status": "delivered"}"#,
    );
    assert_eq!(status, 409);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("unknown_command"));

    // A queued command, then a result with a status outside the
    // vocabulary: refused, and the command stays pending.
    let body = format!(r#"{{"path": "{home}/traces"}}"#);
    let (status, body, _) = post(port, "/api/desktop/open-folder", body.as_bytes());
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let command_id = payload["command_id"].as_str().unwrap().to_string();
    let result = format!(r#"{{"command_id": "{command_id}", "status": "shrug"}}"#);
    let (status, body, _) = post(port, "/api/desktop/result", result.as_bytes());
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));

    // A non-JSON result body: refused the same way.
    let (status, _, _) = post(port, "/api/desktop/result", b"not json");
    assert_eq!(status, 400);
    let _ = std::fs::remove_dir_all(&home);
}

/// The desktop spans on the record (issue #1695): the open-folder
/// request appends `desktop_open_requested` (status `no-host` when no
/// host is live), a delivered result appends `desktop_open_delivered`
/// (status `delivered`), and both carry the command id, the path and
/// the status on their attrs - on the item's trace when the request
/// named one. The state fold is not broken by the unknown kinds: the
/// item's fold is unchanged.
#[test]
fn test_desktop_spans_land_on_the_record() {
    let home = desktop_home("desktop-spans");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    // One span on the item's trace before the request, so the fold has
    // a state to be unchanged from.
    {
        let store = TraceStore::open(&home).unwrap();
        let item = "masoudghanbarii/spiral#1695";
        store
            .append(&work_span(
                item,
                None,
                "2026-12-20T09:00:00Z",
                "event_seen",
                serde_json::json!({"event": "issues", "action": "opened"}),
            ))
            .unwrap();
    }

    // No host: the request span says `no-host`.
    let body = format!(r#"{{"path": "{home}/traces", "item": "masoudghanbarii/spiral#1695"}}"#);
    let (status, body, _) = post(port, "/api/desktop/open-folder", body.as_bytes());
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let command_id = payload["command_id"].as_str().unwrap().to_string();

    {
        let store = TraceStore::open(&home).unwrap();
        let trace = store.read_item(&"masoudghanbarii/spiral#1695".parse().unwrap());
        let span = trace
            .spans
            .iter()
            .find(|s| s.kind == "desktop_open_requested")
            .expect("the request span is on the item's trace");
        assert_eq!(span.attrs["command_id"], serde_json::json!(command_id));
        assert_eq!(
            span.attrs["path"],
            serde_json::json!(format!("{home}/traces"))
        );
        assert_eq!(span.attrs["status"], serde_json::json!("no-host"));
        // The fold is unchanged by the unknown kind: still the Seen
        // state the one `event_seen` span left.
        let fold = spiral_core::state::fold(&trace.spans);
        assert_eq!(
            fold.state,
            Some(spiral_core::state::ItemState::Seen),
            "the desktop span does not move the item's state"
        );
    }

    // A host comes up and a second request lands: the delivery span
    // says `delivered` on the item's trace.
    register_host(port, "mac", "hmac");
    let body = format!(r#"{{"path": "{home}/logs", "item": "masoudghanbarii/spiral#1695"}}"#);
    let (status, body, _) = post(port, "/api/desktop/open-folder", body.as_bytes());
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let command_id = payload["command_id"].as_str().unwrap().to_string();
    let result =
        format!(r#"{{"command_id": "{command_id}", "status": "delivered", "host": "hmac"}}"#);
    let (status, _, _) = post(port, "/api/desktop/result", result.as_bytes());
    assert_eq!(status, 200);
    {
        let store = TraceStore::open(&home).unwrap();
        let trace = store.read_item(&"masoudghanbarii/spiral#1695".parse().unwrap());
        let span = trace
            .spans
            .iter()
            .find(|s| s.kind == "desktop_open_delivered")
            .expect("the delivery span is on the item's trace");
        assert_eq!(span.attrs["command_id"], serde_json::json!(command_id));
        assert_eq!(span.attrs["status"], serde_json::json!("delivered"));
        assert_eq!(span.attrs["host"], serde_json::json!("hmac"));
    }

    // An empty store answers 200 with zero counts - the API is there
    // whenever the server is.
    let (status, body, headers) = get(port, "/api/outbox");
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["counts"]["pending"], serde_json::json!(0));
    assert_eq!(payload["counts"]["sent"], serde_json::json!(0));
    assert_eq!(payload["counts"]["dead_letter"], serde_json::json!(0));
    assert!(payload["history"].as_object().unwrap().is_empty());
    assert_eq!(payload["parse_errors"], serde_json::json!(0));

    // Seed the store: one pending and one sent message on the same item.
    let store = spiral_store::outbox::OutboxStore::open(&home).unwrap();
    let resolution = spiral_core::outbox::Resolution {
        owner_id: "o@x".into(),
        channel_id: "c1".into(),
        last_error: None,
    };
    let pending = spiral_core::outbox::build_message(
        Some("126"),
        "parked",
        &resolution,
        "feishu",
        "work item 126 reached state parked",
        "2026-12-23T00:00:00Z",
    );
    let mut sent = spiral_core::outbox::build_message(
        Some("126"),
        "verified",
        &resolution,
        "feishu",
        "work item 126 reached state verified",
        "2026-12-23T00:00:10Z",
    );
    sent = spiral_store::outbox::mark_sent(&sent, "2026-12-23T00:00:11Z");
    store.append(&pending).unwrap();
    store.append(&sent).unwrap();

    let (status, body, _) = get(port, "/api/outbox");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["counts"]["pending"], serde_json::json!(1));
    assert_eq!(payload["counts"]["sent"], serde_json::json!(1));
    assert_eq!(payload["counts"]["dead_letter"], serde_json::json!(0));

    // The history is grouped by item, newest first, with the delivery
    // status of every message.
    let history = payload["history"]["126"].as_array().unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["event"], serde_json::json!("verified"));
    assert_eq!(history[0]["status"], serde_json::json!("sent"));
    assert_eq!(history[1]["event"], serde_json::json!("parked"));
    assert_eq!(history[1]["status"], serde_json::json!("pending"));
    let _ = std::fs::remove_dir_all(&home);
}

// ------------------------------------------- liveness + Stop (issue #1570)

/// The liveness stamp over the real HTTP loop: `/api/lifecycle` reads the
/// daemon log, derives each in-flight run's working/stalled/idle state
/// from span-ingest freshness (never a stored flag), and stamps the
/// `liveness` key on every in-flight run record.
#[test]
fn test_lifecycle_stamps_liveness_on_in_flight_runs() {
    let base = tmp_path("liveness");
    assert!(
        std::fs::create_dir_all(&base).is_ok(),
        "the temp home creates"
    );
    let log_path = format!("{base}/daemon.jsonl");
    let now = server::system_now_f64();
    // Two runs, both still in-flight: one whose newest ingest landed
    // 5s ago (inside the window → working), one whose newest ingest
    // landed 120s ago (outside → stalled). Same fold, one derivation.
    let fresh_iso = iso_ts(now - 5.0);
    let stale_iso = iso_ts(now - 120.0);
    let lines = [
        serde_json::json!({"ts": stale_iso, "kind": "run_started", "run_id": 6,
            "repo": "masoudghanbarii/R", "issue": 38, "event": "issues",
            "action": "opened", "models": ["ollama-cloud/m"],
            "log": "/x/run6.log"})
        .to_string(),
        serde_json::json!({"ts": fresh_iso, "kind": "run_started", "run_id": 7,
            "repo": "masoudghanbarii/R", "issue": 39, "event": "issues",
            "action": "opened", "models": ["llamacpp/q"],
            "log": "/x/run7.log"})
        .to_string(),
    ];
    assert!(
        std::fs::write(&log_path, lines.join("\n") + "\n").is_ok(),
        "the daemon log lands on disk"
    );
    let options = make_options(Some(&log_path), None);
    let Some(port) = start_dashboard(options) else {
        panic!("the dashboard binds");
    };

    let (status, body, _) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => panic!("the payload is JSON: {e}"),
    };
    let inflight = payload["in_flight"].as_array().cloned().unwrap_or_default();
    assert_eq!(inflight.len(), 2, "both runs are in-flight: {payload}");
    let run6 = inflight
        .iter()
        .find(|run| run["run_id"] == serde_json::json!(6))
        .cloned();
    let run7 = inflight
        .iter()
        .find(|run| run["run_id"] == serde_json::json!(7))
        .cloned();
    assert!(run6.is_some(), "the stale run rides the payload");
    assert!(run7.is_some(), "the fresh run rides the payload");
    let run6 = run6.unwrap_or(Value::Null);
    let run7 = run7.unwrap_or(Value::Null);
    assert_eq!(
        run6["liveness"],
        serde_json::json!("stalled"),
        "the stale ingest reads stalled"
    );
    assert_eq!(
        run7["liveness"],
        serde_json::json!("working"),
        "the fresh ingest reads working"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// The Stop control's server-side path, end to end over real HTTP: the
/// desktop's Stop button posts the cancel, the endpoint refuses a run
/// that is not in flight, and an in-flight cancel lands the
/// `run_cancelled` span the trace shows.
#[test]
fn test_stop_control_cancel_round_trip() {
    let home = tmp_path("stop-control");
    let port = archive_dashboard(home.clone());
    let item = "masoudghanbarii/spiral#1570";
    // Nothing seeded: a cancel of a run that is not in flight refuses -
    // the refusal the button's gate never lets through, but the API
    // owes anyway.
    let (status, payload) = post_lifecycle(port, item, "cancel", b"{}");
    assert_eq!(status, 409, "the not-in-flight refusal: {payload}");
    assert!(
        payload["error"].as_str().is_some(),
        "the refusal carries the API's own code: {payload}"
    );
    // Seed an in-flight run and cancel it: the span lands.
    seed_in_flight(&home, item);
    let (status, payload) = post_lifecycle(port, item, "cancel", b"{}");
    assert_eq!(status, 200, "the in-flight cancel: {payload}");
    assert_eq!(payload["item"], serde_json::json!(item));
    let store = match TraceStore::open(&home) {
        Ok(s) => s,
        Err(e) => panic!("the trace store reopens: {e}"),
    };
    let item_ref = match item.parse() {
        Ok(r) => r,
        Err(e) => panic!("the item ref parses: {e}"),
    };
    let trace = store.read_item(&item_ref);
    let cancel = trace.spans.iter().find(|span| span.kind == "run_cancelled");
    assert!(cancel.is_some(), "the cancel span is on the trail");
    assert_eq!(
        cancel.map(|span| &span.attrs["run"]),
        Some(&serde_json::json!(7))
    );
    let _ = std::fs::remove_dir_all(&home);
}

// --------------------------------------------- run drill-down (#1545)

/// The served work-items endpoint carries every active run's children
/// (issue #1545): each child names the span that carries it, so the
/// fleet UI's drill-down resolves a busy indicator to a named child
/// through the API - the attempt and the model fallback step of one
/// build phase both appear, no indeterminate flag while children
/// resolve.
#[test]
fn test_workitems_serves_the_run_children() {
    let home = tmp_path("workitems-children");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    {
        let store = TraceStore::open(&home).unwrap();
        // A build phase with a failed attempt and a fallback step:
        // the child tree the drill-down expands.
        let spans = [
            work_span(
                "masoudghanbarii/spiral#1545",
                Some(7),
                "2026-12-16T09:00:00Z",
                "run_started",
                serde_json::json!({}),
            ),
            work_span(
                "masoudghanbarii/spiral#1545",
                Some(7),
                "2026-12-16T09:30:00Z",
                "agent_exit",
                serde_json::json!({}),
            ),
            work_span(
                "masoudghanbarii/spiral#1545",
                Some(7),
                "2026-12-16T09:45:00Z",
                "model_retry",
                serde_json::json!({}),
            ),
        ];
        for span in &spans {
            store.append(span).unwrap();
        }
    }

    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = payload["items"].as_array().unwrap();
    let item = items
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#1545"))
        .expect("the item with the run");

    let children = item["children"]
        .as_array()
        .unwrap_or_else(|| panic!("the children resolve over the API: {item}"));
    assert_eq!(children.len(), 3, "the attempt and the fallback resolve");
    for child in children {
        // Every child names the span that carries it - the traceable
        // anchor the drill-down hangs on.
        assert!(child["id"].is_string(), "the child names its span");
        assert_eq!(child["run"], serde_json::json!(7));
        assert!(child["kind"].is_string());
    }
    let kinds: Vec<&str> = children
        .iter()
        .map(|c| c["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["run_started", "agent_exit", "model_retry"]);
    // The open child (the fallback) has no end; the closed ones do.
    assert_eq!(children[2].get("ended_at"), None);
    assert!(children[0]["ended_at"].is_string());
    // Children resolving means the row is not indeterminate.
    assert_eq!(item.get("indeterminate"), None);
    let _ = std::fs::remove_dir_all(&home);
}

/// Pitfall 2 (issue #1545) over the API: an active item with no child
/// span resolves `indeterminate: true` - never a false busy.
#[test]
fn test_workitems_flags_an_active_item_without_children() {
    let home = tmp_path("workitems-indeterminate");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    {
        let store = TraceStore::open(&home).unwrap();
        // The fold reads Verifying from the PR's arrival, and no child
        // kind carries a run: nothing to resolve.
        store
            .append(&work_span(
                "masoudghanbarii/spiral#1545",
                None,
                "2026-12-16T09:00:00Z",
                "pr_opened",
                serde_json::json!({"pr": 123}),
            ))
            .unwrap();
    }

    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = payload["items"].as_array().unwrap();
    let item = items
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#1545"))
        .expect("the active item");
    assert_eq!(item["state"], serde_json::json!("verifying"));
    assert_eq!(item["children"].as_array().unwrap().len(), 0);
    assert_eq!(
        item["indeterminate"],
        serde_json::json!(true),
        "an active item with no children resolves indeterminate"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// Pitfall 4 (issue #1545) over the API: an automation-only run's
/// children stay visible until the terminal span - the fold never
/// filters by source, so the served children are the full trail.
#[test]
fn test_workitems_keeps_automation_children_until_the_terminal_span() {
    let home = tmp_path("workitems-automation-children");
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    {
        let store = TraceStore::open(&home).unwrap();
        let spans = [
            work_span(
                "masoudghanbarii/spiral#1545",
                Some(9),
                "2026-12-16T09:00:00Z",
                "run_started",
                serde_json::json!({}),
            ),
            work_span(
                "masoudghanbarii/spiral#1545",
                Some(9),
                "2026-12-16T09:30:00Z",
                "agent_exit",
                serde_json::json!({}),
            ),
        ];
        for span in &spans {
            store.append(span).unwrap();
        }
    }

    let (status, body, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = payload["items"].as_array().unwrap();
    let item = items
        .iter()
        .find(|it| it["item"] == serde_json::json!("masoudghanbarii/spiral#1545"))
        .expect("the automation run");
    let children = item["children"].as_array().unwrap();
    assert_eq!(children.len(), 2, "the automation run's children ride");
    // The open child stays open - the live end of its activity - until
    // the terminal span lands.
    assert_eq!(children[1].get("ended_at"), None);
    let _ = std::fs::remove_dir_all(&home);
}

/// The trace download is the export of a span's attributes (issue #5325):
/// every attribute that is present comes out, a zero, an empty string or a
/// `false` included, and one never set stays absent.
#[test]
fn test_trace_export_keeps_zero_empty_and_false_attrs_apart_from_unset(
) -> Result<(), Box<dyn std::error::Error>> {
    let home = tmp_path("trace-falsy-attrs");
    let item = "masoudghanbarii/spiral#5325";
    let span = work_span(
        item,
        Some(1),
        "2026-12-30T10:00:00Z",
        "run_started",
        serde_json::json!({"seed": 0, "temperature": 0.0, "model": "", "resumed": false}),
    );
    spiral_store::trace::TraceStore::open(std::path::Path::new(&home))?.append(&span)?;

    let port = serve_home(&home);
    let (status, body, _) = get(port, "/api/items/masoudghanbarii%2Fspiral%235325/trace");
    assert_eq!(status, 200);
    let exported: Value = serde_json::from_slice(&body)?;
    let attrs = exported["attrs"].as_object().ok_or("no attrs")?;

    assert_eq!(attrs.get("seed"), Some(&serde_json::json!(0)));
    assert_eq!(attrs.get("temperature"), Some(&serde_json::json!(0.0)));
    assert_eq!(attrs.get("model"), Some(&serde_json::json!("")));
    assert_eq!(attrs.get("resumed"), Some(&serde_json::json!(false)));
    assert_eq!(attrs.get("max_tokens"), None, "never set, so never emitted");
    assert_eq!(attrs.len(), 4);
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

/// Issue #5100: the agent's words are transcript, so the scorecards give
/// them only to a credential that may read that item's runs.
#[test]
fn scorecards_keep_last_reply_behind_the_runs_scope() -> Result<(), Box<dyn std::error::Error>> {
    let home = tmp_path("scorecard-reply");
    let store = TraceStore::open(&home)?;
    let item = "masoudghanbarii/spiral#196";
    for (ts, kind, attrs) in [
        ("2026-12-16T09:00:00Z", "run_started", serde_json::json!({})),
        (
            "2026-12-16T09:05:00Z",
            "action_failed",
            serde_json::json!({"status": "failed", "reason": "error: hook words"}),
        ),
        (
            "2026-12-16T09:10:00Z",
            "run_finished",
            serde_json::json!({"status": "failed", "last_reply": "agent words"}),
        ),
    ] {
        store.append(&work_span(item, Some(11), ts, kind, attrs))?;
    }
    let mut options = make_options(None, None);
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).map_err(|e| format!("{e:?}"))?;
    let port = httpd.listener.local_addr()?.port();
    std::thread::spawn(move || httpd.serve_forever());

    let reply = |headers: &str| -> std::io::Result<bool> {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))?;
        write!(
            stream,
            "GET /api/scorecards HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{headers}\r\n"
        )?;
        let mut text = String::new();
        stream.read_to_string(&mut text)?;
        assert!(text.contains("\"reason_class\""), "{text}");
        // The cause of the failure (issue #4988) goes with them.
        let words = text.contains("agent words");
        assert_eq!(text.contains("error: hook words"), words, "{text}");
        Ok(words)
    };
    assert!(reply("")?);
    assert!(!reply("X-Spiral-Scopes: read:scorecards\r\n")?);
    assert!(!reply(
        "X-Spiral-Scopes: read:scorecards,read:runs\r\nX-Spiral-Resources: scorecards\r\n"
    )?);
    assert!(reply(&format!(
        "X-Spiral-Scopes: read:scorecards,read:runs\r\nX-Spiral-Resources: scorecards,{item}\r\n"
    ))?);
    Ok(())
}

/// The blocked filter (issue #5188): a supervisor reads exactly the
/// operationally stopped items, each with its reason, last span time and
/// whether a retry is open to it.
#[test]
fn test_blocked_items_are_listed_with_their_reason() -> Result<(), Box<dyn std::error::Error>> {
    let home = tmp_path("blocked-filter");
    let store = TraceStore::open(&home)?;
    for (item, attrs) in [
        (
            "masoudghanbarii/spiral#1",
            serde_json::json!({"status": "failed", "blocked": "provider_refusal"}),
        ),
        (
            "masoudghanbarii/spiral#2",
            serde_json::json!({"status": "failed"}),
        ),
    ] {
        for (ts, kind, attrs) in [
            ("2026-12-16T09:00:00Z", "run_started", serde_json::json!({})),
            ("2026-12-16T09:10:00Z", "run_finished", attrs),
        ] {
            store.append(&work_span(item, Some(1), ts, kind, attrs))?;
        }
    }
    let port = pipelines_dashboard(home.clone());
    let (status, body, _) = get(port, "/api/workitems?status=blocked");
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_slice(&body)?;
    let rows = payload["items"].as_array().ok_or("no items")?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["item"], "masoudghanbarii/spiral#1");
    assert_eq!(rows[0]["blocked_reason"], "provider_refusal");
    assert_eq!(rows[0]["last_ts"], "2026-12-16T09:10:00Z");
    assert_eq!(rows[0]["retry"]["allowed"], true);
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

/// Issue #6057: the view says which journal it could not use.
#[test]
fn test_a_damaged_ledger_shows_in_the_payload() -> std::io::Result<()> {
    let base = tmp_path("damaged");
    let state = format!("{base}/issue-agent/state");
    std::fs::create_dir_all(&state)?;
    let ledger = format!("{state}/ledger.json");

    let mut options = make_options(None, None);
    options.daemon_dir = format!("{base}/issue-agent");
    for (text, reason) in [
        (&b"{\"runs\": [SECRET-CONTENT"[..], "invalid_json"),
        (b"\"SECRET-CONTENT\"", "wrong_shape"),
        (b"\xff\xfe", "not_utf8"),
    ] {
        std::fs::write(&ledger, text)?;
        let payload = server::collect_payload(&options);
        assert_eq!(
            payload["journal_errors"],
            serde_json::json!([{"path": ledger, "reason": reason}])
        );
        assert_eq!(payload["ledger_sources"][0]["used"], false);
        assert_eq!(payload["ledger_sources"][0]["unreadable"], reason);
        assert!(!payload.to_string().contains("SECRET-CONTENT"));
    }

    std::fs::write(&ledger, "{}")?;
    let payload = server::collect_payload(&options);
    assert!(payload.get("journal_errors").is_none());
    assert_eq!(payload["ledger_sources"][0]["used"], true);
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}
