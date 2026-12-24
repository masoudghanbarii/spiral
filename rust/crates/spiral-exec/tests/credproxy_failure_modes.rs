//! spiral-exec::credproxy's failure-mode regressions (issue #156: the
//! handoff's updater/sandbox edge steps, grounded on the closest real
//! surface): hostile and malformed input meets a named outcome — a
//! parsed [`UpstreamResponse`], a crisp `None`, or a typed rejection —
//! never a panic and never a leaked credential. Net-new over
//! `credproxy_tests.rs`: the wire parser's edges, the body cap's exact
//! boundary, and the case-insensitive credential-header stripping on
//! the forwarded request.

use spiral_exec::credproxy::{
    parse_http_response, read_capped, BodyError, ProviderTransport, ProxyOutcome, ProxyService,
    UpstreamError, UpstreamRequest, UpstreamResponse,
};
use spiral_store::credentials::{CredentialStore, KeySource, LeaseGate};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const KEY: KeySource = KeySource::Key([11u8; 32]);
const TOKEN: &str = "sk-proxied-live-token-0001";

// --------------------------------------------------------------- fake

/// One scripted provider answer behind the [`ProviderTransport`] seam;
/// the forwarded requests stay readable for the header assertions.
struct ScriptedTransport {
    answers: Mutex<VecDeque<UpstreamResponse>>,
    seen: Arc<Mutex<Vec<UpstreamRequest>>>,
}

impl ScriptedTransport {
    fn seen_handle(&self) -> Arc<Mutex<Vec<UpstreamRequest>>> {
        self.seen.clone()
    }
}

impl ProviderTransport for ScriptedTransport {
    fn send(&self, request: UpstreamRequest) -> Result<UpstreamResponse, UpstreamError> {
        self.seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(request);
        self.answers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
            .ok_or_else(|| UpstreamError("the fake has no scripted answer".into()))
    }
}

/// A live credential with an active lease on it, one `200` answer
/// scripted, and the service over both. Returns the service, the
/// forwarded-request log and the lease id.
fn active_proxy() -> (ProxyService, Arc<Mutex<Vec<UpstreamRequest>>>, String) {
    let store = Arc::new(Mutex::new(CredentialStore::open_memory()));
    let credential = {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .add_credential("member-a", "opencode", TOKEN, &KEY, 1.0)
            .expect("the credential adds")
    };
    let lease = {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .reserve_lease(&credential, 1, 600, 2.0)
            .expect("the lease reserves")
    };
    {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .activate_lease(&lease, "receipt:active", 2.5)
            .expect("the lease activates");
    }
    let transport = ScriptedTransport {
        answers: Mutex::new(VecDeque::from([UpstreamResponse {
            status: 200,
            headers: Vec::new(),
            body: b"{}".to_vec(),
        }])),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let seen = transport.seen_handle();
    let proxy = ProxyService::new(
        store.clone(),
        LeaseGate::new(store, 5.0),
        Box::new(transport),
        KEY,
    );
    (proxy, seen, lease)
}

// ------------------------------------------------------- forwarding

/// A caller's credential headers are stripped before the forward — in
/// every case shape (exact, mixed, upper) and for repeated names —
/// while ordinary headers ride along untouched.
#[test]
fn forwarded_requests_strip_caller_credentials_in_every_case_shape() {
    let (mut proxy, seen, lease) = active_proxy();
    let mut body: &[u8] = b"{}";
    let outcome = proxy.handle(
        &lease,
        "POST",
        "/v1/messages",
        vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("authorization".to_string(), "Bearer caller-a".to_string()),
            ("AUTHORIZATION".to_string(), "Bearer caller-b".to_string()),
            ("X-API-KEY".to_string(), "caller-x".to_string()),
            ("x-api-key".to_string(), "caller-y".to_string()),
            ("cookie".to_string(), "session=1".to_string()),
            ("Cookie".to_string(), "session=2".to_string()),
            ("accept".to_string(), "text/plain".to_string()),
        ],
        &mut body,
        // Past the gate's initial empty snapshot TTL (5.0): the check
        // rebuilds from the store and finds the active lease.
        11.0,
    );
    match outcome {
        ProxyOutcome::Delivered { status: 200, .. } => {}
        other => panic!("the request delivers, got {other:?}"),
    }

    let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
    let forwarded = seen.first().expect("the forward was logged");
    for (name, value) in &forwarded.headers {
        let lower = name.to_ascii_lowercase();
        assert!(
            lower != "authorization" || *value == format!("Bearer {TOKEN}"),
            "the only authorization is the lease's own: {name}: {value}"
        );
        assert!(
            lower != "cookie",
            "no caller cookie forwards: {name}: {value}"
        );
        assert!(
            lower != "x-api-key",
            "no caller api key forwards: {name}: {value}"
        );
    }
    assert!(
        forwarded
            .headers
            .iter()
            .any(|(name, value)| name == "accept" && value == "text/plain"),
        "ordinary headers ride along"
    );
    let authorizations = forwarded
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .count();
    assert_eq!(
        authorizations, 1,
        "exactly the leased credential's header remains"
    );
}

/// Header entries a hostile caller might send — empty values, an empty
/// name, whitespace values — never panic the forwarding: the request
/// delivers and the malformed material simply leaves with the rest.
#[test]
fn malformed_header_entries_never_panic_the_forwarding() {
    for headers in [
        vec![("accept".to_string(), String::new())],
        vec![(String::new(), "orphan-value".to_string())],
        vec![("content-type".to_string(), "   ".to_string())],
        Vec::new(),
    ] {
        let (mut proxy, seen, lease) = active_proxy();
        let mut body: &[u8] = b"";
        let outcome = proxy.handle(&lease, "GET", "/v1/messages", headers, &mut body, 11.0);
        match outcome {
            ProxyOutcome::Delivered { status: 200, .. } => {}
            other => panic!("headers passed the gate, got {other:?}"),
        }
        let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(seen.len(), 1, "the forward happened");
    }
}

// ------------------------------------------------- response parsing

/// The relay-answer parser accepts the shapes a real edge emits and
/// answers `None` for everything it cannot trust: malformed input in,
/// `None` out — no panic on any of it.
#[test]
fn response_parsing_accepts_edge_shapes_and_refuses_the_rest() {
    // The well-formed minimal answer, with a message-shaped reason.
    let parsed = parse_http_response(b"HTTP/1.1 200 OK\r\n\r\nbody").expect("minimal parses");
    assert_eq!(parsed.status, 200);
    assert!(parsed.headers.is_empty());
    assert_eq!(parsed.body, b"body");

    // An empty header value keeps its name with an empty value.
    let parsed = parse_http_response(b"HTTP/1.1 204 No Content\r\nx-empty:\r\n\r\n")
        .expect("an empty value parses");
    assert_eq!(parsed.status, 204);
    assert_eq!(parsed.headers, vec![("x-empty".to_string(), String::new())]);

    // Repeated names are kept whole and in order — no dedup, no panic;
    // names keep their case, values trim symmetrically.
    let parsed = parse_http_response(b"HTTP/1.1 200 OK\r\nx-a: first\r\nX-A:  second\r\n\r\n")
        .expect("repeated names parse");
    assert_eq!(
        parsed.headers,
        vec![
            ("x-a".to_string(), "first".to_string()),
            ("X-A".to_string(), "second".to_string()),
        ]
    );

    // A header line without its colon is skipped, not a panic; an
    // empty-named entry survives as the empty name.
    let parsed =
        parse_http_response(b"HTTP/1.1 200 OK\r\nmalformed\r\n: ghost\r\nmore: ok\r\n\r\n")
            .expect("a colon-less line does not sink the answer");
    assert_eq!(
        parsed.headers,
        vec![
            (String::new(), "ghost".to_string()),
            ("more".to_string(), "ok".to_string()),
        ]
    );

    // Everything unparsable is `None`: empty bytes, a status line with
    // no second token, a non-numeric status, a head with no blank-line
    // split.
    assert_eq!(parse_http_response(b""), None);
    assert_eq!(parse_http_response(b"\r\n\r\n"), None);
    assert_eq!(parse_http_response(b"HTTP/1.1\r\n\r\n"), None);
    assert_eq!(parse_http_response(b"HTTP/1.1 notanumber\r\n\r\n"), None);
    assert_eq!(parse_http_response(b"HTTP/1.1 200 OK"), None);
    assert_eq!(parse_http_response(b"garbage"), None);

    // Invalid UTF-8 in the head is refused, not decoded lossily (the
    // split exists, so this exercises the decoding check itself).
    assert_eq!(
        parse_http_response(&[0xff, 0xfe, b' ', b'2', b'0', b'0', b'\r', b'\n', b'\r', b'\n']),
        None
    );
}

/// The `content-length` contract: a longer body is cut to the declared
/// length, a declaration beyond the stream is clamped to what arrived,
/// and an unparsable length is ignored whole — none of it panics.
#[test]
fn content_length_edges_clamp_without_panicking() {
    let parsed = parse_http_response(b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nbodymore")
        .expect("the declared length cuts");
    assert_eq!(parsed.body, b"bod");

    let parsed = parse_http_response(b"HTTP/1.1 200 OK\r\ncontent-length: 999\r\n\r\nshort")
        .expect("an oversized declaration clamps");
    assert_eq!(parsed.body, b"short");

    let parsed = parse_http_response(b"HTTP/1.1 200 OK\r\ncontent-length: bogus\r\n\r\nwhole body")
        .expect("an unparsable length is ignored");
    assert_eq!(parsed.body, b"whole body");
}

// ------------------------------------------------------------ body cap

/// The cap's exact boundary (net-new over the `credproxy_tests.rs`
/// oversize case): a body exactly the cap streams whole, one byte over
/// rejects with the overrun named as `cap + 1` — the structural guard
/// the oversize rejection leans on.
#[test]
fn the_body_cap_rejects_exactly_one_byte_over_the_boundary() {
    let payload = vec![b'x'; 128];

    let exact = read_capped(&mut payload.as_slice(), 128).expect("a body at the cap streams whole");
    assert_eq!(exact.len(), 128);

    let mut one_over = payload.clone();
    one_over.push(b'x');
    match read_capped(&mut one_over.as_slice(), 128) {
        Err(BodyError::TooLarge { cap, read }) => {
            assert_eq!(cap, 128);
            assert_eq!(read, 129, "the overrun names the reader's stop point");
        }
        other => panic!("one byte over the cap rejects, got {other:?}"),
    }
}
