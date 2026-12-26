//! `spiral batch` contract tests (issue #264): the orchestration layer's
//! edge, end to end -
//!
//!   - the CLI verbs against the real binary over a temp home: submit
//!     (references or an items file), status, export; every validation
//!     refusal exits 2 with the message on stderr;
//!   - the driven lifecycle (advance/complete/fail through the store)
//!     reading back through the CLI with the durations, retries and
//!     failure reasons the export contract carries;
//!   - the loopback API: `POST /api/batch` (201, 409 on a held id, 400
//!     on bad fields), `GET /api/batch` (the list), `GET
//!     /api/batch/{id}` (status, 404 unknown), `GET
//!     /api/batch/{id}/export` (one JSON line per task,
//!     `application/x-ndjson`), and the scope gate (`write:batch`,
//!     `read:batch` - the dashboard console carries both);
//!   - the route table's batch entries.

use serde_json::{json, Value};
use spiral_cli::batch;
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::batch::{submit_batch, BatchConfig, BatchOrchestrator, WorkItem};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static N: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-batch-contract-{label}-{id}-{}",
        std::process::id() as u64 + id * 7919,
    ))
}

fn spiral(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["batch"].iter().chain(args.iter()))
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .output()
        .expect("spiral binary runs")
}

fn stdout_json(out: &Output) -> Value {
    assert!(out.status.success(), "the call failed: {:?}", out);
    serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim())
        .expect("one JSON value on stdout")
}

// ------------------------------------------------------------- the CLI

#[test]
fn submit_status_and_export_round_trip_the_queued_batch() {
    let home = temp_home("roundtrip");

    let submitted = spiral(
        &home,
        &[
            "submit",
            "--items",
            "masoudghanbarii/spiral#1,masoudghanbarii/spiral#2",
            "--batch-id",
            "roundtrip",
            "--concurrency",
            "1",
        ],
    );
    let ack = stdout_json(&submitted);
    assert_eq!(ack["ok"], json!(true));
    assert_eq!(ack["batch_id"], json!("roundtrip"));
    assert_eq!(ack["queued"], json!(2));

    // The state document persists under the spiral home's batch dir.
    let state_path = batch::store_dir(&home).join("roundtrip.json");
    assert!(state_path.exists(), "the state file is on disk");
    let stored: BatchOrchestrator =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(stored.batch_id, "roundtrip");
    assert_eq!(stored.counts().queued, 2);

    let status = stdout_json(&spiral(&home, &["status", "roundtrip"]));
    assert_eq!(status["batch_id"], json!("roundtrip"));
    assert_eq!(status["counts"]["total"], json!(2));
    assert_eq!(status["counts"]["queued"], json!(2));
    assert_eq!(status["tasks"][0]["status"], json!("queued"));

    let out = spiral(&home, &["export", "roundtrip"]);
    assert!(out.status.success(), "export succeeds");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).expect("every export line is a JSON object"))
        .collect();
    assert_eq!(lines.len(), 2, "one line per task");
    assert_eq!(lines[0]["batch_id"], json!("roundtrip"));
    assert_eq!(lines[0]["task"], json!("masoudghanbarii/spiral#1"));
    assert_eq!(lines[0]["status"], json!("queued"));
    assert!(text.ends_with('\n'), "the export ends with one newline");
}

#[test]
fn submit_takes_an_items_file_with_descriptors() {
    let home = temp_home("items-file");
    let file = home.join("items.json");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        &file,
        r#"["masoudghanbarii/spiral#7", {"id": "task-docs", "repo": "masoudghanbarii/spiral"}]"#,
    )
    .unwrap();
    let ack = stdout_json(&spiral(
        &home,
        &["submit", "--file", &file.to_string_lossy()],
    ));
    assert_eq!(ack["tasks"], json!(2));
    let status = stdout_json(&spiral(
        &home,
        &["status", ack["batch_id"].as_str().unwrap()],
    ));
    let tasks = status["tasks"].as_array().unwrap();
    assert_eq!(tasks[0]["task"], json!("masoudghanbarii/spiral#7"));
    assert_eq!(tasks[0]["repo"], json!("masoudghanbarii/spiral"));
    assert_eq!(tasks[1]["task"], json!("task-docs"));
    assert_eq!(tasks[1]["repo"], json!("masoudghanbarii/spiral"));
}

#[test]
fn the_cli_refusals_exit_two_with_the_message() {
    let home = temp_home("refusals");

    // A bare verb and an unknown verb print the usage (exit 2).
    for argv in [&[][..], &["frobnicate"][..]] {
        let out = spiral(&home, argv);
        assert_eq!(out.status.code(), Some(2), "usage class: {argv:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("usage: spiral batch"),
            "the usage text is on stderr"
        );
    }

    // A broken reference is refused, never guessed.
    let out = spiral(&home, &["submit", "--items", "nohash"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("owner/repo#n"));

    // Missing items.
    let out = spiral(&home, &["submit"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--items"));

    // An id that cannot hold a file name.
    let out = spiral(
        &home,
        &["submit", "--items", "o/r#1", "--batch-id", "../escape"],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("letters, digits"));

    // A held id is refused (the second submit of the same id).
    spiral(&home, &["submit", "--items", "o/r#1", "--batch-id", "held"]);
    let out = spiral(&home, &["submit", "--items", "o/r#2", "--batch-id", "held"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("already held"));

    // Unknown ids on the read verbs.
    for argv in [&["status", "ghost"][..], &["export", "ghost"][..]] {
        let out = spiral(&home, argv);
        assert_eq!(out.status.code(), Some(2), "{argv:?} is the usage class");
        assert!(String::from_utf8_lossy(&out.stderr).contains("no batch of id"));
    }
}

#[test]
fn the_driven_lifecycle_reads_back_through_the_cli() {
    let home = temp_home("driven");
    // Drive the orchestrator in-process (the executor's contract: the
    // advance/complete/fail calls), then persist with the same store
    // helper the CLI writes - the CLI read verbs must serve the result
    // unchanged.
    let items: Vec<WorkItem> = ["masoudghanbarii/spiral#1", "masoudghanbarii/spiral#2"]
        .iter()
        .map(|r| WorkItem::from_reference(r).unwrap())
        .collect();
    let mut orch = submit_batch(
        "driven",
        items,
        BatchConfig {
            concurrency: 2,
            timeout_secs: 600,
            retry_limit: 1,
            max_prs_per_repo: 0,
            rate_window_secs: 0,
        },
        "/wt",
    )
    .unwrap();
    orch.advance(1000);
    orch.complete_task("masoudghanbarii/spiral#1", 1050)
        .unwrap();
    orch.fail_task("masoudghanbarii/spiral#2", "the verifier refused", 1060)
        .unwrap();
    orch.advance(1070); // the retry re-dispatches task #2 on a fresh tree
    batch::save(&home, &orch).unwrap();

    let status = stdout_json(&spiral(&home, &["status", "driven", "--now", "2000"]));
    let tasks = status["tasks"].as_array().unwrap();
    assert_eq!(tasks[0]["status"], json!("completed"));
    assert_eq!(
        tasks[0]["duration_secs"],
        json!(50),
        "finish closes the duration"
    );
    assert_eq!(tasks[0]["retries"], json!(0));
    assert_eq!(status["counts"]["completed"], json!(1));
    assert_eq!(status["counts"]["dispatched"], json!(1));

    let text =
        String::from_utf8_lossy(&spiral(&home, &["export", "driven", "--now", "2000"]).stdout)
            .to_string();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let done = &lines[0];
    assert_eq!(done["status"], json!("completed"));
    assert_eq!(done["duration_secs"], json!(50));
    let retried = &lines[1];
    assert_eq!(retried["status"], json!("dispatched"));
    assert_eq!(retried["attempt"], json!(2));
    assert_eq!(retried["retries"], json!(1));
    let worktree = retried["worktree"].as_str().unwrap();
    assert!(
        worktree.ends_with("masoudghanbarii-spiral-2-attempt-2"),
        "the retry's fresh tree rides the export: {worktree}"
    );
    assert!(worktree.starts_with("/wt/driven/"));
}

#[test]
fn the_export_carries_the_terminal_failure() {
    let home = temp_home("failed");
    let items: Vec<WorkItem> = ["o/r#1"]
        .iter()
        .map(|r| WorkItem::from_reference(r).unwrap())
        .collect();
    let mut orch = submit_batch(
        "failed",
        items,
        BatchConfig {
            concurrency: 1,
            timeout_secs: 600,
            retry_limit: 0,
            max_prs_per_repo: 0,
            rate_window_secs: 0,
        },
        "/wt",
    )
    .unwrap();
    orch.advance(10);
    orch.fail_task("o/r#1", "build errors", 20).unwrap();
    batch::save(&home, &orch).unwrap();
    let out = spiral(&home, &["export", "failed", "--now", "20"]);
    let line: Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(line["status"], json!("failed"));
    assert_eq!(line["failure"], json!("build errors"));
    assert_eq!(line["duration_secs"], json!(10));
    assert_eq!(line["retries"], json!(0));
}

// -------------------------------------------------------- the live API

type Headers = Vec<(&'static str, String)>;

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
    let httpd = AgentDashboard::new("127.0.0.1", 0, api_options(home)).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// One HTTP round-trip: the body rides `body` (with its content length)
/// when present, every `extra` header is appended verbatim.
fn request(
    port: u16,
    method: &str,
    path: &str,
    extra: Headers,
    body: Option<&[u8]>,
) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let head = match body {
        Some(bytes) => format!(
            "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            bytes.len()
        ),
        None => format!("{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n"),
    };
    write!(stream, "{head}").unwrap();
    for (name, value) in &extra {
        write!(stream, "{name}: {value}\r\n").unwrap();
    }
    write!(stream, "\r\n").unwrap();
    if let Some(bytes) = body {
        stream.write_all(bytes).unwrap();
    }
    stream.flush().unwrap();
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .expect("the one-shot response ends");
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a header terminator");
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let content_type = head
        .lines()
        .skip(1)
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.eq_ignore_ascii_case("content-type")).then(|| v.trim().to_string())
        })
        .unwrap_or_default();
    (status, content_type, buf[header_end + 4..].to_vec())
}

fn scopes(values: &[&str]) -> Headers {
    values
        .iter()
        .map(|value| ("X-Spiral-Scopes", value.to_string()))
        .collect()
}

fn post_scoped(port: u16, path: &str, body: &str, extra: Headers) -> (u16, String, Value) {
    let (status, content_type, body) = request(port, "POST", path, extra, Some(body.as_bytes()));
    (
        status,
        content_type,
        serde_json::from_slice(&body).unwrap_or(Value::Null),
    )
}

fn get_scoped(port: u16, path: &str, extra: Headers) -> (u16, String, Vec<u8>) {
    request(port, "GET", path, extra, None)
}

#[test]
fn post_batch_creates_conflicts_and_validates() {
    let home = temp_home("post");
    let port = spawn(&home);

    let (status, _, ack) = post_scoped(
        port,
        "/api/batch",
        r#"{"items": ["o/r#1", "o/r#2"], "batch_id": "api-b", "concurrency": 1}"#,
        Vec::new(),
    );
    assert_eq!(status, 201, "the submission acks created");
    assert_eq!(ack["ok"], json!(true));
    assert_eq!(ack["batch_id"], json!("api-b"));
    assert_eq!(ack["tasks"], json!(2));
    assert_eq!(ack["queued"], json!(2));
    // The state is on disk where the CLI finds it.
    let stored = batch::load(&home, "api-b").unwrap().unwrap();
    assert_eq!(stored.counts().queued, 2);
    assert_eq!(
        stored.config.concurrency, 1,
        "the body's schedule rides through"
    );

    // A re-submit of the held id is a conflict, not an error dump.
    let (status, _, repeat) = post_scoped(
        port,
        "/api/batch",
        r#"{"items": ["o/r#3"], "batch_id": "api-b"}"#,
        Vec::new(),
    );
    assert_eq!(status, 409);
    assert_eq!(repeat["error"], json!("duplicate_batch"));

    // Broken bodies are 400 with the validation message.
    for body in [
        r#"{"items": ["nohash"]}"#,
        r#"{}"#,
        r#"{"items": "o/r#1", "concurrency": 0}"#,
        r#"{"items": [{"id": "x"}]}"#,
    ] {
        let (status, _, err) = post_scoped(port, "/api/batch", body, Vec::new());
        assert_eq!(status, 400, "{body}");
        assert_eq!(err["ok"], json!(false));
        assert!(err["message"].is_string(), "the message is a string: {err}");
    }
}

#[test]
fn the_read_endpoints_serve_the_batch_state() {
    let home = temp_home("reads");
    let port = spawn(&home);

    // Drive the lifecycle in-process (the executor's contract) and
    // persist with the same store helpers the API reads.
    let items: Vec<WorkItem> = ["o/r#1", "o/r#2"]
        .iter()
        .map(|r| WorkItem::from_reference(r).unwrap())
        .collect();
    let mut orch = submit_batch(
        "driven-api",
        items,
        BatchConfig {
            concurrency: 2,
            timeout_secs: 600,
            retry_limit: 0,
            max_prs_per_repo: 0,
            rate_window_secs: 0,
        },
        "/wt",
    )
    .unwrap();
    orch.advance(1000);
    orch.complete_task("o/r#1", 1030).unwrap();
    batch::save(&home, &orch).unwrap();

    // The list names the batch.
    let (status, _, body) = get_scoped(port, "/api/batch", Vec::new());
    assert_eq!(status, 200);
    let list: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(list["batches"], json!(["driven-api"]));

    // The status view (the ?now= query pins the clock).
    let (status, content_type, body) =
        get_scoped(port, "/api/batch/driven-api?now=2000", Vec::new());
    assert_eq!(status, 200);
    assert!(content_type.starts_with("application/json"));
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["batch_id"], json!("driven-api"));
    let tasks = payload["tasks"].as_array().unwrap();
    assert_eq!(tasks[0]["status"], json!("completed"));
    assert_eq!(tasks[0]["duration_secs"], json!(30));
    assert_eq!(tasks[1]["status"], json!("dispatched"));

    // The JSONL export: one line per task, ndjson content type.
    let (status, content_type, body) = get_scoped(port, "/api/batch/driven-api/export", Vec::new());
    assert_eq!(status, 200);
    assert!(
        content_type.starts_with("application/x-ndjson"),
        "the export is ndjson: {content_type}"
    );
    let text = String::from_utf8_lossy(&body);
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["task"], json!("o/r#1"));
    assert_eq!(lines[0]["status"], json!("completed"));

    // Unknown and unusable ids answer honestly.
    let (status, _, _) = get_scoped(port, "/api/batch/ghost", Vec::new());
    assert_eq!(status, 404);
    let (status, _, _) = get_scoped(port, "/api/batch/ghost/export", Vec::new());
    assert_eq!(status, 404);
    let (status, _, _) = get_scoped(port, "/api/batch/..%2Fescape", Vec::new());
    assert_eq!(status, 400, "a non-path-safe id is refused, never read");
}

#[test]
fn the_batch_routes_speak_the_permission_table_and_scopes() {
    // The table: all four routes are item-less batch permissions.
    let write =
        spiral_cli::serve::route_permission("POST", "/api/batch", "").expect("a POST permission");
    assert_eq!((write.action, write.resource), ("write", "batch"));
    for path in [
        "/api/batch",
        "/api/batch/driven-api",
        "/api/batch/driven-api/export",
    ] {
        let read = spiral_cli::serve::route_permission("GET", path, "").expect("a GET permission");
        assert_eq!((read.action, read.resource), ("read", "batch"), "{path}");
    }
    assert!(
        spiral_cli::serve::route_permission("PUT", "/api/batch", "").is_none(),
        "unsupported methods stay outside the table"
    );
    // The dashboard console's scopes carry both.
    assert!(spiral_cli::serve::DASHBOARD_SCOPES.contains(&"read:batch"));
    assert!(spiral_cli::serve::DASHBOARD_SCOPES.contains(&"write:batch"));

    // Live: a credential without write:batch cannot submit; with it,
    // the loopback console's own (headerless) requests pass.
    let home = temp_home("perm");
    let port = spawn(&home);
    let body = r#"{"items": ["o/r#1"], "batch_id": "scoped-b"}"#;
    let (status, _, denied) = post_scoped(port, "/api/batch", body, scopes(&["read:batch"]));
    assert_eq!(status, 403, "a read-only credential cannot submit");
    assert_eq!(denied["error"], json!("insufficient_scope"));

    let (status, _, _) = post_scoped(port, "/api/batch", body, scopes(&["write:batch"]));
    assert_eq!(status, 201, "write:batch submits");

    let (status, _, _) = get_scoped(port, "/api/batch/scoped-b", scopes(&["write:batch"]));
    assert_eq!(status, 403, "a write-only credential cannot read");
    let (status, _, _) = get_scoped(port, "/api/batch/scoped-b", scopes(&["read:batch"]));
    assert_eq!(status, 200, "read:batch reads the status");
}
