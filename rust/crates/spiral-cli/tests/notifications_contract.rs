//! The attention-event channel (issue #298) - contract tests for the
//! edge: the watcher's tick against a seeded trace store, the notifications
//! log it always writes, the opt-in's gating of the native send, and the
//! `/api/notifications` endpoint over live loopback HTTP on an ephemeral
//! port. No test spawns a process or reaches the network (ADR-0001 D2);
//! the native backend is a spy, so nothing here touches a notification
//! center.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use spiral_cli::notify::{tick, LOG_LIMIT};
use spiral_cli::serve::{notifications_payload, AgentDashboard, Options};
use spiral_core::notifications::{ITEM_PARKED, RUN_FAILED, SCHEMA_VERSION};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::notifications::{append_events, events_path, read_events};
use spiral_store::trace::TraceStore;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; cleaned up by each test's own `cleanup`.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-notifications-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The test item.
const ITEM: &str = "octo/spiral#298";

/// One run-started span (the queue-side warm-up a failure needs to be
/// a state move).
fn started(home_run: u64, ts: &str) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:run_started")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().unwrap()),
        Some(home_run),
        Stage::Run,
        "run_started",
        "daemon",
        "3fa9c1e2b7d0",
        Default::default(),
    )
}

/// One failed-run span (the attention).
fn failed(ts: &str) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:action_failed")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().unwrap()),
        Some(11),
        Stage::Run,
        "action_failed",
        "daemon",
        "3fa9c1e2b7d0",
        serde_json::json!({"status": "failed", "note": "the verify step exited 3"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    )
}

/// One parked span (the other attention, with the park's own words).
fn parked(ts: &str) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:parked")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().unwrap()),
        None,
        Stage::Run,
        "parked",
        "daemon",
        "3fa9c1e2b7d0",
        serde_json::json!({"note": "budget exhausted"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    )
}

/// The native spy that always accepts.
fn yes_native(_title: &str, _body: &str) -> bool {
    true
}

/// Remove a temp home, tolerating absence.
fn cleanup(home: &std::path::Path) {
    let _ = std::fs::remove_dir_all(home);
}

/// One loopback GET; the response head parsed just enough to route on.
fn get(port: u16, path: &str) -> (u16, Vec<u8>, HashMap<String, String>) {
    get_with(port, path, "")
}

/// [`get`] with more request header lines, each ended by CRLF.
fn get_with(port: u16, path: &str, more: &str) -> (u16, Vec<u8>, HashMap<String, String>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{more}Connection: close\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response).to_string();
    let status = text
        .lines()
        .next()
        .and_then(|head| head.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let headers: HashMap<String, String> = text
        .split("\r\n\r\n")
        .next()
        .unwrap_or(&text)
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(": ")?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect();
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body.into_bytes(), headers)
}

/// A running server on an ephemeral port over `home`.
fn start_server(home: &std::path::Path) -> u16 {
    let mut options = Options::empty();
    options.home = home.to_string_lossy().to_string();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

// ---------------------------------------------------------------------------
// The watcher's tick: detect, log, gate
// ---------------------------------------------------------------------------

#[test]
fn the_tick_logs_every_attention_event_and_gates_the_popup() {
    let home = temp_dir("tick");
    let store = TraceStore::open(home.to_path_buf()).unwrap();
    store.append(&started(11, "2026-12-18T09:00:00Z")).unwrap();
    store.append(&parked("2026-12-18T09:30:00Z")).unwrap();
    store.append(&started(12, "2026-12-18T10:00:00Z")).unwrap();
    store.append(&failed("2026-12-18T10:30:00Z")).unwrap();

    let mut watch = spiral_core::notifications::Watch::new();
    let report = tick(&home, &mut watch, yes_native);
    assert_eq!(report.detected, 2, "one park move and one failure move");
    assert_eq!(report.logged, 2, "the log is the durable answer");
    assert_eq!(
        report.notified, 0,
        "no opt-in, no popup - even with the yes spy"
    );

    // The log holds them, newest first on read; the events carry the
    // snapshots the notifications name.
    let events = read_events(&home, LOG_LIMIT);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, RUN_FAILED);
    assert_eq!(events[0].detail, "the verify step exited 3");
    assert_eq!(events[0].factory, "3fa9c1e2b7d0");
    assert_eq!(events[0].source, "daemon");
    assert_eq!(events[1].kind, ITEM_PARKED);
    assert_eq!(events[1].detail, "budget exhausted");

    // A second tick answers nothing: the registry held the spans.
    let again = tick(&home, &mut watch, yes_native);
    assert_eq!(again, spiral_cli::notify::Tick::default());

    cleanup(&home);
}

#[test]
fn the_opt_in_only_lets_the_popup_through() {
    // The watcher's own unit tests pin the fail-closed reading (the
    // app namespace's key under the console credential); here the
    // contract pins the gate's end-to-end effect: with the store
    // absent - off - even an always-yes backend sends nothing, while
    // the log channel keeps its events.
    let home = temp_dir("optin");
    let store = TraceStore::open(home.to_path_buf()).unwrap();
    store.append(&started(11, "2026-12-18T09:00:00Z")).unwrap();
    store.append(&failed("2026-12-18T10:30:00Z")).unwrap();
    let mut watch = spiral_core::notifications::Watch::new();
    let report = tick(&home, &mut watch, yes_native);
    assert_eq!(report.logged, 1, "the log records without the opt-in");
    assert_eq!(report.notified, 0, "off is silent");
    cleanup(&home);
}

// ---------------------------------------------------------------------------
// The endpoint: /api/notifications
// ---------------------------------------------------------------------------

#[test]
fn the_endpoint_serves_the_log_tail_newest_first() {
    let home = temp_dir("endpoint");
    let store = TraceStore::open(home.to_path_buf()).unwrap();
    store.append(&started(11, "2026-12-18T09:00:00Z")).unwrap();
    store.append(&parked("2026-12-18T09:30:00Z")).unwrap();
    store.append(&started(12, "2026-12-18T10:00:00Z")).unwrap();
    store.append(&failed("2026-12-18T10:30:00Z")).unwrap();
    let mut watch = spiral_core::notifications::Watch::new();
    tick(&home, &mut watch, yes_native);

    let port = start_server(&home);
    let (status, body, headers) = get(port, "/api/notifications");
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        payload["notifications"]["schema"],
        serde_json::json!(SCHEMA_VERSION)
    );
    assert_eq!(payload["notifications"]["count"], serde_json::json!(2));
    let events = payload["notifications"]["events"].as_array().unwrap();
    assert_eq!(events.len(), 2, "the tail, newest first");
    assert_eq!(events[0]["kind"], serde_json::json!("run_failed"));
    assert_eq!(events[0]["item"], serde_json::json!(ITEM));
    assert_eq!(events[0]["ts"], serde_json::json!("2026-12-18T10:30:00Z"));
    assert_eq!(events[1]["kind"], serde_json::json!("item_parked"));

    // The limit names the tail's length: one event, the newest.
    let (status, body, _) = get(port, "/api/notifications?limit=1");
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["notifications"]["count"], serde_json::json!(1));
    assert_eq!(
        payload["notifications"]["events"][0]["kind"],
        serde_json::json!("run_failed")
    );

    // A nonsense limit falls back to the default.
    let (status, _, _) = get(port, "/api/notifications?limit=banana");
    assert_eq!(status, 200);

    // Nothing names secret material, ever - the events are the fleet's
    // snapshots only. (The log path and its mode stay out of the
    // payload too.)
    let text = String::from_utf8_lossy(&body).to_string();
    assert!(!text.contains("events.jsonl"), "the storage path leaked");

    cleanup(&home);
}

#[test]
fn the_endpoint_is_an_empty_list_for_a_fresh_home() {
    let home = temp_dir("empty");
    let port = start_server(&home);
    let (status, body, _) = get(port, "/api/notifications");
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        payload["notifications"]["schema"],
        serde_json::json!(SCHEMA_VERSION)
    );
    assert!(payload["notifications"]["events"]
        .as_array()
        .unwrap()
        .is_empty());

    // Appended events reach the endpoint on the next read, even when
    // the watcher (a different process, in production) wrote them.
    append_events(
        &home,
        &[
            serde_json::from_str::<spiral_core::notifications::AttentionEvent>(
                &serde_json::json!({
                    "v": 1, "kind": "item_parked", "item": "octo/other#7",
                    "ts": "2026-12-18T11:00:00Z", "span_id": "abc123",
                    "detail": "the queue stopped", "factory": "3fa9c1e2b7d0",
                    "source": "daemon"
                })
                .to_string(),
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let payload = notifications_payload("", LOG_LIMIT);
    // The empty-home shape for the payload fn itself, any home.
    assert_eq!(payload["notifications"]["count"], serde_json::json!(0));
    let (_, served, _) = get(port, "/api/notifications");
    let payload: serde_json::Value = serde_json::from_slice(&served).unwrap();
    assert_eq!(payload["notifications"]["count"], serde_json::json!(1));
    assert_eq!(
        payload["notifications"]["events"][0]["item"],
        serde_json::json!("octo/other#7")
    );

    cleanup(&home);
}

#[test]
fn the_log_file_lives_where_the_contract_says() {
    // The log's own path: `notifications/events.jsonl` under the home -
    // the observable record, one line per event, a file the operator
    // can `tail`, and a read that answers empty for a home without it.
    let home = temp_dir("path");
    let other = temp_dir("missing");
    assert!(read_events(&other, 10).is_empty());
    let _ = append_events(
        &home,
        &[serde_json::from_str(
            &serde_json::json!({
                "v": 1, "kind": "run_failed", "item": "octo/sp#2",
                "ts": "2026-12-18T09:30:00Z", "span_id": "zz2",
                "detail": "boom", "factory": "f", "source": "daemon"
            })
            .to_string(),
        )
        .unwrap()],
    )
    .unwrap();
    let path = events_path(&home);
    assert_eq!(
        path,
        home.join("notifications").join("events.jsonl"),
        "the documented path is the documented path"
    );
    let text = std::fs::read_to_string(path).unwrap();
    assert_eq!(text.lines().count(), 1, "one line per event");
    cleanup(&home);
    cleanup(&other);
}

/// Issue #5007: an agent's words reach only a reader of that item's runs.
#[test]
fn a_runs_words_need_the_right_to_read_its_runs() -> Result<(), Box<dyn std::error::Error>> {
    let home = temp_dir("run-words");
    let event = serde_json::json!({
        "v": 1, "kind": "run_failed", "item": ITEM, "ts": "2026-12-31T09:00:00Z",
        "span_id": "words1", "detail": "I could not build it.", "factory": "f",
        "source": "daemon", "origin": "assistant", "tool_output": false
    });
    append_events(&home, &[serde_json::from_value(event)?])?;
    let port = start_server(&home);
    let detail = |headers: &str| {
        let (status, body, _) = get_with(port, "/api/notifications", headers);
        assert_eq!(status, 200);
        let payload = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default();
        payload["notifications"]["events"][0]["detail"].clone()
    };
    assert_eq!(detail(""), "I could not build it.");
    assert_eq!(
        detail("X-Spiral-Scopes: read:notifications\r\n"),
        "the run failed"
    );
    assert_eq!(
        detail(
            "X-Spiral-Scopes: read:notifications,read:runs\r\n\
             X-Spiral-Resources: notifications\r\n"
        ),
        "the run failed",
        "the item is outside the allow-list"
    );
    cleanup(&home);
    Ok(())
}
