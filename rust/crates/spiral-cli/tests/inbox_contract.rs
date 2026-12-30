//! `/api/inbox` over a live dashboard (issue #5049).

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use std::io::{Read, Write};
use std::net::TcpStream;

type Tested = Result<(), Box<dyn std::error::Error>>;

fn call(port: u16, head: &str, body: &str) -> Result<(u16, Value), Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    write!(
        stream,
        "{head}\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    let (head, body) = answer.split_once("\r\n\r\n").ok_or("no body")?;
    let status = head.split_whitespace().nth(1).ok_or("no status")?.parse()?;
    Ok((status, serde_json::from_str(body)?))
}

#[test]
fn the_badge_is_the_list_and_marking_it_clears_it() -> Tested {
    let home = tempfile::tempdir()?;
    let items = home.path().join("traces/o__r");
    std::fs::create_dir_all(&items)?;
    let span = Span::new(
        span_id("spiral", "a"),
        "2026-01-01T00:00:00Z".into(),
        Some(ItemRef::parse("o/r#1")?),
        Some(1),
        Stage::Run,
        "parked",
        "spiral",
        "v",
        Default::default(),
    );
    let line = serde_json::to_string(&span)?;
    std::fs::write(items.join("1.jsonl"), format!("{line}\n"))?;
    let options = Options {
        client_dir: String::new(),
        auth_token: String::new(),
        port: 0,
        bind: "127.0.0.1".into(),
        ledger: String::new(),
        logs_dir: String::new(),
        daemon_log: String::new(),
        daemon_dir: String::new(),
        daemon_dir_hint: String::new(),
        observability: String::new(),
        home: home.path().display().to_string(),
        factory_root: String::new(),
        requested_port: 0,
    };
    let server = AgentDashboard::new("127.0.0.1", 0, options).map_err(|e| format!("{e:?}"))?;
    let port = server.local_port();
    std::thread::spawn(move || server.serve_forever());

    let (status, feed) = call(port, "GET /api/inbox HTTP/1.0", "")?;
    assert_eq!((status, &feed["unread"]), (200, &json!(1)), "{feed}");
    assert_eq!(feed["entries"][0]["kind"], "parked");
    let marks = json!({"ids": [feed["entries"][0]["id"], "unlisted"]}).to_string();
    let (status, feed) = call(port, "POST /api/inbox/read HTTP/1.0", &marks)?;
    assert_eq!((status, &feed["unread"]), (200, &json!(0)), "{feed}");
    assert_eq!(feed["entries"][0]["read"], true);

    // Item-scoped credentials never see the fleet-wide feed.
    let scoped = "GET /api/inbox HTTP/1.0\r\nX-Spiral-Scopes: read:inbox\r\n\
                  X-Spiral-Resources: o/r#2";
    assert_eq!(call(port, scoped, "")?.0, 403);
    Ok(())
}
