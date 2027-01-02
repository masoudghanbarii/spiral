//! `GET /api/runs/{item}/activity` (issue #5310): a client that opens a run
//! mid-stream gets the unfinished tool calls with their arguments, read from
//! the agent's transcript - here a stand-in `opencode` that answers
//! `api get` from two files.
//!
//! No panicking call forms (`unwrap`/`expect`) in these tests.

#![cfg(unix)]

use spiral_cli::serve::{route_permission, AgentDashboard, Options};
use spiral_store::trace::TraceStore;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

const ITEM: &str = "octo/widget#5310";
const PATH: &str = "/api/runs/octo%2Fwidget%235310/activity";

fn span(store: &TraceStore, kind: &str, ts: &str) {
    let item = spiral_core::span::ItemRef::parse(ITEM).ok();
    let span = spiral_core::span::Span::new(
        spiral_core::span::span_id("spiral", &format!("{kind}:{ts}")),
        ts.to_string(),
        item,
        Some(3),
        spiral_core::span::Stage::Run,
        kind.to_string(),
        "spiral".to_string(),
        "1e2f3a4b5c6d".to_string(),
        serde_json::Map::new(),
    );
    assert!(store.append(&span).is_ok(), "the span appends");
}

/// A home with run 3 started, its live log naming a session, and the
/// stand-in agent holding one finished and one running call.
fn fixture(tag: &str) -> (PathBuf, TraceStore) {
    let home = std::env::temp_dir().join(format!("spiral-activity-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => panic!("the store opens: {e}"),
    };
    span(&store, "run_started", "2026-12-30T10:00:00Z");
    let agent = home.join("opencode");
    let script = "#!/bin/sh\nd=$(dirname \"$0\")\ncase \"$3\" in\n\
                  */message*) cat \"$d/messages.json\" ;;\n*) cat \"$d/session.json\" ;;\nesac\n";
    let created = millis("2026-12-30T10:01:00Z");
    let messages = serde_json::json!({"data": [{"id": "msg_1", "time": {"created": created}, "content": [
        {"type": "tool", "id": "done", "name": "read",
         "state": {"status": "completed", "input": {"filePath": "a"}}},
        {"type": "tool", "id": "live", "name": "shell", "state": {"status": "running",
         "input": {"command": "cargo test sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6"}}},
    ]}]});
    let local = format!("opencode_path = {:?}\n", agent.to_string_lossy());
    let written = std::fs::create_dir_all(home.join("runs")).is_ok()
        && std::fs::write(
            home.join("runs/20261230T100000Z-run3-widget-i5310.log"),
            "# run 3 repo octo/widget issue #5310\n{\"type\":\"step_start\",\"sessionID\":\"ses_1\"}\n",
        )
        .is_ok()
        && std::fs::write(home.join("local.toml"), local).is_ok()
        && std::fs::write(home.join("messages.json"), messages.to_string()).is_ok()
        && std::fs::write(
            home.join("session.json"),
            r#"{"data":{"title":"agent octo/widget #5310"}}"#,
        )
        .is_ok()
        && std::fs::write(&agent, script).is_ok()
        && std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).is_ok();
    assert!(written, "the fixture writes");
    (home, store)
}

fn millis(ts: &str) -> u64 {
    let secs = spiral_core::stage_action::ts_epoch_s(ts).unwrap_or_default();
    (secs * 1000.0) as u64
}

fn start_server(home: &str) -> u16 {
    let options = Options {
        client_dir: String::new(),
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: String::new(),
        logs_dir: String::new(),
        daemon_log: String::new(),
        // The home: a real daemon on the machine is never read.
        daemon_dir: home.to_string(),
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

fn activity(port: u16) -> serde_json::Value {
    let (status, body, _) = get(port, PATH);
    assert_eq!(status, 200, "the body: {body:?}");
    serde_json::from_str(&body).unwrap_or_default()
}

#[test]
fn a_mid_run_join_gets_the_unfinished_call_and_a_rejoin_gets_it_once() {
    let (home, store) = fixture("live");
    let port = start_server(&home.to_string_lossy());
    let joined = activity(port);
    assert_eq!(joined["ended"], false);
    assert_eq!(
        joined["calls"],
        serde_json::json!([{"call_id": "live", "tool": "shell", "status": "running",
            "arguments": "{\"command\":\"cargo test [REDACTED]\"}",
            "message_id": "msg_1", "title": "agent octo/widget #5310"}])
    );
    assert_eq!(activity(port), joined, "a rejoin replays, never appends");
    let counts = |of: &serde_json::Value| {
        ["succeeded", "failed", "interrupted", "running", "total"]
            .map(|key| of["summary"][key].as_u64())
    };
    assert_eq!(counts(&joined), [1, 0, 0, 1, 2].map(Some));
    assert!(!joined["summary"].to_string().contains("cargo"));

    span(&store, "run_finished", "2026-12-30T10:05:00Z");
    let after = activity(port);
    assert_eq!(after["ended"], true);
    assert_eq!(after["calls"], serde_json::json!([]));
    assert_eq!(counts(&after), [1, 0, 1, 0, 2].map(Some));
    assert!(std::fs::remove_file(home.join("session.json")).is_ok());
    assert_eq!(
        activity(port)["summary"],
        serde_json::json!({"unavailable": "the transcript cannot be read"})
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_resumed_session_counts_each_runs_calls_apart() {
    let (home, store) = fixture("resumed");
    span(&store, "run_finished", "2026-12-30T10:05:00Z");
    let item = spiral_core::span::ItemRef::parse(ITEM).ok();
    let second = spiral_core::span::Span::new(
        spiral_core::span::span_id("spiral", "run4"),
        "2026-12-30T11:00:00Z".to_string(),
        item,
        Some(4),
        spiral_core::span::Stage::Run,
        "run_started".to_string(),
        "spiral".to_string(),
        "1e2f3a4b5c6d".to_string(),
        serde_json::Map::new(),
    );
    assert!(store.append(&second).is_ok(), "the span appends");
    let message = |ts: &str, status: &str| {
        serde_json::json!({"time": {"created": millis(ts)},
            "content": [{"type": "tool", "id": ts, "name": "shell",
                         "state": {"status": status, "input": {}}}]})
    };
    let messages = serde_json::json!({"data": [
        message("2026-12-30T11:02:00Z", "error"),
        message("2026-12-30T11:01:00Z", "error"),
        message("2026-12-30T10:01:00Z", "completed"),
    ]});
    let written = std::fs::write(home.join("messages.json"), messages.to_string()).is_ok()
        && std::fs::write(
            home.join("runs/20261230T110000Z-run4-widget-i5310.log"),
            "# run 4 repo octo/widget issue #5310\n{\"type\":\"step_start\",\"sessionID\":\"ses_1\"}\n",
        )
        .is_ok();
    assert!(written, "the resumed run writes");
    let port = start_server(&home.to_string_lossy());
    for (run, expected) in [(3, [1, 0, 1]), (4, [0, 2, 2])] {
        let (status, body, _) = get(port, &format!("{PATH}?run={run}"));
        assert_eq!(status, 200, "the body: {body:?}");
        let answer: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        let counts = ["succeeded", "failed", "total"].map(|key| answer["summary"][key].as_u64());
        assert_eq!(counts, expected.map(Some), "run {run}: {answer}");
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn another_repos_session_under_the_same_run_and_issue_shows_nothing() {
    let (home, _store) = fixture("wrong-repo");
    let title = r#"{"data":{"title":"agent octo/other #5310"}}"#;
    assert!(std::fs::write(home.join("session.json"), title).is_ok());
    let answer = activity(start_server(&home.to_string_lossy()));
    assert_eq!(answer["calls"], serde_json::json!([]));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_newest_log_wins_over_the_first_directory_that_has_one() {
    let (home, _store) = fixture("newest");
    // An older match in a directory looked at earlier, naming no session.
    let stale = home.join("logs/runs/20261229T100000Z-run3-widget-i5310.log");
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    let written = std::fs::create_dir_all(home.join("logs/runs")).is_ok()
        && std::fs::File::create(&stale)
            .and_then(|file| file.set_modified(old))
            .is_ok();
    assert!(written, "the stale log writes");
    let answer = activity(start_server(&home.to_string_lossy()));
    assert_eq!(answer["calls"][0]["call_id"], "live", "{answer}");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn an_unreadable_transcript_is_an_error_not_an_empty_run() {
    let (home, _store) = fixture("broken");
    assert!(std::fs::remove_file(home.join("session.json")).is_ok());
    let (status, body, _) = get(start_server(&home.to_string_lossy()), PATH);
    assert_eq!(status, 502, "the body: {body:?}");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_route_is_scoped_to_its_item() {
    let permission = route_permission("GET", PATH, "");
    let scoped = permission.map(|p| (p.action, p.resource, p.item));
    assert_eq!(scoped, Some(("read", "runs", Some(ITEM.to_string()))));
}

/// Two repos share the repo name, the run and the issue number (issue
/// #5329): no route serves the other owner's log, even when it is newer
/// or the only one there.
#[test]
fn no_route_serves_another_repos_run_log() {
    let (home, store) = fixture("5329");
    let logs = "/api/runs/octo%2Fwidget%235310/logs";
    let name = "20261230T100000Z-run3-widget-i5310.log";
    let theirs = "20261230T110000Z-run3-widget-i5310.log";
    let header = |owner: &str| format!("# run 3 repo {owner}/widget issue #5310 event e\n");
    let mirror = home.join("logs/runs");
    let mine = "{\"type\":\"step_start\",\"sessionID\":\"ses_1\",\"text\":\"mine\"}\n";
    let written = std::fs::create_dir_all(&mirror).is_ok()
        && std::fs::write(mirror.join(name), header("octo") + mine).is_ok()
        && std::fs::write(mirror.join(theirs), header("other") + "THEIRS\n").is_ok()
        && std::fs::write(home.join("runs").join(theirs), header("other")).is_ok();
    assert!(written, "the logs write");
    let port = start_server(&home.to_string_lossy());

    let (status, body, _) = get(port, logs);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("mine") && !body.contains("THEIRS"), "{body}");

    let (status, body, _) = get(port, PATH);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"live\""), "its own session is read: {body}");

    assert!(std::fs::remove_file(mirror.join(name)).is_ok());
    let (status, body, _) = get(port, logs);
    assert_eq!(status, 404, "{body}");
    assert!(
        body.contains("no_log") && !body.contains("THEIRS"),
        "{body}"
    );

    // A failed run whose recorded log name is another repo's file.
    let item = spiral_core::span::ItemRef::parse(ITEM).ok();
    for (kind, ts, attrs) in [
        (
            "run_started",
            "2026-12-30T12:00:00Z",
            serde_json::json!({"log": theirs}),
        ),
        (
            "action_failed",
            "2026-12-30T12:01:00Z",
            serde_json::json!({"status": "failed"}),
        ),
    ] {
        let span = spiral_core::span::Span::new(
            spiral_core::span::span_id("spiral", &format!("{kind}:{ts}")),
            ts.to_string(),
            item.clone(),
            Some(4),
            spiral_core::span::Stage::Run,
            kind.to_string(),
            "spiral".to_string(),
            "1e2f3a4b5c6d".to_string(),
            attrs.as_object().cloned().unwrap_or_default(),
        );
        assert!(store.append(&span).is_ok(), "the span appends");
    }
    let (status, body, _) = get(port, "/api/items/octo%2Fwidget%235310/failure-log");
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("\"missing\"") && !body.contains("THEIRS"),
        "{body}"
    );
    let _ = std::fs::remove_dir_all(&home);
}
