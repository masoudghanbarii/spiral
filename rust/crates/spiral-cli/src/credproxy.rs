//! `spiral credproxy` - the CLI edge of the subscription credential
//! proxy (issue #102): add, rotate and revoke member subscription
//! tokens in the sealed credential store (`<spiral home>/credproxy/
//! credentials.json`), read the store's status, and run the loopback
//! proxy server the leased agent runs send their provider traffic
//! through.
//!
//! The key material comes from the operator (the `SPIRAL_CREDPROXY_KEY`
//! environment variable or `--key-file <path>`); it is never printed,
//! never stored, never passed on. The proxy serves loopback only.

use serde_json::json;
use spiral_exec::credproxy::{HttpTransport, ProxyService};
use spiral_store::credentials::{CredentialKind, CredentialStore, KeySource, LeaseGate};
use spiral_store::trace::spiral_home;
use std::io::{Read, Take, Write};
use std::sync::{Arc, Mutex};

/// The `spiral credproxy` usage, printed on a bare or mistyped verb.
const CREDPROXY_USAGE: &str = "usage: spiral credproxy add-token <member> <provider> <token> [--kind <api_key|oauth_token|subscription_token>] [--key-file <path>]\n       spiral credproxy status\n       spiral credproxy bump <credential-id> <new-token> [--key-file <path>]\n       spiral credproxy revoke <credential-id>\n       spiral credproxy rotate-owner <credential-id> <new-member>\n       spiral credproxy serve <credential-id> [--port <port>] [--key-file <path>]\n\nthe subscription credential proxy (issue #102): add or rotate a\nmember's subscription token in the sealed credential store, revoke it\n(open leases are reclaimed), rotate the credential's owner (open leases\nmove to revalidating), print the store's status as one JSON line, or\nserve the loopback proxy the leased agent runs send their provider\ntraffic through (bound to 127.0.0.1 only; the lease id arrives in the\nX-Spiral-Lease header). The master key comes from\nSPIRAL_CREDPROXY_KEY or --key-file <path>; it is never printed or\nstored. add-token records the auth kind (issue #282:\napi_key, oauth_token or subscription_token - default subscription_token)\nso each kind answers with its own auth header and env variables.\nexits 0 on success, 1 on I/O or store failures, 2 on usage\n";

/// The dispatch: `spiral credproxy <verb> ...`.
pub fn run(argv: &[String]) -> i32 {
    match argv.first().map(String::as_str) {
        Some("add-token") => add_token_cmd(&argv[1..]),
        Some("status") => status_cmd(),
        Some("bump") => bump_cmd(&argv[1..]),
        Some("revoke") => revoke_cmd(&argv[1..]),
        Some("rotate-owner") => rotate_owner_cmd(&argv[1..]),
        Some("serve") => serve_cmd(&argv[1..]),
        _ => {
            eprint!("{CREDPROXY_USAGE}");
            2
        }
    }
}

/// The master key source: `--key-file <path>` wins, else the
/// `SPIRAL_CREDPROXY_KEY` environment variable. Neither value is ever
/// echoed.
fn key_source(argv: &[String]) -> Result<KeySource, i32> {
    if let Some(path) = take_flag(argv, "--key-file") {
        return Ok(KeySource::File(path.into()));
    }
    if std::env::var_os("SPIRAL_CREDPROXY_KEY").is_some() {
        return Ok(KeySource::Environment("SPIRAL_CREDPROXY_KEY".into()));
    }
    eprintln!(
        "spiral credproxy: no master key - set SPIRAL_CREDPROXY_KEY or pass --key-file <path>"
    );
    Err(2)
}

/// Pull `--flag <value>` out of argv, removing both.
fn take_flag(argv: &[String], flag: &str) -> Option<String> {
    argv.iter()
        .position(|a| a == flag)
        .and_then(|i| argv.get(i + 1).cloned())
}

fn positional(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--key-file" || argv[i] == "--port" {
            i += 2;
        } else {
            out.push(argv[i].clone());
            i += 1;
        }
    }
    out
}

fn open_store() -> Result<CredentialStore, i32> {
    let path = spiral_store::credentials::store_path(&spiral_home());
    CredentialStore::open(&path).map_err(|e| {
        eprintln!("spiral credproxy: cannot open the credential store: {e}");
        1
    })
}

fn now_s() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn add_token_cmd(argv: &[String]) -> i32 {
    let key = match key_source(argv) {
        Ok(k) => k,
        Err(code) => return code,
    };
    // The auth kind (issue #282): `--kind <api_key|oauth_token|
    // subscription_token>`; absent, the store's original subscription
    // kind. An unknown kind is a usage error, never a silent default.
    let kind = match take_flag(argv, "--kind") {
        Some(kind_text) => match CredentialKind::parse(&kind_text) {
            Some(kind) => kind,
            None => {
                eprintln!(
                    "spiral credproxy: unknown credential kind `{kind_text}` - \
                     api_key, oauth_token or subscription_token"
                );
                return 2;
            }
        },
        None => CredentialKind::SubscriptionToken,
    };
    let args = positional(argv);
    if args.len() != 3 {
        eprint!("{CREDPROXY_USAGE}");
        return 2;
    }
    let mut store = match open_store() {
        Ok(s) => s,
        Err(code) => return code,
    };
    match store.add_credential_kind(&args[0], &args[1], kind, &args[2], None, &key, now_s()) {
        Ok(id) => {
            println!(
                "{}",
                json!({"added": id, "member": args[0], "provider": args[1], "kind": kind.as_str()})
            );
            0
        }
        Err(e) => {
            eprintln!("spiral credproxy: add-token refused: {e}");
            1
        }
    }
}

fn bump_cmd(argv: &[String]) -> i32 {
    let key = match key_source(argv) {
        Ok(k) => k,
        Err(code) => return code,
    };
    let args = positional(argv);
    if args.len() != 2 {
        eprint!("{CREDPROXY_USAGE}");
        return 2;
    }
    let mut store = match open_store() {
        Ok(s) => s,
        Err(code) => return code,
    };
    match store.bump_version(&args[0], &args[1], &key, now_s()) {
        Ok(version) => {
            println!("{}", json!({"credential": args[0], "version": version}));
            0
        }
        Err(e) => {
            eprintln!("spiral credproxy: bump refused: {e}");
            1
        }
    }
}

fn revoke_cmd(argv: &[String]) -> i32 {
    let args = positional(argv);
    if args.len() != 1 {
        eprint!("{CREDPROXY_USAGE}");
        return 2;
    }
    let mut store = match open_store() {
        Ok(s) => s,
        Err(code) => return code,
    };
    match store.revoke_credential(&args[0], now_s()) {
        Ok(report) => {
            println!(
                "{}",
                json!({"revoked": args[0], "drained": report.drained, "pending": report.pending})
            );
            0
        }
        Err(e) => {
            eprintln!("spiral credproxy: revoke refused: {e}");
            1
        }
    }
}

fn rotate_owner_cmd(argv: &[String]) -> i32 {
    let args = positional(argv);
    if args.len() != 2 {
        eprint!("{CREDPROXY_USAGE}");
        return 2;
    }
    let mut store = match open_store() {
        Ok(s) => s,
        Err(code) => return code,
    };
    match store.rotate_owner(&args[0], &args[1], now_s()) {
        Ok(report) => {
            println!(
                "{}",
                json!({"rotated": args[0], "member": args[1], "pending": report.pending})
            );
            0
        }
        Err(e) => {
            eprintln!("spiral credproxy: rotate-owner refused: {e}");
            1
        }
    }
}

/// The store's status as one JSON line: counts, the folded token
/// bucket totals (issue #283), the pending revalidations, and
/// per-credential facts (id, member, provider, status, current
/// version - no token material, sealed or plain).
fn status_cmd() -> i32 {
    let store = match open_store() {
        Ok(s) => s,
        Err(code) => return code,
    };
    let (credentials, leases, usage) = store.counts();
    let mut list = Vec::new();
    if let Some(items) = store.document()["credentials"].as_array() {
        for cred in items {
            let versions = cred["versions"].as_array().map(Vec::len).unwrap_or(0);
            list.push(json!({
                "id": cred["id"],
                "member": cred["member"],
                "provider": cred["provider"],
                "status": cred["status"],
                "versions": versions,
            }));
        }
    }
    println!(
        "{}",
        json!({
            "store": store.path().display().to_string(),
            "counts": {"credentials": credentials, "leases": leases, "usage": usage},
            "tokens": store.usage_buckets(),
            "pending_revalidations": store.pending_revalidations(),
            "credentials": list,
        })
    );
    0
}

/// The loopback proxy server (issue #102): bound to 127.0.0.1 only,
/// one request per connection, the lease id in the `X-Spiral-Lease`
/// header, the body streamed under the cap. Everything that comes
/// back - delivered or rejected - is redacted of the leased token
/// before it reaches the socket.
fn serve_cmd(argv: &[String]) -> i32 {
    let key = match key_source(argv) {
        Ok(k) => k,
        Err(code) => return code,
    };
    let positional = positional(argv);
    if positional.len() != 1 {
        eprint!("{CREDPROXY_USAGE}");
        return 2;
    }
    let credential_id = positional[0].clone();
    let port = take_flag(argv, "--port")
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(0);

    let path = spiral_store::credentials::store_path(&spiral_home());
    let store = match CredentialStore::open(&path) {
        Ok(s) => Arc::new(Mutex::new(s)),
        Err(e) => {
            eprintln!("spiral credproxy: cannot open the credential store: {e}");
            return 1;
        }
    };

    let lease = {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        match inner.reserve_lease(&credential_id, 0, 3600, now_s()) {
            Ok(id) => id,
            Err(e) => {
                eprintln!("spiral credproxy: the lease was refused: {e}");
                return 1;
            }
        }
    };
    let gate = LeaseGate::new(store.clone(), 5.0);
    let mut service = ProxyService::new(
        store,
        gate,
        Box::new(HttpTransport {
            authority: std::env::var("SPIRAL_CREDPROXY_RELAY")
                .unwrap_or_else(|_| "127.0.0.1:8390".to_string()),
        }),
        key,
    );

    let listener = match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("spiral credproxy: cannot bind the loopback proxy: {e}");
            return 1;
        }
    };
    let bound = listener.local_addr().map(|a| a.port()).unwrap_or_default();
    println!(
        "{}",
        json!({"serving": true, "lease": lease, "port": bound, "loopback": true})
    );
    for stream in listener.incoming().flatten() {
        let mut stream = stream;
        // One request per connection: read to EOF (curl-shaped callers
        // send Connection: close), answer, close.
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let (lease_header, method, target, headers, mut body_reader) = match parse_request(&raw) {
            Some(parsed) => parsed,
            None => {
                let _ = write_simple(&mut stream, 400, b"{\"error\":\"bad request\"}");
                continue;
            }
        };
        // The proxy spends a real token, so no web page may call it.
        if from_a_web_page(&headers) {
            let _ = write_simple(&mut stream, 403, b"{\"error\":\"browser request\"}");
            continue;
        }
        let lease_header = lease_header.unwrap_or_else(|| lease.clone());
        let outcome = service.handle(
            &lease_header,
            &method,
            &target,
            headers,
            &mut body_reader,
            now_s(),
        );
        let (status, body) = (outcome.status(), outcome.body().to_vec());
        let _ = write_simple(&mut stream, status, &body);
    }
    0
}

/// A browser names its page in `Origin` or `Sec-Fetch-Site`, and a domain
/// rebound to loopback in `Host`; an agent's client sends none of these.
fn from_a_web_page(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        let local = || {
            let host = value
                .rsplit_once(':')
                .map_or(value.as_str(), |(host, _)| host);
            matches!(host, "127.0.0.1" | "localhost" | "[::1]")
        };
        name.eq_ignore_ascii_case("origin")
            || name.eq_ignore_ascii_case("sec-fetch-site")
            || (name.eq_ignore_ascii_case("host") && !local())
    })
}

/// Parse one HTTP/1.1 request: the `X-Spiral-Lease` header, the method,
/// the target, the remaining headers, and the body as a
/// Content-Length-bounded reader.
#[allow(clippy::type_complexity)]
fn parse_request(
    raw: &[u8],
) -> Option<(
    Option<String>,
    String,
    String,
    Vec<(String, String)>,
    Take<&[u8]>,
)> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = (split + 4).min(raw.len());
    // The body stream ends at Content-Length bytes (a pipelined second
    // request behind it never leaks into this one's body).
    let body_reader = (&raw[body_start..]).take(length as u64);
    let lease = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-spiral-lease"))
        .map(|(_, v)| v.clone());
    Some((lease, method, target, headers, body_reader))
}

/// One HTTP/1.1 response frame on the wire.
fn write_simple(stream: &mut impl Write, status: u16, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} Spiral Proxy\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod web_page_tests {
    use super::from_a_web_page;

    #[test]
    fn a_web_page_is_told_from_an_agent() {
        let one = |name: &str, value: &str| from_a_web_page(&[(name.into(), value.into())]);
        assert!(one("Origin", "http://evil.example"));
        assert!(one("Sec-Fetch-Site", "cross-site"));
        assert!(one("Host", "evil.example:8390"));
        assert!(!one("Host", "127.0.0.1:8390"));
        assert!(!one("Host", "localhost"));
        assert!(!one("Sec-Fetch-Mode", "cors"));
    }
}
