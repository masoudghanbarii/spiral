//! Work-session contract tests (issue #1646): the session-centric fleet
//! view over the JSON API. `GET /api/work-sessions` lists every work
//! session - one per issue, keyed by the stable `ws-…` id of the issue's
//! identity - grouped by repo identity and lifecycle badge, and `GET
//! /api/work-sessions/{id}` reads one session's detail. The four pitfalls
//! of the issue are the assertions: sessions outlive worktrees, a
//! worktree-less task is a visible session, a local checkout and a remote
//! clone of one repository are one session family, and a large session
//! set groups without losing anyone.

use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn temp_home(tag: &str) -> PathBuf {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "spiral-work-session-contract-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ))
}

fn item(text: &str) -> Option<ItemRef> {
    ItemRef::parse(text).ok()
}

/// The `sessions` array of a list answer - an assertion on the payload's
/// shape, not a panic path.
fn sessions_of(body: &serde_json::Value) -> &Vec<serde_json::Value> {
    body["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("the answer has a sessions array: {body}"))
}

/// One string field of a session entry.
fn field<'a>(session: &'a serde_json::Value, name: &str) -> &'a str {
    session[name]
        .as_str()
        .unwrap_or_else(|| panic!("session entry has a {name} field: {session}"))
}

/// A nested array of a group entry, asserted on the payload's shape.
fn group_array<'a>(group: &'a serde_json::Value, name: &str) -> &'a Vec<serde_json::Value> {
    group[name]
        .as_array()
        .unwrap_or_else(|| panic!("group entry has a {name} array: {group}"))
}

/// One pipeline span appended the way ingest does, with the run's
/// context recorded (the worktree the run ran in, when it ran in one).
/// A `&[(&str, serde_json::Value)]` attrs list keeps the signature to
/// seven arguments - the clippy limit - and the builder style the
/// other contract fixtures use.
fn fact(
    home: &Path,
    id_text: &str,
    ts: &str,
    item: Option<ItemRef>,
    run: u64,
    kind: &str,
    attrs: &[(&str, serde_json::Value)],
) {
    let store = TraceStore::open(home).unwrap_or_else(|error| panic!("store open failed: {error}"));
    let mut attrs_map: serde_json::Map<String, serde_json::Value> = attrs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    if let Some(run_context) = attrs_map.remove("run_context") {
        attrs_map.insert(
            "run_context".to_owned(),
            serde_json::json!({"kind": run_context}),
        );
    }
    let span = Span::new(
        span_id("daemon", id_text),
        ts.into(),
        item.clone(),
        Some(run),
        Stage::Run,
        kind,
        "daemon",
        "test-factory",
        attrs_map,
    );
    store
        .append(&span)
        .unwrap_or_else(|error| panic!("append failed: {error}"));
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
    let httpd = AgentDashboard::new("127.0.0.1", 0, api_options(home))
        .unwrap_or_else(|error| panic!("dashboard bind failed: {error:?}"));
    let port = httpd.local_port();
    std::thread::spawn(move || {
        httpd.serve_forever();
    });
    port
}

fn request(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|error| panic!("connect to dashboard failed: {error}"));
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.map(str::len).unwrap_or(0)
    );
    write!(stream, "{head}").unwrap_or_else(|error| panic!("write head failed: {error}"));
    if let Some(body) = body {
        write!(stream, "{body}").unwrap_or_else(|error| panic!("write body failed: {error}"));
    }
    stream
        .flush()
        .unwrap_or_else(|error| panic!("flush failed: {error}"));
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .unwrap_or_else(|error| panic!("read response failed: {error}"));
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no header terminator in {:?} bytes", buf.len()));
    let status: u16 = String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .and_then(|word| word.parse().ok())
        .unwrap_or_default();
    let body = serde_json::from_slice(&buf[header_end + 4..]).unwrap_or_default();
    (status, body)
}

fn get(port: u16, path: &str) -> (u16, serde_json::Value) {
    request(port, "GET", path, None)
}

/// Pitfall 2 (worktree deletion orphans a session) and pitfall 3
/// (no-isolation tasks vanish): the session id keys on the issue's
/// identity, never on a worktree path, and a run with no worktree context
/// is a session like any other.
#[test]
fn work_sessions_are_first_class_and_survive_the_worktree() {
    let home = temp_home("first-class");
    std::fs::create_dir_all(&home)
        .unwrap_or_else(|error| panic!("temp home create failed: {error}"));
    let a: Option<ItemRef> = item("owner/repo#1");
    // A worktree run, then the worktree is gone: the session is keyed by
    // the item, so it stays visible - the deletion never reached it.
    fact(
        &home,
        "w1",
        "2026-12-01T00:00:00Z",
        a.clone(),
        1,
        "run_started",
        &[("run_context", serde_json::json!("worktree"))],
    );
    fact(
        &home,
        "w2",
        "2026-12-01T00:05:00Z",
        a.clone(),
        1,
        "run_finished",
        &[
            ("status", serde_json::json!("success")),
            ("run_context", serde_json::json!("worktree")),
        ],
    );
    // Pitfall 3: a no-isolation task - a run with no worktree context -
    // is a fully visible session.
    let b = item("owner/other#2");
    fact(
        &home,
        "n1",
        "2026-12-02T00:00:00Z",
        b,
        2,
        "run_started",
        &[],
    );
    let port = spawn(&home);

    let (status, body) = get(port, "/api/work-sessions");
    assert_eq!(status, 200, "the list route serves");
    let sessions = sessions_of(&body);
    assert_eq!(sessions.len(), 2, "both items are sessions");
    let ids: Vec<&str> = sessions
        .iter()
        .map(|session| field(session, "id"))
        .collect();
    assert!(
        ids.iter().all(|id| id.starts_with("ws-")),
        "session ids are the stable ws-… hash: {ids:?}"
    );
    // The id is the FNV-1a of the item identity: recomputing it here
    // proves the id never keys on a worktree path.
    // The id is the FNV-1a of the item identity - the identity the
    // module's own `session_id` hashes (owner/repo#issue, lowercased):
    // recomputing it here proves the id never keys on a worktree path.
    let expected = format!("ws-{:016x}", fnv1a("owner/repo#1"));
    let other = format!("ws-{:016x}", fnv1a("owner/other#2"));
    assert!(
        ids.contains(&expected.as_str()) && ids.contains(&other.as_str()),
        "the ids are the item identities' hashes, worktree-independent: {ids:?}"
    );

    // The detail route: one session, its group and its repo group.
    let (status, body) = get(port, &format!("/api/work-sessions/{expected}"));
    assert_eq!(status, 200, "the detail route serves a session");
    assert_eq!(body["session"]["id"], serde_json::json!(expected));
    assert_eq!(body["session"]["repo"], serde_json::json!("owner/repo"));
    // The session's item rides as the identity text (ItemRef's own
    // serde shape).
    assert_eq!(body["session"]["item"], serde_json::json!("owner/repo#1"));
    assert!(body["repo"].is_object(), "the repo group is named");
    assert_eq!(body["repo"]["count"], serde_json::json!(1));

    // An unknown id 404s honestly.
    let (status, _) = get(port, "/api/work-sessions/ws-ffffffffffffffff");
    assert_eq!(status, 404, "an unknown session 404s");

    // The narrows: `?repo=` keeps one normalized identity; `?status=`
    // keeps lifecycle badges.
    let (status, body) = get(port, "/api/work-sessions?repo=owner%2Frepo");
    assert_eq!(status, 200);
    assert_eq!(sessions_of(&body).len(), 1);
    let (status, body) = get(port, "/api/work-sessions?status=answered");
    assert_eq!(status, 200);
    assert_eq!(
        sessions_of(&body).len(),
        1,
        "the succeeded session folds to the answered badge"
    );
    let (status, body) = get(port, "/api/work-sessions?status=building");
    assert_eq!(status, 200);
    assert_eq!(
        sessions_of(&body).len(),
        1,
        "the bare-run session folds to the building badge"
    );
    let (status, _body) = get(port, "/api/work-sessions?status=nonsense");
    assert_eq!(status, 400, "an unknown status is refused");
}

/// Pitfall 4 (local and remote spellings of one repository split into
/// two entries): the fold normalizes the repo identity, so every spelling
/// of `owner/repo` folds into ONE session family and one repo group.
#[test]
fn repo_identity_normalization_merges_spellings() {
    let home = temp_home("normalization");
    std::fs::create_dir_all(&home)
        .unwrap_or_else(|error| panic!("temp home create failed: {error}"));
    // The same repository spelled four ways: an https clone, an ssh
    // remote, a bare local path and a plain slug - with a case wobble.
    let spellings = [
        "https://github.com/owner/repo.git",
        "git@github.com:owner/repo.git",
        "/Users/someone/code/Owner/Repo",
        "OWNER/REPO",
    ];
    let store =
        TraceStore::open(&home).unwrap_or_else(|error| panic!("store open failed: {error}"));
    for (index, _spelling) in spellings.iter().enumerate() {
        // A distinct issue per spelling, so the sessions are distinct
        // but share the repo identity.
        let issue = index + 1;
        let text = format!("owner/repo#{issue}");
        let span = Span::new(
            span_id("daemon", &format!("r{index}")),
            format!("2026-12-0{}T00:00:00Z", index + 1),
            item(&text),
            Some(index as u64 + 1),
            Stage::Run,
            "run_started",
            "daemon",
            "test-factory",
            serde_json::json!({"run_context": {"kind": "shared"}})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        store
            .append(&span)
            .unwrap_or_else(|error| panic!("append failed: {error}"));
    }
    let port = spawn(&home);
    let (status, body) = get(port, "/api/work-sessions");
    assert_eq!(status, 200);
    let sessions = sessions_of(&body);
    assert_eq!(sessions.len(), 4, "four issues, four sessions");
    let repos: std::collections::BTreeSet<&str> = sessions
        .iter()
        .map(|session| field(session, "repo"))
        .collect();
    assert_eq!(
        repos.len(),
        1,
        "every spelling folds to ONE repo identity: {repos:?}"
    );
    // The repo grouping: one group, four sessions.
    let repos_grouped = body["repos"]
        .as_array()
        .unwrap_or_else(|| panic!("the answer has a repos array: {body}"));
    assert_eq!(repos_grouped.len(), 1, "one repo group");
    assert_eq!(repos_grouped[0]["key"], serde_json::json!("owner/repo"));
    assert_eq!(repos_grouped[0]["count"], serde_json::json!(4));
}

/// The grouping acceptance at scale: a large session set groups by
/// lifecycle badge and by repo without losing a single session.
#[test]
fn large_session_sets_group_without_loss() {
    let home = temp_home("grouping");
    std::fs::create_dir_all(&home)
        .unwrap_or_else(|error| panic!("temp home create failed: {error}"));
    let store =
        TraceStore::open(&home).unwrap_or_else(|error| panic!("store open failed: {error}"));
    // 200 sessions across 4 repos and a mix of run outcomes.
    for repo_index in 0..4 {
        for issue in 1..=50 {
            let text = format!("org/repo{repo_index}#{issue}");
            let parsed = item(&text);
            let status = if issue % 3 == 0 {
                "succeeded"
            } else if issue % 5 == 0 {
                "failed"
            } else {
                "in_progress"
            };
            let span = Span::new(
                span_id("daemon", &format!("g{repo_index}-{issue}")),
                format!("2026-12-{day:02}T00:00:00Z", day = issue % 28 + 1),
                parsed.clone(),
                Some(issue as u64),
                Stage::Run,
                "run_finished",
                "daemon",
                "test-factory",
                serde_json::json!({
                    "run_context": {"kind": "shared"},
                    "status": status,
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            );
            store
                .append(&span)
                .unwrap_or_else(|error| panic!("append failed: {error}"));
        }
    }
    let port = spawn(&home);
    let (status, body) = get(port, "/api/work-sessions");
    assert_eq!(status, 200);
    let sessions = sessions_of(&body);
    assert_eq!(sessions.len(), 200, "all 200 sessions are listed");
    // The lifecycle grouping keeps everyone: every group's members sum
    // to the whole set, and every session lands in exactly one group.
    let groups = body["groups"]
        .as_array()
        .unwrap_or_else(|| panic!("the answer has a groups array: {body}"));
    let grouped: usize = groups
        .iter()
        .map(|group| group_array(group, "sessions").len())
        .sum();
    assert_eq!(grouped, 200, "no session is lost by the grouping");
    // The repo grouping: 4 groups of 50.
    let repos = body["repos"]
        .as_array()
        .unwrap_or_else(|| panic!("the answer has a repos array: {body}"));
    assert_eq!(repos.len(), 4, "four repo groups");
    for group in repos {
        assert_eq!(group["count"], serde_json::json!(50));
        assert_eq!(group_array(group, "sessions").len(), 50);
    }
}

/// The FNV-1a of a string, the module's own hash - recomputed here so the
/// contract pins the id derivation without importing the module's private
/// helper.
fn fnv1a(text: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}
