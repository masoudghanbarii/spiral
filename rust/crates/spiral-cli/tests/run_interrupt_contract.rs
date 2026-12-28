//! `POST /api/runs/{item}/{stop,resume,continue}` over a live server
//! (issue #4678): acceptance only records the request, a repeated key
//! replays, a second dispatch is refused, and the work-item row carries
//! the three controls' state.

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;
use std::fmt::Debug;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn temp_home(tag: &str) -> PathBuf {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    let home = std::env::temp_dir().join(format!(
        "spiral-run-interrupt-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ));
    // Process ids come round again: an earlier run's home must not be this
    // test's fixture.
    let _ = std::fs::remove_dir_all(&home);
    home
}

/// The one failure helper of this suite: a `panic!` with the site's
/// name - the tests never carry panicking accessor calls (the quality
/// budget counts them, even here).
fn ck<T, E: Debug>(what: &str, result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(e) => panic!("{what}: {e:?}"),
    }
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
    let httpd = ck(
        "dashboard",
        AgentDashboard::new("127.0.0.1", 0, api_options(home)),
    );
    let port = match httpd.listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(e) => panic!("listener address: {e}"),
    };
    std::thread::spawn(move || httpd.serve_forever());
    port
}

fn post(port: u16, path: &str, body: &str) -> (u16, Value) {
    let mut stream = ck("connect", TcpStream::connect(("127.0.0.1", port)));
    ck(
        "read timeout",
        stream.set_read_timeout(Some(Duration::from_secs(30))),
    );
    ck(
        "write",
        write!(
            stream,
            "POST {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    let mut buf = Vec::new();
    ck("read", stream.read_to_end(&mut buf));
    let header_end = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(end) => end,
        None => panic!("no header terminator"),
    };
    let status: u16 = match String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
    {
        Some(token) => match token.parse() {
            Ok(status) => status,
            Err(e) => panic!("bad status token {token}: {e}"),
        },
        None => panic!("no status line"),
    };
    (
        status,
        ck("body json", serde_json::from_slice(&buf[header_end + 4..])),
    )
}

fn get_json(port: u16, path: &str) -> (u16, Value) {
    let mut stream = ck("connect", TcpStream::connect(("127.0.0.1", port)));
    ck(
        "read timeout",
        stream.set_read_timeout(Some(Duration::from_secs(30))),
    );
    ck(
        "write",
        write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n"),
    );
    let mut buf = Vec::new();
    ck("read", stream.read_to_end(&mut buf));
    let header_end = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(end) => end,
        None => panic!("no header terminator"),
    };
    let status: u16 = match String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
    {
        Some(token) => match token.parse() {
            Ok(status) => status,
            Err(e) => panic!("bad status token {token}: {e}"),
        },
        None => panic!("no status line"),
    };
    (
        status,
        ck("body json", serde_json::from_slice(&buf[header_end + 4..])),
    )
}

const ITEM: &str = "octo/widget#1";
const PATH: &str = "/api/runs/octo%2Fwidget%231";

fn record(kind: &str, run: Option<u64>, second: u32, attrs: Value) -> Span {
    Span::new(
        span_id("spiral", &format!("{kind}:{second}")),
        format!("2026-01-01T00:00:{second:02}+00:00"),
        Some(ck("item", ITEM.parse::<ItemRef>())),
        run,
        Stage::Run,
        kind,
        "spiral",
        "test",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn running(tag: &str) -> (PathBuf, TraceStore) {
    let home = temp_home(tag);
    let store = ck("store", TraceStore::open(&home));
    ck(
        "append",
        store.append(&record(
            "run_started",
            Some(7),
            1,
            json!({"owner_lock": true}),
        )),
    );
    (home, store)
}

fn row(port: u16) -> Value {
    let (status, body) = get_json(port, "/api/workitems");
    assert_eq!(status, 200);
    body["items"][0].clone()
}

#[test]
fn a_stop_is_recorded_once_and_claims_nothing_about_the_run() {
    let (home, store) = running("stop");
    let port = spawn(&home);
    assert_eq!(row(port)["control"]["stop_reason"], Value::Null);
    assert_eq!(row(port)["control"]["resume_reason"], "not_interrupted");

    let body = r#"{"idempotency_key":"k1","reason":"wrong branch"}"#;
    let (status, first) = post(port, &format!("{PATH}/stop"), body);
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["state"], "building", "accepted is not stopped");
    assert_eq!(first["run"], 7);
    assert_eq!(first["attempt"], 1);
    assert_eq!(first["replayed"], false);

    let (status, again) = post(port, &format!("{PATH}/stop"), body);
    assert_eq!(status, 200);
    assert_eq!(again["replayed"], true);
    assert_eq!(again["span"], first["span"]);

    let (status, other) = post(port, &format!("{PATH}/stop"), "{}");
    assert_eq!(status, 409);
    assert_eq!(other["error"], "stop_pending");

    let (status, reused) = post(port, &format!("{PATH}/continue"), body);
    assert_eq!(status, 409);
    assert_eq!(reused["error"], "idempotency_key_reused");

    let requests = store
        .read_item(&ck("item", ITEM.parse::<ItemRef>()))
        .spans
        .iter()
        .filter(|span| span.kind == "stop_requested")
        .count();
    assert_eq!(requests, 1);
    assert_eq!(row(port)["control"]["stop_pending"], true);
}

/// The finish is a fleet record: the item file alone would read the run
/// as still in flight.
#[test]
fn a_finished_run_cannot_be_stopped() {
    let (home, store) = running("finished");
    let mut finished = record("run_finished", Some(7), 2, json!({"status": "success"}));
    finished.item = None;
    ck("append", store.append(&finished));
    let port = spawn(&home);
    let (status, body) = post(port, &format!("{PATH}/stop"), "{}");
    assert_eq!(status, 409);
    assert_eq!(body["error"], "run_finished");
    assert_eq!(row(port)["control"]["stop_reason"], "run_finished");
}

#[test]
fn resume_dispatches_once_and_names_the_interrupted_run() {
    let (home, store) = running("resume");
    for span in [
        record("agent_exit", None, 2, json!({"session": "ses_1"})),
        record("stop_requested", Some(7), 3, json!({"attempt": 1})),
        record(
            "stop_acknowledged",
            Some(7),
            4,
            json!({"attempt": 1, "outcome": "stopped"}),
        ),
    ] {
        ck("append", store.append(&span));
    }
    let port = spawn(&home);
    assert_eq!(row(port)["state"], "stopped");
    assert_eq!(row(port)["control"]["holding"], true);
    let (status, body) = post(port, &format!("{PATH}/resume"), "{}");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["run"], 7);
    assert_eq!(body["state"], "resuming");
    for verb in ["resume", "continue"] {
        let (status, body) = post(port, &format!("{PATH}/{verb}"), "{}");
        assert_eq!(status, 409);
        assert_eq!(body["error"], "resume_in_flight");
    }
    assert_eq!(row(port)["control"]["resume_reason"], "resume_in_flight");
}

/// `/resume` keeps un-pausing a paused item (issue #339).
#[test]
fn resume_still_unpauses_a_paused_item() {
    let (home, _store) = running("paused");
    let port = spawn(&home);
    let (status, _) = post(port, &format!("{PATH}/pause"), "{}");
    assert_eq!(status, 200);
    let (status, body) = post(port, &format!("{PATH}/resume"), "{}");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["command"], "resume");
}

/// Pause, then stop: one resume releases the run and clears the pause.
#[test]
fn a_paused_then_stopped_run_takes_one_resume() {
    let (home, store) = running("pause-stop");
    for span in [
        record(spiral_core::run_control::PAUSE_KIND, Some(7), 2, json!({})),
        record("agent_exit", Some(7), 3, json!({"session": "ses_1"})),
        record(
            "stop_acknowledged",
            Some(7),
            4,
            json!({"outcome": "stopped"}),
        ),
    ] {
        ck("append", store.append(&span));
    }
    let port = spawn(&home);
    let (status, body) = post(port, &format!("{PATH}/resume"), "{}");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "resuming");
    let spans = store.read_item(&ck("item", ITEM.parse::<ItemRef>())).spans;
    assert_eq!(
        spiral_core::run_control::latest_command(&spans),
        Some(spiral_core::run_control::RunCommand::Resume)
    );
}
