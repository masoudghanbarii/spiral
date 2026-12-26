//! Credential and session security contract tests (issue #296): the
//! opt-in bearer gate, the session mint/revoke edges, the cookie's
//! non-authenticity, and the legacy-registry migration's sealed
//! fallback, over live loopback HTTP (the same one-shot round-trip
//! shape `server_contract.rs` and `batch_contract.rs` use).
//!
//! The gate is armed only by `AGENT_DASHBOARD_AUTH_TOKEN` (the master
//! token); with it unset every pre-#296 request shape answers exactly
//! as it did - the hermeticity the shipped suite relies on.

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

type Headers = Vec<(&'static str, String)>;

static HOME_N: AtomicU64 = AtomicU64::new(0);

fn temp_home(tag: &str) -> String {
    let n = HOME_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir()
        .join(format!("spiral-credsec-{}-{}-{n}", std::process::id(), tag))
        .to_string_lossy()
        .to_string()
}

fn options(token: &str, home: &str) -> Options {
    Options {
        client_dir: String::new(),
        auth_token: token.to_string(),
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: "".to_string(),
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

fn spawn(token: &str, home: &str) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, options(token, home)).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

/// One HTTP round-trip (the batch_contract shape): `extra` headers ride
/// verbatim, `body` rides with its content length.
fn request(
    port: u16,
    method: &str,
    path: &str,
    extra: Headers,
    body: Option<&[u8]>,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    // 30s: the first request can include the serve-side boot (the desktop
    // provider's detect and sandbox) — it can exceed 10s while the
    // co-hosted factory run saturates the box; a wedged server still
    // fails the read inside 30s.
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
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
    let headers: Vec<(String, String)> = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
        .collect();
    (status, headers, buf[header_end + 4..].to_vec())
}

fn bearer(value: &str) -> Headers {
    vec![("Authorization", format!("Bearer {value}"))]
}

fn body_json(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

// ------------------------------------------------------------- the gate

#[test]
fn the_gate_stays_off_without_a_configured_token() {
    let home = temp_home("gate-off");
    let port = spawn("", &home);

    // No header, a wrong header - every pre-#296 shape answers 200.
    for extra in [
        Vec::new(),
        bearer("some-token"),
        vec![("Authorization", "Bearer sess-1:secret".into())],
    ] {
        let (status, _, _) = request(port, "GET", "/api/lifecycle", extra.clone(), None);
        assert_eq!(
            status, 200,
            "the gate is off: an unconfigured vault must not refuse"
        );
    }
}

#[test]
fn the_armed_gate_demands_a_bearer_and_names_the_reason() {
    let home = temp_home("gate-on");
    let port = spawn("master-token", &home);

    // No Authorization header.
    let (status, _, body) = request(port, "GET", "/api/lifecycle", Vec::new(), None);
    assert_eq!(status, 401);
    let refusal = body_json(&body);
    assert_eq!(refusal["error"], json!("unauthorized"));
    assert_eq!(refusal["reason"], json!("missing"));

    // A wrong bearer answer names itself.
    let (status, _, body) = request(port, "GET", "/api/lifecycle", bearer("wrong-token"), None);
    assert_eq!(status, 401);
    assert_eq!(body_json(&body)["reason"], json!("unknown"));

    // A header that is not a usable bearer value is malformed, and a
    // `Bearer sess-…:` with the secret missing parses as malformed.
    for header in ["Basic bWFzdGVy", "Bearer sess-123:", "Bearer "] {
        let (status, _, body) = request(
            port,
            "GET",
            "/api/lifecycle",
            vec![("Authorization", header.to_string())],
            None,
        );
        assert_eq!(status, 401, "{header}");
        assert_eq!(body_json(&body)["reason"], json!("malformed"), "{header}");
    }

    // The right master token passes.
    let (status, _, body) = request(port, "GET", "/api/lifecycle", bearer("master-token"), None);
    assert_eq!(status, 200);
    let payload = body_json(&body);
    assert!(payload.get("in_flight").is_some(), "the payload serves");
}

#[test]
fn the_static_page_and_favicon_serve_ungated() {
    let home = temp_home("static");
    let port = spawn("master-token", &home);

    let (page_status, _, page) = request(port, "GET", "/", Vec::new(), None);
    assert_eq!(page_status, 200);
    assert!(
        !page.is_empty(),
        "the dashboard page serves without a bearer"
    );
    let (favicon_status, _, _) = request(port, "GET", "/favicon.png", Vec::new(), None);
    assert_eq!(favicon_status, 200);
}

#[test]
fn the_env_token_arms_the_gate() {
    let env: std::collections::HashMap<String, String> = [
        ("AGENT_DASHBOARD_AUTH_TOKEN", "from-env"),
        ("AGENT_DASHBOARD_PORT", "8321"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let lookup = |k: &str| env.get(k).cloned();
    let opts = spiral_cli::serve::load_options(&[], &lookup).unwrap();
    assert_eq!(opts.auth_token, "from-env");

    let opts2 = spiral_cli::serve::load_options(&[], &|_| None).unwrap();
    assert_eq!(opts2.auth_token, "", "unset everywhere is the empty token");
}

// --------------------------------------------------- session mint edges

#[test]
fn sessions_mint_use_and_revoke_over_live_http() {
    let home = temp_home("sessions");
    let port = spawn("master-token", &home);

    // Minting with nothing presented refuses at the gate (missing);
    // a session bearer passes the gate but not the master re-check -
    // only the master mints (no nested sessions).
    let (status, _, body) = request(port, "POST", "/api/auth/sessions", Vec::new(), Some(b"{}"));
    assert_eq!(status, 401);
    assert_eq!(body_json(&body)["reason"], json!("missing"));
    let (status, _, body) = request(
        port,
        "POST",
        "/api/auth/sessions",
        vec![("Authorization", "Bearer sess-x:y".into())],
        Some(b"{}"),
    );
    assert_eq!(status, 401);
    // The un-minted pair never passes the gate - the outer refusal is
    // the gate's, the master re-check only speaks to live sessions.
    assert_eq!(body_json(&body)["reason"], json!("unknown"));

    // The master mints: the answer names the id, the secret (the only
    // time) and the instants, capped to the 15-minute ceiling, and the
    // cookie rides the same id.
    let (status, headers, body) = request(
        port,
        "POST",
        "/api/auth/sessions",
        bearer("master-token"),
        Some(br#"{"ttl_seconds": 90}"#),
    );
    assert_eq!(status, 200);
    let mint = body_json(&body);
    assert!(mint["token_id"].as_str().unwrap_or("").starts_with("sess-"));
    assert!(!mint["secret"].as_str().unwrap_or("").is_empty());
    assert_eq!(mint["ttl_seconds"], json!(90));
    assert!(mint["issued_at"].as_str().is_some());
    assert!(mint["expires_at"].as_str().is_some());
    let cookie = headers
        .iter()
        .find(|(k, _)| *k == "set-cookie")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    assert!(
        cookie.contains("HttpOnly"),
        "the cookie is script-proof: {cookie}"
    );
    assert!(cookie.contains("SameSite=Strict"), "{cookie}");
    assert!(cookie.contains("Max-Age=90"), "{cookie}");
    assert!(
        cookie.contains(&format!(
            "spiral_session={}",
            mint["token_id"].as_str().unwrap_or("")
        )),
        "{cookie}"
    );
    assert!(
        !cookie.contains(mint["secret"].as_str().unwrap_or("xxx")),
        "the cookie carries the id, never the secret: {cookie}"
    );

    // The (id, secret) pair rides the bearer gate on a read.
    let pair = format!(
        "Bearer {}:{}",
        mint["token_id"].as_str().unwrap_or(""),
        mint["secret"].as_str().unwrap_or("")
    );
    let (status, _, _) = request(
        port,
        "GET",
        "/api/lifecycle",
        vec![("Authorization", pair.clone())],
        None,
    );
    assert_eq!(status, 200, "the minted pair passes the gate");

    // The wrong secret for a live id refuses (unknown, not expired).
    let wrong = format!("Bearer {}:wrong", mint["token_id"].as_str().unwrap_or(""));
    let (status, _, body) = request(
        port,
        "GET",
        "/api/lifecycle",
        vec![("Authorization", wrong)],
        None,
    );
    assert_eq!(status, 401);
    assert_eq!(body_json(&body)["reason"], json!("unknown"));

    // The cookie alone is never an authentication: it names the id, but
    // the bearer header is the requirement.
    let (status, _, body) = request(
        port,
        "GET",
        "/api/lifecycle",
        vec![(
            "Cookie",
            format!("spiral_session={}", mint["token_id"].as_str().unwrap_or("")),
        )],
        None,
    );
    assert_eq!(status, 401, "the cookie alone must not authenticate");
    assert_eq!(body_json(&body)["reason"], json!("missing"));

    // Revocation takes the master only. A bare request refuses at the
    // gate; a live session pair passes the gate but not the master
    // re-check (no nested sessions).
    let (status, _, body) = request(
        port,
        "POST",
        "/api/auth/sessions/revoke",
        Vec::new(),
        Some(
            format!(
                r#"{{"token_id": "{}"}}"#,
                mint["token_id"].as_str().unwrap_or("")
            )
            .as_bytes(),
        ),
    );
    assert_eq!(status, 401);
    assert_eq!(body_json(&body)["reason"], json!("missing"));
    let (status, _, body) = request(
        port,
        "POST",
        "/api/auth/sessions/revoke",
        bearer("master-token"),
        Some(
            format!(
                r#"{{"token_id": "{}"}}"#,
                mint["token_id"].as_str().unwrap_or("")
            )
            .as_bytes(),
        ),
    );
    assert_eq!(status, 200);
    assert_eq!(body_json(&body)["revoked"], json!(true));
    let (status, _, body) = request(
        port,
        "GET",
        "/api/lifecycle",
        vec![("Authorization", pair)],
        None,
    );
    assert_eq!(status, 401);
    assert_eq!(body_json(&body)["reason"], json!("revoked"));

    // Revoking an unknown id answers truthfully, not an error.
    let (status, _, body) = request(
        port,
        "POST",
        "/api/auth/sessions/revoke",
        bearer("master-token"),
        Some(br#"{"token_id": "sess-ghost"}"#),
    );
    assert_eq!(status, 200);
    assert_eq!(body_json(&body)["revoked"], json!(false));
}

#[test]
fn the_ttl_clamps_to_the_fifteen_minute_ceiling() {
    let home = temp_home("ttl");
    let port = spawn("master-token", &home);
    let (status, _, body) = request(
        port,
        "POST",
        "/api/auth/sessions",
        bearer("master-token"),
        Some(br#"{"ttl_seconds": 99999}"#),
    );
    assert_eq!(status, 200);
    assert_eq!(
        body_json(&body)["ttl_seconds"],
        json!(900),
        "any ask above the cap mints 900"
    );
}

// ------------------------------------------------- the migration edge

#[test]
fn the_legacy_registry_migrates_and_sealed_keys_answer() {
    let home = temp_home("migrate");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        format!("{home}/api_credentials.json"),
        json!({"schema": "spiral/credentials@1", "credentials": [
            {"id": "agent-a", "key": "the-legacy-key",
             "scopes": ["read:lifecycle", "read:workitems"], "resources": []}
        ]})
        .to_string(),
    )
    .unwrap();

    // The startup migration runs inside `AgentDashboard::new` when the
    // token is armed: the plaintext file is deleted, the entry is
    // sealed at `<home>/credproxy/secure_credentials.json`.
    let port = spawn("master-token", &home);
    assert!(
        !std::fs::exists(format!("{home}/api_credentials.json")).unwrap_or(true),
        "the plaintext registry is deleted after the migration"
    );
    let sealed = std::fs::read_to_string(format!("{home}/credproxy/secure_credentials.json"))
        .unwrap_or_default();
    assert!(!sealed.is_empty(), "the sealed store exists");
    assert!(
        !sealed.contains("the-legacy-key"),
        "the key never rides the disk in any form: {sealed}"
    );

    // The same key now resolves through the sealed index: the served
    // dashboard resolves it even though the plaintext file is gone.
    // (The armed gate still requires the bearer header on every routed
    // request, so the round-trip carries both headers.)
    let (status, _, body) = request(
        port,
        "GET",
        "/api/lifecycle",
        [
            bearer("master-token"),
            vec![("X-Spiral-Key", "the-legacy-key".into())],
        ]
        .concat(),
        None,
    );
    assert_eq!(status, 200, "the sealed credential answers");
    let payload = body_json(&body);
    assert!(payload.get("in_flight").is_some(), "the payload serves");

    // An unknown key stays a 401 through both registries.
    let (status, _, _) = request(
        port,
        "GET",
        "/api/lifecycle",
        [
            bearer("master-token"),
            vec![("X-Spiral-Key", "no-such-key".into())],
        ]
        .concat(),
        None,
    );
    assert_eq!(status, 401);
}

#[test]
fn the_gate_off_start_never_touches_the_legacy_registry() {
    let home = temp_home("hermetic");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        format!("{home}/api_credentials.json"),
        json!({"credentials": []}).to_string(),
    )
    .unwrap();
    let port = spawn("", &home);

    // Without the token the migration is skipped and the pre-#296
    // shapes serve; the sealed store is never created.
    let (status, _, _) = request(port, "GET", "/api/lifecycle", Vec::new(), None);
    assert_eq!(status, 200);
    assert!(
        std::fs::exists(format!("{home}/api_credentials.json")).unwrap_or(false),
        "an unconfigured gate leaves the registry alone"
    );
    assert!(
        !std::fs::exists(format!("{home}/credproxy/secure_credentials.json")).unwrap_or(false),
        "no sealed store exists without the gate"
    );
}
