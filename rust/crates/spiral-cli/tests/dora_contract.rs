//! `GET /api/dora` end-to-end (issue #239): the real server on an
//! ephemeral port against a seeded temp store - the house contract-test
//! shape of `metrics_contract.rs`. Pins the row shape, the
//! `?repo=`/`?from=`/`?to=` narrowing, the fail-soft bounds, the empty
//! store, and the parity acceptance item: the payload module returns
//! the same numbers the route serves.

use serde_json::Value;
use spiral_cli::dora::dora_payload;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; cleaned up by each test's own remove_dir_all.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-dora-api-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn make_options(home: &str) -> Options {
    let mut options = Options::empty();
    options.client_dir = String::new();
    options.home = home.to_string();
    options
}

/// The real server on an ephemeral loopback port.
fn serve(home: &Path) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, make_options(home.to_str().unwrap())).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

fn get(port: u16, path: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let status: u16 = String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_default();
    let body = String::from_utf8_lossy(&buf[header_end + 4..]).to_string();
    let value = serde_json::from_str(&body).expect("the route answers one JSON object");
    (status, value)
}

/// The `spiral` binary (the release-check path the run command uses).
fn spiral_binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_spiral"));
    command.env("SPIRAL_HOME", "");
    command
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("the CLI printed one JSON object")
}

/// One span with optional attrs; item-ful unless `item` is `None`.
fn sp(item: Option<&str>, ts: &str, kind: &str, attrs: Value) -> Span {
    Span::new(
        span_id("test", &format!("{item:?}{ts}{kind}{attrs}")),
        ts.into(),
        item.map(|text| ItemRef::parse(text).unwrap()),
        None,
        Stage::Run,
        kind,
        "test",
        "test",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// octo/app#1 ships twice around a rollback (the restore fold), and
/// octo/lib#1 ships once - all inside 2026-W48.
fn seed(store: &TraceStore) {
    for span in [
        sp(
            Some("octo/app#1"),
            "2026-11-24T09:00:00Z",
            "queued",
            serde_json::json!({}),
        ),
        sp(
            Some("octo/app#1"),
            "2026-11-24T10:00:00Z",
            "release_published",
            serde_json::json!({"repo": "octo/app", "tag": "v1"}),
        ),
        sp(
            Some("octo/app#1"),
            "2026-11-25T10:00:00Z",
            "rolled_back",
            serde_json::json!({"repo": "octo/app", "tag": "v1", "to_tag": "v0"}),
        ),
        sp(
            Some("octo/app#1"),
            "2026-11-27T10:00:00Z",
            "release_published",
            serde_json::json!({"repo": "octo/app", "tag": "v2"}),
        ),
        sp(
            Some("octo/lib#1"),
            "2026-11-24T12:00:00Z",
            "release_published",
            serde_json::json!({"tag": "v1"}),
        ),
    ] {
        store.append(&span).unwrap();
    }
}

#[test]
fn http_dora_serves_the_weekly_rows_and_their_narrowing() {
    let home = temp_dir("rows");
    {
        let store = TraceStore::open(&home).unwrap();
        seed(&store);
    }
    let port = serve(&home);

    // The whole store: one row per repository-week, sorted by repo.
    let (status, api) = get(port, "/api/dora");
    assert_eq!(status, 200);
    let rows = api["rows"].as_array().expect("rows is an array").clone();
    assert_eq!(rows.len(), 2, "{api}");
    assert_eq!(rows[0]["repo"], serde_json::json!("octo/app"));
    assert_eq!(rows[0]["week"], serde_json::json!("2026-W48"));
    assert_eq!(rows[0]["deployment_frequency"], serde_json::json!(2));
    assert_eq!(rows[0]["reverts"], serde_json::json!(1));
    assert_eq!(rows[0]["failed_changes"], serde_json::json!(1));
    assert_eq!(rows[0]["change_failure_rate"], serde_json::json!(0.5));
    assert_eq!(rows[0]["restorations"], serde_json::json!(1));
    assert_eq!(
        rows[0]["time_to_restore_median_s"],
        serde_json::json!(172_800.0)
    );
    // The lead-time median of the two release events: (1h + 3d1h)/2.
    assert_eq!(rows[0]["lead_time_median_s"], serde_json::json!(133_200.0));
    assert_eq!(rows[0]["lead_time_incomplete"], serde_json::json!(0));
    assert_eq!(rows[1]["repo"], serde_json::json!("octo/lib"));
    // One clean deployment: rate 0.0, not null (null is the zero-deploy
    // case the core fold test pins).
    assert_eq!(rows[1]["change_failure_rate"], serde_json::json!(0.0));

    // `?repo=` narrows to the one repository - encoded or not.
    let (status, one) = get(port, "/api/dora?repo=octo/lib");
    assert_eq!(status, 200);
    assert_eq!(one["rows"].as_array().unwrap().len(), 1);
    assert_eq!(one["rows"][0]["repo"], serde_json::json!("octo/lib"));
    let (status, encoded) = get(port, "/api/dora?repo=octo%2Fapp");
    assert_eq!(status, 200);
    assert_eq!(encoded["rows"][0]["repo"], serde_json::json!("octo/app"));

    // `?from=&to=` narrows at week granularity: W48 only, then nothing.
    let (status, week) = get(port, "/api/dora?from=2026-11-23&to=2026-11-29");
    assert_eq!(status, 200);
    assert_eq!(week["rows"].as_array().unwrap().len(), 2);
    let (status, none) = get(port, "/api/dora?from=2026-12-01");
    assert_eq!(status, 200);
    assert!(none["rows"].as_array().unwrap().is_empty());

    // An unreadable bound is no bound - the fail-soft house rule.
    let (status, soft) = get(port, "/api/dora?from=soonish");
    assert_eq!(status, 200);
    assert_eq!(soft["rows"].as_array().unwrap().len(), 2);

    // The parity acceptance item: the payload module returns the same
    // numbers the route serves for the same store. The HTTP body
    // carries the response envelope (issue #292) on top - removed
    // here, the envelope being the transport's, not the module's.
    let payload = dora_payload(home.to_str().unwrap(), None, None, None).unwrap();
    let mut sealed = payload.clone();
    sealed["schema_version"] = serde_json::json!(1);
    assert_eq!(sealed, api, "payload module vs GET /api/dora");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn http_dora_empty_store_is_empty_rows_with_200() {
    let home = temp_dir("empty");
    let port = serve(&home);
    let (status, api) = get(port, "/api/dora");
    assert_eq!(status, 200);
    assert!(api["rows"].as_array().unwrap().is_empty());
    assert!(api["warnings"].as_array().unwrap().is_empty());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn http_dora_warns_on_the_unlinked_revert() {
    let home = temp_dir("unlinked");
    {
        let store = TraceStore::open(&home).unwrap();
        store
            .append(&sp(
                Some("octo/app#2"),
                "2026-11-24T10:00:00Z",
                "release_published",
                serde_json::json!({}),
            ))
            .unwrap();
        store
            .append(&sp(
                None,
                "2026-11-25T10:00:00Z",
                "rolled_back",
                serde_json::json!({"repo": "octo/app"}),
            ))
            .unwrap();
    }
    let port = serve(&home);
    let (status, api) = get(port, "/api/dora");
    assert_eq!(status, 200);
    let week = &api["rows"][0];
    assert_eq!(week["unlinked_reverts"], serde_json::json!(1));
    assert_eq!(week["reverts"], serde_json::json!(0));
    assert_eq!(api["warnings"].as_array().unwrap().len(), 1);
    let _ = fs::remove_dir_all(&home);
}

// The CLI command keeps to the parity rule: `spiral dora` prints the
// same numbers as the route for the same store.
#[test]
fn cli_dora_matches_the_route_for_the_same_store() {
    let home = temp_dir("cli");
    {
        let store = TraceStore::open(&home).unwrap();
        seed(&store);
    }
    let port = serve(&home);
    let (_, api) = get(port, "/api/dora");
    let output = spiral_binary()
        .env("SPIRAL_HOME", &home)
        .args(["dora"])
        .output()
        .expect("the spiral binary runs");
    assert_eq!(output.status.code(), Some(0), "{:?}", output.stderr);
    assert_eq!(json(&output)["rows"], api["rows"], "CLI vs GET /api/dora");
    let _ = fs::remove_dir_all(&home);
}
