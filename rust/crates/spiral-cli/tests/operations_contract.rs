//! The operations contract (issue #1599): the operation-handle flow -
//! enqueue answers with the handle and never the work, the worker
//! settles off-request so a cold scan outlives the short read timeout,
//! the handle retrieves the settled record, and every failure (unknown
//! class, unknown id, missing adapter) is a visible typed error. The
//! state vocabulary is the item-state spelling family, and the
//! response bodies ride the sealed envelope (issue #292).

use serde_json::Value;
use spiral_cli::serve as server;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::operations::{
    timeout_class_s, AdapterTable, OperationClass, OperationError, OperationState,
};
use spiral_core::state::ItemState;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn tmp_path(tag: &str) -> String {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir()
        .join(format!(
            "spiral-operations-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ))
        .to_string_lossy()
        .to_string()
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

/// An owner dashboard with its own trace store, serving on a loopback
/// port; the port is the return.
fn serve_home(home: &str) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, make_options(home)).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

// ------------------------------------------------------- raw HTTP helpers

fn get(port: u16, path: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    header_split(buf)
}

fn post(port: u16, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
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

/// The (status, body) pair of one raw response.
fn header_split(buf: Vec<u8>) -> (u16, Vec<u8>) {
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
    (status, buf[header_end + 4..].to_vec())
}

fn get_json(port: u16, path: &str) -> (u16, Value) {
    let (status, body) = get(port, path);
    (status, serde_json::from_slice(&body).unwrap())
}

fn post_json(port: u16, path: &str, body: &Value) -> (u16, Value) {
    let (status, payload) = post(port, path, body.to_string().as_bytes());
    (status, serde_json::from_slice(&payload).unwrap())
}

/// Enqueue one class and return the handle response (asserting 200).
fn enqueue(port: u16, class: &str) -> Value {
    let (status, payload) = post_json(
        port,
        "/api/operations",
        &serde_json::json!({"class": class}),
    );
    assert_eq!(status, 200, "enqueue of {class} must be accepted");
    payload
}

/// Poll the handle until the record settles into a terminal state; the
/// settled record rides the response. Bounded: a worker that never
/// settles fails the test, not the clock.
fn poll_until_terminal(port: u16, id: &str) -> Value {
    for attempt in 0..200 {
        let (status, record) = get_json(port, &format!("/api/operations/{id}"));
        assert_eq!(status, 200);
        let state = record["state"].as_str().unwrap_or("");
        if OperationState::parse(state)
            .map(|s| s.is_terminal())
            .unwrap_or(false)
        {
            return record;
        }
        if attempt == 199 {
            panic!("operation {id} never settled; last state '{state}'");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    unreachable!()
}

// ------------------------------------------------------------- the handle

#[test]
fn test_enqueue_returns_the_handle_not_the_work() {
    let home = tmp_path("handle");
    std::fs::create_dir_all(&home).unwrap();
    let port = serve_home(&home);

    let payload = enqueue(port, "queue");
    // The answer is the handle: id, the initial state, the class's
    // timeout budget - never the work itself.
    assert_eq!(payload["ok"], serde_json::json!(true));
    let id = payload["id"].as_str().unwrap();
    assert!(id.starts_with("op") && id.len() > 2, "handle id '{id}'");
    assert_eq!(payload["state"], serde_json::json!("queued"));
    assert_eq!(payload["timeout_class_s"], serde_json::json!(5.0));
    // The work is not in the response: no payload keys ride the handle.
    assert!(payload.get("items").is_none());
    assert!(payload.get("result").is_none());
    // The sealed envelope (issue #292): every JSON body carries the
    // schema version.
    assert_eq!(payload["schema_version"], serde_json::json!(1));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn test_every_class_enqueues_with_its_timeout_class() {
    let home = tmp_path("classes");
    std::fs::create_dir_all(&home).unwrap();
    let port = serve_home(&home);

    // The documented table: the view reads share the short budget, the
    // assignment map and scorecards double it, the cold scan carries
    // the long one - the class the issue's acceptance criterion names.
    let expected: &[(&str, f64)] = &[
        ("queue", 5.0),
        ("in_flight", 5.0),
        ("finished", 5.0),
        ("assignment_map", 10.0),
        ("scorecards", 10.0),
        ("cold_scan", 120.0),
    ];
    for (class, seconds) in expected {
        let payload = enqueue(port, class);
        assert_eq!(
            payload["timeout_class_s"].as_f64().unwrap(),
            *seconds,
            "class {class} timeout"
        );
        assert_eq!(payload["state"], serde_json::json!("queued"));
        // The pure layer agrees with the wire: the same table drives
        // both (no second source of truth).
        let parsed = OperationClass::parse(class).expect("a typed class");
        assert_eq!(timeout_class_s(parsed), *seconds);
    }
    let _ = std::fs::remove_dir_all(&home);
}

// ----------------------------------------------------- visible errors

#[test]
fn test_unknown_class_is_a_visible_error_at_the_edge() {
    let home = tmp_path("unknown-class");
    std::fs::create_dir_all(&home).unwrap();
    let port = serve_home(&home);

    // An unknown class is refused at the edge with the typed error -
    // never a silent default to some other class.
    let (status, payload) = post_json(
        port,
        "/api/operations",
        &serde_json::json!({"class": "nope"}),
    );
    assert_eq!(status, 400);
    assert_eq!(payload["error"], serde_json::json!("unknown_class"));
    assert!(payload["message"].as_str().unwrap().contains("nope"));
    // Nothing was enqueued: the list stays empty.
    let (status, list) = get_json(port, "/api/operations");
    assert_eq!(status, 200);
    assert!(list["operations"].as_array().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn test_bad_bodies_are_visible_errors() {
    let home = tmp_path("bad-body");
    std::fs::create_dir_all(&home).unwrap();
    let port = serve_home(&home);

    // Not a JSON object.
    let (status, body) = post(port, "/api/operations", b"[]");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    assert!(payload["message"].as_str().unwrap().contains("JSON object"));

    // Not JSON at all.
    let (status, body) = post(port, "/api/operations", b"not json");
    assert_eq!(status, 400);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    assert!(payload["message"].as_str().unwrap().contains("JSON object"));

    // A class that is not named.
    let (status, payload) = post_json(port, "/api/operations", &serde_json::json!({"other": 1}));
    assert_eq!(status, 400);
    assert_eq!(payload["error"], serde_json::json!("bad_class"));

    // A class that is empty after trimming.
    let (status, payload) = post_json(port, "/api/operations", &serde_json::json!({"class": "  "}));
    assert_eq!(status, 400);
    assert_eq!(payload["error"], serde_json::json!("bad_class"));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn test_unknown_operation_id_is_a_visible_404() {
    let home = tmp_path("unknown-id");
    std::fs::create_dir_all(&home).unwrap();
    let port = serve_home(&home);

    // An id that names no record is a visible 404 naming the id -
    // never an empty success.
    let (status, payload) = get_json(port, "/api/operations/op-does-not-exist");
    assert_eq!(status, 404);
    assert_eq!(payload["error"], serde_json::json!("not_found"));
    assert!(payload["message"]
        .as_str()
        .unwrap()
        .contains("op-does-not-exist"));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn test_missing_adapter_is_a_visible_typed_error() {
    // The serve edge registers an adapter for every class, so the
    // missing-adapter branch is the defensive one: it fires when a
    // class has no adapter, and it is a typed error - never a silent
    // empty result. The contract is pinned here at the typed layer the
    // serve edge maps onto its 400.
    let table = AdapterTable::new();
    let error = table
        .run(OperationClass::ColdScan, "/home")
        .expect_err("an empty table has no adapter");
    assert_eq!(error.code(), "missing_adapter");
    assert!(error.message().contains("cold_scan"));
    match &error {
        OperationError::MissingAdapter { class } => assert_eq!(class, "cold_scan"),
        other => panic!("expected MissingAdapter, got {other:?}"),
    }
    // A registered class runs; the refusal is per class, not global.
    let mut table = AdapterTable::new();
    table.register(
        OperationClass::Queue,
        Box::new(|_home| serde_json::json!({"items": []})),
    );
    assert!(table.has(OperationClass::Queue));
    assert!(!table.has(OperationClass::ColdScan));
}

// ------------------------------------------- the acceptance criterion

#[test]
fn test_cold_operation_outlives_the_request_and_the_handle_retrieves_it() {
    let home = tmp_path("cold-scan");
    std::fs::create_dir_all(&home).unwrap();
    let port = serve_home(&home);

    // The enqueue answers immediately with the handle - the request
    // thread never waits for the work.
    let payload = enqueue(port, "cold_scan");
    let id = payload["id"].as_str().unwrap().to_string();

    // The record is retrievable by the handle the moment it exists, in
    // whatever state the worker has reached.
    let (status, record) = get_json(port, &format!("/api/operations/{id}"));
    assert_eq!(status, 200);
    assert_eq!(record["id"], serde_json::json!(id));
    assert_eq!(record["class"], serde_json::json!("cold_scan"));
    assert!(OperationState::parse(record["state"].as_str().unwrap()).is_some());

    // The worker settles off-request: a cold scan that outlives the
    // short read timeout still completes, and the handle retrieves the
    // settled record - the issue's acceptance criterion.
    let settled = poll_until_terminal(port, &id);
    assert_eq!(
        settled["state"],
        serde_json::json!("completed"),
        "the cold scan must complete: {settled}"
    );
    assert!(
        settled["result"].is_object(),
        "the payload rides the record"
    );
    assert!(settled.get("error").is_none());
    let created = settled["created_ts"].as_f64().unwrap();
    let updated = settled["updated_ts"].as_f64().unwrap();
    assert!(updated >= created, "timestamps must not run backwards");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn test_list_shows_every_record_in_id_order() {
    let home = tmp_path("list");
    std::fs::create_dir_all(&home).unwrap();
    let port = serve_home(&home);

    let first = enqueue(port, "queue");
    let second = enqueue(port, "in_flight");
    let third = enqueue(port, "scorecards");

    let (status, list) = get_json(port, "/api/operations");
    assert_eq!(status, 200);
    let operations = list["operations"].as_array().unwrap();
    assert_eq!(operations.len(), 3);
    // Id order: the registry's assignment order, op1 → op3.
    assert_eq!(operations[0]["id"], first["id"]);
    assert_eq!(operations[1]["id"], second["id"]);
    assert_eq!(operations[2]["id"], third["id"]);
    // Every record carries the class, the state and the timeout budget.
    assert_eq!(operations[0]["class"], serde_json::json!("queue"));
    assert_eq!(operations[1]["class"], serde_json::json!("in_flight"));
    assert_eq!(operations[2]["class"], serde_json::json!("scorecards"));
    assert_eq!(operations[2]["timeout_class_s"], serde_json::json!(10.0));
    for record in operations {
        assert!(OperationState::parse(record["state"].as_str().unwrap()).is_some());
        assert!(record["created_ts"].as_f64().is_some());
    }
    let _ = std::fs::remove_dir_all(&home);
}

// ------------------------------------------------------ state parity

#[test]
fn test_state_vocabulary_parity_with_item_states() {
    // The operation states are the item-state spelling family: the same
    // snake_case wire names, parsed by the same kind of parser. The
    // shared words (queued, failed) must match `ItemState::event_name`
    // exactly; the operation-only words (running, completed, timed_out)
    // are additions in the same family, never a second vocabulary.
    for state in [
        OperationState::Queued,
        OperationState::Running,
        OperationState::Completed,
        OperationState::Failed,
        OperationState::TimedOut,
    ] {
        let word = state.as_str();
        // Round trip through the wire parser.
        assert_eq!(OperationState::parse(word), Some(state));
        // The family spelling: lowercase snake_case.
        assert!(
            word.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "state word '{word}' must be snake_case"
        );
        // Where the item vocabulary has the same word, the spellings
        // are identical - one source of truth for shared states.
        if let Some(item_state) = ItemState::parse_event(word) {
            assert_eq!(
                item_state.event_name(),
                word,
                "state '{word}' diverges from the item vocabulary"
            );
        }
    }
    // The shared words are exactly the two the item vocabulary names.
    assert_eq!(
        ItemState::parse_event("queued").map(|s| s.event_name()),
        Some("queued")
    );
    assert_eq!(
        ItemState::parse_event("failed").map(|s| s.event_name()),
        Some("failed")
    );
    // The operation-only words are not item states - they are the
    // operation lifecycle's own additions.
    for word in ["running", "completed", "timed_out"] {
        assert!(ItemState::parse_event(word).is_none());
    }
}

// ---------------------------------------------------- permission table

#[test]
fn test_operations_routes_carry_their_permissions() {
    // The route table maps both surfaces: the list is a read of
    // `operations`, the handle poll is the same resource.
    let list = server::route_permission("GET", "/api/operations", "").expect("a permission");
    assert_eq!((list.action, list.resource), ("read", "operations"));
    let one = server::route_permission("GET", "/api/operations/op1", "").expect("a permission");
    assert_eq!((one.action, one.resource), ("read", "operations"));
    let enqueue = server::route_permission("POST", "/api/operations", "").expect("a permission");
    assert_eq!((enqueue.action, enqueue.resource), ("write", "operations"));
}
