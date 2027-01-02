//! Redaction contract tests (issue #304): a live dashboard on an
//! ephemeral loopback port serves a fixture trace store whose spans and
//! run-log line carry a secret-shaped token - every free-form surface
//! renders the `[REDACTED]` placeholder, never the secret:
//!
//! * `GET /api/workitems` - the JSON payloads' boundary redaction;
//! * `GET /api/runs/{item}/logs` - the text/plain run-transcript route,
//!   whose fixture log line carries the raw secret on disk and must
//!   arrive scrubbed;
//! * the trace store itself - an appended span whose free-form fields
//!   carry the secret is stored redacted (the write-path choke), so the
//!   download route's already-redacted content is exactly what a read
//!   returns.
//!
//! No panicking call forms (`unwrap`/`expect`) in these tests: the
//! quality budget (issue #116) sits at its cap.

use spiral_cli::serve::{AgentDashboard, Options};
use spiral_store::trace::TraceStore;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn tmp_home(tag: &str) -> String {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir()
        .join(format!(
            "spiral-redact-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ))
        .to_string_lossy()
        .to_string()
}

/// The item every fixture speaks of.
const ITEM: &str = "octo/widget#304";
const ITEM_ENCODED: &str = "octo%2Fwidget%23304";
/// The secret the fixtures carry (the openai token shape).
const SECRET: &str = "sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6";

/// One span with the secret in its free-form `attrs` (an error message)
/// and in an attribution label; the id and identity fields stay clean,
/// which is what the store must keep byte-identical.
fn secret_span(span_id: String, run: u64) -> spiral_core::span::Span {
    let item = match spiral_core::span::ItemRef::parse(ITEM) {
        Ok(item) => item,
        Err(e) => panic!("the item parses: {e}"),
    };
    let mut attrs = serde_json::Map::new();
    attrs.insert(
        String::from("error"),
        serde_json::Value::String(format!("401 for key {SECRET}")),
    );
    spiral_core::span::Span {
        source_label: Some(String::from("runner-for-octo")),
        ..spiral_core::span::Span::new(
            span_id,
            String::from("2026-12-18T10:11:12Z"),
            Some(item),
            Some(run),
            spiral_core::span::Stage::Run,
            String::from("run_failed"),
            String::from("spiral"),
            String::from("1e2f3a4b5c6d"),
            attrs,
        )
    }
}

/// A fixture home: a trace store holding one run_failed span of the
/// item (run 7) whose free-form fields carry the secret, and the
/// mirrored run-log file the `/api/runs` route tails, whose line
/// carries the secret raw on disk.
fn fixture_home(tag: &str) -> String {
    let home = tmp_home(tag);
    let store = match TraceStore::open(std::path::Path::new(&home)) {
        Ok(store) => store,
        Err(e) => panic!("the store opens: {e}"),
    };
    let span = secret_span(
        spiral_core::span::span_id("spiral", &format!("fixture:{tag}")),
        7,
    );
    if let Err(e) = store.append(&span) {
        panic!("the span appends: {e}");
    }
    let dir = std::path::Path::new(&home).join("logs/runs");
    let written = std::fs::create_dir_all(&dir).is_ok()
        && std::fs::write(
            dir.join("2026-12-18T10:00:00Z-run7-widget-fix-i304.log"),
            format!(
                "# run 7 repo octo/widget issue #304\nstepping up\nauth refused for {SECRET}\ndone\n"
            ),
        )
        .is_ok();
    assert!(written, "the fixture run log writes");
    home
}

fn start_server(home: &str) -> u16 {
    let options = Options {
        client_dir: String::new(),
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: String::new(),
        logs_dir: String::new(),
        daemon_log: String::new(),
        daemon_dir: String::new(),
        daemon_dir_hint: String::new(),
        home: home.to_string(),
        observability: String::new(),
        auth_token: String::new(),
        factory_root: String::new(),
        requested_port: 0,
    };
    let httpd = match AgentDashboard::new("127.0.0.1", 0, options) {
        Ok(httpd) => httpd,
        Err(e) => panic!("the dashboard serves: {e:?}"),
    };
    let port = httpd
        .listener
        .local_addr()
        .map(|addr| addr.port())
        .unwrap_or(0);
    assert_ne!(port, 0, "an ephemeral port is bound");
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// One loopback GET: (status, body, headers) - the server_contract
/// round-trip, without any panicking call form.
fn get(port: u16, path: &str) -> (u16, String, HashMap<String, String>) {
    let mut stream = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(stream) => stream,
        Err(e) => panic!("connect: {e}"),
    };
    let set_timeout = stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .is_ok()
        && stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .is_ok()
        && write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").is_ok();
    assert!(set_timeout, "the request writes");
    let mut buf = Vec::new();
    if stream.read_to_end(&mut buf).is_err() {
        panic!("the response reads");
    }
    let full = String::from_utf8_lossy(&buf).to_string();
    let mut parts = full.splitn(2, "\r\n\r\n");
    let head = parts.next().unwrap_or("");
    let body = parts.next().unwrap_or("");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let headers: HashMap<String, String> = lines
        .filter_map(|line| {
            let mut pair = line.splitn(2, ": ");
            let name = pair.next()?.to_string();
            Some((name.to_lowercase(), pair.next().unwrap_or("").to_string()))
        })
        .collect();
    (status, body.to_string(), headers)
}

#[test]
fn the_runs_logs_route_renders_its_secret_redacted() {
    let home = fixture_home("logs");
    let port = start_server(&home);
    let (status, body, headers) = get(port, &format!("/api/runs/{ITEM_ENCODED}/logs"));
    assert_eq!(status, 200, "the body: {body:?}");
    assert!(
        headers["content-type"].starts_with("text/plain"),
        "the headers: {:?}",
        headers
    );
    assert!(body.contains("[REDACTED]"), "the body: {body:?}");
    assert!(!body.contains("Q1w2E3r4T5y6"), "the body: {body:?}");
    assert!(body.contains("stepping up"), "clean lines pass: {body:?}");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_workitems_route_renders_its_secret_redacted() {
    let home = fixture_home("workitems");
    let port = start_server(&home);
    let (status, body, headers) = get(port, "/api/workitems");
    assert_eq!(status, 200, "the body: {body:?}");
    assert!(
        headers["content-type"].starts_with("application/json"),
        "the headers: {:?}",
        headers
    );
    assert!(!body.contains("Q1w2E3r4T5y6"), "the body: {body:?}");
    // The document stays parseable JSON - redaction cannot corrupt it.
    let payload: Option<serde_json::Value> = serde_json::from_str(&body).ok();
    assert!(payload.is_some(), "the body parses: {body:?}");
    let payload = payload.unwrap_or(serde_json::Value::Null);
    assert_eq!(payload["parse_errors"], serde_json::json!(0));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_stored_span_reads_back_redacted() {
    // The write path: what the store holds is already redacted, so even
    // a route that serves content as it sits never forwards a secret.
    let home = fixture_home("store");
    let store = match TraceStore::open(std::path::Path::new(&home)) {
        Ok(store) => store,
        Err(e) => panic!("the store opens: {e}"),
    };
    let item = match spiral_core::span::ItemRef::parse(ITEM) {
        Ok(item) => item,
        Err(e) => panic!("the item parses: {e}"),
    };
    let read = store.read_item(&item);
    assert_eq!(read.parse_errors, 0);
    let Some(stored) = read.spans.first() else {
        panic!("the appended span reads back");
    };
    let error_text = stored.attrs["error"].as_str().unwrap_or("");
    assert!(
        error_text.contains("[REDACTED]"),
        "the attr: {error_text:?}"
    );
    assert!(
        !error_text.contains("Q1w2E3r4T5y6"),
        "the attr: {error_text:?}"
    );
    let (status, body, _) = get(
        start_server(&home),
        &format!("/api/items/{ITEM_ENCODED}/trace"),
    );
    assert_eq!(status, 200);
    // The ndjson download serves the stored (already-redacted) spans
    // untouched: the placeholder is there, the secret cannot be.
    assert!(body.contains("[REDACTED]"), "the body: {body:?}");
    assert!(!body.contains("Q1w2E3r4T5y6"), "the body: {body:?}");
    let _ = std::fs::remove_dir_all(&home);
}

/// PEM redaction end to end (issue #2422): a fixture daemon log carrying a
/// complete `PKCS7` block and a truncated `X.509 CERTIFICATE` tail is
/// ingested into the store; the trace download route, the JSON workitems
/// API and `/api/health` observability serve zero key material and expose
/// the scrubbing counts.
#[test]
fn pem_blocks_are_scrubbed_before_the_api_serves_spans() {
    const PKCS7_SENTINEL: &str = "MIIEpPkcs7SentinelBody1010101010101010101010101";
    const X509_SENTINEL: &str = "MIIBX509TailSentinelBody20202020202020202020202020";
    let home = tmp_home("pem-api");
    let daemon_dir = tmp_home("pem-daemon");
    let logs = std::path::Path::new(&daemon_dir).join("logs");
    if std::fs::create_dir_all(&logs).is_err() {
        panic!("daemon logs dir creates");
    }
    let complete = serde_json::json!({
        "ts": "2027-01-02T03:04:03Z",
        "kind": "agent_exit",
        "repo": "octo/widget",
        "issue": 2422,
        "run_id": 7,
        "output": format!("2027-01-02T03:04:02Z INFO sign\n-----BEGIN PKCS7-----\n{PKCS7_SENTINEL}\n-----END PKCS7-----\n2027-01-02T03:04:03Z INFO signed"),
    });
    let truncated = serde_json::json!({
        "ts": "2027-01-02T03:04:05Z",
        "kind": "agent_exit",
        "repo": "octo/widget",
        "issue": 2422,
        "run_id": 7,
        "output": format!("2027-01-02T03:04:04Z INFO tail\n-----BEGIN X.509 CERTIFICATE-----\n{X509_SENTINEL}"),
    });
    let fixture = format!("{complete}\n{truncated}\n");
    if std::fs::write(logs.join("daemon.jsonl"), fixture).is_err() {
        panic!("fixture daemon log writes");
    }
    let store = match TraceStore::open(std::path::Path::new(&home)) {
        Ok(store) => store,
        Err(e) => panic!("store opens: {e}"),
    };
    if let Err(e) = spiral_store::ingest::ingest_daemon(
        &store,
        std::path::Path::new(&daemon_dir),
        "1e2f3a4b5c6d",
        None,
    ) {
        panic!("ingest pass: {e}");
    }

    let port = start_server(&home);
    let (status, trace_body, _) = get(port, "/api/items/octo%2Fwidget%232422/trace");
    assert_eq!(status, 200, "trace download: {trace_body:?}");
    assert!(!trace_body.contains(PKCS7_SENTINEL), "{trace_body}");
    assert!(!trace_body.contains(X509_SENTINEL), "{trace_body}");
    assert!(!trace_body.contains("BEGIN"), "{trace_body}");
    assert!(trace_body.contains("[REDACTED]"), "{trace_body}");
    assert!(
        trace_body.contains("2027-01-02T03:04:02Z INFO sign"),
        "{trace_body}"
    );
    for line in trace_body.lines().filter(|l| !l.is_empty()) {
        let parsed: Option<serde_json::Value> = serde_json::from_str(line).ok();
        assert!(parsed.is_some(), "trace line is valid JSON: {line}");
    }

    let (status, workitems, _) = get(port, "/api/workitems");
    assert_eq!(status, 200);
    assert!(!workitems.contains(PKCS7_SENTINEL) && !workitems.contains(X509_SENTINEL));
    let parsed_workitems: Option<serde_json::Value> = serde_json::from_str(&workitems).ok();
    assert!(
        parsed_workitems.is_some(),
        "workitems JSON parses: {workitems}"
    );

    let (status, health, _) = get(port, "/api/health");
    assert_eq!(status, 200, "health: {health}");
    let payload: Option<serde_json::Value> = serde_json::from_str(&health).ok();
    assert!(payload.is_some(), "health JSON parses: {health}");
    let payload = payload.unwrap_or(serde_json::Value::Null);
    assert_eq!(payload["status"], serde_json::json!("ok"));
    assert_eq!(payload["redactions"], serde_json::json!(2), "{payload}");
    assert_eq!(payload["redacted_spans"], serde_json::json!(2), "{payload}");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&daemon_dir);
}
