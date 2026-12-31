//! `/api/questions` over a live dashboard (issue #4982).

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::checkpoint::{CheckpointRecord, CheckpointRequest};
use spiral_core::span::ItemRef;
use spiral_store::checkpoint_store::CheckpointStore;
use std::io::{Read, Write};
use std::net::TcpStream;

type Tested = Result<(), Box<dyn std::error::Error>>;

fn call(port: u16, head: &str, body: &str) -> Result<(u16, Value), Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    write!(
        stream,
        "{head}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    let (head, body) = answer.split_once("\r\n\r\n").ok_or("no body")?;
    let status = head.split_whitespace().nth(1).ok_or("no status")?.parse()?;
    Ok((status, serde_json::from_str(body)?))
}

#[test]
fn a_question_is_listed_and_answered_once_within_the_read_scope() -> Tested {
    let home = tempfile::tempdir()?;
    let checkpoints = CheckpointStore::open(home.path())?;
    for (token, item) in [("cp-one", "o/r#1"), ("cp-two", "o/r#2")] {
        checkpoints.save(&CheckpointRecord::open(
            &ItemRef::parse(item)?,
            1,
            token.into(),
            &CheckpointRequest {
                question: format!("question of {item}"),
                position: "here".into(),
                timeout_s: None,
            },
            "2026-01-01T00:00:00Z",
            None,
            None,
        ))?;
    }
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
    let asked = |scopes: &str, resources: &str| {
        format!(
            "GET /api/questions HTTP/1.0\r\nHost: localhost:8321\r\nX-Spiral-Scopes: {scopes}\r\n\
             X-Spiral-Resources: {resources}"
        )
    };
    const JSON: &str = "\r\nHost: 127.0.0.1\r\nContent-Type: application/json";
    let answered = |head: &str| format!("POST /api/questions/answer HTTP/1.0{JSON}{head}");
    let answer = |token: &str| json!({"token": token, "answer": "main"}).to_string();

    let (status, all) = call(port, "GET /api/questions HTTP/1.0\r\nHost: [::1]:8321", "")?;
    assert_eq!(status, 200, "{all}");
    assert_eq!(all["questions"].as_array().map(Vec::len), Some(2), "{all}");

    // Without the run read scope no agent words go out.
    let (status, none) = call(port, &asked("read:questions", "questions"), "")?;
    assert_eq!((status, &none["questions"]), (200, &json!([])), "{none}");
    // The item allow-list narrows the list and the answer.
    let narrow = "questions,o/r#1";
    let (_, one) = call(port, &asked("read:questions,read:runs", narrow), "")?;
    assert_eq!(one["questions"][0]["item"], "o/r#1", "{one}");
    assert_eq!(one["questions"].as_array().map(Vec::len), Some(1), "{one}");
    let limited =
        format!("\r\nX-Spiral-Scopes: write:questions,read:runs\r\nX-Spiral-Resources: {narrow}");
    assert_eq!(call(port, &answered(&limited), &answer("cp-two"))?.0, 404);
    let reader = "\r\nX-Spiral-Scopes: read:questions,read:runs";
    assert_eq!(call(port, &answered(reader), &answer("cp-one"))?.0, 403);

    // What a page on another site can send is refused, reads included.
    for (head, status) in [
        ("Host: 127.0.0.1\r\nContent-Type: text/plain", 415),
        ("Host: 127.0.0.1", 415),
        ("Host: evil.example\r\nContent-Type: application/json", 403),
        ("Content-Type: application/json", 403),
        (
            "Host: 127.0.0.1\r\nOrigin: http://evil.example\r\nContent-Type: application/json",
            403,
        ),
        (
            "Host: 127.0.0.1\r\nOrigin: null\r\nContent-Type: application/json",
            403,
        ),
    ] {
        let head = format!("POST /api/questions/answer HTTP/1.0\r\n{head}");
        assert_eq!(call(port, &head, &answer("cp-one"))?.0, status, "{head}");
    }
    let rebound = "GET /api/questions HTTP/1.0\r\nHost: 127.0.0.1.evil.example";
    assert_eq!(call(port, rebound, "")?.0, 403);
    assert_eq!(call(port, &answered(""), &answer("../x"))?.0, 400);
    assert_eq!(call(port, &answered(""), &answer("cp-gone"))?.0, 404);
    // The dashboard's own page sends its origin.
    let own = format!("{limited}\r\nOrigin: http://127.0.0.1");
    assert_eq!(call(port, &answered(&own), &answer("cp-one"))?.0, 200);
    assert_eq!(call(port, &answered(""), &answer("cp-one"))?.0, 409);
    assert_eq!(
        checkpoints.load("cp-one")?.and_then(|record| record.answer),
        Some("main".into())
    );
    assert_eq!(
        checkpoints.load("cp-two")?.and_then(|record| record.answer),
        None
    );
    Ok(())
}
