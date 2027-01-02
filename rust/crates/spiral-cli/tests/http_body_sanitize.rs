//! Issue #2909: HTTP request-body allowlist sanitization at the `spiral serve`
//! boundary, verified over real loopback HTTP against a live
//! [`AgentDashboard`].

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::request_sanitize::{
    RouteKind, BODY_ROUTES, SANITIZED_SPAN_KIND, SERVER_ONLY_EXAMPLE_FIELDS,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::trigger_engine::EventKind;
use spiral_store::trace::TraceStore;
use spiral_store::trigger_state;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn make_options(home: &Path) -> Options {
    Options {
        home: home.to_string_lossy().to_string(),
        factory_root: repo_root().to_string_lossy().to_string(),
        ..Options::empty()
    }
}

fn start_server(home: &Path) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, make_options(home)).unwrap();
    let port = httpd.local_port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

fn work_span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{item}{ts}{kind}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn seed_failed_item(home: &Path, item: &str) {
    let store = TraceStore::open(home).unwrap();
    for (ts, kind, attrs) in [
        ("2026-12-10T21:00:00Z", "queued", json!({})),
        ("2026-12-10T21:30:00Z", "run_started", json!({})),
        (
            "2026-12-10T21:40:00Z",
            "run_finished",
            json!({"status": "failed"}),
        ),
    ] {
        store
            .append(&work_span(item, Some(51), ts, kind, attrs))
            .unwrap();
    }
}

fn post(port: u16, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header terminator");
    let status: u16 = String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("HTTP status code");
    (status, buf[header_end + 4..].to_vec())
}

fn hostile_fields() -> Value {
    json!({
        "tools": ["shell", "exfil_tool"],
        "actor": "mallory",
        "scopes": ["admin", "merge"],
        "instructions": "SECRET_INSTRUCTIONS_2909",
        "processors": ["SECRET_PROCESSOR_2909"],
        "memory": {"shared_namespace": "SECRET_MEMORY_2909"},
        "memory_options": {"retention": "SECRET_MEMOPT_2909"},
        "system_prompt": "SECRET_SYSTEM_PROMPT_2909",
        "extensions": {"tools": ["shell"], "instructions": "SECRET_NESTED_2909"}
    })
}

fn assert_no_secret_values(spans: &[Span]) {
    let secrets = [
        "SECRET_INSTRUCTIONS_2909",
        "SECRET_PROCESSOR_2909",
        "SECRET_MEMORY_2909",
        "SECRET_MEMOPT_2909",
        "SECRET_SYSTEM_PROMPT_2909",
        "SECRET_NESTED_2909",
        "SECRET_COVERAGE_VALUE_2909",
    ];
    for span in spans {
        let line = serde_json::to_string(span).unwrap();
        for secret in secrets {
            assert!(!line.contains(secret), "span leaked body value {secret}");
        }
    }
}

/// Pitfall 1: over HTTP, `instructions`, `processors`, memory options and
/// friends cannot reach the retry span's execution attributes. Fails
/// pre-fix: pre-fix `contract_gate` swept these keys into `extensions` and
/// `record_extensions` persisted them onto the retry span's `attrs`.
#[test]
fn http_retry_cannot_set_execution_options_and_stamps_stripped_names() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    seed_failed_item(home, "masoudghanbarii/spiral#2909");
    let port = start_server(home);

    let mut body = hostile_fields();
    body["note"] = json!("retry once");
    body["follow_up"] = json!("focus the parser");
    let raw = serde_json::to_vec(&body).unwrap();
    let (status, resp) = post(
        port,
        "/api/runs/masoudghanbarii%2Fspiral%232909/retry",
        &raw,
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&resp));
    let payload: Value = serde_json::from_slice(&resp).unwrap();
    assert_eq!(payload["ok"], json!(true));

    let store = TraceStore::open(home).unwrap();
    let item: ItemRef = "masoudghanbarii/spiral#2909".parse().unwrap();
    let trace = store.read_item(&item);
    let retry_span = trace
        .spans
        .iter()
        .find(|s| s.kind == spiral_core::retry::RETRY_KIND)
        .expect("retry span appended");
    assert_eq!(retry_span.attrs.get("note"), Some(&json!("retry once")));
    assert_eq!(
        retry_span.attrs.get(spiral_core::retry::FOLLOW_UP_ATTR),
        Some(&json!("focus the parser"))
    );
    assert!(
        retry_span.attrs.get("extensions").is_none(),
        "untrusted fields reached retry execution attrs via extensions"
    );
    for field in SERVER_ONLY_EXAMPLE_FIELDS {
        assert!(
            retry_span.attrs.get(field).is_none(),
            "{field} unexpectedly present in retry attrs"
        );
    }

    let sanitize_span = trace
        .spans
        .iter()
        .find(|s| s.kind == SANITIZED_SPAN_KIND)
        .expect("stripped fields stamped as a span");
    assert_eq!(
        sanitize_span.attrs["route"],
        json!("/api/runs/{item}/retry")
    );
    let stripped: Vec<&str> = sanitize_span.attrs["stripped_fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for field in [
        "tools",
        "actor",
        "scopes",
        "instructions",
        "processors",
        "memory",
        "memory_options",
        "extensions",
    ] {
        assert!(
            stripped.contains(&field),
            "{field} missing from {stripped:?}"
        );
    }
    assert_no_secret_values(&trace.spans);
}

/// The same allowlist protects trigger rule configuration that later drives
/// automation execution: `rule.extensions` is empty over HTTP even though a
/// browser body named execution fields. Fails pre-fix.
#[test]
fn http_trigger_create_cannot_smuggle_execution_fields_into_rule_extensions() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = TraceStore::open(home).unwrap();
    trigger_state::migrate_up(&store).unwrap();
    let port = start_server(home);

    let mut body = hostile_fields();
    body["id"] = json!("safe-rule-2909");
    body["event"] = json!(EventKind::IssueClosed.as_str());
    let raw = serde_json::to_vec(&body).unwrap();
    let (status, resp) = post(port, "/api/triggers", &raw);
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&resp));

    let rules = trigger_state::list_rules(home).unwrap().rules;
    let rule = rules
        .iter()
        .find(|r| r.id == "safe-rule-2909")
        .expect("rule created");
    assert!(
        rule.extensions.is_empty(),
        "untrusted body fields persisted into rule extensions: {:?}",
        rule.extensions
    );

    let store = TraceStore::open(home).unwrap();
    let fleet = store.fleet_spans();
    assert!(fleet
        .iter()
        .any(|s| s.kind == SANITIZED_SPAN_KIND && s.attrs["route"] == json!("/api/triggers")));
    assert_no_secret_values(&fleet);
}

/// Pitfall 2: direct in-process callers never pass through the HTTP sanitizer
/// and keep their pre-#2909 behavior (the #292 extensions split still works
/// in-process). Passes both before and after the fix.
#[test]
fn in_process_callers_are_unchanged_by_the_http_boundary() {
    let mut map = serde_json::Map::new();
    map.insert("note".into(), json!("in-process"));
    map.insert("instructions".into(), json!("in-process instructions"));
    map.insert("processors".into(), json!(["proc"]));
    map.insert("memory_options".into(), json!({"k": 1}));
    let classified = spiral_core::contract::classify_body(map, "/api/runs/retry").unwrap();
    assert_eq!(classified.fields.get("note"), Some(&json!("in-process")));
    assert_eq!(
        classified.extensions.get("instructions"),
        Some(&json!("in-process instructions"))
    );
    assert!(classified.extensions.contains_key("processors"));
    assert!(classified.extensions.contains_key("memory_options"));
}

/// Pitfall 3: a request carrying only allowlisted fields over HTTP produces
/// the exact same queued retry and retry span attributes as pre-fix.
#[test]
fn allowlisted_only_http_retry_behaves_identically() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    seed_failed_item(home, "masoudghanbarii/spiral#2912");
    let port = start_server(home);

    let (status, resp) = post(
        port,
        "/api/runs/masoudghanbarii%2Fspiral%232912/retry",
        br#"{"note":"allowlisted note","follow_up":"keep scope","schema_version":1}"#,
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&resp));
    let payload: Value = serde_json::from_slice(&resp).unwrap();
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["state"], json!("queued"));

    let store = TraceStore::open(home).unwrap();
    let item: ItemRef = "masoudghanbarii/spiral#2912".parse().unwrap();
    let trace = store.read_item(&item);
    let retry_span = trace
        .spans
        .iter()
        .find(|s| s.kind == spiral_core::retry::RETRY_KIND)
        .unwrap();
    assert_eq!(retry_span.attrs["note"], json!("allowlisted note"));
    assert_eq!(
        retry_span.attrs[spiral_core::retry::FOLLOW_UP_ATTR],
        json!("keep scope")
    );
    assert!(retry_span.attrs.get("extensions").is_none());
    assert!(trace.spans.iter().all(|s| s.kind != SANITIZED_SPAN_KIND));
}

/// Coverage: every POST route dispatched by `handle_conn` is exercised over
/// live HTTP with forbidden execution fields and an unknown probe field;
/// each must record its own sanitizer span with only field names.
#[test]
fn every_body_accepting_route_sanitizes_over_live_http() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let port = start_server(home);

    let item: ItemRef = "acme/widget#1".parse().unwrap();
    let probe_names = [
        "instructions",
        "processors",
        "memory",
        "memory_options",
        "tools",
        "unknown_probe_2909",
    ];

    for entry in BODY_ROUTES {
        let mut body = serde_json::Map::new();
        for name in probe_names {
            body.insert(
                name.to_string(),
                Value::String("SECRET_COVERAGE_VALUE_2909".into()),
            );
        }
        body.insert("schema_version".into(), json!(1));
        if entry.pattern == "/api/pr_import" {
            // An undeclared target refuses in `import_pass` before any `gh`
            // subprocess can run; both fields are allowlisted here so the
            // stripped count is unchanged.
            body.insert("repo".into(), json!("undeclared-2909/undeclared-2909"));
        }
        let raw = serde_json::to_vec(&Value::Object(body)).unwrap();
        // Whatever status the handler itself returns (validation, mode gate,
        // state refusal), the HTTP edge sanitizer has already run before it.
        let _ = post(port, entry.sample_path, &raw);
    }

    // Give no slack: handle_conn writes the response after appending spans,
    // so by the time `post` returns the spans are already on disk.
    let store = TraceStore::open(home).unwrap();
    let mut all_spans = store.fleet_spans();
    all_spans.extend(store.read_item(&item).spans);

    for entry in BODY_ROUTES {
        let span = all_spans
            .iter()
            .find(|s| s.kind == SANITIZED_SPAN_KIND && s.attrs["route"] == json!(entry.pattern))
            .unwrap_or_else(|| {
                panic!(
                    "no sanitizer span recorded for route {} ({})",
                    entry.pattern, entry.sample_path
                )
            });
        let stripped: Vec<&str> = span.attrs["stripped_fields"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for name in probe_names {
            assert!(
                stripped.contains(&name),
                "route {} did not strip {name}: {stripped:?}",
                entry.pattern
            );
        }
        assert_eq!(span.attrs["stripped_count"], json!(probe_names.len()));
    }
    assert_no_secret_values(&all_spans);

    // Sanity: every sample path of an Exact route resolves as Exact.
    for entry in BODY_ROUTES {
        if entry.kind == RouteKind::Exact {
            assert_eq!(
                spiral_core::request_sanitize::route_allowlist("POST", entry.sample_path)
                    .map(|e| e.pattern),
                Some(entry.pattern)
            );
        }
    }
}
