// Alias API contract tests (issue #1673): the per-repo display-alias
// routes of `spiral serve` - list, get, set, clear - plus the alias
// enrichment on the lifecycle payload and the `alias_set`/`alias_cleared`
// spans the writes stamp.
//
// The routes ride the anonymous loopback dashboard credential
// (DASHBOARD_SCOPES), so no headers are needed - the same edge the app's
// worker uses.

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn tmp_path(tag: &str) -> String {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir()
        .join(format!(
            "spiral-alias-contract-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ))
        .to_string_lossy()
        .to_string()
}

fn serve_home(home: &str) -> u16 {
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
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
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
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .split("\r\n")
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (
        status,
        serde_json::from_slice(&buf[header_end + 4..]).unwrap(),
    )
}

fn post(port: u16, path: &str, body: &Value) -> (u16, Value) {
    let body = body.to_string().into_bytes();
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
    stream.write_all(&body).unwrap();
    stream.flush().unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .split("\r\n")
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (
        status,
        serde_json::from_slice(&buf[header_end + 4..]).unwrap(),
    )
}

/// A trace-store span line of one kind (the alias routes stamp spans).
/// Spans live under `home/traces/<owner>__<repo>/<issue>.jsonl`.
fn spans_of_kind(home: &str, kind: &str) -> Vec<Value> {
    let mut spans = Vec::new();
    let Ok(traces) = std::fs::read_dir(format!("{home}/traces")) else {
        return spans;
    };
    for entry in traces.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&path) else {
            continue;
        };
        for file in files.flatten() {
            let Ok(text) = std::fs::read_to_string(file.path()) else {
                continue;
            };
            for line in text.lines() {
                let Ok(value) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if value["kind"].as_str() == Some(kind) {
                    spans.push(value);
                }
            }
        }
    }
    spans
}

// ------------------------------------------------------------- list/get

#[test]
fn test_alias_list_empty_store_reads_as_empty_table() {
    let home = tmp_path("list-empty");
    let port = serve_home(&home);
    let (status, payload) = get(port, "/api/aliases");
    assert_eq!(status, 200);
    assert_eq!(payload["aliases"], json!({}));
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_alias_get_missing_reads_as_null_alias() {
    let home = tmp_path("get-missing");
    let port = serve_home(&home);
    let (status, payload) = get(port, "/api/aliases/masoudghanbarii%2FR%2338");
    assert_eq!(status, 200);
    assert_eq!(payload["item"], json!("masoudghanbarii/R#38"));
    assert!(payload["alias"].is_null());
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_alias_get_bad_item_is_400() {
    let home = tmp_path("get-bad");
    let port = serve_home(&home);
    let (status, payload) = get(port, "/api/aliases/not-an-item");
    assert_eq!(status, 400);
    assert_eq!(payload["error"], json!("bad_item"));
    std::fs::remove_dir_all(&home).ok();
}

// ---------------------------------------------------------------- set

#[test]
fn test_alias_set_writes_and_stamps_span() {
    let home = tmp_path("set-write");
    let port = serve_home(&home);
    let (status, payload) = post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#38", "alias": "the R fix"}),
    );
    assert_eq!(status, 200);
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["written"], json!(true));
    assert_eq!(payload["alias"], json!("the R fix"));

    let (status, payload) = get(port, "/api/aliases/masoudghanbarii%2FR%2338");
    assert_eq!(status, 200);
    assert_eq!(payload["alias"], json!("the R fix"));

    let (status, payload) = get(port, "/api/aliases");
    assert_eq!(status, 200);
    assert_eq!(
        payload["aliases"]["masoudghanbarii/R#38"],
        json!("the R fix")
    );

    let spans = spans_of_kind(&home, "alias_set");
    assert_eq!(
        spans.len(),
        1,
        "exactly one alias_set span per written edit"
    );
    assert_eq!(spans[0]["item"], json!("masoudghanbarii/R#38"));
    assert_eq!(spans[0]["attrs"]["alias"], json!("the R fix"));
    assert!(spans[0]["attrs"]["previous"].is_null());
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_alias_set_same_value_is_idempotent_without_rewrite() {
    let home = tmp_path("set-idempotent");
    let port = serve_home(&home);
    let (status, payload) = post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#38", "alias": "the R fix"}),
    );
    assert_eq!(status, 200);
    assert_eq!(payload["written"], json!(true));

    // The same alias again: the current value comes back, nothing is
    // rewritten, no span is stamped.
    let (status, payload) = post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#38", "alias": "the R fix"}),
    );
    assert_eq!(status, 200);
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["alias"], json!("the R fix"));
    assert_eq!(
        payload["written"],
        json!(false),
        "re-setting is not a write"
    );
    assert!(payload.get("span").is_none());

    assert_eq!(spans_of_kind(&home, "alias_set").len(), 1);
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_alias_set_renames_carry_previous_in_span() {
    let home = tmp_path("set-rename");
    let port = serve_home(&home);
    post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#38", "alias": "first name"}),
    );
    let (_, payload) = post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#38", "alias": "second name"}),
    );
    assert_eq!(payload["written"], json!(true));
    let spans = spans_of_kind(&home, "alias_set");
    assert_eq!(spans.len(), 2);
    let renamed = spans
        .iter()
        .find(|s| s["attrs"]["alias"] == json!("second name"))
        .expect("the rename span exists");
    assert_eq!(renamed["attrs"]["previous"], json!("first name"));
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_alias_set_empty_alias_is_400() {
    let home = tmp_path("set-empty");
    let port = serve_home(&home);
    let (status, payload) = post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#38", "alias": "   "}),
    );
    assert_eq!(status, 400);
    assert_eq!(payload["error"], json!("bad_alias"));
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_alias_set_bad_item_is_400() {
    let home = tmp_path("set-bad-item");
    let port = serve_home(&home);
    let (status, payload) = post(
        port,
        "/api/aliases",
        &json!({"item": "garbage", "alias": "x"}),
    );
    assert_eq!(status, 400);
    assert_eq!(payload["error"], json!("bad_item"));
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_alias_set_non_object_body_is_400() {
    let home = tmp_path("set-bad-body");
    let port = serve_home(&home);
    let (status, payload) = post(port, "/api/aliases", &json!(["not", "an", "object"]));
    assert_eq!(status, 400);
    assert_eq!(payload["error"], json!("bad_body"));
    std::fs::remove_dir_all(&home).ok();
}

// --------------------------------------------------------------- clear

#[test]
fn test_alias_clear_removes_and_stamps_span() {
    let home = tmp_path("clear-write");
    let port = serve_home(&home);
    post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#38", "alias": "the R fix"}),
    );
    let (status, payload) = post(
        port,
        "/api/aliases/clear",
        &json!({"item": "masoudghanbarii/R#38"}),
    );
    assert_eq!(status, 200);
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["written"], json!(true));
    assert_eq!(payload["cleared"], json!("the R fix"));

    let (_, payload) = get(port, "/api/aliases");
    assert_eq!(payload["aliases"], json!({}), "the table is empty again");

    let spans = spans_of_kind(&home, "alias_cleared");
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0]["attrs"]["alias"], json!("the R fix"));
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_alias_clear_missing_is_noop() {
    let home = tmp_path("clear-missing");
    let port = serve_home(&home);
    let (status, payload) = post(
        port,
        "/api/aliases/clear",
        &json!({"item": "masoudghanbarii/R#38"}),
    );
    assert_eq!(status, 200);
    assert_eq!(
        payload["written"],
        json!(false),
        "nothing was there to clear"
    );
    assert!(spans_of_kind(&home, "alias_cleared").is_empty());
    std::fs::remove_dir_all(&home).ok();
}

// ----------------------------------------------------------- enrichment

#[test]
fn test_lifecycle_payload_carries_aliases_additively() {
    let home = tmp_path("enrich");
    std::fs::create_dir_all(&home).unwrap();
    let log_path = format!("{home}/daemon.jsonl");
    let lines = [
        json!({"ts": "2026-12-09T21:49:28+00:00", "kind": "queued",
            "event": "issues", "repo": "masoudghanbarii/R", "issue": 38,
            "action": "opened", "delivery": "dl", "queue_size": 1})
        .to_string(),
        // An in-flight run of a *second* item: it lands in the assignments
        // map (keyed `repo#issue`), so the enrichment has an entry to touch.
        json!({"ts": "2026-12-09T21:50:00+00:00", "kind": "run_started",
            "run_id": 7, "repo": "masoudghanbarii/R", "issue": 39,
            "event": "issues", "action": "opened"})
        .to_string(),
    ];
    std::fs::write(&log_path, lines.join("\n") + "\n").unwrap();
    let port = {
        let mut options = Options {
            client_dir: String::new(),
            port: 0,
            bind: "127.0.0.1".to_string(),
            ledger: String::new(),
            logs_dir: String::new(),
            daemon_log: log_path,
            daemon_dir: String::new(),
            daemon_dir_hint: String::new(),
            observability: String::new(),
            auth_token: String::new(),
            factory_root: String::new(),
            home: home.clone(),
            requested_port: 0,
        };
        // The daemon-dir discovery would otherwise pick up the real
        // machine's daemon home; this test owns its sources entirely.
        options.daemon_dir = home.clone();
        let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
        let p = httpd.listener.local_addr().unwrap().port();
        std::thread::spawn(move || httpd.serve_forever());
        p
    };

    // Without aliases: the queue row carries a null alias, the raw
    // identity untouched.
    let (status, payload) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    let queue = payload["queue"].as_array().unwrap();
    assert_eq!(queue[0]["repo"], json!("masoudghanbarii/R"));
    assert_eq!(queue[0]["issue"], json!(38));
    assert!(queue[0]["alias"].is_null());

    // The assignments map carries in-flight runs: item 39's entry gains
    // the alias too (set below), while the queued item 38 has no entry.
    // Set aliases for both, then read.
    post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#38", "alias": "the R fix"}),
    );
    post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#39", "alias": "the runner"}),
    );
    let (status, payload) = get(port, "/api/lifecycle");
    assert_eq!(status, 200);
    let queue = payload["queue"].as_array().unwrap();
    assert_eq!(
        queue[0]["alias"],
        json!("the R fix"),
        "queue row gains the alias"
    );
    assert_eq!(queue[0]["issue"], json!(38), "raw identity stays");
    let assignments = payload["assignments"].as_object().unwrap();
    let entry = assignments
        .get("masoudghanbarii/R#39")
        .expect("the in-flight run lands in the assignments map");
    assert_eq!(
        entry["alias"],
        json!("the runner"),
        "assignment entry gains the alias"
    );
    assert!(
        assignments.get("masoudghanbarii/R#38").is_none(),
        "the queued item has no assignment entry"
    );
    std::fs::remove_dir_all(&home).ok();
}

/// The lifecycle payload of a served home (the enrichment tests' read).
#[allow(dead_code)]
fn lifecycle_of(port: u16) -> (u16, Value) {
    get(port, "/api/lifecycle")
}

// ------------------------------------------------- authorization scope

#[test]
fn test_alias_routes_accept_the_dashboard_credential() {
    // No X-Spiral-* headers at all: the anonymous loopback dashboard
    // credential governs. Both the read and the write scopes were added
    // to DASHBOARD_SCOPES, so these succeed unauthenticated.
    let home = tmp_path("authz");
    let port = serve_home(&home);
    let (status, _) = get(port, "/api/aliases");
    assert_eq!(status, 200, "read:aliases is in DASHBOARD_SCOPES");
    let (status, _) = post(
        port,
        "/api/aliases",
        &json!({"item": "masoudghanbarii/R#38", "alias": "x"}),
    );
    assert_eq!(status, 200, "write:aliases is in DASHBOARD_SCOPES");
    std::fs::remove_dir_all(&home).ok();
}
