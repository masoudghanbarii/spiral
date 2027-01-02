//! `GET /api/memory/search` (issue #5220) through the running dashboard:
//! cards quote runs, so the read scopes and the item allow-list decide which
//! are searched.

use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;

const ITEM_A: &str = "octo/spiral#1";
const ITEM_B: &str = "octo/spiral#2";

fn seeded(tag: &str) -> std::io::Result<PathBuf> {
    let home = std::env::temp_dir().join(format!("spiral-memory-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let store = TraceStore::open(&home)?;
    for item in [ITEM_A, ITEM_B] {
        let attrs = [("reason".to_string(), serde_json::json!("flaky migration"))];
        store.append(&Span::new(
            span_id("spiral", item),
            "2026-01-01T00:00:00+00:00".into(),
            ItemRef::parse(item).ok(),
            Some(1),
            Stage::Run,
            "parked",
            "spiral",
            "f",
            attrs.into_iter().collect(),
        ))?;
    }
    spiral_store::canon_store::append(&home, "migration", "never edit one", "ana", "t", None)?;
    Ok(home)
}

fn serve(home: &std::path::Path) -> u16 {
    let options = Options {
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
        home: home.to_string_lossy().into_owned(),
        requested_port: 0,
        factory_root: String::new(),
    };
    let Ok(httpd) = AgentDashboard::new("127.0.0.1", 0, options) else {
        return 0;
    };
    let port = httpd.local_port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

fn get(port: u16, path: &str, headers: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    write!(
        stream,
        "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n{headers}\r\n"
    )?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

#[test]
fn the_search_reads_only_the_items_the_caller_may_read() -> std::io::Result<()> {
    let port = serve(&seeded("scopes")?);
    let path = "/api/memory/search?q=migration";
    let reader = "X-Spiral-Scopes: read:memory\r\nX-Spiral-Scopes: read:runs\r\n";

    let all = get(port, path, reader)?;
    assert!(all.contains(ITEM_A) && all.contains(ITEM_B), "{all}");

    let one = format!("{reader}X-Spiral-Resources: memory\r\nX-Spiral-Resources: {ITEM_A}\r\n");
    let one = get(port, path, &one)?;
    assert!(one.contains(ITEM_A) && !one.contains(ITEM_B), "{one}");

    let no_runs = get(port, path, "X-Spiral-Scopes: read:memory\r\n")?;
    assert!(no_runs.contains("never edit one"), "{no_runs}");
    assert!(!no_runs.contains("flaky"), "{no_runs}");

    let refused = get(port, path, "X-Spiral-Scopes: read:runs\r\n")?;
    assert!(refused.contains("insufficient_scope"), "{refused}");

    let small = get(port, &format!("{path}&budget=1"), reader)?;
    assert!(small.contains("\"truncated\":true"), "{small}");
    Ok(())
}
