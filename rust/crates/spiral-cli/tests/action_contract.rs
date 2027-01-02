//! Action-class contract tests (issue #255): the policy over the live
//! JSON API - a propose/execute dispatch refuses until a confirmation
//! stands, the confirmation gates exactly its tool at its class and is
//! single-use and expiring, the idempotent replay answers the same
//! receipt while a reused id with a different payload conflicts, the
//! raise-only rule survives the wire (a claimed lower class never
//! waves the gate), every refusal maps to its own (code, error), the
//! recorded spans sit behind the chat write barrier and never move the
//! work item, and the new request-phase socket deadline does not wedge
//! the server (a connected-then-silent client cannot pin it).

use spiral_cli::serve::{self, AgentDashboard, Options};
use spiral_core::action_class::{CONFIRMED, DISPATCHED};
use spiral_core::chat::{is_chat_span, session_from_spans};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::fold;
use spiral_store::trace::TraceStore;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn temp_home(tag: &str) -> PathBuf {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("spiral-action-{tag}-{}-{n}", std::process::id()))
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
        requested_port: 0,
        factory_root: String::new(),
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
        // 30s: the action's boot (sandbox spawn and detect) can exceed
        // 10s on this host while the co-hosted factory run saturates the
        // box; a still-silent server still fails the read inside 30s.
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

fn post(port: u16, path: &str, body: &str) -> (u16, serde_json::Value) {
    request(port, "POST", path, Some(body))
}

const ITEM: &str = "masoudghanbarii/spiral#255";

/// A home with a finished run, a live server, and the open session's
/// id - the fixture every gate-flow test reads.
fn booted(tag: &str) -> (PathBuf, u16, String) {
    let home = temp_home(tag);
    let item_ref = item(ITEM);
    finished_run(&home, &item_ref);
    let port = spawn(&home);
    let body = format!(r##"{{"item": "{ITEM}", "parent_run": 7}}"##);
    let (code, opened) = post(port, "/api/sessions/open", &body);
    assert_eq!(code, 200, "the session opens: {opened}");
    let session_id = opened["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    (home, port, session_id)
}

fn confirm_body(session_id: &str, tool: &str, ttl: Option<i64>) -> String {
    match ttl {
        Some(ttl) => {
            format!(r##"{{"session_id": "{session_id}", "tool": "{tool}", "ttl_seconds": {ttl}}}"##)
        }
        None => format!(r##"{{"session_id": "{session_id}", "tool": "{tool}"}}"##),
    }
}

fn confirm(port: u16, session_id: &str, tool: &str) -> serde_json::Value {
    let (code, answer) = post(
        port,
        "/api/sessions/confirm",
        &confirm_body(session_id, tool, None),
    );
    assert_eq!(code, 200, "the confirm lands: {answer}");
    answer
}

fn action_body(session_id: &str, tool: &str, request_id: &str, extra: &str) -> String {
    format!(
        r##"{{"session_id": "{session_id}", "tool": "{tool}", "request_id": "{request_id}"{extra}}}"##
    )
}

// ------------------------------------------------------------ the gate flow

/// Propose refuses ungated; confirm arms it; the dispatch rides the
/// gate's token; the gate is single-use; a fresh confirmation re-arms.
#[test]
fn the_gate_flow_over_the_api() {
    let (home, port, session) = booted("gate-flow");

    // Ungated propose refuses, naming the class.
    let (code, refused) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "gh_pr_create", "r1", ""),
    );
    assert_eq!(code, 409, "no gate, no propose: {refused}");
    assert_eq!(refused["error"], serde_json::json!("confirmation_required"));

    // The confirmation lands with its gate material.
    let answer = confirm(port, &session, "gh_pr_create");
    assert_eq!(answer["gate"]["tool"], serde_json::json!("gh_pr_create"));
    assert_eq!(answer["gate"]["class"], serde_json::json!("propose"));
    let token = answer["gate"]["token"].as_str().unwrap().to_string();
    assert!(!token.is_empty(), "the gate carries its token");
    assert!(answer["gate"]["expires_at"].as_str().is_some());

    // The dispatch goes through and records the consumed token.
    let (code, done) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "gh_pr_create", "r2", ""),
    );
    assert_eq!(code, 200, "the gated dispatch: {done}");
    assert_eq!(done["replayed"], serde_json::json!(false));
    assert_eq!(done["class"], serde_json::json!("propose"));

    // Single-use: a second dispatch of the same tool refuses again.
    let (code, refused) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "gh_pr_create", "r3", ""),
    );
    assert_eq!(code, 409, "the spent gate is gone: {refused}");
    assert_eq!(refused["error"], serde_json::json!("confirmation_required"));

    // A fresh confirmation re-arms the dispatch.
    confirm(port, &session, "gh_pr_create");
    let (code, done) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "gh_pr_create", "r4", ""),
    );
    assert_eq!(code, 200, "the fresh gate: {done}");

    std::fs::remove_dir_all(&home).unwrap();
}

/// Read-only flows with no gate at all (issue #255's quiet class).
#[test]
fn a_read_only_action_needs_no_gate() {
    let (home, port, session) = booted("read-only");
    let (code, done) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "search", "r1", ""),
    );
    assert_eq!(code, 200, "the quiet class flows: {done}");
    assert_eq!(done["class"], serde_json::json!("read_only"));
    std::fs::remove_dir_all(&home).unwrap();
}

/// The raise-only rule over the wire: a claimed lower class never
/// waves the gate; an unknown claimed class is a bad request.
#[test]
fn the_raise_only_rule_holds_over_the_wire() {
    let (home, port, session) = booted("raise-only");

    // The escalation attempt claims read_only on a mutating tool: the
    // effective class is the tool's own execute, refused ungated.
    let (code, refused) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "write_file", "r1", r#", "claimed": "read_only""#),
    );
    assert_eq!(code, 409, "the claim is raised, not lowered: {refused}");
    assert_eq!(refused["error"], serde_json::json!("confirmation_required"));
    assert!(
        refused["message"].as_str().unwrap().contains("execute"),
        "the refusal names the effective class: {refused}"
    );

    // A claimed class must parse: a typo is a bad request, never a
    // silent reclassification.
    let (code, refused) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "search", "r2", r#", "claimed": "admin""#),
    );
    assert_eq!(code, 400, "no such class: {refused}");
    assert_eq!(refused["error"], serde_json::json!("bad_class"));

    std::fs::remove_dir_all(&home).unwrap();
}

/// The idempotent replay answers the original receipt; the same id
/// with a different payload is a conflicting reuse, refused.
#[test]
fn the_replay_replays_and_the_conflict_conflicts() {
    let (home, port, session) = booted("idempotency");
    confirm(port, &session, "post_comment");
    let payload = r#", "payload": {"text": "the verifier flagged one criterion"}"#;
    let body = action_body(&session, "post_comment", "req-1", payload);

    // The first dispatch lands; the identical request replays it.
    let (code, first) = post(port, "/api/sessions/action", &body);
    assert_eq!(code, 200, "the first dispatch: {first}");
    let receipt = first["span"].as_str().unwrap().to_string();
    let (code, replay) = post(port, "/api/sessions/action", &body);
    assert_eq!(code, 200, "the replay: {replay}");
    assert_eq!(replay["replayed"], serde_json::json!(true));
    assert_eq!(
        replay["span"],
        serde_json::json!(receipt),
        "the same receipt"
    );
    assert_eq!(replay["class"], serde_json::json!("propose"));

    // The same id with a different payload: conflicting reuse.
    let hijacked = action_body(
        &session,
        "post_comment",
        "req-1",
        r#", "payload": {"text": "the verifier flagged two criteria"}"#,
    );
    let (code, refused) = post(port, "/api/sessions/action", &hijacked);
    assert_eq!(code, 409, "the id is spent on another payload: {refused}");
    assert_eq!(refused["error"], serde_json::json!("conflicting_request"));

    std::fs::remove_dir_all(&home).unwrap();
}

/// The gate expires: ttl 1s, one nap, the action refuses again - the
/// held answer released instead of deadlocking the session.
#[test]
fn the_gate_expires_over_the_api() {
    let (home, port, session) = booted("expiry");
    let (code, answer) = post(
        port,
        "/api/sessions/confirm",
        &confirm_body(&session, "post_comment", Some(1)),
    );
    assert_eq!(code, 200, "the short gate: {answer}");
    assert_eq!(answer["gate"]["class"], serde_json::json!("propose"));
    std::thread::sleep(Duration::from_millis(1400));
    let (code, refused) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "post_comment", "r1", ""),
    );
    assert_eq!(code, 409, "an expired gate authorizes nothing: {refused}");
    assert_eq!(refused["error"], serde_json::json!("confirmation_required"));
    std::fs::remove_dir_all(&home).unwrap();
}

/// The refusals map their own (code, error): closed session, unknown
/// session, unknown tool, read-only confirm attempt.
#[test]
fn the_refusals_map_their_codes() {
    let (home, port, session) = booted("refusals");

    // Unknown session.
    for endpoint in ["/api/sessions/confirm", "/api/sessions/action"] {
        let body = if endpoint.ends_with("confirm") {
            r##"{"session_id": "no-such", "tool": "gh_pr_create"}"##.to_string()
        } else {
            r##"{"session_id": "no-such", "tool": "search", "request_id": "r1"}"##.to_string()
        };
        let (code, refused) = post(port, endpoint, &body);
        assert_eq!(code, 404, "{endpoint}: {refused}");
        assert_eq!(refused["error"], serde_json::json!("not_found"));
    }

    // Unknown tool on both edges.
    let (code, refused) = post(
        port,
        "/api/sessions/confirm",
        &confirm_body(&session, "deploy_to_production", None),
    );
    assert_eq!(code, 400, "unknown tool: {refused}");
    assert_eq!(refused["error"], serde_json::json!("unknown_tool"));
    let (code, refused) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "not_a_tool", "r1", ""),
    );
    assert_eq!(code, 400, "unknown tool: {refused}");
    assert_eq!(refused["error"], serde_json::json!("unknown_tool"));

    // A read-only tool is never confirmable.
    let (code, refused) = post(
        port,
        "/api/sessions/confirm",
        &confirm_body(&session, "search", None),
    );
    assert_eq!(code, 400, "reads need no gate: {refused}");
    assert_eq!(refused["error"], serde_json::json!("not_confirmable"));

    // Missing material is a bad request, not a 500.
    let (code, refused) = post(port, "/api/sessions/action", r#"{"session_id": "x"}"#);
    assert_eq!(code, 400, "missing tool: {refused}");
    let (code, refused) = post(
        port,
        "/api/sessions/action",
        r#"{"session_id": "x", "tool": "search"}"#,
    );
    assert_eq!(code, 400, "missing request id: {refused}");

    // Then close the session: both edges refuse on the closed gate.
    let (code, _) = post(
        port,
        "/api/sessions/close",
        &format!(r##"{{"session_id": "{session}", "reason": "done"}}"##),
    );
    assert_eq!(code, 200);
    let (code, refused) = post(
        port,
        "/api/sessions/confirm",
        &confirm_body(&session, "gh_pr_create", None),
    );
    assert_eq!(code, 409, "closed: {refused}");
    assert_eq!(refused["error"], serde_json::json!("session_closed"));
    let (code, refused) = post(
        port,
        "/api/sessions/action",
        &action_body(&session, "search", "r2", ""),
    );
    assert_eq!(code, 409, "closed: {refused}");
    assert_eq!(refused["error"], serde_json::json!("session_closed"));

    std::fs::remove_dir_all(&home).unwrap();
}

/// The recorded spans sit behind the chat write barrier (so the fold
/// never moves the work item) and both kinds rebuild from the store.
#[test]
fn the_policy_spans_stay_behind_the_write_barrier() {
    let (home, port, session) = booted("barrier");
    let item_ref = item(ITEM);
    let state_after_open = {
        let store = TraceStore::open(&home).unwrap();
        fold(&store.read_item(&item_ref).spans).state
    };
    confirm(port, &session, "gh_pr_create");
    let (code, done) = post(
        port,
        "/api/sessions/action",
        &action_body(
            &session,
            "gh_pr_create",
            "r1",
            r#", "payload": {"head": "the fix"}"#,
        ),
    );
    assert_eq!(code, 200, "the gated dispatch: {done}");

    // Every span the policy wrote chats; the fold reads the same state.
    let store = TraceStore::open(&home).unwrap();
    let spans = store.read_item(&item_ref).spans;
    let gate = spans
        .iter()
        .find(|span| span.kind == CONFIRMED)
        .expect("the confirmation rebuilt");
    let receipt = spans
        .iter()
        .find(|span| span.kind == DISPATCHED)
        .expect("the receipt rebuilt");
    for span in [gate, receipt] {
        assert!(
            is_chat_span(span),
            "{} sits behind the write barrier",
            span.kind
        );
        assert_eq!(span.attrs["session_kind"], serde_json::json!("chat"));
        assert_eq!(span.attrs["session_id"], serde_json::json!(session));
    }
    assert_eq!(
        receipt.attrs["token"], gate.attrs["token"],
        "the dispatch records the token it consumed"
    );
    assert_eq!(fold(&spans).state, state_after_open, "the fold is unmoved");
    // The conversation still reads: the session detail shows the same
    // open session (the policy edges never closed it).
    assert!(
        session_from_spans(&spans, &session).is_some(),
        "the session remains"
    );
    std::fs::remove_dir_all(&home).unwrap();
}

/// The request-phase socket deadline (issue #255) does not wedge the
/// server: a client that connects, says nothing and vanishes cannot
/// pin the thread - the very next request answers normally.
#[test]
fn a_silent_connection_does_not_wedge_the_server() {
    let (home, port, _session) = booted("wedge");
    let silent = TcpStream::connect(("127.0.0.1", port)).unwrap();
    // Nothing is sent; the handle is dropped at once.
    drop(silent);
    let (code, answer) = request(port, "GET", "/api/lifecycle", None);
    assert_eq!(code, 200, "the server still answers: {answer}");
    // And the conversation edges still work.
    let (code, _) = post(
        port,
        "/api/sessions/action",
        &action_body(&_session, "search", "r9", ""),
    );
    assert_eq!(code, 200, "the edges still flow");
    std::fs::remove_dir_all(&home).unwrap();
}

/// The routes map their write:sessions permission (issue #124's table
/// stays honest about the new edges).
#[test]
fn the_new_routes_map_the_sessions_permission() {
    let confirm = serve::route_permission("POST", "/api/sessions/confirm", "");
    let action = serve::route_permission("POST", "/api/sessions/action", "");
    for (route, refused) in [
        (confirm.expect("confirm maps"), "confirm"),
        (action.expect("action maps"), "action"),
    ] {
        assert_eq!(route.action, "write", "{refused}");
        assert_eq!(route.resource, "sessions", "{refused}");
        assert!(!route.stream, "{refused}");
    }
}
