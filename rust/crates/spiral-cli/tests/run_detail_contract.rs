//! The run detail's correctness contracts (issue #289): the run-type
//! badge reads only the dedicated `run_type` discriminator and its
//! labels are the ones `RunType::label()` spells; the lifecycle poll
//! treats 404 as terminal (one not-found indication, no rescheduling);
//! and the trace download's name follows its payload (gzip body →
//! `.jsonl.gz` + the gzip media type, plain body → `.jsonl`). Static
//! page needles on `PAGE`, live HTTP round-trips on an ephemeral
//! loopback port - the suite's style.

use spiral_cli::page::PAGE;
use spiral_cli::serve as server;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::run_type::RunType;
use spiral_store::trace::TraceStore;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

fn tmp_path(tag: &str) -> String {
    std::env::temp_dir()
        .join(format!("spiral-run-detail-{}-{tag}", std::process::id()))
        .to_string_lossy()
        .to_string()
}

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
fn dashboard(home: String) -> u16 {
    let mut options = make_options();
    options.home = home.clone();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// The (status, body, headers) triple of one GET.
fn get(port: u16, path: &str) -> (u16, Vec<u8>, HashMap<String, String>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    stream.flush().unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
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
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    (status, buf[header_end + 4..].to_vec(), headers)
}

fn disposition(headers: &HashMap<String, String>) -> String {
    headers
        .get("content-disposition")
        .cloned()
        .unwrap_or_default()
}

// ------------------------------------------------------- the badge

/// The badge keyed to the discriminator, never to a shared field: the
/// page reads `r.run_type` (its dedicated key), the label lookup never
/// consults the command/automation/event fields, and the four label
/// spellings served are exactly what `RunType::label()` produces. A
/// run carrying no `run_type` renders no badge, never a wrong one.
#[test]
fn the_run_detail_badge_reads_the_dedicated_discriminator_only() {
    assert!(
        PAGE.contains("function runTypeLabel(r){return RUN_TYPE_LABELS[String(r.run_type||'').toLowerCase()]||'';}"),
        "the badge resolves from the dedicated run_type key alone"
    );
    // The labels are the shared vocabulary's: each maps from the
    // machine spelling to the exact string RunType::label() returns.
    for (machine, ty) in [
        ("schedule", RunType::Schedule),
        ("manual", RunType::Manual),
        ("retry", RunType::Retry),
        ("fallback", RunType::Fallback),
    ] {
        let needle = format!("{machine}:'{}'", ty.label());
        assert!(
            PAGE.contains(&needle),
            "the page's label for {machine} must be RunType::label(): {needle}"
        );
    }
    // The timeline renders it first, before the seen/queued timestamps.
    assert!(
        PAGE.contains("const rt=runTypeLabel(r);if(rt)parts.push(pill('',rt));"),
        "the run-type pill rides the run's timeline"
    );
}

/// The credential-source pill (issue #357): the dashboard's run detail
/// reads the dedicated `credential_source` key - never a shared field -
/// and its labels are the four source kinds the resolution contract
/// defines, spelled exactly as `CredentialSourceKind::as_str()` emits
/// them. A run carrying no `credential_source` renders no pill.
#[test]
fn the_credential_source_pill_reads_the_dedicated_key_only() {
    assert!(
        PAGE.contains("function credentialSourceLabel(r){return CREDENTIAL_SOURCE_LABELS[String(r.credential_source||'').toLowerCase()]||'';}"),
        "the pill resolves from the dedicated credential_source key alone"
    );
    // The four kinds are the resolution vocabulary's, in the machine
    // spellings the trace's attribute carries.
    for (machine, label) in [
        ("run_override", "Run override"),
        ("saved_secret", "Saved secret"),
        ("connected_account", "Connected account"),
        ("environment_default", "Environment default"),
    ] {
        let needle = format!("{machine}:'{}'", label);
        assert!(
            PAGE.contains(&needle),
            "the page's label for {machine} must be {label}: {needle}"
        );
    }
    // The pill rides the run's timeline, next to the run-type pill.
    assert!(
        PAGE.contains("const cs=credentialSourceLabel(r);if(cs)parts.push(pill('',cs));"),
        "the credential-source pill rides the run's timeline"
    );
}

// ------------------------------------------------- the 404 terminal
/// The poll's 404 is terminal (issue #289): the response is answered
/// the moment it arrives - no backoff wait, no rescheduled retry - and
/// the not-found indication renders with alert semantics.
#[test]
fn the_poll_treats_a_not_found_as_terminal_no_retry_scheduled() {
    for needle in [
        "if(res.status===404){terminalNotFound('HTTP 404 - the lifecycle source is gone');return;}",
        "function terminalNotFound(reason){pollTerminal=true;",
        "role=\"alert\"",
        "not found; not retrying",
        "function schedulePoll(){if(!pollTerminal&&!pollTimer)",
        "let pollTerminal=false;",
    ] {
        assert!(PAGE.contains(needle), "the page misses {needle}");
    }
    // The terminal branch's return happens before the generic
    // not-ok-throw that would ride the normal retry cadence - the
    // order is the contract: 404 never reaches the throw.
    let at_404 = PAGE.find("res.status===404").unwrap();
    let at_throw = PAGE.find("if(!res.ok)throw").unwrap();
    assert!(
        at_404 < at_throw,
        "the 404 verdict must come before the generic throw-and-retry"
    );
}

// ------------------------------------------ the download's honest name

/// A plain trace downloads under the plain name and its NDJSON media
/// type, exactly as it always has (issue #289).
#[test]
fn a_plain_trace_download_carries_the_jsonl_name() {
    let home = write_trace("plain", b"ts\titem\nspans\n");
    let port = dashboard(home.clone());
    let (status, body, headers) = get(port, "/api/items/masoudghanbarii%2Fspiral%2330/trace");
    assert_eq!(status, 200, "the on-file trace is served");
    assert_eq!(body, b"ts\titem\nspans\n");
    let name = disposition(&headers);
    assert!(
        name.contains("filename=trace-masoudghanbarii__spiral_30.jsonl"),
        "the plain body keeps its .jsonl name, got {name}"
    );
    assert!(
        headers.get("content-type").unwrap().contains("x-ndjson"),
        "a plain body is served as NDJSON"
    );
}

/// The pitfall regression (issue #289): gzip-compressed bytes on file
/// download with the `.jsonl.gz` name and the gzip media type - the
/// extraction tools downstream are never told a plain-file lie.
#[test]
fn a_gzip_trace_download_carries_the_jsonl_gz_name() {
    // Real gzip member head: magic 1f 8b, deflation method 08.
    let home = write_trace("gzip", &[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let port = dashboard(home);
    let (status, body, headers) = get(port, "/api/items/masoudghanbarii%2Fspiral%2330/trace");
    assert_eq!(status, 200);
    assert_eq!(body, vec![0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let name = disposition(&headers);
    assert!(
        name.contains("trace-masoudghanbarii__spiral_30.jsonl.gz"),
        "the gzip body must download named .jsonl.gz, got {name}"
    );
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/gzip")
    );
}

/// A missing trace is the 404 the route already answers - the fetch
/// policy's Terminal::NotFound case, served by the daemon side.
#[test]
fn a_missing_trace_answers_not_found() {
    let home = tmp_path("missing-trace");
    let port = dashboard(home);
    assert_eq!(
        get(port, "/api/items/masoudghanbarii%2Fspiral%2330/trace").0,
        404
    );
}

// The store writer: an item's trace file under the store home, the
// layout the download route reads. Nothing is appended - the route
// serves the bytes the file carries. `tag` isolates homes across the
// tests: they run in parallel and never share a trace path.
fn write_trace(tag: &str, bytes: &[u8]) -> String {
    let home = tmp_path(tag);
    let store = TraceStore::open(Path::new(&home)).unwrap();
    let path = store.item_file_path(&"masoudghanbarii/spiral#30".parse().unwrap());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    home
}

/// The routes' permission stays as the route table spells it: the trace
/// download is a GET resource route (issue #289 does not move it).
#[test]
fn the_trace_route_is_a_get_resource() {
    assert!(
        server::route_permission("GET", "/api/items/masoudghanbarii/spiral#30/trace", "").is_some()
    );
}
