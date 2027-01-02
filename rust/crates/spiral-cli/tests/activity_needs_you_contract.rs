//! Activity search (issue #5183) and the needs-you flag (issue #5176) over
//! the live HTTP API, the command and the page.

use spiral_cli::page::PAGE;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::serde_json::{self, json, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;

/// A Spiral folder of the test's own. An empty `home` would mean the real one
/// of whoever runs the tests: its settings and its list of desktops.
fn own_home() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    let name = format!(
        "spiral-own-home-{}-{}-{next}",
        std::process::id(),
        now.as_nanos()
    );
    std::env::temp_dir().join(name).display().to_string()
}

fn make_options() -> Options {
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
        home: own_home(),
        factory_root: String::new(),
        requested_port: 0,
    }
}

/// A dashboard over `home`, serving on an ephemeral loopback port.
fn dashboard(home: String) -> Fallible<u16> {
    let mut options = make_options();
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).map_err(|e| format!("{e:?}"))?;
    let port = httpd.listener.local_addr()?.port();
    std::thread::spawn(move || httpd.serve_forever());
    Ok(port)
}

/// The status and JSON body of one GET.
fn get(port: u16, path: &str) -> Fallible<(u16, Value)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")?;
    stream.flush()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf)?;
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("no header terminator")?;
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status = head.split_whitespace().nth(1).ok_or("no status")?.parse()?;
    Ok((status, serde_json::from_slice(&buf[header_end + 4..])?))
}

fn append(home: &str, issue: u64, ts: &str, kind: &str, attrs: Value) -> Fallible<()> {
    TraceStore::open(home)?.append(&Span::new(
        span_id("test", &format!("{issue}:{ts}:{kind}")),
        ts.into(),
        Some(ItemRef::parse(&format!("o/r#{issue}"))?),
        Some(1),
        Stage::Run,
        kind,
        "test",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    ))?;
    Ok(())
}

fn kinds(body: &Value) -> Vec<&str> {
    let rows = body["entries"].as_array().map(Vec::as_slice);
    rows.unwrap_or_default()
        .iter()
        .filter_map(|row| row["kind"].as_str())
        .collect()
}

#[test]
fn the_search_finds_only_what_the_list_shows() -> Fallible<()> {
    let home = own_home();
    append(&home, 1, "2026-12-01T00:00:00Z", "run_started", json!({}))?;
    let reply = json!({"message_kind": "answer", "text": "secret reply"});
    append(&home, 1, "2026-12-01T00:01:00Z", "chat_message", reply)?;
    let parked = json!({"reason": "needs a choice"});
    append(&home, 2, "2026-12-01T00:02:00Z", "parked", parked)?;
    let port = dashboard(home)?;

    let (status, list) = get(port, "/api/activity?item=o%2Fr%231")?;
    assert_eq!(
        (status, kinds(&list)),
        (200, vec!["run_started", "chat_message"])
    );
    let (_, hit) = get(port, "/api/activity?q=a%20choice")?;
    assert_eq!(kinds(&hit), ["parked"]);
    assert_eq!(hit["entries"][0]["item"], "o/r#2");
    let (_, scoped) = get(port, "/api/activity?q=choice&item=o%2Fr%231")?;
    assert!(kinds(&scoped).is_empty());
    let (_, hidden) = get(port, "/api/activity?q=secret%20reply")?;
    assert!(kinds(&hidden).is_empty());
    assert_eq!(get(port, "/api/activity")?.0, 400);
    Ok(())
}

#[test]
fn a_raised_flag_shows_beside_the_state_until_the_next_prompt() -> Fallible<()> {
    let home = own_home();
    append(
        &home,
        1,
        "2026-12-01T00:00:00Z",
        "parked",
        json!({"status": "parked"}),
    )?;
    let port = dashboard(home.clone())?;
    let row = || -> Fallible<Value> { Ok(get(port, "/api/workitems")?.1["items"][0].clone()) };
    let before = row()?;
    assert_eq!(before["needs_you"], Value::Null);

    let raise = |item: &str, reason: &str| {
        let words = [item, "--reason", reason, "--hook", "--home", &home];
        spiral_cli::needs_you::run(&words.map(String::from))
    };
    assert_eq!(raise("o/r#1", "  "), 2);
    assert_eq!(raise("o/r#9", "pick one"), 2);
    assert_eq!(raise("o/r#1", "pick one"), 0);
    let raised = row()?;
    assert_eq!(raised["needs_you"]["reason"], "pick one");
    assert_eq!(raised["needs_you"]["source"], "hook");
    assert_eq!(raised["state"], before["state"]);
    assert_eq!(raised["retry"], before["retry"]);
    let (_, list) = get(port, "/api/activity?item=o%2Fr%231")?;
    assert_eq!(kinds(&list), ["parked", "needs_you_raised"]);

    let prompt = json!({"message_kind": "message"});
    append(&home, 1, "2099-01-01T00:00:00Z", "chat_message", prompt)?;
    assert_eq!(row()?["needs_you"], Value::Null);
    Ok(())
}

#[test]
fn the_page_lists_searches_and_shows_the_flag_through_one_path() {
    for needle in [
        "getJson('/api/activity?item='",
        "getJson('/api/activity?q='",
        "needsYouPill(it)",
        "id=\"needsYouShow\"",
        "key:'needs_you_notifications_enabled'",
    ] {
        assert!(PAGE.contains(needle), "the page misses {needle}");
    }
}
