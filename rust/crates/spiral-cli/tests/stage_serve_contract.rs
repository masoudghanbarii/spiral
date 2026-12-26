//! Stage-action JSON API and MCP tool-surface contract tests (issue
//! #188): the write route's permission, the POST contract over a live
//! loopback server - 200 moved (persisted), 400 bad body / same-stage,
//! 409 the held state lock, 429 the cooldown, 403 the mode gate, 403
//! the cross-scope caller, 500 the factory-unavailable posture, the
//! 413 cap - and the MCP-style surface: `tools/list` generated from the
//! one catalog (a raw merge named on no tool), `tools/call` for the
//! move and the guarded merge, the JSON-RPC error codes for unknown
//! methods and bad arguments, and the notification's empty 204.
//!
//! The factory-on behavior needs a loadable `factory/factory.toml` at
//! the serve root (`spiral serve`'s cwd, `stage_policy`), so those
//! tests run the binary as a child process in a prepared root
//! (`--port 0`, the startup line carries the port); everything else
//! drives the in-process harness `server_contract.rs` uses.

use spiral_cli::serve::{route_permission, AgentDashboard, Options, DASHBOARD_SCOPES};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::stage_action as sa;
use spiral_store::trace::TraceStore;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

// ------------------------------------------------------------- the harness

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-stage-serve-{}-{}-{label}",
        std::process::id(),
        id
    ))
}

fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).unwrap()
}

/// The committed checkout: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// The committed factory's text with the stage mode substituted.
fn factory_text(stage: &str) -> String {
    let text =
        std::fs::read_to_string(repo_root().join("factory/factory.toml")).expect("factory reads");
    text.replacen("stage = \"on\"", &format!("stage = \"{stage}\""), 1)
}

/// A prepared serve root: the committed factory and invariants files,
/// with the stage mode substituted (`load_factory` needs both).
fn prepared_root(label: &str, stage: &str) -> PathBuf {
    let root = unique(label);
    std::fs::create_dir_all(root.join("factory")).unwrap();
    std::fs::write(root.join("factory/factory.toml"), factory_text(stage)).unwrap();
    std::fs::copy(
        repo_root().join("factory/invariants.toml"),
        root.join("factory/invariants.toml"),
    )
    .unwrap_or_else(|e| panic!("the invariants copy: {e}"));
    root
}

/// One seeded `queued` fact written through the store API.
fn seed_queued(home: &std::path::Path, it: &ItemRef, run: u64, ts: &str) {
    let store = TraceStore::open(home).unwrap();
    store
        .append(&Span::new(
            span_id("github", &format!("seed-{run}-{ts}")),
            ts.to_string(),
            Some(it.clone()),
            Some(run),
            Stage::Intake,
            "queued",
            "github",
            "stage-serve-tests",
            serde_json::Map::new(),
        ))
        .unwrap();
}

/// One seeded `run_started` fact (the fold answers building, the item's
/// active run is this run).
fn seed_started(home: &std::path::Path, it: &ItemRef, run: u64, ts: &str) {
    let store = TraceStore::open(home).unwrap();
    store
        .append(&Span::new(
            span_id("github", &format!("seed-run-{run}-{ts}")),
            ts.to_string(),
            Some(it.clone()),
            Some(run),
            Stage::Intake,
            "run_started",
            "github",
            "stage-serve-tests",
            serde_json::Map::new(),
        ))
        .unwrap();
}

/// One seeded `stage_moved` fact (the cooldown test's earlier move).
fn seed_move(home: &std::path::Path, it: &ItemRef, to: &str, ts: &str) {
    let mut attrs = serde_json::Map::new();
    attrs.insert(sa::TO_ATTR.into(), serde_json::json!(to));
    let store = TraceStore::open(home).unwrap();
    store
        .append(&Span::new(
            span_id("spiral", &format!("seed-move-{to}-{ts}")),
            ts.to_string(),
            Some(it.clone()),
            Some(1),
            Stage::Build,
            sa::STAGE_MOVED_KIND,
            "spiral",
            "stage-serve-tests",
            attrs,
        ))
        .unwrap();
}

/// The active-run lock file's escaped name (the store's spelling: the
/// item's `/` and `#` both escaped).
fn lock_name(it: &ItemRef, run: u64) -> String {
    format!("{it}+{run}.lock")
        .replace('/', "%2F")
        .replace('#', "%23")
}

// ------------------------------------------------- the loopback subprocess

type StdioPipe = std::process::ChildStdout;

/// A live `spiral serve` child in a prepared root; killed on drop.
struct Server {
    child: Child,
    port: u16,
    stderr_log: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    // The announce side's pipe, kept open for the server's whole life:
    // the startup writes two lines (issue #209's observability boot) and
    // a closed reader turns the second println into a broken-pipe panic
    // that kills the child.
    _stdout_keep: StdioPipe,
}

impl Server {
    fn start(root: &std::path::Path, home: &std::path::Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_spiral"))
            .args(["serve", "--port", "0"])
            .current_dir(root)
            .env("SPIRAL_HOME", home)
            .env_remove("AGENT_DASHBOARD_PORT")
            .env_remove("AGENT_DASHBOARD_BIND")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the spiral binary spawns");
        let stderr_pipe = child.stderr.take().expect("piped stderr");
        let stderr_log: std::sync::Arc<std::sync::Mutex<Vec<u8>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log_keep: std::sync::Arc<std::sync::Mutex<Vec<u8>>> =
            std::sync::Arc::clone(&stderr_log);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut reader = stderr_pipe;
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => log_keep.lock().unwrap().extend_from_slice(&chunk[..n]),
                }
            }
        });
        let stdout = child.stdout.take().expect("piped stdout");
        let started = Instant::now();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let port = loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => panic!("the server closed before announcing a port"),
                Ok(_) => {}
                Err(e) => panic!("the server's startup line did not read: {e}"),
            }
            // The startup line announces the bound port.
            if let Some(text) = line
                .strip_prefix("spiral serve: http://127.0.0.1:")
                .map(|rest| rest.split('/').next().unwrap_or("").to_string())
            {
                if let Ok(port) = text.parse::<u16>() {
                    break port;
                }
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the server never announced its port: {line:?}"
            );
        };
        // The announce reader's pipe stays with the server: `into_inner`
        // lifts the child's stdout back out of the BufReader without
        // closing it (the boot writes a second line after this returns).
        let keep_stdout = reader.into_inner();
        Server {
            child,
            port,
            stderr_log,
            _stdout_keep: keep_stdout,
        }
    }

    /// One POST round-trip with a scope presentation.
    fn post(
        &self,
        path: &str,
        body: serde_json::Value,
        scopes: &[&str],
    ) -> (u16, serde_json::Value) {
        let mut headers = String::new();
        for scope in scopes {
            headers.push_str(&format!("X-Spiral-Scopes: {scope}\r\n"));
        }
        post_json(self.port, path, &body.to_string().into_bytes(), &headers)
    }

    /// One raw round-trip: a POST of the body (the head carries the
    /// declared length; the 413 case is the over-cap body).
    fn raw(&self, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let head = format!(
            "POST {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        // The server may answer before the body is fully sent (the cap
        // refuses on the declared length); every write is advisory.
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let split = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(buf.len());
        let head = String::from_utf8_lossy(&buf[..split]).to_string();
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, buf[buf.len().min(split + 4)..].to_vec())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
        let log = self.stderr_log.lock().unwrap();
        if !log.is_empty() {
            eprintln!(
                "[child {} stderr] {}",
                self.port,
                String::from_utf8_lossy(&log)
            );
        }
    }
}

/// One POST round-trip with extra request headers.
fn post_json(port: u16, path: &str, body: &[u8], extra_scopes: &str) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_scopes}\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap_or_default();
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let head = String::from_utf8_lossy(&buf[..split]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if buf.len() <= split + 4 {
        return (status, serde_json::Value::Null);
    }
    (
        status,
        serde_json::from_slice(&buf[split + 4..]).expect("a JSON body"),
    )
}

// ------------------------------------------------------- route permissions

/// Both stage routes are the one write resource (`stage`), item-less -
/// the body names the item, the same shape the reviews route chose,
/// and every other method stays un-routed.
#[test]
fn the_stage_routes_are_the_stage_write_resource() {
    for path in ["/api/stage_action", "/api/mcp"] {
        let permission = route_permission("POST", path, "").expect("a POST permission");
        assert_eq!(permission.action, "write");
        assert_eq!(permission.resource, "stage");
        assert_eq!(permission.item, None);
    }
    assert!(route_permission("GET", "/api/stage_action", "").is_none());
    assert!(route_permission("PATCH", "/api/stage_action", "").is_none());
    // The route's write scope is a presented credential's vocabulary.
    assert!(DASHBOARD_SCOPES.contains(&"write:stage"));
}

// --------------------------------------------------- the live-move contract

/// A queued item's active run moves over the live server: 200 with the
/// moved payload (from, to, hooks, span), and the store under
/// SPIRAL_HOME carries the move - the fold answers the new stage, the
/// span's attrs record the reason. A bare repeat is the same-stage
/// no-op refusal (400) and appends nothing.
#[test]
fn a_move_over_the_api_hands_off_and_persists() {
    let root = prepared_root("live-move", "on");
    let home = unique("live-move-home");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    let server = Server::start(&root, &home);

    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1,
                           "reason": "ready for verify"}),
        &[],
    );
    assert_eq!(status, 200, "the move lands: {payload}");
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["result"], serde_json::json!("moved"));
    assert_eq!(payload["item"], serde_json::json!(it.to_string()));
    assert_eq!(payload["from"], serde_json::json!("building"));
    assert_eq!(payload["to"], serde_json::json!("verifying"));
    assert_eq!(payload["run"], serde_json::json!(1));
    let hooks = payload["hooks"].as_array().expect("the hooks list");
    assert_eq!(hooks[0], serde_json::json!("leave:builder_started"));
    assert_eq!(hooks[1], serde_json::json!("enter:verify_requested"));

    // The store carries it: the fold answers verifying, one move span
    // with the reason recorded, the payload's span the appended one.
    let trace = TraceStore::open(&home).unwrap().read_item(&it);
    assert_eq!(
        spiral_core::state::fold(&trace.spans).state,
        Some(spiral_core::state::ItemState::Verifying)
    );
    let moves: Vec<&Span> = trace
        .spans
        .iter()
        .filter(|span| span.kind == sa::STAGE_MOVED_KIND)
        .collect();
    assert_eq!(moves.len(), 1);
    assert_eq!(payload["span"], serde_json::json!(moves[0].id));
    assert_eq!(
        moves[0]
            .attrs
            .get(sa::REASON_ATTR)
            .and_then(serde_json::Value::as_str),
        Some("ready for verify")
    );

    // A repeat without any update field is the same-stage no-op: the
    // 400, nothing new appended.
    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1}),
        &[],
    );
    assert_eq!(status, 400, "a no-op move refuses: {payload}");
    assert_eq!(payload["error"], serde_json::json!("same_stage"));
    let trace = TraceStore::open(&home).unwrap().read_item(&it);
    assert_eq!(
        trace
            .spans
            .iter()
            .filter(|span| span.kind == sa::STAGE_MOVED_KIND)
            .count(),
        1
    );
}

/// The body contract, refused before anything is touched: a non-object
/// body, a missing item, an unspellable item, a missing or unknown
/// `to`, a missing or non-integer run, and a non-string reason - the
/// typed errors, zero spans appended.
#[test]
fn the_stage_body_contract_refuses_before_anything_touches() {
    let root = prepared_root("body", "on");
    let home = unique("body-home");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    let server = Server::start(&root, &home);
    let before = TraceStore::open(&home).unwrap().read_item(&it).spans;

    // A non-object body.
    let (status, payload) = server.post("/api/stage_action", serde_json::json!([1, 2]), &[]);
    assert_eq!(status, 400, "{payload}");
    assert_eq!(payload["error"], serde_json::json!("bad_body"));
    // The field contracts, each refused with its typed error.
    for (body, expected_status, expected) in [
        (
            serde_json::json!({"to": "verifying", "run": 1}),
            400,
            "bad_body",
        ), // no item
        (
            serde_json::json!({"item": "not an item", "to": "verifying", "run": 1}),
            // issue #282: a malformed item reference is the classified
            // not-found, never a plain 400.
            404,
            "invalid_key",
        ),
        (
            serde_json::json!({"item": it.to_string(), "run": 1}),
            400,
            "bad_body",
        ), // no `to`
        (
            serde_json::json!({"item": it.to_string(), "to": "raw_merge", "run": 1}),
            400,
            "unknown_stage",
        ),
        (
            serde_json::json!({"item": it.to_string(), "to": "verifying"}),
            400,
            "bad_body",
        ), // no run
        (
            serde_json::json!({"item": it.to_string(), "to": "verifying", "run": "one"}),
            400,
            "bad_body",
        ),
        (
            serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1,
                               "reason": 5}),
            400,
            "bad_body",
        ),
    ] {
        let (status, payload) = server.post("/api/stage_action", body, &[]);
        assert_eq!(status, expected_status, "refused: {payload}");
        assert_eq!(payload["ok"], serde_json::json!(false));
        assert_eq!(payload["error"], serde_json::json!(expected));
    }
    // The store: untouched all along.
    assert_eq!(
        TraceStore::open(&home).unwrap().read_item(&it).spans,
        before
    );
}

/// The held state lock is the live 409 (the NOWAIT conflict, never a
/// wait): the test holds the item's active-run lock file the way a
/// concurrent mover holds it, the POST answers 409 conflict within
/// moments, and the store is untouched.
#[test]
fn a_held_state_lock_is_the_live_409() {
    let root = prepared_root("409", "on");
    let home = unique("409-home");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    let server = Server::start(&root, &home);
    let before = TraceStore::open(&home).unwrap().read_item(&it).spans;

    let lock_dir = home.join("state-locks");
    std::fs::create_dir_all(&lock_dir).unwrap();
    let held = std::fs::File::options()
        .create(true)
        .append(true)
        .open(lock_dir.join(lock_name(&it, 1)))
        .unwrap();
    held.try_lock().expect("the test takes the lock first");
    let started = Instant::now();
    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1}),
        &[],
    );
    let elapsed = started.elapsed();
    assert_eq!(status, 409, "the conflict is the 409: {payload}");
    assert_eq!(payload["error"], serde_json::json!("conflict"));
    assert!(
        elapsed < Duration::from_secs(5),
        "the NOWAIT policy never waits: {elapsed:?}"
    );
    assert_eq!(
        TraceStore::open(&home).unwrap().read_item(&it).spans,
        before
    );
}

/// The per-item cooldown is the live 429: a move long after the last
/// one lands (the seeded move is a year old), and a second advance
/// inside the budget refuses with the admission error.
#[test]
fn the_cooldown_is_the_live_429() {
    let root = prepared_root("429", "on");
    let home = unique("429-home");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    // A year-old move: the budget (the factory's default, minutes) is
    // long past, the move lands.
    seed_move(&home, &it, "building", "2026-01-01T10:00:00Z");
    let server = Server::start(&root, &home);

    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1,
                           "reason": "past the budget"}),
        &[],
    );
    assert_eq!(
        status, 200,
        "a move long after the last one lands: {payload}"
    );
    assert_eq!(payload["result"], serde_json::json!("moved"));

    // A second advance inside the budget: the admission refusal.
    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "building", "run": 1}),
        &[],
    );
    assert_eq!(status, 429, "inside the cooldown: {payload}");
    assert_eq!(payload["error"], serde_json::json!("admission"));
}

/// The cross-scope caller is the live 403: a presented scope list with
/// a move scope that does not cover the item's repo - the typed
/// authority refusal, nothing appended; the covering presentation
/// moves.
#[test]
fn a_cross_scope_caller_is_the_live_403() {
    let root = prepared_root("scope", "on");
    let home = unique("scope-home");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    let server = Server::start(&root, &home);
    let before = TraceStore::open(&home).unwrap().read_item(&it).spans;

    // `write:stage` keeps the route open; the move scope refuses the
    // authority (a presented list never falls back to `move:*`).
    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1}),
        &["write:stage", "move:other/repo"],
    );
    assert_eq!(status, 403, "out of scope: {payload}");
    assert_eq!(payload["error"], serde_json::json!("scope"));
    assert_eq!(
        TraceStore::open(&home).unwrap().read_item(&it).spans,
        before
    );

    // The covering presentation moves.
    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1}),
        &["write:stage", "move:masoudghanbarii/spiral"],
    );
    assert_eq!(status, 200, "the covering caller moves: {payload}");
    assert_eq!(payload["result"], serde_json::json!("moved"));
}

/// A stale caller (a run behind the item's active run) is the live 403
/// with the typed `stale_run` refusal - the double-advance guard, all
/// the way out.
#[test]
fn a_stale_caller_is_the_live_403_stale_run() {
    let root = prepared_root("stale", "on");
    let home = unique("stale-home");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    seed_started(&home, &it, 2, "2026-01-01T10:02:00Z");
    let server = Server::start(&root, &home);
    let before = TraceStore::open(&home).unwrap().read_item(&it).spans;

    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1}),
        &[],
    );
    assert_eq!(status, 403, "run 1 is stale: {payload}");
    assert_eq!(payload["error"], serde_json::json!("stale_run"));
    assert_eq!(
        TraceStore::open(&home).unwrap().read_item(&it).spans,
        before
    );
}

/// The mode gate is the live 403: a factory with `[modes] stage = "off"`
/// refuses every move at the gate, nothing appended.
#[test]
fn the_mode_off_gate_is_the_live_403() {
    let root = prepared_root("mode-off", "off");
    let home = unique("mode-off-home");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    let server = Server::start(&root, &home);
    let before = TraceStore::open(&home).unwrap().read_item(&it).spans;

    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1}),
        &[],
    );
    assert_eq!(status, 403, "mode off refuses: {payload}");
    assert_eq!(payload["error"], serde_json::json!("mode_off"));
    assert_eq!(
        TraceStore::open(&home).unwrap().read_item(&it).spans,
        before
    );
}

/// The factory-unavailable posture (an in-process server in the test
/// crate's cwd, where no factory definition sits): the 500 with the
/// typed error - a stage move without a loadable factory is never
/// defaulted open.
#[test]
fn a_missing_factory_is_the_live_500() {
    let home = unique("no-factory-home");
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
        home: home.to_string_lossy().to_string(),
        factory_root: String::new(),
        requested_port: 0,
    };
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, payload) = post_json(
        port,
        "/api/stage_action",
        &serde_json::json!({"item": "masoudghanbarii/spiral#188",
                            "to": "verifying", "run": 1})
        .to_string()
        .into_bytes(),
        "",
    );
    assert_eq!(status, 500, "no factory, no move: {payload}");
    assert_eq!(payload["error"], serde_json::json!("factory_unavailable"));
}

/// The 413 cap: a declared body over the cap is refused whole, before
/// the body is read.
#[test]
fn an_oversized_stage_body_is_the_413() {
    let root = prepared_root("413", "on");
    let home = unique("413-home");
    let server = Server::start(&root, &home);
    let huge = vec![b'a'; spiral_cli::serve::RETRY_BODY_CAP + 1];
    let (status, _) = server.raw("/api/stage_action", &huge);
    assert_eq!(status, 413, "the oversized body is refused");
}

// --------------------------------------------------------------- MCP surface

/// The MCP `tools/list` answer is the one catalog: `stage_move` and the
/// guarded `merge`, schemas complete - and a raw merge named on no
/// tool, the raw operation on no service surface.
#[test]
fn the_mcp_tools_list_is_the_one_catalog() {
    let root = prepared_root("mcp-list", "on");
    let home = unique("mcp-list-home");
    let server = Server::start(&root, &home);

    let (status, payload) = server.post(
        "/api/mcp",
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        &[],
    );
    assert_eq!(status, 200, "{payload}");
    let tools = payload["result"]["tools"].as_array().expect("the tools");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, vec!["stage_move", "merge"]);
    assert!(!serde_json::to_string(&payload)
        .unwrap()
        .contains("raw_merge"));
    assert_eq!(
        tools[0]["inputSchema"]["required"],
        serde_json::json!(["item", "to", "run"])
    );
    assert_eq!(
        tools[1]["inputSchema"]["required"],
        serde_json::json!(["item", "run"])
    );
    // The document is exactly the catalog (the one construction).
    assert_eq!(sa::catalog().actions.len(), 2);
    assert_eq!(
        sa::catalog().actions[0].name,
        "stage_move",
        "the move tool leads the list"
    );
}

/// The MCP `tools/call` moves: `result.content[0].text` carries the
/// move payload (`isError` false), the store carries the span - and
/// the `merge` tool maps to `to: merged`, where a gate-less item
/// refuses through the same tool surface (`isError` true).
#[test]
fn the_mcp_tools_call_moves_and_refuses_the_unguarded_merge() {
    let root = prepared_root("mcp-call", "on");
    let home = unique("mcp-call-home");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    let server = Server::start(&root, &home);

    let (status, payload) = server.post(
        "/api/mcp",
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "stage_move",
                       "arguments": {"item": it.to_string(), "to": "verifying", "run": 1,
                                     "reason": "mcp handoff"}}}),
        &[],
    );
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["result"]["isError"], serde_json::json!(false));
    let text = payload["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    let moved: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(moved["result"], serde_json::json!("moved"));
    assert_eq!(moved["to"], serde_json::json!("verifying"));
    assert_eq!(
        moved["hooks"].as_array().unwrap()[1],
        serde_json::json!("enter:verify_requested")
    );
    let trace = TraceStore::open(&home).unwrap().read_item(&it);
    let view = spiral_core::state::fold(&trace.spans);
    assert_eq!(view.state, Some(spiral_core::state::ItemState::Verifying));

    // The merge tool maps to `to: merged`: with no passing verdict the
    // gate holds, the tool answers the refusal (`isError` true).
    let (status, payload) = server.post(
        "/api/mcp",
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "merge",
                       "arguments": {"item": it.to_string(), "run": 1}}}),
        &[],
    );
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["result"]["isError"], serde_json::json!(true));
    let text = payload["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    let refused: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(refused["ok"], serde_json::json!(false));
    assert_eq!(refused["error"], serde_json::json!("merge_gate"));
}

/// The JSON-RPC error shape: an unknown tool is the -32602 tool error
/// (HTTP 200), an unknown method the -32601 (HTTP 200), a missing
/// method the -32600 (HTTP 400), a tool call missing its `to` the
/// -32602, and a notification (no id) answers empty 204.
#[test]
fn the_mcp_error_shapes_follow_the_json_rpc_map() {
    let root = prepared_root("mcp-errors", "on");
    let home = unique("mcp-errors-home");
    let server = Server::start(&root, &home);

    // Unknown tool: the raw merge is on no tool, the error names the
    // catalog's carry.
    let (status, payload) = server.post(
        "/api/mcp",
        serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "raw_merge", "arguments": {}}}),
        &[],
    );
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["error"]["code"], serde_json::json!(-32602));
    assert!(payload["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no action outside the catalog is callable"));

    // Unknown method.
    let (status, payload) = server.post(
        "/api/mcp",
        serde_json::json!({"jsonrpc": "2.0", "id": 5, "method": "resources/list"}),
        &[],
    );
    assert_eq!(status, 200);
    assert_eq!(payload["error"]["code"], serde_json::json!(-32601));

    // A missing method: the 400.
    let (status, payload) = server.post(
        "/api/mcp",
        serde_json::json!({"jsonrpc": "2.0", "id": 6}),
        &[],
    );
    assert_eq!(status, 400);
    assert_eq!(payload["error"]["code"], serde_json::json!(-32600));

    // A tool call without `to`: the tool error, not a 400.
    let (status, payload) = server.post(
        "/api/mcp",
        serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "stage_move",
                       "arguments": {"item": "masoudghanbarii/spiral#188", "run": 1}}}),
        &[],
    );
    assert_eq!(status, 200, "{payload}");
    assert_eq!(payload["error"]["code"], serde_json::json!(-32602));

    // A notification (no id): 204, an empty body.
    let (status, _) = server.raw(
        "/api/mcp",
        br#"{"jsonrpc": "2.0", "method": "initialized"}"#,
    );
    assert_eq!(status, 204, "the notification answers 204");
}

/// The stage view facts ride the dashboard's work-items row too - the
/// fold state the board paints and the stage view print agree.
#[test]
fn a_move_over_the_api_shows_on_the_items_board() {
    let root = prepared_root("board", "on");
    let home = unique("board-home");
    let it = item("masoudghanbarii/spiral#188");
    seed_queued(&home, &it, 1, "2026-01-01T10:00:00Z");
    let server = Server::start(&root, &home);

    // The board answers the pre-move state.
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(
        stream,
        "GET /api/workitems HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap_or_default();
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let head = String::from_utf8_lossy(&buf[..split]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    assert_eq!(status, 200);
    let board: serde_json::Value = serde_json::from_slice(&buf[split + 4..]).unwrap();
    let text = serde_json::to_string(&board).unwrap();
    assert!(
        text.contains("queued"),
        "the seeded item paints its stage word: {text}"
    );

    // The move, then the board answers the new stage.
    let (status, payload) = server.post(
        "/api/stage_action",
        serde_json::json!({"item": it.to_string(), "to": "verifying", "run": 1,
                           "reason": "board check"}),
        &[],
    );
    assert_eq!(status, 200, "{payload}");
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    write!(
        stream,
        "GET /api/workitems HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap_or_default();
    let board: serde_json::Value =
        serde_json::from_slice(&buf[buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4..])
            .unwrap();
    let text = serde_json::to_string(&board).unwrap();
    assert!(
        text.contains("verifying"),
        "the board carries the moved stage word: {text}"
    );
}
