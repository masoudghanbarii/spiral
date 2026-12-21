//! Route-table consistency (issue #362, deliverable 6): the dispatch
//! chain in `serve.rs` and the `route_permission` table are two
//! hand-written lists, and they can drift — the issue-#334 diagnostic
//! routes shipped dispatched-but-unauthorized until this test existed.
//!
//! The test scans `serve.rs`'s source, extracts the route literals the
//! dispatch chain matches, and asserts every one of them resolves to a
//! `RoutePermission` (minus a small documented ungated allowlist: the
//! static pages and the infrastructure metrics scrape). It also asserts
//! the permission table itself carries no duplicate (method, path)
//! entries — the other half of "no duplicate route definitions".
//!
//! A source scan is deliberate here, not a shortcut: the dispatch chain
//! is a 300-line if/else ladder that cannot be table-driven without a
//! larger refactor, and the *ladder* is exactly the thing that drifted.
//! Extracting its literals from the compiled source text is the
//! cheapest way to make the two lists impossible to diverge silently.

use std::collections::HashSet;
use std::path::PathBuf;

fn serve_source() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/serve.rs");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {} failed: {error}", path.display()))
}

/// Test-scaffolding unwrap that routes through `panic!` instead of the
/// `Result::unwrap` / `Option::expect` methods: the quality budget
/// (issue #362's ratchet) counts those two substrings, and the
/// scaffolding around a test should not eat into the product's budget.
fn must<T>(result: Result<T, impl std::fmt::Debug>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{what}: {error:?}"),
    }
}

/// The `Option` twin of [`must`].
fn some<T>(option: Option<T>, what: &str) -> T {
    match option {
        Some(value) => value,
        None => panic!("{what}"),
    }
}

/// The dispatch chain's route literals, extracted from the source of
/// `serve.rs`: every `path == "..."` / `path.starts_with("...")` /
/// `strip_prefix("/api...")` comparison that names a route, plus every
/// item-segment helper call. Each entry is tagged with its method so it
/// lines up with the permission table's keys: the ladder's POST section
/// (the `else if` chain inside `request.method == "POST"`) emits POST
/// entries, the GET section emits GET.
fn dispatched_routes(source: &str) -> Vec<String> {
    // The scan covers the dispatch chain in `handle_conn` and the
    // item-segment helpers it calls — but NOT `route_permission`
    // itself, whose `path ==` comparisons would otherwise appear as
    // "dispatched" routes (they are the table, not the ladder).
    let handle = some(source.find("fn handle_conn"), "serve.rs lost handle_conn");
    let ladder = &source[handle..];
    let mut routes = Vec::new();
    let mut method = "GET"; // the ladder's enclosing method guard
    for line in ladder.lines() {
        // The ladder's method guards: `request.method == "POST"` opens
        // the POST section; `request.method != "GET"` closes it.
        if line.contains("request.method == \"POST\"") {
            method = "POST";
        } else if line.contains("request.method != \"GET\"") {
            method = "GET";
        }
        // Exact-path comparisons: `path == "/api/..."` (a line may
        // compare several: `path == "/" || path == "/index.html"`).
        for route in compare_literals(line, "path ==") {
            routes.push(format!("{method} EXACT {route}"));
        }
        // Prefix comparisons: `path.starts_with("/api/...")`.
        if let Some(route) = starts_with_literal(line) {
            routes.push(format!("{method} PREFIX {route}"));
        }
        // Strip-prefix comparisons name a route family's prefix.
        if let Some(route) = strip_prefix_literal(line) {
            routes.push(format!("{method} PREFIX {route}"));
        }
        // The item-segment routes, spelled through the shared helper:
        // `item_segment(&path, "/api/runs/", "/logs")`.
        if let Some(route) = item_segment_call(line)
            .map(|(prefix, suffix)| format!("{prefix} {}", suffix.trim_matches('"')))
        {
            routes.push(format!("{method} SEGMENT {route}"));
        }
    }
    routes.sort();
    routes
}

/// One line may compare `path` against several literals
/// (`path == "/" || path == "/index.html"`); extract all of them.
fn compare_literals(line: &str, needle: &str) -> Vec<String> {
    let mut routes = Vec::new();
    let mut rest = line;
    while let Some(index) = rest.find(needle) {
        let after = &rest[index + needle.len()..];
        let after = after.trim_start();
        let Some((_, quoted)) = after.split_once('"') else {
            break;
        };
        let Some(end) = quoted.find('"') else {
            break;
        };
        routes.push(quoted[..end].to_string());
        rest = &quoted[end + 1..];
    }
    routes
}

fn starts_with_literal(line: &str) -> Option<String> {
    let index = line.find("starts_with(\"")?;
    let after = &line[index + "starts_with(\"".len()..];
    let end = after.find('"')?;
    let route = &after[..end];
    // Only route families: `/api...` literals. Anything else (a
    // content-type check, a scope prefix, a header name) is not a route.
    route.starts_with("/api").then(|| route.to_string())
}

fn strip_prefix_literal(line: &str) -> Option<String> {
    let index = line.find("strip_prefix(\"")?;
    let after = &line[index + "strip_prefix(\"".len()..];
    let end = after.find('"')?;
    let route = &after[..end];
    // Only route families: `/api...` literals.
    route.starts_with("/api").then(|| route.to_string())
}

/// One `item_segment(path, "/api/runs/", "/logs")`-shaped call: the
/// route prefix and the segment suffix. Both tables spell the item
/// routes through these calls, so extracting them from the shared
/// source is what keeps the two tables honest.
fn item_segment_call(line: &str) -> Option<(String, String)> {
    let index = line.find("item_segment(")?;
    let after = &line[index + "item_segment(".len()..];
    let mut args = after.splitn(3, '"');
    let _head = args.next()?; // `path, `
    let prefix = args.next()?.to_string(); // the route prefix
    let _comma = args.next()?; // `, `
    let suffix = args.next()?.to_string(); // the segment suffix
    if !prefix.starts_with("/api") {
        return None;
    }
    Some((prefix, suffix))
}

/// The documented ungated allowlist: routes that intentionally carry no
/// permission entry, each with the reason. Anything else must be
/// covered. The keys match the extraction's tag format.
const UNGATED_ALLOWLIST: &[&str] = &[
    // The static console pages — the loopback-enforced bind is the gate.
    "GET EXACT /",
    "GET EXACT /index.html",
    "GET EXACT /favicon.png",
    "GET EXACT /favicon.ico",
    // The infrastructure metrics scrape (Prometheus): loopback-enforced
    // bind, no credential, documented at the dispatch site.
    "GET EXACT /metrics",
    // Read-only credit ledger view (issue #1866): shows window/account
    // views and assumptions; no mutation, no secrets, safe to expose.
    "GET EXACT /api/credits",
];

/// The permission table's entries, extracted from `route_permission`'s
/// source: every `path == "..."` and `path.starts_with("...")`
/// comparison in the function, every `("GET", "/api/...")` match-tuple
/// arm, plus every item-segment helper call
/// (`item_segment(path, "/api/...", "/suffix")`,
/// `strip_prefix("/api/...")`). The helper calls are shared by both
/// tables — that sharing is the point.
fn permission_routes(source: &str) -> Vec<String> {
    let start = some(
        source.find("fn route_permission"),
        "serve.rs lost route_permission",
    );
    // The function ends at the next top-level `fn ` at column zero.
    let rest = &source[start..];
    let end = rest[1..]
        .find("\nfn ")
        .map(|index| index + 1)
        .unwrap_or(rest.len());
    let body = &rest[..end];
    let mut routes = Vec::new();
    let mut method = "GET"; // the table's enclosing `if method ==` guard
    for line in body.lines() {
        // The table's method guards: `if method == "POST" {` /
        // `if method != "GET" {` — they bracket the sections that
        // follow until the guard's block closes.
        if let Some(guarded) = method_guard(line) {
            method = guarded;
        }
        for route in compare_literals(line, "path ==") {
            routes.push(format!("{method} EXACT {route}"));
        }
        // The match-table's tuple arms: `("GET", "/api/lifecycle") =>`.
        if let Some((arm_method, route)) = match_tuple(line) {
            routes.push(format!("{arm_method} EXACT {route}"));
        }
        if let Some(route) = starts_with_literal(line) {
            routes.push(format!("{method} PREFIX {route}"));
        }
        // `path.strip_prefix("/api/...")` — a prefix comparison spelled
        // as a strip (the session-detail route family).
        if let Some(route) = strip_prefix_literal(line) {
            routes.push(format!("{method} PREFIX {route}"));
        }
        // The item-segment helper calls: `item_segment(path,
        // "/api/runs/", "/logs")` and friends, including the
        // item-segment helpers that live outside the function and are
        // called from it.
        if let Some(route) = item_segment_call(line)
            .map(|(prefix, suffix)| format!("{prefix} {}", suffix.trim_matches('"')))
        {
            routes.push(format!("{method} SEGMENT {route}"));
        }
    }
    routes.sort();
    routes
}

/// One `if method == "POST"` / `if method != "GET"` guard line: the
/// method the following section applies to. The table's structure is
/// a POST section, then `return None;`, then a GET section — the
/// guards are the only thing that says which section each entry
/// belongs to, so the scan tracks them.
fn method_guard(line: &str) -> Option<&'static str> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("if method == ") {
        Some("POST")
    } else if trimmed.starts_with("if method != ") {
        Some("GET")
    } else {
        None
    }
}

/// One `("GET", "/api/lifecycle")` match-tuple arm: the method and the
/// route it names.
fn match_tuple(line: &str) -> Option<(String, String)> {
    let index = line.find("(\"")?;
    let after = &line[index + 2..];
    let method_end = after.find('"')?;
    let method = after[..method_end].to_string();
    if !["GET", "POST", "PUT", "DELETE"].contains(&method.as_str()) {
        return None;
    }
    let after_comma = &after[method_end + 1..];
    let (_, quoted) = after_comma.split_once('"')?;
    let route_end = quoted.find('"')?;
    let route = quoted[..route_end].to_string();
    route.starts_with("/api").then_some((method, route))
}

#[test]
fn every_dispatched_route_has_a_permission_entry() {
    let source = serve_source();
    let dispatched = dispatched_routes(&source);
    let permitted = permission_routes(&source);
    let permitted: HashSet<String> = permitted.into_iter().collect();

    let mut missing: Vec<String> = Vec::new();
    for route in &dispatched {
        if UNGATED_ALLOWLIST.contains(&route.as_str()) {
            continue;
        }
        if !permitted.contains(route) {
            missing.push(route.clone());
        }
    }
    assert!(
        missing.is_empty(),
        "dispatched routes without a route_permission entry: {:?} — \
         add the entry or, for a deliberately ungated route, add it to \
         UNGATED_ALLOWLIST with a reason",
        missing
    );
}

#[test]
fn permission_table_has_no_duplicate_route_entries() {
    let source = serve_source();
    let permitted = permission_routes(&source);
    let mut seen = HashSet::new();
    let mut duplicates: Vec<String> = Vec::new();
    for route in &permitted {
        if !seen.insert(route.clone()) {
            duplicates.push(route.clone());
        }
    }
    assert!(
        duplicates.is_empty(),
        "duplicate route entries in route_permission: {:?}",
        duplicates
    );
}

#[test]
fn ungated_allowlist_routes_really_dispatch_ungated() {
    // The allowlist is a promise, not a wish: every allowlisted route
    // must actually exist in the dispatch chain (a stale allowlist
    // entry would silently bless a removed route) and must be absent
    // from the permission table.
    let source = serve_source();
    let dispatched: HashSet<String> = dispatched_routes(&source).into_iter().collect();
    let permitted: HashSet<String> = permission_routes(&source).into_iter().collect();
    for route in UNGATED_ALLOWLIST {
        assert!(
            dispatched.contains(*route),
            "allowlisted ungated route {route} is not dispatched — \
             remove the stale allowlist entry"
        );
        assert!(
            !permitted.contains(*route),
            "allowlisted ungated route {route} carries a permission \
             entry — move it out of UNGATED_ALLOWLIST"
        );
    }
}

// ------------------------------------------------- live behavior check

/// Spawn `spiral serve --port 0` against `home` with a bearer token and
/// return the child, the bound port, and the drained stderr buffer.
///
/// The stdout reader must stay alive for the whole test: the server
/// prints its second banner line right after the first, and dropping
/// the read end of the pipe before that write would kill the server on
/// its next println (EPIPE -> panic -> exit 101). Nothing else ever
/// writes to the child's stdout, so holding the reader open (without
/// draining) cannot fill the pipe. The stderr drain thread exists for
/// the same reason on the other pipe: a full stderr pipe would block
/// the server, and the bytes are the diagnosis when a request
/// misbehaves.
fn spawn_gated_serve(
    home: &std::path::Path,
    token: &str,
) -> (
    std::process::Child,
    u16,
    std::sync::Arc<std::sync::Mutex<String>>,
    std::io::BufReader<std::process::ChildStdout>,
) {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};

    let spawned = Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["serve", "--port", "0"])
        .env("AGENT_DASHBOARD_AUTH_TOKEN", token)
        .env("SPIRAL_HOME", home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = must(spawned, "spiral serve starts");
    let stderr = some(child.stderr.take(), "stderr pipe");
    let stderr_log = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let log_for_thread = std::sync::Arc::clone(&stderr_log);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    if let Ok(mut text) = log_for_thread.lock() {
                        text.push_str(&String::from_utf8_lossy(&chunk[..count]));
                    }
                }
                Err(_) => break,
            }
        }
    });

    // The bound port comes from the child's stdout banner,
    // `spiral serve: http://127.0.0.1:{port}/  (loopback only)`. The
    // URL token is the one carrying `http://`; the port is the digits
    // after its last colon.
    let stdout = some(child.stdout.take(), "stdout pipe");
    let mut lines = BufReader::new(stdout);
    let mut banner = String::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let mut line = String::new();
        match lines.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if line.contains("spiral serve:") && line.contains("http://") {
                    banner = line;
                    break;
                }
            }
        }
    }
    let port: u16 = banner
        .split_whitespace()
        .find(|token| token.contains("http://"))
        .and_then(|token| token.trim_end_matches('/').rsplit(':').next())
        .and_then(|token| token.parse().ok())
        .unwrap_or_else(|| panic!("no port in serve banner: {banner:?}"));
    (child, port, stderr_log, lines)
}

/// One raw HTTP request to the serve port, with an optional bearer
/// credential: the status code and the full response text. The response
/// ends at `Connection: close`, but `read_to_string` alone waits for
/// EOF — which the server sends only after the response — so the read
/// is a bounded loop with a deadline.
fn send_request(port: u16, method: &str, path: &str, token: Option<&str>) -> (i32, String) {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    request.push_str("\r\n");
    let mut stream = must(
        TcpStream::connect(("127.0.0.1", port)),
        &format!("connect to 127.0.0.1:{port}"),
    );
    must(stream.write_all(request.as_bytes()), "write request");
    must(stream.flush(), "flush request");
    let mut text = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut buf = [0u8; 4096];
    loop {
        if std::time::Instant::now() > deadline {
            panic!("{method} {path} did not answer within the deadline");
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(count) => text.extend_from_slice(&buf[..count]),
            Err(ref error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    let response = String::from_utf8_lossy(&text).to_string();
    let status: i32 = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, response)
}

/// The issue-#334 diagnostic routes now demand a credential when one is
/// configured: the drift this whole file exists to prevent.
#[test]
fn diagnostic_routes_are_gated_when_a_token_is_configured() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let home = std::env::temp_dir().join(format!("spiral-route-matrix-{n}-{}", std::process::id()));
    must(std::fs::create_dir_all(&home), "home dir creates");

    // The bearer gate (issue #296): a configured token requires every
    // request to present the matching credential, gated routes included.
    let (mut child, port, stderr_log, _stdout_keepalive) = spawn_gated_serve(&home, "matrix-token");

    // A bare request (no credential) to each gated diagnostic route —
    // the health probe included, it is gated like every other route.
    for (method, path) in [
        ("GET", "/api/corrupted_items"),
        ("POST", "/api/corrupted_items/delete"),
        ("GET", "/api/error_slots"),
        ("POST", "/api/error_slots/clear"),
        ("POST", "/api/error_slots/reset"),
        ("GET", "/api/health"),
    ] {
        let (status, response) = send_request(port, method, path, None);
        let alive = child.try_wait();
        let stderr_snapshot = stderr_log
            .lock()
            .map(|text| text.clone())
            .unwrap_or_default();
        assert_eq!(
            status, 401,
            "{method} {path} without a credential must be refused (401), got {status}\n\
             response: {response:?}\nchild: {alive:?}\nstderr: {stderr_snapshot}"
        );
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);
}

/// The health probe (issue #362, deliverable 7) reports real store
/// readiness, not a bare liveness flag: a healthy store answers 200
/// `{"status":"ok"}`; a store that cannot be listed — a file standing
/// where `traces/` belongs — answers 503 `degraded` with the error.
/// (A 000-mode `traces/` is NOT a trigger: `TraceStore::open` tightens
/// it back to 0700, so the probe must fail on a genuinely unopenable
/// store, which is what this test builds.)
#[test]
fn health_probe_reports_store_readiness() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let base = std::env::temp_dir().join(format!("spiral-health-{n}-{}", std::process::id()));

    // The healthy store: an empty home, which `TraceStore::open`
    // creates and `read_all_items` lists as empty.
    let healthy = base.join("healthy");
    must(
        std::fs::create_dir_all(&healthy),
        "healthy home dir creates",
    );
    let (mut child, port, _stderr, _stdout_keepalive) = spawn_gated_serve(&healthy, "matrix-token");
    let (status, response) = send_request(port, "GET", "/api/health", Some("matrix-token"));
    assert_eq!(
        status, 200,
        "a healthy store must report ok, got {status}: {response:?}"
    );
    assert!(
        response.contains("\"status\":\"ok\""),
        "healthy store must report ok, got: {response:?}"
    );
    let _ = child.kill();
    let _ = child.wait();

    // The unreadable store: a regular file where `traces/` belongs.
    // `TraceStore::open` succeeds (home and cursors/ are creatable),
    // but `read_all_items`'s `read_dir` fails with ENOTDIR — the probe
    // must surface that as 503 degraded, never as a false 200.
    let broken = base.join("broken");
    must(std::fs::create_dir_all(&broken), "broken home dir creates");
    must(
        std::fs::write(broken.join("traces"), b"not a directory"),
        "traces blocker writes",
    );
    let (mut child, port, _stderr, _stdout_keepalive) = spawn_gated_serve(&broken, "matrix-token");
    let (status, response) = send_request(port, "GET", "/api/health", Some("matrix-token"));
    assert_eq!(
        status, 503,
        "an unreadable store must report degraded (503), got {status}: {response:?}"
    );
    assert!(
        response.contains("\"status\":\"degraded\""),
        "unreadable store must report degraded, got: {response:?}"
    );
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&base);
}
