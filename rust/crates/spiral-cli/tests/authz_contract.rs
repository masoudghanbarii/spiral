//! Authorization contract tests (issue #124) - the credential-scoped
//! authorization of every route class in one suite: scope-header
//! presentation and the multi-header merge, the response-field gate on
//! the work-item board and the stream snapshot, the WebSocket upgrade's
//! connection-time rejections, the route matrix (a credential scoped to
//! one resource cannot reach another), and the resource-scoped API key
//! against every item-scoped route type (JSON, file download, log
//! retrieval, WebSocket).

use spiral_cli::serve as server;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::authz;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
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
        .join(format!("spiral-authz-{}-{}-{}", std::process::id(), tag, n))
        .to_string_lossy()
        .to_string()
}

/// The item the fixtures stamp provenance onto (item A).
const ITEM_A: &str = "masoudghanbarii/spiral#122";
/// The item outside the resource-scoped key's allow-list (item B).
const ITEM_B: &str = "masoudghanbarii/spiral#123";

fn item_urlencoded(item: &str) -> String {
    item.replace('#', "%23").replace('/', "%2F")
}

/// The fixture spans' timestamps are literal ISO stamps (the same shape
/// the store round-trips), not computed from the run number.
fn span(now: u64, id_tag: &str, item: &str, kind: &str) -> Span {
    let item_ref = ItemRef::parse(item).expect("a valid item ref");
    Span::new(
        span_id("spiral", &format!("{id_tag}:{item}:{kind}:{now}")),
        format!("2026-12-1{}T21:00:00Z", (now % 10)),
        Some(item_ref),
        Some(6),
        Stage::Run,
        kind,
        "spiral",
        "3fa9c1e2b7d0",
        serde_json::Map::new(),
    )
}

/// A fixture store with item A (stamped: provenance + attribution +
/// origin ticket, with a run log and a queued state) and item B (one
/// bare span). Returns the home path.
fn make_store(home: &str) -> String {
    std::fs::create_dir_all(format!("{home}/logs/runs")).unwrap();
    let store = TraceStore::open(home).expect("a fresh store");
    // Item A: the queued span carries the gated optional fields - the
    // task provenance (created_by_*), the creator/role identity and
    // origin ticket (the #106 attribution) and the originating URL.
    let mut a = span(1700000000, "seed", ITEM_A, "queued");
    a.source_identity = Some("github-webhook-123".to_string());
    a.source_label = Some("Masoud".to_string());
    a.creator_identity = Some("masoudghanbarii".to_string());
    a.origin_ticket = Some("masoudghanbarii/spiral#121".to_string());
    a.created_by_run = Some(6);
    a.created_by_automation = Some("builder-1".to_string());
    store.append(&a).expect("span appended");
    // Item B: one bare span, no optional fields at all.
    store
        .append(&span(1700000001, "seed", ITEM_B, "queued"))
        .expect("span appended");
    // A run log for item A's run 6 (the log retrieval route's data).
    std::fs::write(
        format!("{home}/logs/runs/20260101T000000Z-run6-spiral-i122.log"),
        "# run 6 repo masoudghanbarii/spiral issue #122\nrun line one\nrun line two\n",
    )
    .unwrap();
    home.to_string()
}

fn serve_options(home: &str) -> Options {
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
        requested_port: 0,
        factory_root: String::new(),
    }
}

fn start_server(home: &str) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, serve_options(home)).unwrap();
    let port = httpd.local_port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

type Headers = Vec<(&'static str, String)>;

/// One raw HTTP/1.0 round trip with arbitrary headers (repeated names
/// stay, the authz contract's own regression pin).
fn request(
    port: u16,
    method: &str,
    path: &str,
    headers: &Headers,
    body: Option<&[u8]>,
) -> (u16, Vec<u8>, HashMap<String, String>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut head = format!("{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n");
    for (name, value) in headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    let body_len = body.map(|b| b.len()).unwrap_or(0);
    if method == "POST" {
        write!(
            stream,
            "{head}Content-Type: application/json\r\nContent-Length: {body_len}\r\n\r\n"
        )
        .unwrap();
    } else {
        write!(stream, "{head}\r\n").unwrap();
    }
    if let Some(body) = body {
        stream.write_all(body).unwrap();
    }
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break, // the read timeout - one-shot responses ended
        }
    }
    let (status, _, headers, body) = split_head(&buf);
    (status, body, headers)
}

fn split_head(buf: &[u8]) -> (u16, String, HashMap<String, String>, Vec<u8>) {
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in head.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    let body = buf[header_end + 4..].to_vec();
    (status, head, headers, body)
}

fn scopes(values: &[&str]) -> Headers {
    values
        .iter()
        .map(|value| ("X-Spiral-Scopes", value.to_string()))
        .collect()
}

fn keyed(key: &str) -> Headers {
    vec![("X-Spiral-Key", key.to_string())]
}

fn json(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).expect("a JSON body")
}

// ------------------------------------------------- multi-header merge test

#[test]
fn test_multi_scope_headers_merge_into_the_effective_set() {
    // issue #124 regression: two separate `X-Spiral-Scopes` headers -
    // both recognized, both merged. A server reading only the first
    // header loses `read:provenance`, and the gated fields the second
    // header permits never ship: this assertion fails there.
    let home = make_store(&tmp_home("merge"));
    let port = start_server(&home);

    let mut headers = scopes(&["read:workitems"]);
    headers.extend(scopes(&["read:provenance"]));
    let (status, body, _) = request(port, "GET", "/api/workitems", &headers, None);
    assert_eq!(status, 200);
    let item = item_row(&body, ITEM_A);
    assert_eq!(
        item["created_by_automation"],
        serde_json::json!("builder-1"),
        "the merged set admits the gated fields"
    );
    assert_eq!(item["created_by_run"], serde_json::json!(6));
}

fn item_row(body: &[u8], item: &str) -> serde_json::Value {
    item_row_opt(body, item).unwrap_or_default()
}

/// The row lookup without a panicking call (the quality budget counts
/// them): a missing row surfaces as a failed assertion at the call
/// site, not a panic here.
fn item_row_opt(body: &[u8], item: &str) -> Option<serde_json::Value> {
    json(body)["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["item"] == serde_json::json!(item))
        .cloned()
}

// ------------------------------------------------- response-field gate test

#[test]
fn test_optional_task_and_role_fields_gated_by_scope() {
    let home = make_store(&tmp_home("gate"));
    let port = start_server(&home);

    // The base-scope credential: the gated task/role fields are absent,
    // the ungated ones intact.
    let headers = scopes(&["read:workitems"]);
    let (status, body, _) = request(port, "GET", "/api/workitems", &headers, None);
    assert_eq!(status, 200);
    let a = item_row(&body, ITEM_A);
    for field in authz::PROVENANCE_FIELDS {
        assert!(
            a.get(field).is_none(),
            "a base-scope caller received the gated field {field}"
        );
    }
    assert!(a.get("item").is_some(), "the ungated keys stay");

    // The elevated credential: the same route, the fields present (the
    // two scopes ride on two headers - the merge, the pitfall's fix).
    let mut headers = scopes(&["read:workitems"]);
    headers.extend(scopes(&["read:provenance"]));
    let (status, body, _) = request(port, "GET", "/api/workitems", &headers, None);
    assert_eq!(status, 200);
    let a = item_row(&body, ITEM_A);
    assert_eq!(a["created_by_automation"], serde_json::json!("builder-1"));
    assert_eq!(a["created_by_run"], serde_json::json!(6));
    assert_eq!(a["creator_identity"], serde_json::json!("masoudghanbarii"));
    assert_eq!(
        a["origin_ticket"],
        serde_json::json!("masoudghanbarii/spiral#121")
    );
    assert_eq!(
        a["source_identity"],
        serde_json::json!("github-webhook-123")
    );
}

// ------------------------------------------------- WebSocket upgrade tests

const WS_CLIENT_KEY: &str = "x3JJHMbDL1EzLkh9GBhXDw==";
const WS_EXPECTED_ACCEPT: &str = "HSmrc0sMlYUkAGmm5OPpG2HaGWk=";

/// The WebSocket handshake round trip: (status, headers, response-frame
/// payloads, raw body bytes). For a denial the body is the JSON
/// refusal and no frame answers; for a 101 the frames answer.
fn ws_upgrade(
    port: u16,
    headers: &Headers,
    query: &str,
) -> (u16, HashMap<String, String>, Vec<String>, Vec<u8>) {
    let path = if query.is_empty() {
        "/api/stream".to_string()
    } else {
        format!("/api/stream?{query}")
    };
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut head = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    for (name, value) in headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str(&format!(
        "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {WS_CLIENT_KEY}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    ));
    stream.write_all(head.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    // Read until two response frames sit behind the head (the 101's
    // hello + update), or the socket closes under us - the denial's
    // one-shot response ends at its own close.
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            if parse_frames(&buf[pos + 4..]).len() >= 2 {
                break;
            }
        }
        if buf.len() > 256_000 {
            break; // the loop's backstop, never the contract's path
        }
    }
    let (_, head, headers, body) = split_head(&buf);
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, headers, parse_frames(&body), body.to_vec())
}

/// Every complete frame at the front of the bytes (server frames are
/// unmasked; a partial tail frame is ignored until more bytes come).
fn parse_frames(bytes: &[u8]) -> Vec<String> {
    let mut payloads = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        match authz::ws_parse_frame(&bytes[at..], false) {
            Some((frame, used)) => {
                if frame.opcode == 0x1 {
                    payloads.push(String::from_utf8(frame.payload).unwrap());
                }
                at += used;
            }
            None => break,
        }
    }
    payloads
}

#[test]
fn test_websocket_under_scoped_credential_rejected_before_upgrade() {
    let home = make_store(&tmp_home("ws-deny"));
    let port = start_server(&home);
    // The credential lacks the stream scope: the denial is the JSON
    // refusal - no 101, no Upgrade header - i.e. rejected before the
    // upgrade completes.
    let headers = scopes(&["read:workitems"]);
    let (status, headers, frames, body) = ws_upgrade(port, &headers, "");
    assert_eq!(status, 403, "an under-scoped subscriber is refused");
    assert!(
        !headers.contains_key("sec-websocket-accept"),
        "no handshake answered an under-scoped request"
    );
    assert!(
        headers
            .get("upgrade")
            .map(|v| !v.eq_ignore_ascii_case("websocket"))
            .unwrap_or(true),
        "no upgrade header rides the refusal"
    );
    assert!(frames.is_empty(), "no frames flow on a refusal");
    let refusal = json(&body);
    assert_eq!(refusal["error"], serde_json::json!("insufficient_scope"));
    assert_eq!(refusal["required_scope"], serde_json::json!("read:stream"));
}

#[test]
fn test_websocket_upgrade_completes_authorized_and_frames_flow() {
    let home = make_store(&tmp_home("ws-ok"));
    let port = start_server(&home);
    // Anonymous callers adopt the loopback console credential - its
    // default scopes include the stream.
    let console: Headers = Vec::new();
    let (status, headers, frames, _) = ws_upgrade(port, &console, "");
    assert_eq!(status, 101, "the upgrade completes");
    assert_eq!(
        headers.get("sec-websocket-accept").map(String::as_str),
        Some(WS_EXPECTED_ACCEPT),
        "the RFC 6455 accept digest"
    );
    assert_eq!(
        headers.get("upgrade").map(String::as_str),
        Some("websocket"),
        "the upgrade header"
    );
    assert!(frames.len() >= 2, "frames flowed: {frames:?}");
    let hello: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
    assert_eq!(hello["type"], serde_json::json!("hello"));
    let update: serde_json::Value = serde_json::from_str(&frames[1]).unwrap();
    assert_eq!(update["type"], serde_json::json!("update"));
    // The console holds the field scope: the gated fields ride.
    assert!(
        update.to_string().contains("created_by_automation"),
        "the console's snapshot carries the provenance"
    );
}

#[test]
fn test_websocket_board_subscription_gates_fields_for_keys() {
    // A key holds the stream scope but not the field scope: the update
    // frame's items carry no gated fields.
    let home = make_store(&tmp_home("ws-gate"));
    std::fs::write(
        format!("{home}/api_credentials.json"),
        serde_json::json!({"credentials": [{
            "id": "stream-key", "key": "spk-stream",
            "scopes": ["read:stream"], "resources": []
        }]})
        .to_string(),
    )
    .unwrap();
    let port = start_server(&home);
    let headers = keyed("spk-stream");
    let (status, _, frames, _) = ws_upgrade(port, &headers, "");
    assert_eq!(status, 101);
    let update: serde_json::Value = serde_json::from_str(&frames[1]).unwrap();
    for field in authz::PROVENANCE_FIELDS {
        assert!(
            !update.to_string().contains(field),
            "the stream frame leaked {field} to a field-scoped-out credential"
        );
    }
}

#[test]
fn test_websocket_one_item_subscription_outside_the_key_scope_rejected() {
    let home = make_store(&tmp_home("ws-item"));
    std::fs::write(
        format!("{home}/api_credentials.json"),
        serde_json::json!({"credentials": [{
            "id": "automation-a", "key": "spk-test-key",
            "scopes": ["read:stream"], "resources": [ITEM_A]
        }]})
        .to_string(),
    )
    .unwrap();
    let port = start_server(&home);
    // The key is scoped to item A: subscribing to item A completes;
    // item B is out of the boundary before the upgrade.
    let headers = keyed("spk-test-key");
    let query = format!("item={}", item_urlencoded(ITEM_A));
    let (status, _, frames, _) = ws_upgrade(port, &headers, &query);
    assert_eq!(status, 101, "the subscribed item is inside the scope");
    assert!(
        frames
            .iter()
            .any(|frame| serde_json::from_str::<serde_json::Value>(frame)
                .map(|payload| payload["item"] == ITEM_A)
                .unwrap_or(false)),
        "the hello names the subscribed item"
    );
    let query = format!("item={}", item_urlencoded(ITEM_B));
    let (status, headers, frames, _) = ws_upgrade(port, &headers, &query);
    assert_eq!(status, 403, "item B is outside the scope");
    assert!(!headers.contains_key("sec-websocket-accept"));
    assert!(frames.is_empty());
}

// ------------------------------------------------- the route matrix test

/// Every board-wide JSON route: name, path, the scope that governs it.
const ROUTES: [(&str, &str, &str); 16] = [
    ("lifecycle", "/api/lifecycle", "read:lifecycle"),
    ("workitems", "/api/workitems", "read:workitems"),
    ("scorecards", "/api/scorecards", "read:scorecards"),
    ("experiments", "/api/experiments", "read:experiments"),
    ("metrics", "/api/metrics", "read:metrics"),
    (
        "stage_history",
        "/api/stage_history?stage=run",
        "read:stage_history",
    ),
    ("hooks", "/api/hooks", "read:hooks"),
    ("triggers", "/api/triggers", "read:triggers"), // issue #131
    ("dora", "/api/dora", "read:dora"),             // issue #239
    ("usage", "/api/usage", "read:usage"),          // issue #5127
    ("forecast", "/api/forecast", "read:forecast"), // issue #5008
    ("alerts", "/api/alerts", "read:alerts"),       // issue #5240
    ("skills", "/api/skills", "read:skills"),       // issue #5233
    (
        "integrations",
        "/api/integrations",
        "read:integrations", // issue #209
    ),
    (
        "notifications",
        "/api/notifications",
        "read:notifications", // issue #298
    ),
    (
        "work_sessions",
        "/api/work-sessions",
        "read:work_sessions", // issue #1646
    ),
];

#[test]
fn test_every_json_route_enforces_its_scope_consistently() {
    let home = make_store(&tmp_home("matrix"));
    let port = start_server(&home);

    // The audit: for every route, a credential holding one of the
    // others but not this one is refused with the named scope - no
    // route class skips the checker.
    for (name, path, scope) in ROUTES {
        for (_, _, other) in ROUTES {
            if other == scope {
                continue;
            }
            let headers = scopes(&[other]);
            let (status, body, _) = request(port, "GET", path, &headers, None);
            assert_ne!(status, 200, "{name} let a {other}-only credential through");
            let refusal = json(&body);
            assert_eq!(refusal["error"], serde_json::json!("insufficient_scope"));
            assert_eq!(
                refusal["required_scope"],
                serde_json::json!(scope),
                "{name} names the scope it needs"
            );
        }
        // The route's own scope answers 200.
        let headers = scopes(&[scope]);
        let (status, _, _) = request(port, "GET", path, &headers, None);
        assert_eq!(status, 200, "{name} accepts its own scope");
    }

    // A credential with no usable scope reaches nothing.
    let headers = scopes(&["read:nonexistent"]);
    for (_, path, _) in ROUTES {
        let (status, _, _) = request(port, "GET", path, &headers, None);
        assert_eq!(status, 403, "a scopeless credential is refused on {path}");
    }
}

/// The trigger routes' write scope (issue #131): a read-only
/// credential cannot write a rule; a write-capable one reaches the
/// route, and on an unmigrated store the strictly-opt-in refusal names
/// the migration.
#[test]
fn test_triggers_writes_need_write_scope_and_absent_artifact_refuses_cleanly() {
    let home = make_store(&tmp_home("triggers-scope"));
    let port = start_server(&home);

    // A read-only credential is refused before any dispatch.
    let headers = scopes(&["read:triggers"]);
    let (status, body, _) = request(
        port,
        "POST",
        "/api/triggers",
        &headers,
        Some(br#"{"id": "on-merge", "event": "pr_merged"}"#),
    );
    assert_eq!(status, 403);
    assert_eq!(
        json(&body)["error"],
        serde_json::json!("insufficient_scope")
    );

    // The write scope reaches the route: on this store the artifact is
    // absent, so the strictly-opt-in refusal answers (400) with the
    // migration hint - not a raw 500.
    let headers = scopes(&["write:triggers"]);
    for path in [
        "/api/triggers",
        "/api/triggers/update",
        "/api/triggers/delete",
    ] {
        let (status, body, _) = request(
            port,
            "POST",
            path,
            &headers,
            Some(br#"{"id": "on-merge", "event": "pr_merged"}"#),
        );
        assert_eq!(status, 400, "on {path}");
        assert_eq!(json(&body)["error"], serde_json::json!("triggers_absent"));
    }
}

#[test]
fn test_the_loopback_console_default_keeps_every_route() {
    // The shipped dashboard page and its fetches send no headers: the
    // explicit console credential governs and everything answers.
    let home = make_store(&tmp_home("anon"));
    let port = start_server(&home);
    for (name, path, _) in ROUTES {
        let (status, _, _) = request(port, "GET", path, &Vec::new(), None);
        assert_eq!(status, 200, "the console default lost {name}");
    }
    let (status, _, _) = request(port, "GET", "/", &Vec::new(), None);
    assert_eq!(status, 200);
}

// ------------------------------------------------- resource-scoped key tests

/// A server whose registry scopes `spk-a` to item A: the read scopes
/// of every item-scoped route class plus the write and the field scope
/// (the trace download's), all restricted to one item.
fn key_server(extra: &[serde_json::Value]) -> u16 {
    let home = make_store(&tmp_home("key"));
    let mut credentials = vec![serde_json::json!({
        "id": "automation-a", "key": "spk-a",
        "scopes": ["read:runs", "read:workitems", "read:stream",
                   "write:runs", "read:provenance"],
        "resources": [ITEM_A]
    })];
    credentials.extend(extra.iter().cloned());
    std::fs::write(
        format!("{home}/api_credentials.json"),
        serde_json::json!({"credentials": credentials}).to_string(),
    )
    .unwrap();
    start_server(&home)
}

#[test]
fn test_resource_scoped_key_denied_on_the_file_download_outside_scope() {
    // issue #124: the download route is item-scoped; item B is off the
    // allow-list.
    let port = key_server(&[]);
    let headers = keyed("spk-a");
    let (status, body, _) = request(
        port,
        "GET",
        &format!("/api/items/{}/trace", item_urlencoded(ITEM_B)),
        &headers,
        None,
    );
    assert_eq!(status, 403, "the download route denies item B");
    assert_eq!(
        json(&body)["error"],
        serde_json::json!("forbidden_resource")
    );
    // And item A downloads.
    let (status, _, headers) = request(
        port,
        "GET",
        &format!("/api/items/{}/trace", item_urlencoded(ITEM_A)),
        &headers,
        None,
    );
    assert_eq!(status, 200, "item A downloads");
    assert_eq!(
        headers["content-type"],
        "application/x-ndjson; charset=utf-8"
    );
}

#[test]
fn test_resource_scoped_key_denied_on_log_retrieval_outside_scope() {
    // issue #124: the log route refuses item B for a key pinned to A.
    let port = key_server(&[]);
    let headers = keyed("spk-a");
    let (status, body, _) = request(
        port,
        "GET",
        &format!("/api/runs/{}/logs", item_urlencoded(ITEM_B)),
        &headers,
        None,
    );
    assert_eq!(status, 403, "the log route denies item B");
    assert_eq!(
        json(&body)["error"],
        serde_json::json!("forbidden_resource")
    );
    let (status, body, headers) = request(
        port,
        "GET",
        &format!("/api/runs/{}/logs", item_urlencoded(ITEM_A)),
        &headers,
        None,
    );
    assert_eq!(status, 200, "item A's log serves");
    assert!(
        String::from_utf8(body).unwrap().contains("run line one"),
        "the run log's lines serve"
    );
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
}

#[test]
fn test_resource_scoped_key_denied_on_the_write_and_stream_outside_scope() {
    // The write route is item-scoped too: a retry POST for item B is
    // refused by the middleware before the retry logic runs.
    let port = key_server(&[]);
    let headers = keyed("spk-a");
    let (status, body, _) = request(
        port,
        "POST",
        &format!("/api/runs/{}/retry", item_urlencoded(ITEM_B)),
        &headers,
        Some(b""),
    );
    assert_eq!(status, 403);
    assert_eq!(
        json(&body)["error"],
        serde_json::json!("forbidden_resource")
    );
    // The same key retry for item A passes the middleware (the retry
    // logic's own verdicts - not the authorization's - answer).
    let (status, body, _) = request(
        port,
        "POST",
        &format!("/api/runs/{}/retry", item_urlencoded(ITEM_A)),
        &headers,
        Some(b""),
    );
    assert_ne!(
        status,
        403,
        "item A is inside the allow-list: {}",
        json(&body)
    );
}

#[test]
fn test_unknown_key_and_the_field_scope_rule() {
    let port = key_server(&[serde_json::json!({
        "id": "no-field-scope", "key": "spk-b",
        "scopes": ["read:workitems"], "resources": [ITEM_A]
    })]);
    let (status, body, _) = request(port, "GET", "/api/workitems", &keyed("spk-unknown"), None);
    assert_eq!(status, 401, "an unknown key refuses");
    assert_eq!(
        json(&body)["error"],
        serde_json::json!("invalid_credential")
    );

    // The trace download additionally requires the field scope: its raw
    // bytes carry the provenance, the gate cannot strip a byte stream.
    let mut headers = keyed("spk-b");
    let (status, _, _) = request(
        port,
        "GET",
        &format!("/api/items/{}/trace", item_urlencoded(ITEM_A)),
        &headers,
        None,
    );
    assert_eq!(
        status, 403,
        "the raw download without the field scope refuses"
    );
    // Widening the key from a second header set (the merge) admits it.
    headers.push(("X-Spiral-Scopes", "read:provenance".to_string()));
    let (status, _, _) = request(
        port,
        "GET",
        &format!("/api/items/{}/trace", item_urlencoded(ITEM_A)),
        &headers,
        None,
    );
    assert_eq!(status, 200, "the merged set carries the field scope");
}

// ------------------------------------------------- the pure route table

#[test]
fn test_route_permission_table_covers_every_route_class() {
    // The audit in one place: the table maps every route class to its
    // permission - JSON, file download, log retrieval, stream, write.
    let check = |method: &str, path: &str, query: &str| {
        server::route_permission(method, path, query).expect("a permission for the route")
    };
    let p = check("GET", "/api/workitems", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "workitems", None)
    );
    let p = check("POST", "/api/runs/o%2Fr%231/retry", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("write", "runs", Some("o/r#1"))
    );
    let p = check("GET", "/api/runs/o%2Fr%231/logs", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "runs", Some("o/r#1"))
    );
    // The failure-log route (issue #193): the failed run's diagnostic
    // log, read-scoped under `runs` - the same bytes the log
    // retrieval route guards, named by the item's terminal spans.
    let p = check("GET", "/api/items/o%2Fr%23193/failure-log", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "runs", Some("o/r#193"))
    );
    // And only reads: the POST on the same path is not in the table.
    assert!(server::route_permission("POST", "/api/items/o%2Fr%23193/failure-log", "").is_none());
    // The trigger rules' CRUD (issue #131): reads are `read:triggers`,
    // every write route is `write:triggers`, item-less (the body names
    // the rule id).
    let p = check("GET", "/api/triggers", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "triggers", None)
    );
    for path in [
        "/api/triggers",
        "/api/triggers/update",
        "/api/triggers/delete",
    ] {
        let p = check("POST", path, "");
        assert_eq!(
            (p.action, p.resource, p.item.as_deref()),
            ("write", "triggers", None),
            "{path}"
        );
    }
    let p = check("GET", "/api/items/o%2Fr%231/trace", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "workitems", Some("o/r#1"))
    );
    assert!(p.field_scope, "the download route carries the field gate");
    // The worktree graph route (issue #1775): a dedicated read scope.
    let p = check("GET", "/api/items/o%2Fr%231/graph", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "graph", Some("o/r#1"))
    );
    assert!(!p.field_scope, "the graph route carries no gated fields");
    // The live worktree branch (issue #4687): a dedicated read scope.
    let p = check("GET", "/api/items/o%2Fr%231/branch", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "branch", Some("o/r#1"))
    );
    // The work-session console (issue #1646): the session-centric fleet
    // list - one read scope, item-less (the session id names the
    // session, not an item).
    let p = check("GET", "/api/work-sessions", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "work_sessions", None)
    );
    let p = check("GET", "/api/work-sessions/ws-0123456789abcdef", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "work_sessions", None),
        "the detail route is the same work_sessions read"
    );
    assert!(server::route_permission("POST", "/api/work-sessions", "").is_none());
    // The isolated-desktop provider's state (issue #1561): one read
    // scope, item-less (the answer is the whole manager state).
    let p = check("GET", "/api/desktop", "");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "desktop", None)
    );
    assert!(server::route_permission("POST", "/api/desktop", "").is_none());
    let p = check("GET", "/api/stream", "item=o%2Fr%231");
    assert_eq!(p.item.as_deref(), Some("o/r#1"));
    assert!(p.stream, "the stream route flags its upgrade");
    // The board stream (no item): still one permission, still the gate.
    assert!(
        check("GET", "/api/stream", "").item.is_none(),
        "the board subscription is not item-scoped"
    );
    // The shell is outside the table (no credential required at all).
    assert!(server::route_permission("GET", "/", "").is_none());
    assert!(server::route_permission("GET", "/favicon.png", "").is_none());
    // The unknowns stay outside (404 territory, checked for no caller).
    assert!(server::route_permission("GET", "/api/unknown", "").is_none());
    assert!(server::route_permission("PUT", "/api/workitems", "").is_none());
}

#[test]
fn test_health_names_the_state_root_only_to_provenance_readers() {
    let home = make_store(&tmp_home("health-root"));
    let port = start_server(&home);

    let (status, body, _) = request(port, "GET", "/api/health", &scopes(&["read:health"]), None);
    assert_eq!(status, 200);
    assert_eq!(json(&body)["state"]["mode"], serde_json::json!("live"));
    assert!(json(&body)["state"].get("root").is_none());

    let headers = scopes(&["read:health", "read:provenance"]);
    let (status, body, _) = request(port, "GET", "/api/health", &headers, None);
    assert_eq!(status, 200);
    assert_eq!(json(&body)["state"]["root"], serde_json::json!(home));
}

/// The one write that had no permission entry (issue #5190): a caller
/// without the scope is refused before the handler.
#[test]
fn agent_archive_refuses_a_caller_without_the_scope() {
    let home = make_store(&tmp_home("unmapped"));
    let port = start_server(&home);
    let reader = scopes(&["read:workitems"]);
    for path in [
        "/api/runs/o%2Fr%231/agent_archive",
        "/api/v1/items/o%2Fr%231/agent_archive",
    ] {
        let (status, body, _) = request(port, "POST", path, &reader, Some(b"{}"));
        assert_eq!(status, 403, "{path}");
        assert_eq!(json(&body)["error"], "insufficient_scope", "{path}");
    }
}
