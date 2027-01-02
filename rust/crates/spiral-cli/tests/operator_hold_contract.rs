//! Operator-hold HTTP/JSON contract (issue #5965): parked and snoozed
//! operator holds over `spiral serve`'s JSON API and dashboard read path.
//!
//!   - `POST /api/items/{item}/hold` persists at choice time and the
//!     fleet list (`GET /api/workitems`, `?status=parked`) and
//!     `GET /api/holds` list the held item immediately;
//!   - a fresh server instance on the same home (restart) lists held
//!     items at once, and an item held in the store whose trace is not
//!     listed still appears;
//!   - timeline (from `app::timeline` over the item's spans), fold and
//!     API row agree on held state and on snooze-expiry transition;
//!   - `POST /api/items/{item}/reopen` reuses the item's existing run and
//!     never starts a second one (idempotent on repeat);
//!   - validation refusals (bad kind, missing snooze expiry) write
//!     nothing.

use serde_json::{json, Value};
use spiral_cli::serve::{
    route_permission, sweep_snooze_expiry_once, workitems_payload, AgentDashboard, Options,
};
use spiral_core::app::timeline;
use spiral_core::operator_hold::{HoldKind, OperatorHold, SNOOZE_EXPIRED_KIND};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, fold_traced, ItemState};
use spiral_store::operator_hold_store::OperatorHoldStore;
use spiral_store::trace::TraceStore;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn tmp_home(label: &str) -> std::path::PathBuf {
    let nanos = now_ms();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-hold-api-{label}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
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
        factory_root: home.to_string(),
        requested_port: 0,
    }
}

fn dashboard(home: &std::path::Path) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, make_options(&home.to_string_lossy())).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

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

fn request(port: u16, method: &str, path: &str, body: &[u8]) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header terminator");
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
    let body_bytes = &buf[header_end + 4..];
    let value: Value = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(body_bytes).expect("json body")
    };
    (status, value)
}

fn seed_item(home: &std::path::Path, text: &str, run: u64) {
    let store = TraceStore::open(home).unwrap();
    let item = ItemRef::parse(text).unwrap();
    for (ts, run_id, kind) in [
        ("2026-12-21T00:00:00Z", None, "queued"),
        ("2026-12-21T00:00:01Z", Some(run), "run_started"),
    ] {
        store
            .append(&Span::new(
                span_id("test", &format!("{text}:{ts}:{kind}")),
                ts.to_string(),
                Some(item.clone()),
                run_id,
                if kind == "run_started" {
                    Stage::Run
                } else {
                    Stage::Intake
                },
                kind,
                "test",
                "fac0",
                Default::default(),
            ))
            .unwrap();
    }
}

fn row_for<'a>(payload: &'a Value, item: &str) -> Option<&'a Value> {
    payload
        .get("items")?
        .as_array()?
        .iter()
        .find(|row| row.get("item").and_then(Value::as_str) == Some(item))
}

#[test]
fn hold_restart_reopen_agree_across_api_fleet_list_and_timeline() {
    let home = tmp_home("restart");
    let item_text = "o/r#101";
    seed_item(&home, item_text, 3);
    // A held item with NO trace file at all (must still list after restart).
    let traceless = "o/r#102";
    OperatorHoldStore::open(&home)
        .unwrap()
        .set(OperatorHold::new(traceless, HoldKind::Parked, now_ms(), None).unwrap())
        .unwrap();

    let port1 = dashboard(&home);
    let (status, held) = request(
        port1,
        "POST",
        &format!("/api/items/{}/hold", urlencode(item_text)),
        json!({"kind": "snoozed", "snooze_ms": 600_000, "reason": "hold for review"})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(status, 200, "hold accepted: {held}");
    assert_eq!(held.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(held.get("state").and_then(Value::as_str), Some("parked"));
    assert_eq!(held.get("run").and_then(Value::as_u64), Some(3));
    assert_eq!(
        held.get("runs").and_then(Value::as_array).map(Vec::len),
        Some(1),
        "setting hold did not start a new run"
    );

    // Fleet list + status filter + holds endpoint agree before restart.
    let (status, board1) = request(port1, "GET", "/api/workitems", b"");
    assert_eq!(status, 200);
    let row1 = row_for(&board1, item_text).expect("held item in /api/workitems");
    assert_eq!(row1.get("state").and_then(Value::as_str), Some("parked"));
    assert_eq!(
        row1.get("hold_kind").and_then(Value::as_str),
        Some("snoozed")
    );
    assert!(row1
        .get("hold_expires_at_ms")
        .and_then(Value::as_u64)
        .is_some());
    let (_, filtered) = request(port1, "GET", "/api/workitems?status=parked", b"");
    assert!(
        row_for(&filtered, item_text).is_some(),
        "?status=parked includes held item"
    );
    let (_, holds1) = request(port1, "GET", "/api/holds", b"");
    assert_eq!(
        holds1.get("holds").and_then(Value::as_array).map(Vec::len),
        Some(2)
    );

    // Fresh server instance on the same home (restart, no shared memory
    // state read from the old instance): both held items list at once.
    let port2 = dashboard(&home);
    let (_, board2) = request(port2, "GET", "/api/workitems", b"");
    let row2 = row_for(&board2, item_text).expect("held item listed after restart");
    assert_eq!(row2.get("state").and_then(Value::as_str), Some("parked"));
    assert_eq!(
        row2.get("hold_kind").and_then(Value::as_str),
        Some("snoozed")
    );
    let traceless_row =
        row_for(&board2, traceless).expect("traceless held item listed after restart");
    assert_eq!(
        traceless_row.get("state").and_then(Value::as_str),
        Some("parked")
    );

    // Pure read `workitems_payload` agrees too.
    let pure = workitems_payload(&home.to_string_lossy());
    assert_eq!(
        row_for(&pure, item_text)
            .and_then(|r| r.get("hold_kind"))
            .and_then(Value::as_str),
        Some("snoozed")
    );

    // Timeline + trace fold agree with the API row on the held state.
    let item_ref = ItemRef::parse(item_text).unwrap();
    let spans = TraceStore::open(&home).unwrap().read_item(&item_ref).spans;
    assert_eq!(fold(&spans).state, Some(ItemState::Parked));
    assert!(timeline(&spans)
        .iter()
        .flat_map(|g| g.rows.iter())
        .any(|r| r.kind == "operator_hold" && r.summary.contains("snoozed by operator")));

    // Re-open reuses existing run 3, never a second run, and is idempotent.
    let (status, reopen1) = request(
        port2,
        "POST",
        &format!("/api/items/{}/reopen", urlencode(item_text)),
        b"{}",
    );
    assert_eq!(status, 200, "reopen accepted: {reopen1}");
    assert_eq!(reopen1.get("changed").and_then(Value::as_bool), Some(true));
    assert_eq!(reopen1.get("state").and_then(Value::as_str), Some("queued"));
    assert_eq!(reopen1.get("run").and_then(Value::as_u64), Some(3));
    assert_eq!(
        reopen1.get("runs").and_then(Value::as_array).cloned(),
        Some(vec![json!(3)])
    );

    let (_, reopen2) = request(
        port2,
        "POST",
        &format!("/api/items/{}/reopen", urlencode(item_text)),
        b"{}",
    );
    assert_eq!(reopen2.get("changed").and_then(Value::as_bool), Some(false));
    assert_eq!(
        reopen2.get("runs").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );

    let spans_after = TraceStore::open(&home).unwrap().read_item(&item_ref).spans;
    assert_eq!(fold(&spans_after).runs, vec![3]);
    assert_eq!(
        spans_after
            .iter()
            .filter(|s| s.kind == "run_started")
            .count(),
        1,
        "still exactly one run on the trace"
    );
    let (_, board3) = request(port2, "GET", "/api/workitems", b"");
    let row3 = row_for(&board3, item_text).unwrap();
    assert_eq!(row3.get("state").and_then(Value::as_str), Some("queued"));
    assert!(row3.get("hold_kind").is_none());

    // Permission map covers the new routes.
    assert_eq!(
        route_permission("GET", "/api/holds", "").map(|p| (p.action, p.resource)),
        Some(("read", "workitems"))
    );
    assert_eq!(
        route_permission("POST", &format!("/api/items/{item_text}/reopen"), "")
            .map(|p| (p.action, p.resource)),
        Some(("write", "runs"))
    );

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn snooze_expiry_and_startup_sweep_surface_transition_in_api_and_timeline() {
    let home = tmp_home("snooze");
    let item_text = "o/r#201";
    seed_item(&home, item_text, 2);
    let port = dashboard(&home);

    // Parked hold on a second item that we clear by kind check below.
    let (bad_status, bad) = request(
        port,
        "POST",
        &format!("/api/items/{}/hold", urlencode(item_text)),
        br#"{"kind":"snoozed"}"#,
    );
    assert_eq!(bad_status, 400);
    assert_eq!(
        bad.get("error").and_then(Value::as_str),
        Some("missing_expiry")
    );
    let (bad_kind, _) = request(
        port,
        "POST",
        &format!("/api/items/{}/hold", urlencode(item_text)),
        br#"{"kind":"bogus"}"#,
    );
    assert_eq!(bad_kind, 400);
    // Neither refusal persisted a record.
    assert!(OperatorHoldStore::load(&home).unwrap().is_empty());

    // Active snooze via API.
    let set_ms = now_ms();
    let exp_ms = set_ms + 120_000;
    let (status, _) = request(
        port,
        "POST",
        &format!("/api/items/{}/hold", urlencode(item_text)),
        json!({"kind": "snoozed", "expires_at_ms": exp_ms})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(status, 200);
    let (_, before_board) = request(port, "GET", "/api/workitems", b"");
    assert_eq!(
        row_for(&before_board, item_text)
            .and_then(|r| r.get("hold_kind"))
            .and_then(Value::as_str),
        Some("snoozed")
    );

    // Drive the sweep at a clock past expiry (the store-level sweep takes
    // `now_ms`, and `sweep_snooze_expiry_once` takes real clock: write a
    // fresh already-expired hold via store to exercise the public sweep
    // entry point the server thread runs).
    let expired_hold =
        OperatorHold::new(item_text, HoldKind::Snoozed, set_ms, Some(now_ms() - 1)).unwrap();
    OperatorHoldStore::open(&home)
        .unwrap()
        .set(expired_hold)
        .unwrap();
    assert_eq!(sweep_snooze_expiry_once(&home.to_string_lossy()), 1);

    // Fleet list + API show item re-listed as queued, hold gone.
    let (_, after_board) = request(port, "GET", "/api/workitems", b"");
    let row = row_for(&after_board, item_text).expect("item re-listed after snooze expiry");
    assert_eq!(row.get("state").and_then(Value::as_str), Some("queued"));
    assert!(row.get("hold_kind").is_none());

    // Transition is in fold_traced and timeline, agreeing with API state.
    let item_ref = ItemRef::parse(item_text).unwrap();
    let spans = TraceStore::open(&home).unwrap().read_item(&item_ref).spans;
    let mut moves = Vec::new();
    fold_traced(&spans, Some(&mut moves));
    assert!(moves.iter().any(|t| t.to == Some(ItemState::Queued)
        && spans
            .iter()
            .any(|s| s.id == t.span_id && s.kind == SNOOZE_EXPIRED_KIND)));
    assert!(timeline(&spans)
        .iter()
        .flat_map(|g| g.rows.iter())
        .any(|r| r.kind == SNOOZE_EXPIRED_KIND));

    // A snooze that expired while the server was down fires on the next
    // server startup sweep (inside AgentDashboard::new) before any GET.
    let home2 = tmp_home("startup-sweep");
    let item2 = "o/r#202";
    seed_item(&home2, item2, 1);
    let n = now_ms();
    OperatorHoldStore::open(&home2)
        .unwrap()
        .set(OperatorHold::new(item2, HoldKind::Snoozed, n - 10_000, Some(n - 1)).unwrap())
        .unwrap();
    let port_b = dashboard(&home2);
    let (_, board_b) = request(port_b, "GET", "/api/workitems", b"");
    assert_eq!(
        row_for(&board_b, item2)
            .and_then(|r| r.get("state"))
            .and_then(Value::as_str),
        Some("queued"),
        "startup sweep transitioned the expired snooze before serving"
    );
    assert!(OperatorHoldStore::load(&home2).unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&home2);
}
