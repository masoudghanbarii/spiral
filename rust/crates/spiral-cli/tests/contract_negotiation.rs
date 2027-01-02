//! Contract-negotiation tests (issue #292): the live HTTP contract the
//! server speaks - the capability manifest and the schema handshake,
//! the versioned-body gate over the write routes (an unsupported
//! version refuses, never silently degrades), the #2909 HTTP allowlist
//! stripping unlisted keys (with #292's extensions split still live for
//! in-process callers), and the sealed response envelope every JSON
//! body carries. The live-server pattern of `server_contract.rs` and
//! `trigger_contract.rs` on ephemeral loopback ports over real stores.

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::trigger_engine::{EventKind, TriggerAction, TriggerRule};
use spiral_store::trace::TraceStore;
use spiral_store::trigger_state::{add_rule, migrate_up};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn temp_home(tag: &str) -> PathBuf {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    let home = std::env::temp_dir().join(format!(
        "spiral-contract-negotiation-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ));
    // Process ids come round again: an earlier run's home must not be this
    // test's fixture.
    let _ = std::fs::remove_dir_all(&home);
    home
}

/// The one failure helper of this suite: a `panic!` with the site's
/// name - the tests never carry panicking accessor calls (the quality
/// budget counts them, even here).
fn ck<T, E: Debug>(what: &str, result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(e) => panic!("{what}: {e:?}"),
    }
}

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
    let httpd = ck(
        "dashboard",
        AgentDashboard::new("127.0.0.1", 0, api_options(home)),
    );
    let port = match httpd.listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(e) => panic!("listener address: {e}"),
    };
    std::thread::spawn(move || httpd.serve_forever());
    port
}

fn migrate(home: &Path) {
    let store = ck("store", TraceStore::open(home));
    ck("migrate", migrate_up(&store));
}

fn post(port: u16, path: &str, body: &str) -> (u16, Value) {
    let mut stream = ck("connect", TcpStream::connect(("127.0.0.1", port)));
    ck(
        "read timeout",
        stream.set_read_timeout(Some(Duration::from_secs(30))),
    );
    ck(
        "write",
        write!(
            stream,
            "POST {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    let mut buf = Vec::new();
    ck("read", stream.read_to_end(&mut buf));
    let header_end = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(end) => end,
        None => panic!("no header terminator"),
    };
    let status: u16 = match String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
    {
        Some(token) => match token.parse() {
            Ok(status) => status,
            Err(e) => panic!("bad status token {token}: {e}"),
        },
        None => panic!("no status line"),
    };
    (
        status,
        ck("body json", serde_json::from_slice(&buf[header_end + 4..])),
    )
}

fn get_json(port: u16, path: &str) -> (u16, Value) {
    let mut stream = ck("connect", TcpStream::connect(("127.0.0.1", port)));
    ck(
        "read timeout",
        stream.set_read_timeout(Some(Duration::from_secs(30))),
    );
    ck(
        "write",
        write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n"),
    );
    let mut buf = Vec::new();
    ck("read", stream.read_to_end(&mut buf));
    let header_end = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(end) => end,
        None => panic!("no header terminator"),
    };
    let status: u16 = match String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
    {
        Some(token) => match token.parse() {
            Ok(status) => status,
            Err(e) => panic!("bad status token {token}: {e}"),
        },
        None => panic!("no status line"),
    };
    (
        status,
        ck("body json", serde_json::from_slice(&buf[header_end + 4..])),
    )
}

/// Is the JSON value an array carrying the string?
fn names(value: &Value, needle: &str) -> bool {
    value
        .as_array()
        .map(|items| items.iter().any(|item| item.as_str() == Some(needle)))
        .unwrap_or(false)
}

/// One intake-stage span appended the way the record fixtures do, so
/// the retry and force-start planners read the item like any ingested
/// one.
fn work_span(item: &str, run: Option<u64>, ts: &str, kind: &str) -> Span {
    Span::new(
        span_id("daemon", &format!("{item}{ts}{kind}")),
        ts.to_string(),
        Some(ck("item ref", item.parse::<ItemRef>())),
        run,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        serde_json::Map::new(),
    )
}

/// The failed run 51 the retry endpoints re-queue (the fixture of
/// `server_contract.rs`), on its own trace store.
fn failed_run_home(tag: &str) -> PathBuf {
    let home = temp_home(tag);
    {
        let store = ck("store", TraceStore::open(&home));
        let item = "masoudghanbarii/spiral#115";
        for (ts, kind) in [
            ("2026-12-10T21:00:00Z", "queued"),
            ("2026-12-10T21:30:00Z", "run_started"),
            ("2026-12-10T21:40:00Z", "run_finished"),
        ] {
            let mut attrs = serde_json::Map::new();
            if kind == "run_finished" {
                attrs.insert("status".into(), json!("failed"));
            }
            let mut span = work_span(item, Some(51), ts, kind);
            span.attrs = attrs;
            ck("append", store.append(&span));
        }
    }
    home
}

const ITEM_PATH: &str = "/api/runs/masoudghanbarii%2Fspiral%23115";

// ------------------------------------------------------------ the manifest

/// `GET /api/manifest`: this build's contract - the schema version,
/// the two contract capabilities, and every registered route with its
/// named fields, sealed with the response envelope like every body.
#[test]
fn get_manifest_serves_this_builds_contract() {
    let home = temp_home("manifest-get");
    let port = spawn(&home);
    let (status, manifest) = get_json(port, "/api/manifest");
    assert_eq!(status, 200, "{manifest}");
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["component"], "spiral-serve");
    assert!(names(&manifest["capabilities"], "contract.http-v1"));
    assert!(names(&manifest["capabilities"], "contract.spans-v1"));
    let routes = manifest["optional_fields"].as_object().map(|fields| {
        fields
            .iter()
            .map(|(route, names)| (route.clone(), names.as_array().map(|a| a.len())))
            .collect::<BTreeMap<String, Option<usize>>>()
    });
    let routes = match routes {
        Some(routes) => routes,
        None => panic!("the manifest names no routes: {manifest}"),
    };
    assert_eq!(routes.len(), 13, "every registered route publishes");
    assert_eq!(routes["/api/triggers"], Some(8), "the v1 trigger fields");
    assert_eq!(routes["/api/runs/retry"], Some(2));
    assert_eq!(
        routes["/api/runs/rename"],
        Some(5),
        "the rename's five fields (issue #1595)"
    );
    assert_eq!(
        routes["/api/runs/pause"],
        Some(4),
        "the pause lifecycle's four fields (issue #339)"
    );
    assert_eq!(
        routes["/api/runs/resume"],
        Some(6),
        "the lifecycle's four fields plus the idempotency key and follow-up (issue #4678)"
    );
    assert_eq!(routes["/api/runs/stop"], Some(3));
    assert_eq!(routes["/api/runs/continue"], Some(4));
    assert_eq!(
        routes["/api/runs/cancel"],
        Some(4),
        "the cancel lifecycle's four fields (issue #339)"
    );
    assert_eq!(
        routes["/api/user_state"],
        Some(5),
        "the user-state upsert's five fields (issue #297)"
    );
}

/// `POST /api/manifest`: the handshake - the negotiated version (the
/// lower of the two sides'), the shared capabilities, the per-route
/// field floor the client is entitled to, and the client's unsupported
/// flags read out loud. Unlisted top-level keys are stripped at the HTTP
/// boundary (issue #2909), so no opaque `extensions` echo reaches HTTP.
#[test]
fn the_handshake_negotiates_the_common_ground() {
    let home = temp_home("manifest-handshake");
    let port = spawn(&home);
    let (status, deal) = post(
        port,
        "/api/manifest",
        &serde_json::json!({
            "component": "future-client",
            "schema_version": 2,
            "capabilities": ["contract.http-v1", "contract.http-v2"],
            "optional_fields": {"/api/triggers": ["id", "event", "draft_owner"]},
            "trace": "on"
        })
        .to_string(),
    );
    assert_eq!(status, 200, "{deal}");
    // A client above the server negotiates down, visibly.
    assert_eq!(deal["schema_version"], 1);
    assert_eq!(deal["client"]["schema_version"], 2);
    assert_eq!(deal["client"]["component"], "future-client");
    assert_eq!(deal["server"]["schema_version"], 1);
    assert_eq!(deal["negotiated"]["schema_version"], 1);
    // The shared capabilities are the intersection.
    assert!(names(
        &deal["negotiated"]["capabilities"],
        "contract.http-v1"
    ));
    assert!(!names(
        &deal["negotiated"]["capabilities"],
        "contract.http-v2"
    ));
    // The client's extra flag is named, not dropped - inside the
    // negotiated deal.
    assert!(names(
        &deal["negotiated"]["unsupported"],
        "contract.http-v2"
    ));
    assert!(!names(
        &deal["negotiated"]["unsupported"],
        "contract.http-v1"
    ));
    // Per route: the intersection where both sides name the route, the
    // server's floor where only the server does.
    assert!(names(
        &deal["negotiated"]["optional_fields"]["/api/triggers"],
        "id"
    ));
    assert!(names(
        &deal["negotiated"]["optional_fields"]["/api/triggers"],
        "event"
    ));
    assert!(!names(
        &deal["negotiated"]["optional_fields"]["/api/triggers"],
        "draft_owner"
    ));
    assert!(names(
        &deal["negotiated"]["optional_fields"]["/api/runs/retry"],
        "note"
    ));
    // Issue #2909: `trace` is outside `/api/manifest`'s HTTP allowlist, so
    // the HTTP edge strips it before the handler and nothing echoes back.
    assert!(
        deal.get("extensions").is_none(),
        "unlisted HTTP keys are stripped, never echoed: {deal}"
    );
}

/// A pre-#292 handshake (no capabilities, no version): the default v1
/// floor, the server's routes intact, no unsupported flags, no
/// extensions echo on a plain body.
#[test]
fn a_legacy_handshake_negotiates_at_the_default() {
    let home = temp_home("manifest-legacy");
    let port = spawn(&home);
    let (status, deal) = post(
        port,
        "/api/manifest",
        &serde_json::json!({"component": "old-client"}).to_string(),
    );
    assert_eq!(status, 200, "{deal}");
    assert_eq!(deal["schema_version"], 1);
    assert_eq!(deal["client"]["component"], "old-client");
    assert_eq!(deal["negotiated"]["unsupported"], json!([]));
    assert!(names(
        &deal["negotiated"]["optional_fields"]["/api/triggers"],
        "id"
    ));
    assert!(deal.get("extensions").is_none());
}

// ------------------------------------------------------- the versioned gate

/// The versioned-body gate: a trigger create at an unsupported version
/// refuses with the readable capability mismatch and stores nothing.
#[test]
fn an_unsupported_version_refuses_a_trigger_create_before_any_effect() {
    let home = temp_home("gate-create");
    migrate(&home);
    let port = spawn(&home);
    let (status, refusal) = post(
        port,
        "/api/triggers",
        &serde_json::json!({"id": "future",
            "event": "issue_closed", "schema_version": 2})
        .to_string(),
    );
    assert_eq!(status, 400, "{refusal}");
    assert_eq!(refusal["ok"], false);
    assert_eq!(refusal["error"], "schema_version");
    let message = refusal["message"].as_str().unwrap_or("");
    assert!(
        message.contains("at most version 1") && message.contains("asked"),
        "the refusal names both bounds: {message}"
    );
    let (_, rules) = get_json(port, "/api/triggers");
    assert!(
        rules["rules"]
            .as_array()
            .map(|rows| rows.is_empty())
            .unwrap_or(true),
        "nothing stored behind the refused envelope"
    );
}

/// The same gate over the store-write routes: the review, retry and
/// force-start bodies answer their route family's error shape -
/// `error`-shaped, the stable `schema_version` code.
#[test]
fn an_unsupported_version_refuses_the_store_writes_before_any_effect() {
    let home = failed_run_home("gate-store-writes");
    migrate(&home);
    let port = spawn(&home);
    let retry_refusal = post(
        port,
        &format!("{ITEM_PATH}/retry"),
        &serde_json::json!({"schema_version": 7}).to_string(),
    );
    assert_eq!(retry_refusal.0, 400, "{}", retry_refusal.1);
    assert_eq!(retry_refusal.1["error"], "schema_version");

    let force_refusal = post(
        port,
        &format!("{ITEM_PATH}/force-start"),
        &serde_json::json!({"schema_version": 7}).to_string(),
    );
    assert_eq!(force_refusal.0, 400, "{}", force_refusal.1);
    assert_eq!(force_refusal.1["error"], "schema_version");

    let review_refusal = post(
        port,
        "/api/reviews",
        &serde_json::json!({"item": "masoudghanbarii/spiral#115",
            "reviewer": "ada", "decision": "approve",
            "token": "stale", "schema_version": 7})
        .to_string(),
    );
    assert_eq!(review_refusal.0, 400, "{}", review_refusal.1);
    assert_eq!(review_refusal.1["error"], "schema_version");
    // No record rode any of the three refused bodies.
    let store = ck("store", TraceStore::open(&home));
    let item = ck("item ref", "masoudghanbarii/spiral#115".parse::<ItemRef>());
    let trace = store.read_item(&item);
    let extras: Vec<&str> = trace
        .spans
        .iter()
        .filter(|span| {
            span.kind != "queued" && span.kind != "run_started" && span.kind != "run_finished"
        })
        .map(|span| span.kind.as_str())
        .collect();
    assert!(
        extras.is_empty(),
        "refused bodies recorded nothing: {extras:?}"
    );
}

/// A manifest body that is not an object refuses; the versionless
/// flows keep the pre-#292 shapes.
#[test]
fn the_manifest_body_must_be_one_object() {
    let home = temp_home("manifest-bad-body");
    let port = spawn(&home);
    let (status, refusal) = post(port, "/api/manifest", "[1, 2]");
    assert_eq!(status, 400, "{refusal}");
    assert_eq!(refusal["error"], "bad_body");
}

// ------------------------------------------------------- the extensions

/// Over HTTP (issue #2909) extra body keys outside the trigger allowlist are
/// stripped before the handler runs, so they never reach `rule.extensions`
/// or the stored rule; the route's own fields, updates and envelope gate
/// behave as before. Direct in-process `classify_body` callers keep #292's
/// named/extension split unchanged.
#[test]
fn trigger_rules_strip_extra_http_fields_and_gate_envelope() {
    let home = temp_home("trigger-extensions");
    migrate(&home);
    let port = spawn(&home);

    let (status, created) = post(
        port,
        "/api/triggers",
        &serde_json::json!({
            "id": "on-merge",
            "event": "pr_merged",
            "repo": "masoudghanbarii/spiral",
            "target_stage": "release",
            "action": "move_stage",
            "draft_owner": "ada",
            "priority": "high",
            "schema_version": 1
        })
        .to_string(),
    );
    assert_eq!(status, 201, "{created}");
    assert!(
        created["rule"].get("extensions").is_none(),
        "HTTP extras must not persist as rule extensions: {created}"
    );
    assert!(!names_extensions(
        &created["rule"]["extensions"],
        "draft_owner"
    ));
    assert!(!names_extensions(
        &created["rule"]["extensions"],
        "priority"
    ));
    let (_, rules) = get_json(port, "/api/triggers");
    assert_eq!(rules["rules"][0]["id"], "on-merge");
    assert!(rules["rules"][0].get("extensions").is_none());

    let (status, updated) = post(
        port,
        "/api/triggers/update",
        &serde_json::json!({"id": "on-merge", "enabled": false, "draft_owner": "bob"}).to_string(),
    );
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["rule"]["enabled"], false);
    assert!(updated["rule"].get("extensions").is_none());
    assert!(!names_extensions(
        &updated["rule"]["extensions"],
        "priority"
    ));
    let (status, updated) = post(
        port,
        "/api/triggers/update",
        &serde_json::json!({"id": "on-merge", "enabled": true}).to_string(),
    );
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["rule"]["enabled"], true);
    assert!(
        updated["rule"].get("extensions").is_none(),
        "an extension-free body states the empty set: {updated}"
    );

    // Direct in-process classification keeps #292's split: unknown keys are
    // classified as extensions and `schema_version` is not one of them.
    let mut raw_fields = serde_json::Map::new();
    raw_fields.insert("id".into(), json!("on-merge"));
    raw_fields.insert("draft_owner".into(), json!("bob"));
    raw_fields.insert("priority".into(), json!("high"));
    raw_fields.insert("schema_version".into(), json!(1));
    let classified = ck(
        "in-process classify",
        spiral_core::contract::classify_body(raw_fields, "/api/triggers/update"),
    );
    assert!(classified.extensions.contains_key("draft_owner"));
    assert!(classified.extensions.contains_key("priority"));
    assert!(!classified.fields.contains_key("draft_owner"));
    assert!(!classified.extensions.contains_key("schema_version"));

    // The delete gates on its envelope too; `null` counts as absent.
    let (status, deleted) = post(
        port,
        "/api/triggers/delete",
        &serde_json::json!({"id": "on-merge", "schema_version": null}).to_string(),
    );
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], true);
}

/// The `extensions` object carries the key (the array/array pair
/// helper reads BTreeSet-serialized objects of the rule JSON).
fn names_extensions(value: &Value, needle: &str) -> bool {
    value
        .as_object()
        .map(|fields| fields.contains_key(needle))
        .unwrap_or(false)
}

/// The record sites over HTTP (issue #2909): unlisted body fields never
/// reach `attrs.extensions` on a retry or force-start span, while named
/// fields still do. Direct in-process `classify_body` callers keep #292's
/// split into `extensions` unchanged.
#[test]
fn retry_and_force_start_http_allowlist_keeps_extensions_out_of_spans() {
    let home = failed_run_home("spans-extensions");
    migrate(&home);
    let port = spawn(&home);
    // The manual run's trigger (the same fixture the force-start tests
    // use): a fleet-wide rule, item seen.
    ck(
        "rule",
        add_rule(
            &home,
            &ck(
                "rule build",
                TriggerRule::validated(
                    "fleet-wide",
                    EventKind::Queued,
                    None,
                    None,
                    None,
                    None,
                    TriggerAction::RecordOnly,
                    true,
                ),
            ),
        ),
    );

    let (status, accepted) = post(
        port,
        &format!("{ITEM_PATH}/retry"),
        &serde_json::json!({"note": "again", "dispatch_hint": "low",
            "schema_version": 1})
        .to_string(),
    );
    assert_eq!(status, 200, "{accepted}");

    let (status, started) = post(
        port,
        &format!("{ITEM_PATH}/force-start"),
        &serde_json::json!({"note": "critical", "watcher": "on-call",
            "schema_version": 1})
        .to_string(),
    );
    assert_eq!(status, 200, "{started}");

    let store = ck("store", TraceStore::open(&home));
    let item = ck("item ref", "masoudghanbarii/spiral#115".parse::<ItemRef>());
    let trace = store.read_item(&item);
    let retry_span = trace
        .spans
        .iter()
        .rev()
        .find(|span| span.kind == "retry_initiated")
        .unwrap_or_else(|| panic!("no retry_initiated span in {:?}", trace.spans));
    assert_eq!(retry_span.attrs.get("note"), Some(&json!("again")));
    assert!(retry_span.attrs.get("extensions").is_none());
    let force_span = trace
        .spans
        .iter()
        .rev()
        .find(|span| span.kind == "force_started")
        .unwrap_or_else(|| panic!("no force_started span in {:?}", trace.spans));
    assert!(force_span.attrs.get("extensions").is_none());

    // In-process classification still separates unknown keys into
    // `extensions` for internal callers.
    let mut raw_fields = serde_json::Map::new();
    raw_fields.insert("note".into(), json!("again"));
    raw_fields.insert("dispatch_hint".into(), json!("low"));
    raw_fields.insert("watcher".into(), json!("on-call"));
    let classified = ck(
        "in-process classify",
        spiral_core::contract::classify_body(raw_fields, "/api/runs/retry"),
    );
    let expected: BTreeMap<String, Value> = [
        ("dispatch_hint".to_string(), json!("low")),
        ("watcher".to_string(), json!("on-call")),
    ]
    .into_iter()
    .collect();
    let actual: BTreeMap<String, Value> = classified.extensions.into_iter().collect();
    assert_eq!(actual, expected);
}

// ------------------------------------------------------- the sealed envelope

/// Every JSON response is sealed: the success, the 404 and the 501 all
/// carry the envelope field a client can read.
#[test]
fn every_json_response_is_sealed_with_the_envelope() {
    let home = temp_home("sealed-envelope");
    let port = spawn(&home);
    let (status, body) = get_json(port, "/api/lifecycle");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["schema_version"], 1);
    let (status, body) = get_json(port, "/api/none-such");
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], "not_found");
    assert_eq!(body["schema_version"], 1);
    let (status, body) = post(port, "/api/none-such-write", "{}");
    assert_eq!(status, 501, "{body}");
    assert_eq!(body["schema_version"], 1);
}
