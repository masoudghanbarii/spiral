//! The user-state endpoint's HTTP contract (issue #297): one identity's
//! persistent key-value map served by `spiral serve` - the empty map of
//! a first run, the cross-process persistence (a second server on the
//! same home reads what the first wrote), the compare-and-swap contract
//! (the matching token takes, the stale token is the 409 that carries
//! the current entry), the `?ns=` filter, the refusals a malformed body
//! earns, the scope gate (a key without the route's scope is the 403)
//! and the store's held lock as the retryable 503. Loopback HTTP only;
//! every test owns its temp home.

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp home the OS cleans up between runs.
fn temp_home(label: &str) -> String {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!(
        "spiral-user-state-http-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    home.to_string_lossy().to_string()
}

fn serve_options(home: &str) -> Options {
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
        home: home.to_string(),
        factory_root: String::new(),
        requested_port: 0,
    }
}

/// One server on a loopback port with one explicit home (the
/// user-state store and the credential registry both live there).
fn start_server(home: &str) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, serve_options(home)).unwrap();
    let port = httpd.local_port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// A registry with one keyed credential whose id names its user.
fn write_credentials(home: &str, id: &str, key: &str, scopes: &[&str]) {
    std::fs::write(
        format!("{home}/api_credentials.json"),
        json!({"credentials": [{
            "id": id, "key": key,
            "scopes": scopes, "resources": []
        }]})
        .to_string(),
    )
    .unwrap();
}

/// One raw HTTP/1.0 round trip with arbitrary headers.
fn request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut head = format!("{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n");
    for (name, value) in headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    let body_len = body.map(|b| b.len()).unwrap_or(0);
    if method == "POST" {
        write!(
            stream,
            "{head}Content-Type: application/json\r\nContent-Length: {body_len}\r\n\r\n"
        )
        .unwrap();
    } else {
        write!(stream, "{head}\r\n").unwrap();
    }
    if let Some(body) = body {
        stream.write_all(body).unwrap();
    }
    stream.flush().unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break, // the read timeout - one-shot responses ended
        }
    }
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .split("\r\n")
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body: Value = serde_json::from_slice(&buf[header_end + 4..]).unwrap();
    (status, body)
}

/// The console's GET (the loopback dashboard's own credential).
fn get(port: u16, path: &str) -> (u16, Value) {
    request(port, "GET", path, &[], None)
}

/// The console's POST.
fn post(port: u16, body: &str) -> (u16, Value) {
    request(port, "POST", "/api/user_state", &[], Some(body.as_bytes()))
}

/// Without a token no key protects the write, so a web page elsewhere is
/// refused by what its browser says of it: a foreign `Origin`, or a
/// domain name rebound to loopback.
#[test]
fn a_foreign_web_page_neither_writes_nor_reads() -> std::io::Result<()> {
    let home = temp_home("foreign");
    let port = start_server(&home);
    let body = r#"{"namespace":"app","key":"k","value":1}"#;
    let send = |head: &str, method: &str, path: &str, body: &str| -> std::io::Result<String> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        write!(
            stream,
            "{method} {path} HTTP/1.0\r\n{head}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer)?;
        Ok(answer
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string())
    };
    let local = "Host: localhost:8321";
    for head in [
        "Host: localhost:8321\r\nOrigin: http://evil.example",
        "Host: localhost:8321\r\nOrigin: http://localhost:3000",
        "Host: localhost:8321\r\nOrigin: null",
        "Host: evil.example:8321",
        "Host: evil.example:8321\r\nOrigin: http://evil.example:8321",
    ] {
        assert_eq!(
            send(head, "POST", "/api/user_state", body)?,
            "403",
            "{head}"
        );
        assert_eq!(send(head, "GET", "/api/stream", "")?, "403", "{head}");
        assert_eq!(send(head, "GET", "/api/user_state", "")?, "403", "{head}");
    }
    let (_, map) = get(port, "/api/user_state");
    assert_eq!(map["entries"], json!([]), "nothing was written: {map}");
    let image = "Host: localhost:8321\r\nSec-Fetch-Site: cross-site";
    assert_eq!(send(image, "GET", "/api/desktop/commands", "")?, "403");
    assert_eq!(send(image, "GET", "/", "")?, "200");
    // A head too long to be read whole is dropped, not half believed.
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    let long = "a".repeat(30_000);
    let _ = write!(
        stream,
        "POST /api/user_state?{long} HTTP/1.0\r\nOrigin: http://evil.example\r\n\r\n"
    );
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert!(answer.is_empty(), "{}", String::from_utf8_lossy(&answer));
    let own = "Host: localhost:8321\r\nOrigin: http://localhost:8321";
    assert_eq!(send(own, "POST", "/api/user_state", body)?, "200");
    assert_eq!(send(local, "GET", "/api/user_state", "")?, "200");
    Ok(())
}

// ------------------------------------------------------------- the map reads

/// An identity with no document is the empty map: the first-run state,
/// answered `ok` with no entries - never a 404 for the absence
/// (issue #297).
#[test]
fn an_unknown_identity_reads_as_the_empty_map() {
    let home = temp_home("empty");
    let port = start_server(&home);
    let (status, body) = get(port, "/api/user_state");
    assert_eq!(status, 200);
    assert_eq!(body["ok"], json!(true), "{body}");
    assert_eq!(body["user"], json!("dashboard"), "the console's identity");
    assert_eq!(body["entries"], json!([]), "{body}");
}

/// The map survives processes (issue #297): a second server on the
/// same home reads what the first one's caller wrote - the
/// persistence the desktop app's next launch folds in.
#[test]
fn the_map_survives_another_server() {
    let home = temp_home("persist");
    let port = start_server(&home);
    let (status, written) = post(
        port,
        r#"{"namespace":"app","key":"shell","value":"/bin/zsh","ts":1}"#,
    );
    assert_eq!(status, 200, "{written}");
    // The store stamps the moment (backend-authoritative, issue #297),
    // never the body's own `ts`.
    let moment = written["ts"].as_u64().expect("the answer's moment");
    assert!(
        moment > 1,
        "the body's ts did not become the store's: {written}"
    );

    // A second server (a next session), the same home.
    let next = start_server(&home);
    let (status, body) = get(next, "/api/user_state?ns=app");
    assert_eq!(status, 200);
    let entries = body["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 1, "{body}");
    assert_eq!(entries[0]["namespace"], json!("app"));
    assert_eq!(entries[0]["key"], json!("shell"));
    assert_eq!(entries[0]["value"], json!("/bin/zsh"));
    assert_eq!(
        entries[0]["ts"],
        json!(moment),
        "the store's moment survives the restart"
    );
}

/// A matching compare-and-swap token writes; a stale one is the 409
/// that carries the current entry (issue #297) - nothing overwritten.
#[test]
fn a_matching_token_writes_and_a_stale_one_conflicts() {
    let home = temp_home("cas");
    let port = start_server(&home);
    let (status, first) = post(
        port,
        r#"{"namespace":"app","key":"cursor","value":"block"}"#,
    );
    assert_eq!(status, 200, "{first}");
    let moment = first["ts"].as_u64().expect("the moment");

    // The token the caller last saw: the write takes.
    let (status, body) = post(
        port,
        &format!(r#"{{"namespace":"app","key":"cursor","value":"bar","cas":{moment}}}"#),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body["ts"].as_u64().unwrap_or_default() > moment);

    // The same token again: stale, the 409 carries the current entry.
    let (status, body) = post(
        port,
        &format!(r#"{{"namespace":"app","key":"cursor","value":"underline","cas":{moment}}}"#),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], json!("conflict"));
    assert_eq!(
        body["value"],
        json!("bar"),
        "the answer carries the stored value"
    );
    assert!(body["ts"].as_u64().unwrap_or_default() > moment);

    // And the store still holds the value the winner wrote.
    let (_, body) = get(port, "/api/user_state?ns=app");
    assert_eq!(body["entries"][0]["value"], json!("bar"), "{body}");
}

/// A missing key never has a moment: a caller whose token names a
/// state the store never had conflicts without creating anything
/// (issue #297) - the entry stays absent.
#[test]
fn a_stale_token_against_an_absent_key_conflicts_without_creating() {
    let home = temp_home("absent");
    let port = start_server(&home);
    let (status, body) = post(
        port,
        r#"{"namespace":"app","key":"flag","value":true,"cas":42}"#,
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["ts"], json!(0), "the absence's moment");
    assert_eq!(body["value"], json!(null));
    let (_, whole) = get(port, "/api/user_state");
    assert_eq!(whole["entries"], json!([]), "nothing was created: {whole}");
}

/// The `?ns=` filter narrows the answer to one namespace; the whole
/// read keeps them all (issue #297).
#[test]
fn the_namespace_filter_narrows_the_read() {
    let home = temp_home("filter");
    let port = start_server(&home);
    for (ns, key, value) in [
        ("app", "shell", json!("/bin/zsh")),
        ("app", "cursor", json!("bar")),
        ("dashboard", "layout", json!("wide")),
    ] {
        let (status, body) = post(
            port,
            &format!(r#"{{"namespace":"{ns}","key":"{key}","value":{value}}}"#),
        );
        assert_eq!(status, 200, "{body}");
    }
    let (_, whole) = get(port, "/api/user_state");
    assert_eq!(whole["entries"].as_array().unwrap().len(), 3);
    let (_, app) = get(port, "/api/user_state?ns=app");
    let entries = app["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{app}");
    assert!(entries
        .iter()
        .all(|entry| entry["namespace"] == json!("app")));
}

// ------------------------------------------------------------- the refusals

/// A body without the route's face fields is the 400 it deserves
/// (issue #297); namespace and key it does carry but malformed are the
/// store's 422 refuse - before any effect.
#[test]
fn malformed_bodies_are_refused() {
    let home = temp_home("refused");
    let port = start_server(&home);

    // No object: 400.
    let (status, body) = post(port, "[1,2,3]");
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], json!("bad_body"));

    // The face fields must be there: `key` missing is the 400.
    let (status, body) = request(
        port,
        "POST",
        "/api/user_state",
        &[],
        Some(br#"{"namespace":"app","value":1}"#),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body["message"].as_str().unwrap_or("").contains("key"));

    // The malformed names the store refuses: 422, named, nothing
    // written.
    let (status, body) = post(port, r#"{"namespace":"","key":"k","value":1}"#);
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["error"], json!("refused"));

    // A `cas` that is not a moment: 400 before the store.
    let (status, body) = post(
        port,
        r#"{"namespace":"app","key":"k","value":1,"cas":"yesterday"}"#,
    );
    assert_eq!(status, 400, "{body}");
    assert!(body["message"]
        .as_str()
        .unwrap_or("")
        .contains("non-negative"));

    // Nothing was written by any of those.
    let (_, whole) = get(port, "/api/user_state");
    assert_eq!(whole["entries"], json!([]), "{whole}");
}

/// A credential whose scopes lack the route's requirement is the 403
/// the scope gate answers everywhere (issue #124): named
/// `insufficient_scope` with the required scope.
#[test]
fn a_key_without_the_scope_is_the_403() {
    let home = temp_home("scope");
    write_credentials(&home, "automation-a", "spk-ltd", &["read:metrics"]);
    let port = start_server(&home);
    let headers = [("X-Spiral-Key", "spk-ltd".to_string())];

    let (status, body) = request(port, "GET", "/api/user_state", &headers, None);
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"], json!("insufficient_scope"));
    assert_eq!(body["required_scope"], json!("read:user_state"));

    // The write is gated the same way.
    let (status, body) = request(
        port,
        "POST",
        "/api/user_state",
        &headers,
        Some(br#"{"namespace":"app","key":"k","value":1}"#),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["required_scope"], json!("write:user_state"));

    // A keyed credential with the scopes, the same home: its own map,
    // distinct from the console's.
    write_credentials(
        &home,
        "automation-b",
        "spk-full",
        &["read:user_state", "write:user_state"],
    );
    let headers = [("X-Spiral-Key", "spk-full".to_string())];
    let (status, body) = request(
        port,
        "POST",
        "/api/user_state",
        &headers,
        Some(br#"{"namespace":"app","key":"k","value":7}"#),
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = get(port, "/api/user_state");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["user"],
        json!("dashboard"),
        "the console still its own"
    );
    assert_eq!(body["entries"], json!([]), "the two maps are distinct");
    let (status, body) = request(port, "GET", "/api/user_state", &headers, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["user"], json!("automation-b"), "{body}");
    assert_eq!(body["entries"][0]["value"], json!(7));
}

/// The store's held row lock is the retryable 503 (`store_busy`,
/// issue #297): never a hang, never a 500.
#[test]
fn a_held_row_lock_answers_the_503() {
    let home = temp_home("busy");
    let dir = format!("{home}/user_state");
    std::fs::create_dir_all(&dir).unwrap();
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(format!("{dir}/lock"))
        .expect("the lock file opens");
    holder.try_lock().expect("the test holds the lock");
    let port = start_server(&home);

    // The write is busy.
    let (status, body) = post(port, r#"{"namespace":"app","key":"k","value":1}"#);
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], json!("store_busy"));

    // The release lets the write through.
    drop(holder);
    let (status, body) = post(port, r#"{"namespace":"app","key":"k","value":1}"#);
    assert_eq!(status, 200, "{body}");
}
