//! Issue #1641 (SPR-1407) dashboard boundary regression tests:
//! - secrets in titles and URLs (including percent-encoded query strings and
//!   title fields) are redacted in the JSON API responses served by the real
//!   `spiral serve` HTTP server (`AgentDashboard` on a loopback ephemeral port);
//! - scorecard responses pass through the scrubber;
//! - responses remain valid JSON and carry no plaintext secret or fragment.

use serde_json::Value;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::filled_values::{base64_encode, inject_live, percent_encode, purge_live_run};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_home(tag: &str) -> Result<PathBuf, String> {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "spiral-serve-redact-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("temp dir: {e:?}"))?;
    Ok(dir)
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn options_for(home: &Path, daemon_dir: &Path) -> Options {
    let logs_dir = daemon_dir.join("logs");
    Options {
        client_dir: String::new(),
        auth_token: String::new(),
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: daemon_dir
            .join("state/ledger.json")
            .to_string_lossy()
            .to_string(),
        logs_dir: logs_dir.to_string_lossy().to_string(),
        daemon_log: logs_dir.join("daemon.jsonl").to_string_lossy().to_string(),
        daemon_dir: daemon_dir.to_string_lossy().to_string(),
        daemon_dir_hint: String::new(),
        observability: String::new(),
        home: home.to_string_lossy().to_string(),
        factory_root: repo_root().to_string_lossy().to_string(),
        requested_port: 0,
    }
}

fn get(port: u16, path: &str) -> Result<(u16, Vec<u8>, String), String> {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("connect dashboard: {e:?}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .map_err(|e| format!("{e:?}"))?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")
        .map_err(|e| format!("{e:?}"))?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).map_err(|e| format!("{e:?}"))?;
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "header terminator".to_string())?;
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    let ctype = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-type:"))
        .unwrap_or("")
        .to_string();
    Ok((status, buf[header_end + 4..].to_vec(), ctype))
}

#[test]
fn dashboard_api_responses_redact_secrets_in_titles_urls_scorecards() -> Result<(), String> {
    let home = temp_home("http-home")?;
    let daemon_dir = temp_home("http-daemon")?;
    fs::create_dir_all(daemon_dir.join("logs")).map_err(|e| format!("{e:?}"))?;
    fs::create_dir_all(daemon_dir.join("state")).map_err(|e| format!("{e:?}"))?;

    let run_id = 960_000_777u64;
    let secret = "DashSecret-Z9y8x7w6v5u4t3s2r1q0p0";
    inject_live(run_id, secret).map_err(|e| format!("{e:?}"))?;
    struct Guard(u64);
    impl Drop for Guard {
        fn drop(&mut self) {
            purge_live_run(self.0);
        }
    }
    let _guard = Guard(run_id);

    // Persist a span through the store (redacted at ingest) AND write a raw
    // daemon log line (as an external daemon would) carrying the secret in a
    // window/page title and a percent-encoded URL query, plus base64 of a
    // prefix — so we exercise `serve`'s response-boundary scrubbing directly.
    let store = TraceStore::open(&home).map_err(|e| format!("trace store: {e:?}"))?;
    let item = ItemRef::parse("masoudghanbarii/spiral#1641").map_err(|e| format!("{e:?}"))?;
    let mut attrs = serde_json::Map::new();
    attrs.insert(
        "title".into(),
        serde_json::json!(format!("PR title {secret}")),
    );
    attrs.insert(
        "url".into(),
        serde_json::json!(format!("https://github.com/x?t={secret}")),
    );
    attrs.insert("overall".into(), serde_json::json!(0.42));
    attrs.insert(
        "summary".into(),
        serde_json::json!(format!("verdict secret {secret}")),
    );
    store
        .append(&Span::new(
            span_id("test", "dash-span-1641"),
            "2027-01-01T00:00:00Z".to_string(),
            Some(item.clone()),
            Some(run_id),
            Stage::Verify,
            "verdict",
            "spiral",
            "0123456789ab",
            attrs,
        ))
        .map_err(|e| format!("span append: {e:?}"))?;

    let b64_prefix = base64_encode(&secret.as_bytes()[..12]);
    let daemon_record = serde_json::json!({
        "ts": "2027-01-01T00:00:00Z",
        "kind": "run_failed",
        "run_id": run_id,
        "repo": "masoudghanbarii/spiral",
        "issue": 1641,
        "action": "failed",
        "title": format!("Page title {secret}"),
        "window_title": format!("Window: {secret}"),
        "url": format!("https://spiral.example/runs/1?auth={}", percent_encode(secret)),
        "error": format!("token={secret} b64={b64_prefix}"),
    });
    fs::write(
        daemon_dir.join("logs/daemon.jsonl"),
        format!(
            "{}\n",
            serde_json::to_string(&daemon_record).map_err(|e| format!("{e:?}"))?
        ),
    )
    .map_err(|e| format!("{e:?}"))?;
    let ledger = serde_json::json!({
        "items": [
            {
                "repo": "masoudghanbarii/spiral",
                "issue": 1641,
                "title": format!("Issue title {secret}"),
                "url": format!("https://github.com/masoudghanbarii/spiral/issues/1641?k={secret}"),
                "runs": [{ "run_id": run_id, "outcome": "failed", "error": format!("boom {secret}") }]
            }
        ]
    });
    fs::write(
        daemon_dir.join("state/ledger.json"),
        serde_json::to_string(&ledger).map_err(|e| format!("{e:?}"))?,
    )
    .map_err(|e| format!("{e:?}"))?;

    let options = options_for(&home, &daemon_dir);
    let httpd = AgentDashboard::new("127.0.0.1", 0, options)
        .map_err(|e| format!("dashboard binds: {e:?}"))?;
    let port = httpd.local_port();
    std::thread::spawn(move || httpd.serve_forever());

    let paths = [
        "/api/lifecycle",
        "/api/scorecards",
        "/api/workitems",
        "/api/metrics",
    ];
    for path in paths {
        let (status, body, ctype) = get(port, path)?;
        assert_eq!(status, 200, "{path} status {status}");
        assert!(
            ctype.to_ascii_lowercase().contains("application/json"),
            "{path} ctype: {ctype}"
        );
        let text = String::from_utf8(body.clone()).map_err(|e| format!("utf8 json: {e:?}"))?;
        assert!(!text.contains(secret), "{path} leaked raw secret: {text}");
        assert!(
            !text.contains(&percent_encode(secret)),
            "{path} leaked percent-encoded secret: {text}"
        );
        assert!(
            !text.contains(&b64_prefix),
            "{path} leaked base64 prefix: {text}"
        );
        assert!(
            !text.contains("DashSecret-Z9y8"),
            "{path} leaked fragment: {text}"
        );
        let parsed: Value = serde_json::from_slice(&body)
            .unwrap_or_else(|e| panic!("{path} not valid JSON after redaction: {e}: {text}"));
        assert!(parsed.is_object(), "{path} envelope should be an object");
    }

    // Title/URL specifically in run/workitem view responses.
    let mut saw_marker = false;
    for path in [
        "/api/items/masoudghanbarii%2Fspiral%231641/trace",
        "/api/items/masoudghanbarii%2Fspiral%231641",
        "/api/runs/masoudghanbarii%2Fspiral%231641",
    ] {
        let (status, body, _) = get(port, path)?;
        if status == 200 {
            let text = String::from_utf8(body).map_err(|e| format!("{e:?}"))?;
            assert!(
                !text.contains(secret),
                "{path} leaked title/url secret: {text}"
            );
            serde_json::from_str::<Value>(&text).map_err(|e| format!("valid JSON: {e:?}"))?;
            if text.contains("[REDACTED]") {
                saw_marker = true;
            }
        }
    }
    assert!(
        saw_marker,
        "expected at least one 200 trace/item view to serve the redacted title/url marker"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&daemon_dir);
    Ok(())
}
