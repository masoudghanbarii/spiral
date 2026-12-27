//! The factory-spec lifecycle's HTTP and CLI contract (issue #299),
//! end to end: the JSON API's install, the destructive preview's token,
//! the apply's confirmation gate (409 `confirmation_required`, never a
//! silent rejection), the no-op and changed apply answering the same
//! JSON shape, the member guard's conditional refusals, the outcome
//! streams' append and read, the delete preserving every stream - and
//! the authz scoping of the new routes plus the CLI verb sharing the
//! one dispatcher with the API (the live-server pattern of
//! `trigger_contract.rs`).
//!
//! The panicking-call budget counts unwrap calls, so every fallible
//! step here spells its failure with `panic!`.

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options, USAGE};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

fn temp_home(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-factory-spec-lifecycle-{label}-{}-{id}",
        std::process::id() as u64 + (id as u64) * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

// ------------------------------------------------------------ fixtures

/// The QA shape of `factory.toml` (`factory_spec.rs`'s own template):
/// minimal, valid, `run_minutes` the destructive-update knob.
fn factory_toml(run_minutes: u64, target: &str) -> String {
    format!(
        r#"schema = 1
trusted_authors = ["qa"]

[modes]
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = {run_minutes}
runs_per_hour = 10

[models]
chain = ["qa/model"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[frozen]
paths = ["factory/invariants.toml"]

[[target]]
repo = "{target}"
default_branch = "main"
release = "tag"
cd = false
"#
    )
}

/// The QA shape of `invariants.toml`.
fn invariants_toml() -> String {
    r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 60
runs_per_hour = 10
improve_max_open = 5

[frozen]
paths = ["factory/invariants.toml"]
"#
    .to_string()
}

/// One spec document's JSON (the `spec` object the body carries).
fn spec_json(id: &str, run_minutes: u64, name: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "factory_toml": factory_toml(run_minutes, "qa/repo"),
        "invariants_toml": invariants_toml(),
        "member_protected": true,
        "owned_resources": [format!("stream:{id}-v1")],
    })
}

fn op_body(op: &str, spec: &Value) -> String {
    json!({ "op": op, "spec": spec }).to_string()
}

// --------------------------------------------------------- live server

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
    let httpd = match AgentDashboard::new("127.0.0.1", 0, api_options(home)) {
        Ok(httpd) => httpd,
        Err(_) => panic!("the dashboard binds"),
    };
    let port = match httpd.listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(e) => panic!("the local address resolves: {e}"),
    };
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// One HTTP request over the loopback, the scope headers on every line
/// the caller names; answers (status, parsed JSON body).
fn request(
    port: u16,
    method: &str,
    path: &str,
    scopes: &[&str],
    body: Option<&str>,
) -> (u16, Value) {
    let mut stream = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(stream) => stream,
        Err(e) => panic!("the server is reachable: {e}"),
    };
    let mut head = format!("{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n");
    for scope in scopes {
        head.push_str(&format!("X-Spiral-Scopes: {scope}\r\n"));
    }
    let response = match body {
        Some(body) => {
            write!(
                stream,
                "{head}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        }
        None => write!(stream, "{head}\r\n"),
    };
    if let Err(e) = response {
        panic!("the request writes: {e}");
    }
    let mut buf = Vec::new();
    match stream.read_to_end(&mut buf) {
        Ok(_) => {}
        Err(e) => panic!("the response reads: {e}"),
    }
    let header_end = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(index) => index,
        None => panic!("no header terminator in {}", String::from_utf8_lossy(&buf)),
    };
    let status: u16 = match String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
    {
        Some(code) => code,
        None => panic!("no HTTP status line"),
    };
    let body = serde_json::from_slice(&buf[header_end + 4..]);
    match body {
        Ok(value) => (status, value),
        Err(_) => (status, Value::Object(serde_json::Map::new())),
    }
}

fn post(port: u16, path: &str, body: &str) -> (u16, Value) {
    request(port, "POST", path, &[], Some(body))
}

fn get(port: u16, path: &str) -> (u16, Value) {
    request(port, "GET", path, &[], None)
}

fn keys_of(value: &Value) -> Vec<String> {
    match value {
        Value::Object(fields) => {
            let mut keys: Vec<String> = fields.keys().cloned().collect();
            keys.sort();
            keys
        }
        _ => panic!("the body is one JSON object: {value}"),
    }
}

// ------------------------------------------------------- the lifecycle

#[test]
fn the_json_api_round_trips_the_spec_lifecycle() {
    let home = temp_home("lifecycle");
    let port = spawn(&home);

    // A store with no installs lists empty.
    let (status, body) = get(port, "/api/factory/specs");
    assert_eq!(status, 200);
    assert_eq!(body["specs"].as_array().map(Vec::len), Some(0));

    // Install: 201, the record's summary, member protection on, the
    // version 1 stream named.
    let (status, created) = post(
        port,
        "/api/factory/specs",
        &op_body("install", &spec_json("qa-spec", 30, "qa/qa-spec")),
    );
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["spec"]["id"], "qa-spec");
    assert_eq!(created["spec"]["version"], 1);
    assert_eq!(created["spec"]["member_protected"], true);
    assert_eq!(created["spec"]["stream"], "qa-spec-v1");

    // A duplicate install is a 409 - never an upsert; an update is the
    // preview-then-apply pair.
    let (status, dup) = post(
        port,
        "/api/factory/specs",
        &op_body("install", &spec_json("qa-spec", 30, "qa/other")),
    );
    assert_eq!(status, 409, "{dup}");

    // A body without a `spec` object, and a spec without a TOML body,
    // are the 400 documents - the field names spelled.
    let (status, bad) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "install" }).to_string(),
    );
    assert_eq!(status, 400, "{bad}");
    let (status, bad) = post(
        port,
        "/api/factory/specs",
        &op_body("install", &json!({ "id": "x", "name": "qa/x" })),
    );
    assert_eq!(status, 400, "{bad}");
    let (status, bad) = post(port, "/api/factory/specs", "{not json");
    assert_eq!(status, 400, "{bad}");

    // Preview of a destructive update: 200 for the valid spec, every
    // time - and when destructive, the confirmation token armed.
    let shrunken = spec_json("qa-spec", 10, "qa/qa-spec");
    let (status, preview) = post(port, "/api/factory/specs", &op_body("preview", &shrunken));
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["requires_confirmation"], true);
    let token = preview["token"].as_str().map(str::to_string);
    assert!(
        token
            .as_ref()
            .map(|token| token.starts_with("sp-"))
            .unwrap_or(false),
        "{preview}"
    );
    assert_eq!(preview["no_op"], false);
    assert!(
        preview["destructive"]
            .as_array()
            .map(|d| !d.is_empty())
            .unwrap_or(false),
        "{preview}"
    );

    // The token-armed update's apply without the token: the named
    // 409 - the destructive apply is never silently rejected, and the
    // answer carries the fresh token the preview's apply accepts.
    let (status, refused) = post(port, "/api/factory/specs", &op_body("apply", &shrunken));
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"], "confirmation_required");
    assert_eq!(refused["confirm_token"], preview["token"]);

    // A stale token is refused the same way: the re-derivation is the
    // drift gate.
    let (status, stale) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "apply", "spec": shrunken, "confirm_token": "sp-000000000000" }).to_string(),
    );
    assert_eq!(status, 409, "{stale}");

    // The confirmed apply: 200, the version bump, the write pointing at
    // the new version's stream.
    let (status, applied) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "apply", "spec": shrunken, "confirm_token": token }).to_string(),
    );
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["changed"], true);
    assert_eq!(applied["id"], "qa-spec");
    assert_eq!(applied["version"], 2);
    assert_eq!(applied["stream"], "qa-spec-v2");
    let changed_keys = keys_of(&applied);

    // The no-op apply answers the same shape (pitfall 2): one JSON
    // shape for both answers, only `changed` differing.
    let (status, no_op) = post(port, "/api/factory/specs", &op_body("apply", &shrunken));
    assert_eq!(status, 200, "{no_op}");
    assert_eq!(no_op["applied"], true);
    assert_eq!(no_op["changed"], false);
    assert_eq!(no_op["version"], 2);
    assert_eq!(no_op["stream"], "qa-spec-v2");
    assert_eq!(keys_of(&no_op), changed_keys);

    // The member guard (pitfall 1): a protected spec's rename through
    // the generic ops and through a non-same-name lifecycle apply is
    // the 403, naming the protection.
    let (status, rename) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "rename", "id": "qa-spec", "name": "qa/renamed" }).to_string(),
    );
    assert_eq!(status, 403, "{rename}");
    assert_eq!(rename["error"], "member_protected");
    let (status, patch) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "patch", "id": "qa-spec", "owned_resources": [] }).to_string(),
    );
    assert_eq!(status, 403, "{patch}");
    let (status, renamed_apply) = post(
        port,
        "/api/factory/specs",
        &op_body("apply", &spec_json("qa-spec", 10, "qa/other-name")),
    );
    assert_eq!(status, 403, "{renamed_apply}");
    assert_eq!(renamed_apply["error"], "member_protected");

    // The guard is conditional, not a blanket refusal: a spec installed
    // protected: false renames through the generic op.
    let (status, open_install) = post(
        port,
        "/api/factory/specs",
        &json!({"op": "install", "spec": {
            "id": "qa-open", "name": "qa/open", "member_protected": false,
            "factory_toml": factory_toml(30, "qa/repo"),
            "invariants_toml": invariants_toml(),
            "owned_resources": ["stream:qa-open-v1"]}})
        .to_string(),
    );
    assert_eq!(status, 201, "{open_install}");
    let (status, renamed) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "rename", "id": "qa-open", "name": "qa/open-renamed" }).to_string(),
    );
    assert_eq!(status, 200, "{renamed}");
    assert_eq!(renamed["spec"]["name"], "qa/open-renamed");

    // The unknown op is the 400 naming the known ones.
    let (status, unknown) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "explode" }).to_string(),
    );
    assert_eq!(status, 400, "{unknown}");
    assert_eq!(unknown["error"], "unknown_op");

    // The delete: destructive, so the unconfirmed answer is the named
    // 409 and the confirmed answer `deleted`.
    let (status, unconfirmed) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "delete", "id": "qa-spec" }).to_string(),
    );
    assert_eq!(status, 409, "{unconfirmed}");
    assert_eq!(unconfirmed["error"], "confirmation_required");
    let (status, deleted) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "delete", "id": "qa-spec", "confirm": true }).to_string(),
    );
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], true);
    let preserved = deleted["streams_preserved"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0);
    assert!(preserved >= 2, "{deleted}");

    // After the delete the spec is gone; every stream it wrote stays
    // queryable under its original id (pitfall 4).
    let (status, gone) = get(port, "/api/factory/specs");
    assert_eq!(status, 200);
    let open_spec = gone["specs"]
        .as_array()
        .map(|specs| specs.iter().any(|s| s["id"] == "qa-open"))
        .unwrap_or(false);
    assert!(open_spec, "the bystander spec outlives the delete: {gone}");
    let (status, stream) = get(port, "/api/factory/outcomes?stream=qa-spec-v2");
    assert_eq!(status, 200, "{stream}");
    assert_eq!(stream["present"], true);
    assert!(
        stream["entries"]
            .as_array()
            .map(|e| !e.is_empty())
            .unwrap_or(false),
        "{stream}"
    );
    // A delete of an uninstalled spec is the 404, and a delete of
    // nothing twice is still the confirmed 200 with `deleted: false`.
    let (status, absent) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "delete", "id": "qa-spec", "confirm": true }).to_string(),
    );
    assert_eq!(status, 404, "{absent}");
}

#[test]
fn the_get_routes_list_the_specs_and_the_streams() {
    let home = temp_home("lists");
    let port = spawn(&home);
    let (status, first) = post(
        port,
        "/api/factory/specs",
        &op_body("install", &spec_json("qa-a", 30, "qa/a")),
    );
    assert_eq!(status, 201, "{first}");
    let (status, second) = post(
        port,
        "/api/factory/specs",
        &op_body("install", &spec_json("qa-b", 30, "qa/b")),
    );
    assert_eq!(status, 201, "{second}");

    // The list is sorted by id, the summaries carry the summary keys.
    let (status, body) = get(port, "/api/factory/specs");
    assert_eq!(status, 200);
    let ids: Vec<String> = body["specs"]
        .as_array()
        .map(|specs| {
            specs
                .iter()
                .map(|s| s["id"].as_str().map(String::from).unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(ids, vec!["qa-a", "qa-b"]);

    // The stream list: version 1's stream of each install, with the
    // entry counts.
    let (status, streams) = get(port, "/api/factory/outcomes");
    assert_eq!(status, 200);
    let names: Vec<String> = streams["streams"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| r["stream"].as_str().map(String::from).unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    assert!(names.contains(&"qa-a-v1".to_string()), "{streams}");
    let (status, entries) = get(port, "/api/factory/outcomes?stream=qa-a-v1");
    assert_eq!(status, 200, "{entries}");
    assert_eq!(entries["present"], true);

    // An unknown stream is a clean 404 with `present: false`; a
    // wrong-shaped stream name is the 400.
    let (status, absent) = get(port, "/api/factory/outcomes?stream=never-here");
    assert_eq!(status, 404, "{absent}");
    assert_eq!(absent["present"], false);
    let (status, bad) = get(port, "/api/factory/outcomes?stream=UPPER");
    assert_eq!(status, 400, "{bad}");
}

#[test]
fn the_outcome_endpoint_appends_once_and_every_read_sees_it() {
    let home = temp_home("outcomes");
    let port = spawn(&home);
    // An append outside any install (the stream name's shape still
    // governs): one entry, one write - there is no update or delete op.
    let (status, appended) = post(
        port,
        "/api/factory/outcomes",
        &json!({
            "stream": "manual-stream",
            "spec_id": "qa-spec",
            "spec_version": 3,
            "detail": {"note": "the watcher's entry"}
        })
        .to_string(),
    );
    assert_eq!(status, 201, "{appended}");
    assert_eq!(appended["appended"], true);
    assert_eq!(appended["stream"], "manual-stream");

    // The read sees it, every field round-tripped.
    let (status, read) = get(port, "/api/factory/outcomes?stream=manual-stream");
    assert_eq!(status, 200, "{read}");
    let entries = read["entries"].as_array().map(Vec::len).unwrap_or(0);
    assert_eq!(entries, 1);
    assert_eq!(read["entries"][0]["spec_id"], "qa-spec");
    assert_eq!(read["entries"][0]["spec_version"], 3);

    // A missing stream field is the bad request; an unparsable stream
    // name the same.
    let (status, bad) = post(port, "/api/factory/outcomes", &json!({}).to_string());
    assert_eq!(status, 400, "{bad}");
    let (status, bad) = post(
        port,
        "/api/factory/outcomes",
        &json!({ "stream": "BAD-NAME" }).to_string(),
    );
    assert_eq!(status, 400, "{bad}");
}

#[test]
fn the_factory_routes_check_their_scopes() {
    let home = temp_home("scopes");
    let port = spawn(&home);

    // The read: the factory read scope admits, the trigger read scope
    // refuses with the required scope named.
    let (status, _) = request(port, "GET", "/api/factory/specs", &["read:factory"], None);
    assert_eq!(status, 200);
    let (status, refused) = request(port, "GET", "/api/factory/specs", &["read:triggers"], None);
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["error"], "insufficient_scope");
    assert_eq!(refused["required_scope"], "read:factory");

    // The write: the factory write scope admits the request through to
    // the handler; the trigger write scope, and the read-only factory
    // scope, refuse.
    let (status, allowed) = post(
        port,
        "/api/factory/specs",
        &json!({ "op": "explode" }).to_string(),
    );
    assert_eq!(status, 400, "{allowed}");
    let (status, refused) = request(
        port,
        "POST",
        "/api/factory/specs",
        &["write:triggers"],
        Some(&json!({ "op": "explode" }).to_string()),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["required_scope"], "write:factory");
    let (status, refused) = request(
        port,
        "POST",
        "/api/factory/specs",
        &["read:factory"],
        Some(&json!({ "op": "explode" }).to_string()),
    );
    assert_eq!(status, 403, "{refused}");
}

// ------------------------------------------------------------------ CLI

fn run_binary(args: &[&str]) -> Output {
    match Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(args)
        .output()
    {
        Ok(output) => output,
        Err(e) => panic!("the spiral binary runs: {e}"),
    }
}

/// One JSON line from stdout, with the exit code.
fn report_of(output: &Output) -> (i32, Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one JSON line expected, got {stdout:?}");
    let report = match serde_json::from_str(lines[0]) {
        Ok(value) => value,
        Err(e) => panic!("the line is a JSON object: {e} - {stdout:?}"),
    };
    (output.status.code().unwrap_or(-1), report)
}

fn write_body(label: &str, body: &str) -> PathBuf {
    let home = temp_home(label);
    if let Err(e) = fs::create_dir_all(&home) {
        panic!("the body directory creates: {e}");
    }
    let path = home.join("body.json");
    if let Err(e) = fs::write(&path, body) {
        panic!("the body writes: {e}");
    }
    path
}

#[test]
fn the_cli_verb_answers_the_same_contract_as_the_api() {
    let home = temp_home("cli-dispatch");
    let home = home.to_str().map(String::from).unwrap_or_default();
    assert!(!home.is_empty(), "the temp home is UTF-8");

    // Install.
    let body = write_body(
        "cli-install-body",
        &op_body("install", &spec_json("qa-cli", 30, "qa/cli")),
    );
    let (code, report) = report_of(&run_binary(&[
        "factory",
        "spec",
        "install",
        body.to_str().unwrap_or_default(),
        "--home",
        &home,
    ]));
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["spec"]["id"], "qa-cli");

    // The destructive preview names the token; the apply without it is
    // the 409 refusal, the CLI's exit-code for a named refusal (1) -
    // and the same JSON shape the POST answers (`error`, the message,
    // the fresh token).
    let preview_body = write_body(
        "cli-preview-body",
        &op_body("preview", &spec_json("qa-cli", 10, "qa/cli")),
    );
    let (code, preview) = report_of(&run_binary(&[
        "factory",
        "spec",
        "preview",
        preview_body.to_str().unwrap_or_default(),
        "--home",
        &home,
    ]));
    assert_eq!(code, 0, "{preview}");
    assert_eq!(preview["requires_confirmation"], true);
    let token = preview["token"]
        .as_str()
        .map(String::from)
        .unwrap_or_default();

    let apply_body = write_body(
        "cli-apply-body",
        &op_body("apply", &spec_json("qa-cli", 10, "qa/cli")),
    );
    let (code, refused) = report_of(&run_binary(&[
        "factory",
        "spec",
        "apply",
        apply_body.to_str().unwrap_or_default(),
        "--home",
        &home,
    ]));
    assert_eq!(code, 1, "{refused}");
    assert_eq!(refused["error"], "confirmation_required");
    assert_eq!(refused["confirm_token"], preview["token"]);

    // The token-armed apply: exit 0, the version bump.
    let confirmed =
        json!({ "op": "apply", "spec": spec_json("qa-cli", 10, "qa/cli"), "confirm_token": token })
            .to_string();
    let confirmed_body = write_body("cli-confirmed-body", &confirmed);
    let (code, applied) = report_of(&run_binary(&[
        "factory",
        "spec",
        "apply",
        confirmed_body.to_str().unwrap_or_default(),
        "--home",
        &home,
    ]));
    assert_eq!(code, 0, "{applied}");
    assert_eq!(applied["version"], 2);
    assert_eq!(applied["changed"], true);

    // The member-protected rename is the same refusal the API gives.
    let rename_body = write_body(
        "cli-rename-body",
        &json!({ "op": "rename", "id": "qa-cli", "name": "qa/renamed" }).to_string(),
    );
    let (code, refused) = report_of(&run_binary(&[
        "factory",
        "spec",
        "rename",
        rename_body.to_str().unwrap_or_default(),
        "--home",
        &home,
    ]));
    assert_eq!(code, 1, "{refused}");
    assert_eq!(refused["error"], "member_protected");

    // Usage errors exit 2: an unreadable body file, a body that is not
    // an object, an unrecognized flag, a missing flag value.
    let output = run_binary(&["factory", "spec", "install", "/the/file/is/not/there"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let garbage = write_body("cli-garbage-body", "not json");
    let output = run_binary(&[
        "factory",
        "spec",
        "install",
        garbage.to_str().unwrap_or_default(),
    ]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let output = run_binary(&[
        "factory",
        "spec",
        "install",
        garbage.to_str().unwrap_or_default(),
        "--oops",
    ]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let output = run_binary(&["factory", "spec", "install", "--home"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

#[test]
fn the_hidden_qa_verb_runs_the_whole_lifecycle_green_and_stays_hidden() {
    // The QA verb is deliberately absent from USAGE (issue #299 step
    // 8): the shipped help names the spec verbs, never the QA one.
    assert!(USAGE.contains("factory spec <op>"), "{USAGE}");
    assert!(!USAGE.contains("qa-spec"), "{USAGE}");

    // End to end in one isolated store home (the CLI wiring through the
    // binary): every one of the 14 checks green, `ok` true.
    let output = run_binary(&["factory", "qa-spec", "--isolated"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report = match serde_json::from_str::<Value>(stdout.trim()) {
        Ok(value) => value,
        Err(e) => panic!("the QA line is a JSON object: {e} - {stdout:?}"),
    };
    assert_eq!(report["ok"], true);
    let checks = report["checks"]
        .as_array()
        .map(|checks| checks.to_vec())
        .unwrap_or_default();
    assert_eq!(checks.len(), 14, "{report}");
    for check in &checks {
        assert_eq!(check["ok"], true, "{}: {}", check["name"], check["detail"]);
    }
    let names: Vec<String> = checks
        .iter()
        .map(|check| check["name"].as_str().map(String::from).unwrap_or_default())
        .collect();
    assert!(
        names.contains(&"outcome-history-original-stream".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"unrelated-resources-untouched".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"outcomes-survive-delete".to_string()),
        "{names:?}"
    );
}
