//! Agent-archive contract (issue #2115) - the agent run's guarded
//! archival of the work item it created, served end to end:
//!
//!   - the capability ladder off the factory root: an off (or an
//!     unreadable definition) `[modes] agent_archive` refuses with
//!     403 and appends nothing, shadow evaluates and answers without
//!     appending, on archives;
//!   - the ownership guard: a run that did not create the item is
//!     forbidden; an item no run created too;
//!   - the idle-work guards: an active run, an open pull request and
//!     an in-flight stage are conflicts, no span;
//!   - the result restriction and the body gate: only `archived`,
//!     only with the literal confirmation and the run;
//!   - the double-submit window and the already-archived conflict;
//!   - the one-winner race: a manual start and an archival of the
//!     same item, launched together, serialize on the row lock -
//!     exactly one accepted, the loser's own guard now holds the
//!     item;
//!   - the re-creation loop: restore after the archival returns the
//!     pre-archive state and a manual run starts again - the
//!     archived history never blocks the fresh work.

use serde_json::Value;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::span::{span_id, Span, Stage};
use spiral_core::state::{fold, ItemState};
use spiral_store::trace::TraceStore;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A unique temp path per test, the repo's own conventions.
fn tmp_path(label: &str) -> String {
    let id = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-agent-archive-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir.to_string_lossy().to_string()
}

/// The repo checkout: three levels above this crate.
fn repo_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn make_options(factory_root: &str, home: &str) -> Options {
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
        factory_root: factory_root.to_string(),
        requested_port: 0,
    }
}

/// One span with the fields the state fold reads; `attrs` merged in.
/// The provenance stamp (`created_by_run`) mirrors the intake's own
/// (issue #113): the fixture's creator is run 7 unless the item ref
/// names an orphan.
fn span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    let mut built = Span::new(
        span_id("daemon", &format!("{item}{ts}{kind}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    );
    built.created_by_run = if item.ends_with("#2101") {
        None
    } else {
        Some(7)
    };
    built
}

/// The idle fixture: one seeded item, seen but never queued, created
/// by run 7 (or unstamped for the orphan).
fn seed_idle(home: &str, item: &str) {
    let store = TraceStore::open(home).unwrap();
    store
        .append(&span(
            item,
            None,
            "2026-12-10T21:00:00Z",
            "event_seen",
            serde_json::json!({}),
        ))
        .unwrap();
}

/// The in-flight fixture: an active run the spans opened and never
/// finished.
fn seed_building(home: &str, item: &str) {
    let store = TraceStore::open(home).unwrap();
    store
        .append(&span(
            item,
            Some(7),
            "2026-12-10T21:00:00Z",
            "queued",
            serde_json::json!({}),
        ))
        .unwrap();
    store
        .append(&span(
            item,
            Some(7),
            "2026-12-10T21:30:00Z",
            "run_started",
            serde_json::json!({}),
        ))
        .unwrap();
}

/// The open-pull-request fixture: a pr, no merge past it.
fn seed_open_pr(home: &str, item: &str) {
    seed_idle(home, item);
    let store = TraceStore::open(home).unwrap();
    store
        .append(&span(
            item,
            None,
            "2026-12-10T21:30:00Z",
            "pr_opened",
            serde_json::json!({"pr": 42}),
        ))
        .unwrap();
}

fn stored_spans(home: &str, item: &str) -> usize {
    TraceStore::open(home)
        .unwrap()
        .read_item(&item.parse().unwrap())
        .spans
        .len()
}

fn folded_state(home: &str, item: &str) -> Option<ItemState> {
    fold(
        &TraceStore::open(home)
            .unwrap()
            .read_item(&item.parse().unwrap())
            .spans,
    )
    .state
}

/// One dashboard serving `home` on an ephemeral loopback port; the
/// factory root is empty (the definition fails to load, the
/// capability stays off) unless the test names one.
fn dashboard(home: &str, factory_root: &str) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, make_options(factory_root, home)).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// A factory checkout whose `[modes]` table carries the requested
/// `agent_archive` value; the rest is the committed definition's own.
fn factory_checkout(mode: &str) -> String {
    use std::fs;
    let root = repo_root();
    let factory_dir = root.join("factory");
    let text = fs::read_to_string(factory_dir.join("factory.toml")).expect("the committed factory");
    let invariants =
        fs::read_to_string(factory_dir.join("invariants.toml")).expect("the committed invariants");
    // A temp root: the committed files with the one mode injected
    // after the `[modes]` table's opening line.
    let with_mode = text.replacen(
        "[modes]",
        &format!("[modes]\nagent_archive = \"{mode}\""),
        1,
    );
    let fixture_root = tmp_path("factory");
    let dir = std::path::Path::new(&fixture_root).join("factory");
    fs::create_dir_all(&dir).expect("factory dir");
    fs::write(dir.join("factory.toml"), with_mode).expect("factory.toml");
    fs::write(dir.join("invariants.toml"), invariants).expect("invariants.toml");
    fixture_root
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

/// One POST round trip to the dashboard.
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
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_string(), value.trim().to_string());
        }
    }
    (status, buf[header_end + 4..].to_vec(), headers)
}

/// An agent-archive POST round trip with the item spelled into the
/// path.
fn post_agent_archive(port: u16, item: &str, body: &[u8]) -> (u16, Value) {
    let (status, body, _) = post(
        port,
        &format!("/api/items/{}/agent_archive", urlencode(item)),
        body,
    );
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

const CONFIRMED: &[u8] = br#"{"confirm": true, "run": 7}"#;

const ITEM: &str = "masoudghanbarii/spiral#2115";

// ------------------------------------------------------------ the ladder

#[test]
fn test_off_capability_refuses_with_403_and_appends_nothing() {
    let home = tmp_path("off");
    // No factory root at all: the definition fails to load, the
    // capability stays off - the refuse is the capability's own.
    let port = dashboard(&home, "");
    seed_idle(&home, ITEM);
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 403, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("capability_off"));
    assert_eq!(stored_spans(&home, ITEM), 1, "no span was ever appended");

    // An explicit `off` answers the same way.
    let home = tmp_path("off-explicit");
    let port = dashboard(&home, &factory_checkout("off"));
    seed_idle(&home, ITEM);
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 403, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("capability_off"));
    assert_eq!(stored_spans(&home, ITEM), 1);
}

#[test]
fn test_shadow_mode_evaluates_and_appends_nothing() {
    let home = tmp_path("shadow");
    let port = dashboard(&home, &factory_checkout("shadow"));
    seed_idle(&home, ITEM);
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["shadow"], serde_json::json!(true));
    assert_eq!(payload["decision"], serde_json::json!("archived"));
    // The fold the disk holds is the fold the response's own - the
    // item stayed where it was, seen.
    assert_eq!(stored_spans(&home, ITEM), 1);
    assert_eq!(folded_state(&home, ITEM), Some(ItemState::Seen));

    // A shadow refusal still refuses: the guard ran, the trace
    // changed nothing.
    let (status, payload) = post_agent_archive(port, ITEM, br#"{"confirm": true, "run": 8}"#);
    assert_eq!(status, 403, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("ownership"));
    assert_eq!(stored_spans(&home, ITEM), 1);
}

#[test]
fn test_on_mode_archives_the_item_the_run_created() {
    let home = tmp_path("on");
    let port = dashboard(&home, &factory_checkout("on"));
    seed_idle(&home, ITEM);
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["state"], serde_json::json!("archived"));
    // The span the store holds is the operator board's own record,
    // marked the agent-run archival's own.
    let spans = TraceStore::open(&home)
        .unwrap()
        .read_item(&ITEM.parse().unwrap())
        .spans;
    assert_eq!(spans.len(), 2);
    let archived = spans.last().unwrap();
    assert_eq!(archived.kind, "archived");
    assert_eq!(archived.source, "spiral");
    assert_eq!(
        archived.attrs.get("agent_archive").and_then(Value::as_str),
        Some("run")
    );
    assert_eq!(
        archived.attrs.get("caller_run").and_then(Value::as_u64),
        Some(7)
    );
    // The fold the disk holds answers archived.
    assert_eq!(folded_state(&home, ITEM), Some(ItemState::Archived));
}

// ------------------------------------------------------------ the guards

#[test]
fn test_a_run_that_did_not_create_the_item_is_forbidden() {
    let home = tmp_path("ownership");
    let port = dashboard(&home, &factory_checkout("on"));
    seed_idle(&home, ITEM);
    let before = stored_spans(&home, ITEM);
    let (status, payload) = post_agent_archive(port, ITEM, br#"{"confirm": true, "run": 8}"#);
    assert_eq!(status, 403, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("ownership"));
    let message = payload["message"].as_str().unwrap();
    assert!(message.contains("created by run 7"), "{message}");
    assert_eq!(
        stored_spans(&home, ITEM),
        before,
        "no span was ever appended"
    );

    // An item no run created has no agent-run archival either.
    let orphan = "masoudghanbarii/spiral#2101";
    seed_idle(&home, orphan);
    let (status, payload) = post_agent_archive(port, orphan, CONFIRMED);
    assert_eq!(status, 403, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("ownership"));
    assert!(payload["message"]
        .as_str()
        .unwrap()
        .contains("no recorded creator"));
}

#[test]
fn test_active_run_open_pr_and_in_flight_stage_conflict() {
    // The active run.
    let home = tmp_path("active-run");
    let port = dashboard(&home, &factory_checkout("on"));
    seed_building(&home, ITEM);
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("active_run"));
    assert_eq!(stored_spans(&home, ITEM), 2);

    // The open pull request.
    let home = tmp_path("open-pr");
    let port = dashboard(&home, &factory_checkout("on"));
    seed_open_pr(&home, ITEM);
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("open_pr"));

    // The in-flight stage (queued, no run).
    let home = tmp_path("queued");
    let port = dashboard(&home, &factory_checkout("on"));
    let store = TraceStore::open(&home).unwrap();
    store
        .append(&span(
            ITEM,
            None,
            "2026-12-10T21:00:00Z",
            "queued",
            serde_json::json!({}),
        ))
        .unwrap();
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("in_flight_stage"));
}

#[test]
fn test_only_the_archived_result_is_accepted() {
    let home = tmp_path("result");
    let port = dashboard(&home, &factory_checkout("on"));
    seed_idle(&home, ITEM);
    let (status, payload) = post_agent_archive(
        port,
        ITEM,
        br#"{"confirm": true, "run": 7, "result": "closed"}"#,
    );
    assert_eq!(status, 400, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("bad_result"));
    let (status, payload) = post_agent_archive(
        port,
        ITEM,
        br#"{"confirm": true, "run": 7, "result": "archived"}"#,
    );
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["state"], serde_json::json!("archived"));
}

#[test]
fn test_the_body_gate_demands_the_confirmation_and_the_run() {
    let home = tmp_path("body-gate");
    let port = dashboard(&home, &factory_checkout("on"));
    seed_idle(&home, ITEM);
    let before = stored_spans(&home, ITEM);
    for (body, error) in [
        (&b"{}"[..], "unconfirmed"),
        (&b"{\"confirm\": false, \"run\": 7}"[..], "unconfirmed"),
        (&b"{\"confirm\": true}"[..], "missing_caller"),
        (
            &b"{\"confirm\": true, \"run\": \"seven\"}"[..],
            "missing_caller",
        ),
    ] {
        let (status, payload) = post_agent_archive(port, ITEM, body);
        assert_eq!(status, 400, "{payload} for {error}");
        assert_eq!(payload["error"], serde_json::json!(error));
    }
    assert_eq!(stored_spans(&home, ITEM), before);
}

#[test]
fn test_the_double_submit_window_and_the_already_archived_conflict() {
    let home = tmp_path("double-submit");
    let port = dashboard(&home, &factory_checkout("on"));
    seed_idle(&home, ITEM);
    let (status, _) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 200);
    // The same archival inside the window is the pending-slot answer.
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("pending_agent_archive"));

    // An item the operator board already archived is the fold's own
    // conflict, with no new span.
    let home = tmp_path("already");
    let port = dashboard(&home, &factory_checkout("on"));
    {
        let store = TraceStore::open(&home).unwrap();
        seed_idle(&home, ITEM);
        let mut archived_span = span(
            ITEM,
            None,
            "2026-12-10T22:00:00Z",
            "archived",
            serde_json::json!({}),
        );
        archived_span.source = "spiral".into();
        store.append(&archived_span).unwrap();
    }
    let before = stored_spans(&home, ITEM);
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("already_archived"));
    assert_eq!(stored_spans(&home, ITEM), before);
}

// ------------------------------------------------------------ the race

#[test]
fn test_manual_start_and_archival_serialized_exactly_one_winner() {
    use spiral_core::trigger_engine::{EventKind, TriggerAction, TriggerRule};
    use std::sync::Arc;
    use std::sync::Barrier;

    let home = tmp_path("race");
    let port = dashboard(&home, &factory_checkout("on"));
    seed_idle(&home, ITEM);
    spiral_store::trigger_state::add_rule(
        std::path::Path::new(&home),
        &TriggerRule::validated(
            "fleet-wide",
            EventKind::Queued,
            None,
            None,
            None,
            None,
            TriggerAction::RecordOnly,
            true,
        )
        .unwrap(),
    )
    .unwrap();
    let run_path = format!("/api/runs/{}/force-start", urlencode(ITEM));
    let archive_path = format!("/api/items/{}/agent_archive", urlencode(ITEM));
    let barrier = Arc::new(Barrier::new(2));
    let (run_h, archive_h) = {
        let p = port;
        let run_barrier = Arc::clone(&barrier);
        let archive_barrier = Arc::clone(&barrier);
        (
            std::thread::spawn(move || {
                run_barrier.wait();
                let (status, body, _) = post(p, &run_path, b"{}");
                let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                (status, payload)
            }),
            std::thread::spawn(move || {
                archive_barrier.wait();
                let (status, body, _) = post(p, &archive_path, CONFIRMED);
                let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                (status, payload)
            }),
        )
    };
    let (run_result, archive_result) = (run_h.join().unwrap(), archive_h.join().unwrap());
    // Exactly one accepted; the other is a conflict, the item already
    // in the state the winner's own span holds.
    let run_status = run_result.0;
    let archive_status = archive_result.0;
    assert!(
        (run_status == 200 && archive_status == 409)
            || (run_status == 409 && archive_status == 200),
        "one winner expected, got force-start {run_status:?}={:?} and \
         archival {archive_status:?}={:?}",
        run_result.1,
        archive_result.1
    );
    // And the fold says which one: the winner's span is the one the
    // store holds, and the loser refused against it.
    let state = folded_state(&home, ITEM);
    assert!(
        state == Some(ItemState::Archived) || state == Some(ItemState::Queued),
        "the winner's own state: {state:?}"
    );
}

// ------------------------------------------------------------ re-creation

#[test]
fn test_the_archived_history_never_blocks_the_fresh_work() {
    use spiral_core::trigger_engine::{EventKind, TriggerAction, TriggerRule};

    let home = tmp_path("recreation");
    let port = dashboard(&home, &factory_checkout("on"));
    seed_idle(&home, ITEM);
    spiral_store::trigger_state::add_rule(
        std::path::Path::new(&home),
        &TriggerRule::validated(
            "fleet-wide",
            EventKind::Queued,
            None,
            None,
            None,
            None,
            TriggerAction::RecordOnly,
            true,
        )
        .unwrap(),
    )
    .unwrap();
    // The run archives its item; the manual start is refused against
    // the archived history (the item is on the archived board).
    let (status, payload) = post_agent_archive(port, ITEM, CONFIRMED);
    assert_eq!(status, 200, "{payload}");
    let (status, payload) = {
        let (s, body, _) = post(
            port,
            &format!("/api/runs/{}/force-start", urlencode(ITEM)),
            b"{}",
        );
        (s, serde_json::from_slice(&body).unwrap_or(Value::Null))
    };
    assert_eq!(status, 409, "{payload}");
    // Put the item back: the restore is the operator board's way
    // back, and the fold answers the pre-archive state - the fresh
    // run starts again with the archived history intact on file.
    let (status, body, _) = post(
        port,
        &format!("/api/items/{}/restore", urlencode(ITEM)),
        br#"{"confirm": true}"#,
    );
    assert_eq!(status, 200, "{body:?}");
    let (status, payload) = {
        let (s, body, _) = post(
            port,
            &format!("/api/runs/{}/force-start", urlencode(ITEM)),
            b"{}",
        );
        (s, serde_json::from_slice(&body).unwrap_or(Value::Null))
    };
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["ok"], serde_json::json!(true));
}
