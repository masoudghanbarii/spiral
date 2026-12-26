//! Chat-session contract tests (issue #149): the behaviors the issue calls
//! out, end to end — a session opens on a completed run only, the
//! conversation flows open → turn → close over the JSON API on its trace
//! spans, a session's activity never moves the work item's folded state,
//! a second open on the same (item, run) is refused while the first stands
//! and fresh after its close, the spans survive the trace store and
//! rebuild, and every route maps its (action, resource) permission (the
//! live-server pattern of `trigger_contract.rs`).

use spiral_cli::serve::{self, AgentDashboard, Options};
use spiral_core::chat::{
    append_turn, close_session, is_chat_span, open_session, session_from_spans,
    sessions_from_spans, SessionKind, SessionState, TurnRole,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};
use spiral_store::trace::TraceStore;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn temp_home(tag: &str) -> PathBuf {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "spiral-session-contract-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ))
}

fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).unwrap()
}

/// One pipeline span appended the way ingest does.
fn fact(
    home: &Path,
    id_text: &str,
    ts: &str,
    item: &ItemRef,
    kind: &str,
    attrs: serde_json::Value,
) {
    let store = TraceStore::open(home).unwrap();
    let span = Span::new(
        span_id("daemon", id_text),
        ts.into(),
        Some(item.clone()),
        Some(7),
        Stage::Run,
        kind,
        "daemon",
        "test-factory",
        attrs.as_object().cloned().unwrap_or_default(),
    );
    store.append(&span).unwrap();
}

/// A completed run's two-span trail, the shape the fold reads.
fn finished_run(home: &Path, item: &ItemRef) {
    fact(
        home,
        "d1",
        "2026-12-14T09:00:00Z",
        item,
        "run_started",
        serde_json::json!({}),
    );
    fact(
        home,
        "d2",
        "2026-12-14T09:10:00Z",
        item,
        "run_finished",
        serde_json::json!({"status": "success"}),
    );
}

fn api_options(home: &Path) -> Options {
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
        home: home.to_string_lossy().to_string(),
        factory_root: String::new(),
        requested_port: 0,
    }
}

fn spawn(home: &Path) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, api_options(home)).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

fn request(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    match body {
        Some(body) => write!(
            stream,
            "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap(),
        None => write!(stream, "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap(),
    };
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
    (
        status,
        serde_json::from_slice(&buf[header_end + 4..]).unwrap(),
    )
}

fn get(port: u16, path: &str) -> (u16, serde_json::Value) {
    request(port, "GET", path, None)
}

fn post(port: u16, path: &str, body: &str) -> (u16, serde_json::Value) {
    request(port, "POST", path, Some(body))
}

const ITEM: &str = "masoudghanbarii/spiral#149";

fn open_body() -> String {
    format!(r##"{{"item": "{ITEM}", "parent_run": 7}}"##)
}

fn turn_body(session_id: &str, role: &str, text: &str) -> String {
    format!(r##"{{"session_id": "{session_id}", "role": "{role}", "text": "{text}"}}"##)
}

fn close_body(session_id: &str) -> String {
    format!(r##"{{"session_id": "{session_id}", "reason": "done"}}"##)
}

// ------------------------------- the full conversation over the live API

/// Open on a completed run, one exchange, close; the detail and the list
/// reflect the states in order, and the item's folded state stays what
/// the run's trail made it.
#[test]
fn the_api_opens_turns_and_closes_a_session_read_only() {
    let home = temp_home("api-life");
    let item_ref = item(ITEM);
    finished_run(&home, &item_ref);
    let port = spawn(&home);

    // The list is empty before anything opens.
    let (code, list) = get(port, "/api/sessions");
    assert_eq!(code, 200);
    assert_eq!(list["sessions"].as_array().map(Vec::len), Some(0));

    // Open on run 7 (complete): the session comes back Active, bound.
    let (code, opened) = post(port, "/api/sessions/open", &open_body());
    assert_eq!(code, 200, "the open: {opened}");
    let session_id = opened["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        open_session_raw_state(&home, &session_id),
        SessionState::Active
    );
    assert_eq!(opened["session"]["parent_run"], serde_json::json!(7));
    assert_eq!(
        opened["session"]["state"],
        serde_json::to_value("active").unwrap()
    );

    // One exchange.
    let (code, turn) = post(
        port,
        "/api/sessions/turn",
        &turn_body(&session_id, "user", "what did the verifier flag?"),
    );
    assert_eq!(code, 200, "the user turn: {turn}");
    let (code, reply) = post(
        port,
        "/api/sessions/turn",
        &turn_body(&session_id, "agent", "one criterion was unmet"),
    );
    assert_eq!(code, 200, "the agent turn: {reply}");

    // The detail shows both turns, in step order.
    let (code, detail) = get(port, &format!("/api/sessions/{session_id}"));
    assert_eq!(code, 200);
    let turns = detail["session"]["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["step"], serde_json::json!(0));
    assert_eq!(
        turns[0]["text"],
        serde_json::json!("what did the verifier flag?")
    );
    assert_eq!(turns[1]["role"], serde_json::json!("agent"));

    // The list carries the session too (and narrows by ?item=).
    let (code, list) = get(port, "/api/sessions");
    assert_eq!(code, 200);
    assert_eq!(list["sessions"].as_array().map(Vec::len), Some(1));
    let (code, list) = get(port, &format!("/api/sessions?item={ITEM}"));
    assert_eq!(code, 200);
    assert_eq!(list["sessions"].as_array().map(Vec::len), Some(1));
    let (code, list) = get(port, "/api/sessions?item=masoudghanbarii/spiral#404");
    assert_eq!(code, 200);
    assert_eq!(list["sessions"].as_array().map(Vec::len), Some(0));

    // The folded state after the whole conversation: the run's own
    // Answered, untouched by the session spans (the write barrier, over
    // the real store).
    let store = TraceStore::open(&home).unwrap();
    let trace = store.read_item(&item_ref);
    let view = fold(&trace.spans);
    assert_eq!(view.state, Some(ItemState::Answered));
    assert!(trace.spans.iter().any(is_chat_span));

    // Close.
    let (code, closed) = post(port, "/api/sessions/close", &close_body(&session_id));
    assert_eq!(code, 200, "the close: {closed}");
    let (code, detail) = get(port, &format!("/api/sessions/{session_id}"));
    assert_eq!(code, 200);
    assert_eq!(
        detail["session"]["state"],
        serde_json::to_value("closed").unwrap()
    );

    // A closed session takes no more turns and no second close.
    let (code, refused) = post(
        port,
        "/api/sessions/turn",
        &turn_body(&session_id, "user", "late"),
    );
    assert_eq!(code, 409, "the late turn: {refused}");
    assert_eq!(refused["error"], serde_json::json!("session_closed"));
    let (code, refused) = post(port, "/api/sessions/close", &close_body(&session_id));
    assert_eq!(code, 409, "the second close: {refused}");
    std::fs::remove_dir_all(&home).unwrap();
}

/// The pure open-session record, as the store reads it after the API's
/// writes.
fn open_session_raw_state(home: &Path, session_id: &str) -> SessionState {
    let store = TraceStore::open(home).unwrap();
    let item_ref = item(ITEM);
    let trace = store.read_item(&item_ref);
    session_from_spans(&trace.spans, session_id).unwrap().state
}

/// The gates, over the API: an in-flight run refuses (409), an unknown
/// run refuses (404), a duplicate open refuses (409) while the first
/// session stands, and a fresh open after its close succeeds with a
/// distinct id.
#[test]
fn the_api_gates_opens_in_flight_unknown_and_duplicate() {
    let home = temp_home("api-gates");
    let item_ref = item(ITEM);
    // Run 7 in flight (started, never finished).
    fact(
        &home,
        "d1",
        "2026-12-14T09:00:00Z",
        &item_ref,
        "run_started",
        serde_json::json!({}),
    );
    let port = spawn(&home);

    let (code, refused) = post(port, "/api/sessions/open", &open_body());
    assert_eq!(code, 409, "in flight: {refused}");
    assert_eq!(refused["error"], serde_json::json!("run_in_flight"));

    // Unknown run.
    let body = r##"{"item": "masoudghanbarii/spiral#149", "parent_run": 99}"##;
    let (code, refused) = post(port, "/api/sessions/open", body);
    assert_eq!(code, 404, "unknown run: {refused}");
    assert_eq!(refused["error"], serde_json::json!("unknown_run"));

    // Complete the run; open; a duplicate open refuses with the
    // standing session's id.
    fact(
        &home,
        "d2",
        "2026-12-14T09:10:00Z",
        &item_ref,
        "run_finished",
        serde_json::json!({"status": "success"}),
    );
    let (code, opened) = post(port, "/api/sessions/open", &open_body());
    assert_eq!(code, 200);
    let session_id = opened["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (code, refused) = post(port, "/api/sessions/open", &open_body());
    assert_eq!(code, 409, "duplicate: {refused}");
    assert_eq!(refused["error"], serde_json::json!("duplicate_session"));
    assert!(
        refused["message"].as_str().unwrap().contains(&session_id),
        "the refusal names the standing session: {refused}"
    );

    // Close, then open fresh: allowed again, distinct id.
    let (code, _) = post(port, "/api/sessions/close", &close_body(&session_id));
    assert_eq!(code, 200);
    let (code, fresh) = post(port, "/api/sessions/open", &open_body());
    assert_eq!(code, 200, "fresh after close: {fresh}");
    let fresh_id = fresh["session"]["session_id"].as_str().unwrap().to_string();
    assert_ne!(fresh_id, session_id, "a new session, a new identity");

    // Malformed bodies refuse unread (413/400 paths); a malformed item
    // reference is the classified not-found (issue #282).
    let (code, refused) = post(port, "/api/sessions/open", r##"{"item": "nope"}"##);
    assert_eq!(code, 404, "malformed item: {refused}");
    assert_eq!(refused["error"], serde_json::json!("invalid_key"));
    let (code, refused) = post(port, "/api/sessions/turn", r#"{"session_id": "x"}"#);
    assert_eq!(code, 400, "missing role: {refused}");
    std::fs::remove_dir_all(&home).unwrap();
}

/// The spans the API appends survive the trace store and rebuild to the
/// same conversation the tests above assert — and the pure layer reads
/// them off `read_item`'s spans directly (the store round-trip of the
/// session record).
#[test]
fn the_session_spans_survive_the_store_and_rebuild() {
    let home = temp_home("store-roundtrip");
    let item_ref = item(ITEM);
    finished_run(&home, &item_ref);
    let store = TraceStore::open(&home).unwrap();

    // The pure layer's gate, validation and spans, appended one at a
    // time (the same steps the API edges take).
    let opened = open_session(
        &store.read_item(&item_ref).spans,
        &item_ref,
        7,
        "2026-12-14T10:00:00Z",
        "st1",
        "spiral",
    )
    .unwrap();
    store.append(&opened.span).unwrap();
    let session_id = opened.session.session_id.clone();
    let turn = append_turn(
        &store.read_item(&item_ref).spans,
        &session_id,
        TurnRole::User,
        "store round trip",
        "2026-12-14T10:01:00Z",
        "spiral",
    )
    .unwrap();
    store.append(&turn).unwrap();
    let close = close_session(
        &store.read_item(&item_ref).spans,
        &session_id,
        "covered",
        "2026-12-14T10:02:00Z",
        "spiral",
    )
    .unwrap();
    store.append(&close).unwrap();

    // Rebuild from the store's own read.
    let rebuilt = session_from_spans(&store.read_item(&item_ref).spans, &session_id).unwrap();
    assert_eq!(rebuilt.state, SessionState::Closed);
    assert_eq!(rebuilt.kind, SessionKind::Chat);
    assert_eq!(rebuilt.parent_run, Some(7));
    assert_eq!(rebuilt.turns.len(), 1);
    assert_eq!(rebuilt.turns[0].text, "store round trip");
    assert_eq!(rebuilt.close_reason.as_deref(), Some("covered"));
    assert_eq!(
        sessions_from_spans(&store.read_item(&item_ref).spans).len(),
        1
    );

    // The store's span-id dedupe: appending the same open again is a
    // no-op, never a second session.
    store.append(&opened.span).unwrap();
    assert_eq!(
        sessions_from_spans(&store.read_item(&item_ref).spans).len(),
        1
    );
    // After the close, a fresh open on the same run is a new session
    // with a distinct id — the dedupe only holds while one stands.
    let trace = store.read_item(&item_ref);
    let fresh = open_session(
        &trace.spans,
        &item_ref,
        7,
        "2026-12-14T11:00:00Z",
        "st2",
        "spiral",
    )
    .expect("a fresh open after the first session closed");
    assert_ne!(fresh.session.session_id, session_id);
    std::fs::remove_dir_all(&home).unwrap();
}

/// The route permissions (issue #149): the reads need `read:sessions`,
/// the conversation writes need `write:sessions`.
#[test]
fn the_session_routes_map_their_permissions() {
    let read = serve::route_permission("GET", "/api/sessions", "").expect("a GET permission");
    assert_eq!(read.action, "read");
    assert_eq!(read.resource, "sessions");
    let read = serve::route_permission("GET", "/api/sessions/abcd1234abcd1234", "")
        .expect("a GET permission");
    assert_eq!(read.action, "read");
    assert_eq!(read.resource, "sessions");
    for path in [
        "/api/sessions/open",
        "/api/sessions/turn",
        "/api/sessions/close",
    ] {
        let write = serve::route_permission("POST", path, "").expect("a POST permission");
        assert_eq!(write.action, "write");
        assert_eq!(write.resource, "sessions");
        // GET on the write paths is the detail route's id parse; the
        // permission still reads.
        let read = serve::route_permission("GET", path, "").expect("a GET permission");
        assert_eq!(read.resource, "sessions");
    }
    // The dashboard's default console covers the session routes.
    assert!(serve::DASHBOARD_SCOPES.contains(&"read:sessions"));
    assert!(serve::DASHBOARD_SCOPES.contains(&"write:sessions"));
}
