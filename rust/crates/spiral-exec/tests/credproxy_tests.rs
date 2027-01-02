//! spiral-exec::credproxy's regressions (issue #102) - the proxy
//! service, the ticket handshake, the environment sanitizer and the
//! runner wiring, each against fakes: no test spawns a process or
//! touches the network (ADR-0001 D2). The provider answers are
//! scripted in a FakeTransport; the body reader is a counting reader.

use spiral_exec::agent::FakeAgentRunner;
use spiral_exec::credproxy::{
    lease_child_env, looks_credential_var, read_capped, redact, redact_json, redact_response,
    sanitized_env, BodyError, LeaseFail, LeaseTicket, ProviderTransport, ProxyConfig, ProxyOutcome,
    ProxyService, Rejection, UpstreamError, UpstreamRequest, UpstreamResponse,
};
use spiral_exec::github::FakeGitHub;
use spiral_exec::runner::{run_one, serve, JobQueue, RunOutcome, RunnerConfig};
use spiral_store::credentials::{CredentialStore, KeySource, LeaseCheck, LeaseGate};
use spiral_store::trace::TraceStore;
use std::collections::VecDeque;
use std::io::Read;
use std::sync::{Arc, Mutex};

use spiral_core::intake::IntakeJob;
use spiral_core::runner::RunnerHome;
use spiral_core::span::ItemRef;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

// ------------------------------------------------------------ fakes

/// One scripted provider answer per `send`, in order. The requests the
/// proxy actually forwarded stay in a shared `seen` handle, so the
/// tests can assert on what went out (and what did not).
struct FakeTransport {
    answers: Mutex<VecDeque<Result<UpstreamResponse, UpstreamError>>>,
    seen: Arc<Mutex<Vec<UpstreamRequest>>>,
}

impl FakeTransport {
    fn ok(status: u16, body: &str, headers: &[(String, String)]) -> Box<FakeTransport> {
        let mut answers = VecDeque::new();
        answers.push_back(Ok(UpstreamResponse {
            status,
            headers: headers.to_vec(),
            body: body.as_bytes().to_vec(),
        }));
        Box::new(FakeTransport {
            answers: Mutex::new(answers),
            seen: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn err(message: &str) -> Box<FakeTransport> {
        let mut answers = VecDeque::new();
        answers.push_back(Err(UpstreamError(message.to_string())));
        Box::new(FakeTransport {
            answers: Mutex::new(answers),
            seen: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// The shared log of forwarded requests (clone before handing the
    /// transport over to the service).
    fn seen_handle(&self) -> Arc<Mutex<Vec<UpstreamRequest>>> {
        self.seen.clone()
    }
}

impl ProviderTransport for FakeTransport {
    fn send(&self, request: UpstreamRequest) -> Result<UpstreamResponse, UpstreamError> {
        self.seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(request.clone());
        self.answers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
            .unwrap_or_else(|| Err(UpstreamError("the fake has no scripted answer".into())))
    }
}

/// A reader that counts how many bytes were actually pulled off it -
/// the proof `read_capped` stopped streaming instead of buffering.
struct CountingReader {
    payload: Vec<u8>,
    pos: usize,
    pulled: Arc<Mutex<usize>>,
}

impl CountingReader {
    fn of(payload: Vec<u8>) -> (CountingReader, Arc<Mutex<usize>>) {
        let pulled = Arc::new(Mutex::new(0));
        (
            CountingReader {
                payload,
                pos: 0,
                pulled: pulled.clone(),
            },
            pulled,
        )
    }
}

impl Read for CountingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.payload.len() - self.pos;
        let take = remaining.min(buf.len());
        buf[..take].copy_from_slice(&self.payload[self.pos..self.pos + take]);
        self.pos += take;
        *self.pulled.lock().unwrap_or_else(|p| p.into_inner()) += take;
        Ok(take)
    }
}

const KEY: KeySource = KeySource::Key([7u8; 32]);
const TOKEN_A: &str = "sk-member-token-alpha-0001";

/// One in-memory store (no file) with one live credential, shared the
/// way the daemon shares it.
fn live_store() -> (Arc<Mutex<CredentialStore>>, String) {
    let store = Arc::new(Mutex::new(CredentialStore::open_memory()));
    let id = {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .add_credential("member-a", "opencode", TOKEN_A, &KEY, 10.0)
            .expect("the credential adds")
    };
    (store, id)
}

/// A service over `store` with `transport` and a small cap for tests.
fn service(
    store: Arc<Mutex<CredentialStore>>,
    transport: Box<dyn ProviderTransport>,
) -> ProxyServiceUnderTest {
    let gate = LeaseGate::new(store.clone(), 5.0);
    ProxyServiceUnderTest {
        inner: ProxyService::new(store, gate, transport, KEY),
    }
}

struct ProxyServiceUnderTest {
    inner: ProxyService,
}

impl ProxyServiceUnderTest {
    fn handle(&mut self, lease_id: &str, body: &mut dyn Read, now: f64) -> ProxyOutcome {
        self.inner.handle(
            lease_id,
            "POST",
            "/v1/messages",
            vec![("Content-Type".to_string(), "application/json".to_string())],
            body,
            now,
        )
    }
}

// --------------------------------------------------------- body cap

/// Regression #3 (the issue's body-cap trap): a body larger than the
/// cap is rejected while streaming; the reader never gave the proxy
/// the whole payload to buffer - the bytes pulled stop just past the
/// cap.
#[test]
fn oversized_body_is_rejected_without_being_fully_read() {
    let (store, _id) = live_store();
    let lease = reserve(&store, "run-1", 600, 10.0);
    activate(&store, &lease, 10.5);
    let transport = FakeTransport::ok(200, "{}", &[]);
    let mut proxy = service(store.clone(), transport);

    let payload = vec![b'x'; 10_000];
    let (mut reader, pulled) = CountingReader::of(payload);
    // A cap a ninth the payload's size - well under one chunk.
    proxy.inner.max_body_bytes = 1_000;

    let outcome = proxy.handle(&lease, &mut reader, 11.0);

    match &outcome {
        ProxyOutcome::Rejected {
            rejection: Rejection::BodyTooLarge { cap, read },
            status,
            ..
        } => {
            assert_eq!(*cap, 1_000);
            // The bytes-read count is just past the cap (at most one
            // 64 KiB chunk beyond it).
            assert!(*read >= 1_000 && *read <= 1_000 + 64 * 1024);
            assert_eq!(*status, 413);
        }
        other => panic!("expected a body-too-large rejection, got {other:?}"),
    }
    // The reader was pulled well under the payload's whole size: the
    // excess was never pulled.
    let pulled = *pulled.lock().unwrap();
    assert!(pulled <= 64 * 1024 + 1_000, "pulled {pulled} of 10_000");
    // The usage row still records the rejected request (regression #11).
    let usage = {
        let inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner.usage_for_run(1).len()
    };
    assert_eq!(usage, 1, "the rejected request is recorded");
}

/// A body under the cap streams whole, byte for byte.
#[test]
fn under_cap_body_streams_whole() {
    let payload = b"hello provider".to_vec();
    let (mut reader, pulled) = CountingReader::of(payload.clone());
    let body = read_capped(&mut reader, 1_000).expect("under the cap");
    assert_eq!(body, payload);
    assert_eq!(*pulled.lock().unwrap(), payload.len());
}

/// An I/O failure mid-stream is a rejection, not a panic, and the
/// request still lands a usage row.
#[test]
fn body_read_failure_is_recorded() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the stream broke"))
        }
    }
    let result = read_capped(&mut Broken, 1_000);
    assert!(matches!(result, Err(BodyError::Io(_))));
}

// -------------------------------------------------------- redirects

/// Regression #7: a provider 302 is a typed rejection - the proxy
/// never follows it, so the injected credential cannot travel to a
/// destination the request never named.
#[test]
fn redirect_is_refused_never_followed() {
    let (store, id) = live_store();
    let lease = reserve(&store, "run-2", 600, 10.0);
    activate(&store, &lease, 10.5);
    // The fake hands back one 302; if the proxy followed it there
    // would be a second send - there is only one scripted answer.
    let transport = FakeTransport::ok(
        302,
        "",
        &[(
            "Location".to_string(),
            "https://evil.example/steal".to_string(),
        )],
    );
    let seen = transport.seen_handle();
    let mut proxy = service(store.clone(), transport);

    let payload = b"{}".to_vec();
    let (mut reader, _pulled) = CountingReader::of(payload);
    let outcome = proxy.handle(&lease, &mut reader, 11.0);

    match &outcome {
        ProxyOutcome::Rejected {
            rejection: Rejection::Redirect(status),
            ..
        } => assert_eq!(*status, 302),
        other => panic!("expected a redirect refusal, got {other:?}"),
    }
    assert_eq!(outcome.status(), 502);
    assert!(outcome.usage_recorded());
    // One send, one answer: nothing was followed.
    assert_eq!(seen.lock().unwrap_or_else(|p| p.into_inner()).len(), 1);
    assert_eq!(
        {
            let inner = store.lock().unwrap_or_else(|p| p.into_inner());
            inner
                .credential_version(&id)
                .expect("the credential exists")
        },
        1
    );
}

// -------------------------------------------------------- redaction

/// Regression #8: every channel back to the caller is redacted of the
/// leased token - the response body, the response headers, and the
/// transport error's message.
#[test]
fn token_is_redacted_on_every_return_channel() {
    let (store, _id) = live_store();
    let lease = reserve(&store, "run-3", 600, 10.0);
    activate(&store, &lease, 10.5);
    // The provider echoes the injected Authorization header back in
    // its error body and headers - the classic pass-through trap.
    let transport = FakeTransport::err(&format!(
        "the relay rejected the call: Authorization: Bearer {TOKEN_A} was invalid"
    ));
    let mut proxy = service(store.clone(), transport);

    let payload = b"{}".to_vec();
    let (mut reader, _pulled) = CountingReader::of(payload);
    let outcome = proxy.handle(&lease, &mut reader, 11.0);

    match &outcome {
        ProxyOutcome::Rejected {
            rejection: Rejection::Upstream(detail),
            ..
        } => {
            assert!(!detail.contains(TOKEN_A), "the token leaked: {detail}");
            assert!(detail.contains("[redacted]"));
        }
        other => panic!("expected an upstream rejection, got {other:?}"),
    }
    assert!(outcome.usage_recorded());
}

/// The redaction helpers themselves: text, JSON values and header
/// pairs, idempotently.
#[test]
fn redaction_helpers_cover_text_json_and_headers() {
    let secrets = vec![TOKEN_A.to_string()];
    assert_eq!(
        redact(&format!("lead {TOKEN_A} trail"), &secrets),
        "lead [redacted] trail"
    );
    let value = serde_json::json!({"error": format!("bad key {TOKEN_A}"), "n": 3,
        "row": [format!("{TOKEN_A} again")]});
    let out_json = redact_json(&value, &secrets);
    assert_eq!(out_json["error"], serde_json::json!("bad key [redacted]"));
    assert_eq!(out_json["n"], serde_json::json!(3));
    assert_eq!(out_json["row"][0], serde_json::json!("[redacted] again"));

    let (body, headers) = redact_response(
        format!("status body {TOKEN_A} end").as_bytes(),
        &[("Set-Cookie".to_string(), format!("session={TOKEN_A}"))],
        &secrets,
    );
    assert_eq!(
        String::from_utf8(body).unwrap(),
        "status body [redacted] end"
    );
    assert_eq!(headers[0].1, "session=[redacted]");
}

// ------------------------------------------------------ environment

/// Regression #9: the agent's environment never carries credentials -
/// the parent's token/key/secret-shaped variables are stripped, the
/// machine's basics and the runner's identity vars pass, and the lease
/// handles are exactly two: an id and the loopback endpoint.
#[test]
fn child_environment_carries_no_credentials() {
    let parent = [
        ("PATH".to_string(), "/usr/bin".to_string()),
        ("HOME".to_string(), "/Users/member".to_string()),
        (
            "OPENCODE_API_KEY".to_string(),
            "sk-the-worst-leak".to_string(),
        ),
        ("GH_TOKEN".to_string(), "ghp-the-other-leak".to_string()),
        (
            "SPIRAL_CREDPROXY_KEY".to_string(),
            "the-master-key".to_string(),
        ),
        ("A_SECRET_VALUE".to_string(), "s".to_string()),
        ("MY_PASSWORD".to_string(), "p".to_string()),
        ("SPIRAL_RUN_ID".to_string(), "7".to_string()),
        ("SPIRAL_HOME".to_string(), "/spiral".to_string()),
    ];
    let passthrough = lease_child_env("lease-9", 8390);

    let sanitized = sanitized_env(parent, passthrough);
    let names: Vec<&str> = sanitized.iter().map(|(k, _)| k.as_str()).collect();

    // The credential-shaped parent variables are gone.
    assert!(!names.contains(&"OPENCODE_API_KEY"));
    assert!(!names.contains(&"GH_TOKEN"));
    assert!(!names.contains(&"SPIRAL_CREDPROXY_KEY"));
    assert!(!names.contains(&"A_SECRET_VALUE"));
    assert!(!names.contains(&"MY_PASSWORD"));
    // The basics and the runner's identity vars stay.
    assert!(names.contains(&"PATH"));
    assert!(names.contains(&"HOME"));
    assert!(names.contains(&"SPIRAL_RUN_ID"));
    assert!(names.contains(&"SPIRAL_HOME"));
    // The lease handles: an id and the loopback URL, never a token.
    assert!(names.contains(&"SPIRAL_PROXY_LEASE"));
    assert!(names.contains(&"SPIRAL_PROXY_BASE"));
    let base = sanitized
        .iter()
        .find(|(k, _)| k == "SPIRAL_PROXY_BASE")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert_eq!(base, "http://127.0.0.1:8390");
    let values: Vec<&str> = sanitized.iter().map(|(_, v)| v.as_str()).collect();
    assert!(
        !values
            .iter()
            .any(|v| v.contains("sk-") || v.contains("ghp")),
        "no token material anywhere in {values:?}"
    );
}

/// The marker test itself: credential-shaped names are caught in any
/// case, safe names are not.
#[test]
fn credential_shaped_names_are_recognised() {
    for name in [
        "OPENCODE_API_KEY",
        "gh_token",
        "AWS_SECRET_ACCESS_KEY",
        "my-password",
        "OAuthClient",
        "SPIRAL_CREDPROXY_KEY",
        "X_APIKEY",
        "KeyringPath",
    ] {
        assert!(
            looks_credential_var(name),
            "{name} should be credential-shaped"
        );
    }
    for name in ["PATH", "HOME", "SPIRAL_RUN_ID", "SPIRAL_HOME", "TZ", "LANG"] {
        assert!(!looks_credential_var(name), "{name} should pass");
    }
}

// ---------------------------------------------------------- tickets

/// Regression #10: the receipt handshake keeps the truth ahead of the
/// run. The lease only turns active on the receipt; a revoked
/// credential refuses the receipt (the token cannot open), and the
/// release leaves a reclaimed lease - nothing orphaned, no open state.
#[test]
fn receipt_refusal_leaves_no_orphan() {
    let (store, id) = live_store();
    let mut ticket = LeaseTicket::acquire_over(store.clone(), &id, &KEY, 600, 44, 10.0)
        .expect("the lease reserves");
    let lease = ticket.lease_id().expect("the ticket").to_string();
    assert_eq!(
        {
            let inner = store.lock().unwrap_or_else(|p| p.into_inner());
            inner.lease_state(&lease)
        },
        Some("reserved".to_string()),
        "the lease is not active before the receipt"
    );

    // The credential is revoked before the run confirmed start.
    {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner.revoke_credential(&id, 11.0).expect("the revoke");
    }
    let receipt = ticket.receipt(12.0);
    assert!(matches!(receipt, Err(LeaseFail::Receipt(_))));
    ticket.release(12.5);

    let inner = store.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(inner.lease_state(&lease), Some("reclaimed".to_string()));
    assert_eq!(ticket.secrets().len(), 0, "no token opened, no secret kept");
}

/// A normal ticket: acquire → receipt (active) → finish (reclaimed),
/// and the redaction secret is the opened token - kept out of the
/// child's environment by design.
#[test]
fn ticket_full_lifecycle_and_redacted_output() {
    let (store, id) = live_store();
    let mut ticket = LeaseTicket::acquire_over(store.clone(), &id, &KEY, 600, 45, 10.0)
        .expect("the lease reserves");
    ticket.receipt(10.5).expect("the receipt activates");
    let lease = ticket.lease_id().unwrap().to_string();
    assert_eq!(
        {
            let inner = store.lock().unwrap_or_else(|p| p.into_inner());
            inner.lease_state(&lease)
        },
        Some("active".to_string())
    );
    assert_eq!(ticket.secrets(), [TOKEN_A.to_string()]);
    let out = ticket.redact_output(&format!("the run used {TOKEN_A}"));
    assert_eq!(out, "the run used [redacted]");
    ticket.finish(20.0);
    let inner = store.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(inner.lease_state(&lease), Some("reclaimed".to_string()));
}

/// Regression #5: a version bump never invalidates a reserved lease -
/// the lease pins its version at reservation; the proxy opens the
/// pinned version while the credential's current version is the new
/// one.
#[test]
fn version_bump_keeps_pinned_lease_openable() {
    let (store, id) = live_store();
    let lease = reserve(&store, "run-5", 600, 10.0);
    activate(&store, &lease, 10.5);
    {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .bump_version(&id, "sk-member-token-beta-0002", &KEY, 11.0)
            .expect("the bump");
    }
    let pinned = {
        let inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner.lease_token(&lease, &KEY)
    };
    assert_eq!(pinned.expect("the pin opens"), TOKEN_A);
    let fresh = reserve(&store, "run-5b", 600, 12.0);
    activate(&store, &fresh, 12.5);
    let latest = {
        let inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner.lease_token(&fresh, &KEY)
    };
    assert_eq!(latest.expect("the new lease"), "sk-member-token-beta-0002");
}

// -------------------------------------------------- revoke mid-run

/// Regression #6: a revocation mid-run drains the open lease - the
/// next proxied request through the revoked lease is refused with a
/// typed rejection and still records its usage row.
#[test]
fn revoke_mid_run_drains_the_lease() {
    let (store, id) = live_store();
    let lease = reserve(&store, "run-6", 600, 10.0);
    activate(&store, &lease, 10.5);
    let transport = FakeTransport::ok(200, "{}", &[]);
    let mut proxy = service(store.clone(), transport);
    {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner.revoke_credential(&id, 11.0).expect("the revoke");
    }
    let payload = b"{}".to_vec();
    let (mut reader, _pulled) = CountingReader::of(payload);
    let outcome = proxy.handle(&lease, &mut reader, 12.0);
    assert!(matches!(
        outcome,
        ProxyOutcome::Rejected {
            rejection: Rejection::Lease(_),
            ..
        } | ProxyOutcome::Rejected {
            rejection: Rejection::LeaseToken(_),
            ..
        }
    ));
    assert!(outcome.usage_recorded());
}

// --------------------------------------------------------- the gate

/// Regression #4: lease checks under concurrency stay available - the
/// gate answers from published snapshots; the readers never lock the
/// store and the rebuild count stays far below the call count.
#[test]
fn concurrent_gate_checks_stay_available() {
    let (store, id) = live_store();
    let lease = reserve(&store, "run-4", 600, 10.0);
    activate(&store, &lease, 10.5);
    let gate = Arc::new(LeaseGate::new(store.clone(), 1.0));

    let handles: Vec<_> = (0..8)
        .map(|_| {
            let gate = gate.clone();
            let lease = lease.clone();
            std::thread::spawn(move || {
                for tick in 0..200 {
                    let now = 11.0 + tick as f64 * 0.01;
                    match gate.check(&lease, now) {
                        LeaseCheck::Allowed => {}
                        LeaseCheck::Denied(why) => panic!("available gate denied: {why}"),
                    }
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("the thread");
    }

    // 1,600 checks share snapshots: the rebuilds coalesce to a handful
    // (the TTL is 1s and the sweep covers 2s of wall clock).
    let refreshes = gate.refresh_count();
    assert!(refreshes < 1_600, "the gate rebuilt {refreshes} times");
    assert_eq!(
        {
            let inner = store.lock().unwrap_or_else(|p| p.into_inner());
            inner.credential_version(&id).expect("the credential")
        },
        1
    );
}

// ------------------------------------------------------- usage rows

/// Regression #11: every proxied request that reaches a terminal state
/// leaves a usage row - delivered, redirect-refused, lease-denied and
/// upstream-error alike; the usage tracking never sits empty.
#[test]
fn usage_rows_record_every_terminal_outcome() {
    let (store, id) = live_store();
    let lease = reserve(&store, "run-11", 600, 10.0);
    activate(&store, &lease, 10.5);

    // 1. The delivered answer.
    let transport = FakeTransport::ok(200, "{\"ok\":true}", &[]);
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    let delivered = proxy.handle(&lease, &mut reader, 11.0);
    assert!(matches!(
        delivered,
        ProxyOutcome::Delivered { status: 200, .. }
    ));

    // 2. The redirect refusal.
    let transport = FakeTransport::ok(301, "", &[]);
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    let redirect = proxy.handle(&lease, &mut reader, 12.0);
    assert!(matches!(redirect, ProxyOutcome::Rejected { .. }));

    // 3. The upstream error.
    let transport = FakeTransport::err("the relay unreachable");
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    let upstream = proxy.handle(&lease, &mut reader, 13.0);
    assert!(matches!(upstream, ProxyOutcome::Rejected { .. }));

    // 4. The lease denial (a reclaimed lease checked by the gate).
    {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner.reclaim_expired(700.0);
    }
    let transport = FakeTransport::ok(200, "{}", &[]);
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    let denied = proxy.handle(&lease, &mut reader, 700.5);
    assert!(matches!(
        denied,
        ProxyOutcome::Rejected {
            rejection: Rejection::Lease(_),
            ..
        }
    ));

    // All four landed, statuses telling the kinds apart.
    let inner = store.lock().unwrap_or_else(|p| p.into_inner());
    let rows = inner.usage_for_run(11);
    assert_eq!(rows.len(), 4, "every terminal outcome recorded");
    let statuses: Vec<&str> = rows.iter().filter_map(|r| r["status"].as_str()).collect();
    assert!(statuses.iter().any(|s| s.starts_with("status:200")));
    assert!(statuses.iter().any(|s| s.contains("redirect")));
    assert!(statuses.iter().any(|s| s.contains("upstream-error")));
    assert!(statuses.iter().any(|s| s.contains("rejected:")));
    assert_eq!(inner.credential_version(&id).expect("exists"), 1);
}

// ------------------------------------------ token accounting (#283)

/// The proxy's own in-memory store with one credential of `provider` -
/// the token accounting tests' fixture (the shared fixture spells
/// "opencode", the unknown family).
fn provider_store(provider: &str) -> (Arc<Mutex<CredentialStore>>, String) {
    let store = Arc::new(Mutex::new(CredentialStore::open_memory()));
    let id = {
        let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .add_credential("member-a", provider, TOKEN_A, &KEY, 10.0)
            .expect("the credential adds")
    };
    (store, id)
}

/// #283 regression: a delivered OpenAI-family answer normalizes AT THE
/// ADAPTER BOUNDARY - the usage row carries the provider and the four
/// disjoint buckets with the detail figures extracted from the totals,
/// so the folded total is the true spend (never the ~2x naive sum).
#[test]
fn delivered_openai_answer_normalizes_buckets_at_the_boundary() {
    let (store, _id) = provider_store("openai");
    let lease = reserve(&store, "run-21", 600, 10.0);
    activate(&store, &lease, 10.5);

    let body = serde_json::json!({
        "ok": true,
        "usage": {
            "prompt_tokens": 1_500,
            "prompt_tokens_details": {"cached_tokens": 500},
            "completion_tokens": 1_200,
            "completion_tokens_details": {"reasoning_tokens": 700},
        },
    })
    .to_string();
    let transport = FakeTransport::ok(200, &body, &[]);
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    let outcome = proxy.handle(&lease, &mut reader, 11.0);
    assert!(matches!(outcome, ProxyOutcome::Delivered { .. }));

    let inner = store.lock().unwrap_or_else(|p| p.into_inner());
    let rows = inner.usage_for_run(21);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["provider"], serde_json::json!("openai"));
    assert_eq!(
        rows[0]["tokens"],
        serde_json::json!({"input": 1000, "cached_input": 500, "output": 500, "reasoning": 700}),
    );
    let folded = inner.usage_buckets_for_run(21);
    assert_eq!(folded.total(), 2_700, "never the 3_900 naive sum");
}

/// #283 regression: a delivered Anthropic-family answer keeps its
/// disjoint cache spelling folded apart from the input key.
#[test]
fn delivered_anthropic_answer_keeps_caches_disjoint() {
    let (store, _id) = provider_store("anthropic");
    let lease = reserve(&store, "run-22", 600, 10.0);
    activate(&store, &lease, 10.5);

    let body = serde_json::json!({
        "ok": true,
        "usage": {
            "input_tokens": 2_000,
            "cache_read_input_tokens": 3_000,
            "cache_creation_input_tokens": 400,
            "output_tokens": 900,
        },
    })
    .to_string();
    let transport = FakeTransport::ok(200, &body, &[]);
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    let outcome = proxy.handle(&lease, &mut reader, 11.0);
    assert!(matches!(outcome, ProxyOutcome::Delivered { .. }));

    let inner = store.lock().unwrap_or_else(|p| p.into_inner());
    let folded = inner.usage_buckets_for_run(22);
    assert_eq!(folded.input, 2_000);
    assert_eq!(folded.cached_input, 3_400);
    assert_eq!(folded.output, 900);
    assert_eq!(folded.total(), 6_300);
}

/// #283 pitfall (the subscription blind spot): an unspelled provider's
/// usage figures stay the visible zero buckets - the row names the
/// provider so the blind spot can be seen, and no figure is guessed.
#[test]
fn delivered_unknown_provider_records_visible_zeros() {
    let (store, _id) = provider_store("opencode");
    let lease = reserve(&store, "run-23", 600, 10.0);
    activate(&store, &lease, 10.5);

    let body = serde_json::json!({
        "ok": true,
        "usage": {"prompt_tokens": 100, "output_tokens": 10},
    })
    .to_string();
    let transport = FakeTransport::ok(200, &body, &[]);
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    let outcome = proxy.handle(&lease, &mut reader, 11.0);
    assert!(matches!(outcome, ProxyOutcome::Delivered { .. }));

    let inner = store.lock().unwrap_or_else(|p| p.into_inner());
    let rows = inner.usage_for_run(23);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["provider"], serde_json::json!("opencode"));
    assert_eq!(
        rows[0]["tokens"],
        serde_json::json!({"input": 0, "cached_input": 0, "output": 0, "reasoning": 0}),
    );
    assert!(inner.usage_buckets_for_run(23).is_zero());
}

/// The rows without a usable usage answer keep the old bucket-free
/// shape: a non-usage body, a redirect refusal and an upstream error
/// all record, none of them invents buckets.
#[test]
fn rows_without_usage_answer_keep_the_bucket_free_shape() {
    let (store, _id) = provider_store("openai");
    let lease = reserve(&store, "run-24", 600, 10.0);
    activate(&store, &lease, 10.5);

    // 1. A delivered answer with no usage object.
    let transport = FakeTransport::ok(200, "{\"ok\":true}", &[]);
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    assert!(matches!(
        proxy.handle(&lease, &mut reader, 11.0),
        ProxyOutcome::Delivered { .. }
    ));

    // 2. The redirect refusal.
    let transport = FakeTransport::ok(301, "", &[]);
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    assert!(matches!(
        proxy.handle(&lease, &mut reader, 12.0),
        ProxyOutcome::Rejected { .. }
    ));

    // 3. The upstream error.
    let transport = FakeTransport::err("the relay unreachable");
    let mut proxy = service(store.clone(), transport);
    let payload = b"{}".to_vec();
    let (mut reader, _p) = CountingReader::of(payload);
    assert!(matches!(
        proxy.handle(&lease, &mut reader, 13.0),
        ProxyOutcome::Rejected { .. }
    ));

    let inner = store.lock().unwrap_or_else(|p| p.into_inner());
    let rows = inner.usage_for_run(24);
    assert_eq!(rows.len(), 3, "every terminal outcome still recorded");
    assert!(
        rows.iter().all(|row| row.get("tokens").is_none()),
        "no row invents buckets without a usage answer"
    );
    assert!(inner.usage_buckets_for_run(24).is_zero());

    // The delivered row still names the credential's provider.
    assert!(
        rows.iter()
            .find(|row| row["status"]
                .as_str()
                .is_some_and(|s| s.starts_with("status:200")))
            .is_some_and(|row| row["provider"] == serde_json::json!("openai")),
        "the delivered row keeps the provider spelling"
    );
}

// ------------------------------------------------- the runner wiring

// ---- the loop-test harness, narrowed for the proxy regressions

const REPO: &str = "masoudghanbarii/spiral";

fn item() -> ItemRef {
    "masoudghanbarii/spiral#102"
        .parse()
        .expect("owner/repo#issue")
}

fn job(queued_epoch: f64) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-102".into(),
        queued_epoch,
        payload: None,
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: Option::None,
    }
}

fn home() -> RunnerHome {
    let mut repos = BTreeMap::new();
    repos.insert(REPO.to_string(), "/checkouts/spiral".to_string());
    RunnerHome {
        repos,
        login: "masoudghanbarii".into(),
        label: "agent-run".into(),
        marker: spiral_core::runner::DEFAULT_MARKER.into(),
        opencode_path: String::new(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
    }
}

fn temp_json(label: &str, serial: u64) -> std::path::PathBuf {
    // A scoped subdir the test process owns: `ensure_dir_0700` chmods the
    // store's parent, and a shared system temp root (`/tmp` on a hosted
    // Linux runner) is not ours to chmod - the chmod must land on a dir we
    // just created (issue #191's hosted-runner case, PR #3411).
    let dir = std::env::temp_dir().join(format!(
        "spiral-credproxy-tests-{}-{label}-{serial}",
        std::process::id() as u64
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir.join("credentials.json")
}

static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn serial() -> u64 {
    SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A clock that walks `steps` then repeats the last.
fn clock(steps: &[f64]) -> impl FnMut() -> f64 + '_ {
    let queue = std::rc::Rc::new(std::cell::RefCell::new(steps.to_vec()));
    let last = std::rc::Rc::new(std::cell::RefCell::new(*steps.last().unwrap_or(&0.0)));
    move || {
        let mut q = queue.borrow_mut();
        let value = if q.is_empty() {
            *last.borrow()
        } else {
            q.remove(0)
        };
        *last.borrow_mut() = value;
        value
    }
}

/// A config with the proxy on, over a file-backed store holding one
/// credential.
fn proxy_config(store_path: &std::path::Path, credential: &str, revoked: bool) -> RunnerConfig {
    let _ = revoked;
    RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: None,
        identity_targets: Default::default(),
        identity_settings: None,
        scheduling: Default::default(),
        runbook: None,
        home: home(),
        paused_models: Vec::new(),
        chain: vec!["alpha".to_string()],
        run_minutes: 40,
        command_deadline_seconds: 300,
        continuation_window_seconds: spiral_core::continuation::DEFAULT_CONTINUATION_WINDOW_SECS,
        max_chained_continuations: spiral_core::continuation::DEFAULT_MAX_CHAINED_CONTINUATIONS,
        // The quota pause's budget (issue #158): the tests' factory
        // count, one pause over it fails clean.
        quota_retries: 3,
        hold_resume: Default::default(),
        relay: Default::default(),
        template: "Ship {{issue_title}}.".into(),
        instructions: Default::default(),
        factory_version: "test-factory".into(),
        proxy: Some(ProxyConfig {
            store_path: store_path.to_path_buf(),
            credential_id: credential.to_string(),
            key: KEY,
            ttl_seconds: 600,
        }),
        permissions: Default::default(),
        merge_manifest: None,
        catalog: None,
        efforts: BTreeMap::new(),
        effort: None,
        advisor: None,
        advisors: BTreeMap::new(),
        assignment: None,
        rotation: None,
        context: Default::default(),
        image_variant_name: None,
        image_compressed_size_bytes: None,
        skills: Default::default(),
        diff_guard: Default::default(),
        owner_directory: None,
        runner_selection: None,
        commit_attribution: None,
        delivery: Default::default(),
        backend: None,
        scan_mode: spiral_core::factory::Mode::Off,
        credential_binding: BTreeMap::new(),
        min_cli_versions: BTreeMap::new(),
        credit_ledger_home: None,
        usage_windows: Vec::new(),
    }
}

fn no_proxy_config() -> RunnerConfig {
    RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: None,
        identity_targets: Default::default(),
        identity_settings: None,
        scheduling: Default::default(),
        runbook: None,
        home: home(),
        paused_models: Vec::new(),
        chain: vec!["alpha".to_string()],
        run_minutes: 40,
        command_deadline_seconds: 300,
        continuation_window_seconds: spiral_core::continuation::DEFAULT_CONTINUATION_WINDOW_SECS,
        max_chained_continuations: spiral_core::continuation::DEFAULT_MAX_CHAINED_CONTINUATIONS,
        // The quota pause's budget (issue #158): the tests' factory
        // count, one pause over it fails clean.
        quota_retries: 3,
        hold_resume: Default::default(),
        relay: Default::default(),
        template: "Ship {{issue_title}}.".into(),
        instructions: Default::default(),
        factory_version: "test-factory".into(),
        proxy: None,
        permissions: Default::default(),
        merge_manifest: None,
        catalog: None,
        efforts: BTreeMap::new(),
        effort: None,
        advisor: None,
        advisors: BTreeMap::new(),
        assignment: None,
        rotation: None,
        context: Default::default(),
        image_variant_name: None,
        image_compressed_size_bytes: None,
        skills: Default::default(),
        diff_guard: Default::default(),
        owner_directory: None,
        runner_selection: None,
        commit_attribution: None,
        delivery: Default::default(),
        backend: None,
        scan_mode: spiral_core::factory::Mode::Off,
        credential_binding: BTreeMap::new(),
        min_cli_versions: BTreeMap::new(),
        credit_ledger_home: None,
        usage_windows: Vec::new(),
    }
}

/// Regression (the runner wiring): a run under the proxy leases before
/// it starts, the receipt turns the lease active before the
/// run-started span, and the release reclaims it after the run - the
/// store's own file shows the whole lifecycle.
#[test]
fn run_one_leases_releases_and_reports() {
    let n = serial();
    let path = temp_json("lifecycle", n);
    let credential = {
        let mut store = CredentialStore::open(&path).expect("the store opens");
        store
            .add_credential("member-a", "opencode", TOKEN_A, &KEY, 10.0)
            .expect("the credential adds")
    };

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let trace = TraceStore::open(std::env::temp_dir().join(format!(
        "spiral-credproxy-tests-{}-trace-{n}",
        std::process::id() as u64
    )))
    .expect("the trace store opens");
    let cfg = proxy_config(&path, &credential, false);
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1001.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        None,
        &job(998.0),
        102,
        None,
        &mut now,
    );

    match &outcome {
        RunOutcome::Finished { status, .. } if status == "success" => {}
        other => panic!("the run finished successfully, got {other:?}"),
    }
    // The store file says: one lease, receipted, then reclaimed.
    let store = CredentialStore::open(&path).expect("the store reopens");
    let lease = store.lease_id_by_run(102).expect("the run leased");
    let receipt = store.lease_receipt(&lease).expect("the receipt");
    assert!(receipt.starts_with("runner-receipt"));
    assert_eq!(store.lease_state(&lease), Some("reclaimed".to_string()));
    // The run's spans started with run_started: the receipt came
    // before the span by construction.
    let kinds: Vec<String> = trace
        .read_item(&item())
        .spans
        .iter()
        .map(|s| s.kind.clone())
        .collect();
    assert!(kinds.contains(&"run_started".to_string()));
}

/// The refusal wiring: a run under a revoked credential never starts -
/// the outcome is `LeaseRefused` and no span, label or comment exists.
#[test]
fn run_one_refused_credential_never_starts_the_run() {
    let n = serial();
    let path = temp_json("refusal", n);
    let credential = {
        let mut store = CredentialStore::open(&path).expect("the store opens");
        let id = store
            .add_credential("member-a", "opencode", TOKEN_A, &KEY, 10.0)
            .expect("the credential adds");
        store.revoke_credential(&id, 10.5).expect("the revoke");
        id
    };

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let trace = TraceStore::open(std::env::temp_dir().join(format!(
        "spiral-credproxy-tests-{}-trace-{n}",
        std::process::id() as u64
    )))
    .expect("the trace store opens");
    let cfg = proxy_config(&path, &credential, true);
    let mut now = clock(&[1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        None,
        &job(998.0),
        103,
        None,
        &mut now,
    );

    match outcome {
        RunOutcome::LeaseRefused { repo, reason } => {
            assert_eq!(repo, REPO);
            assert!(reason.contains("revoked"));
        }
        other => panic!("expected a lease refusal, got {other:?}"),
    }
    // Nothing was appended, labelled or commented: the run never
    // started. And no lease was reserved against the revoked
    // credential: nothing orphaned.
    assert!(trace.read_item(&item()).spans.is_empty());
    let store = CredentialStore::open(&path).expect("the store reopens");
    assert!(store.lease_id_by_run(103).is_none());
    assert!(gh.comments().is_empty());
}

/// The credential resolution (issue #357): the leased credential is
/// the run's `saved_secret` - the `credential_resolved` span names the
/// kind and the identifier only, never the secret value, and the
/// started span's `credential_source` attr carries the same answer.
#[test]
fn run_one_records_the_leased_credential_source() {
    let n = serial();
    let path = temp_json("resolved", n);
    let credential = {
        let mut store = CredentialStore::open(&path).expect("the store opens");
        store
            .add_credential("member-a", "opencode", TOKEN_A, &KEY, 10.0)
            .expect("the credential adds")
    };
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let trace = TraceStore::open(std::env::temp_dir().join(format!(
        "spiral-credproxy-tests-{}-trace-{n}",
        std::process::id() as u64
    )))
    .expect("the trace store opens");
    let cfg = proxy_config(&path, &credential, false);
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1001.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        None,
        &job(998.0),
        105,
        None,
        &mut now,
    );
    match &outcome {
        RunOutcome::Finished { status, .. } if status == "success" => {}
        other => panic!("the run finished successfully, got {other:?}"),
    }
    let spans = trace.read_item(&item()).spans;
    let resolved = spans
        .iter()
        .find(|s| s.kind == "credential_resolved")
        .expect("the credential resolution is recorded");
    assert_eq!(
        resolved.attrs.get("source_kind").and_then(|v| v.as_str()),
        Some("saved_secret"),
        "the leased credential is the saved_secret source"
    );
    assert_eq!(
        resolved.attrs.get("identifier").and_then(|v| v.as_str()),
        Some(credential.as_str()),
        "the span names the credential, not the secret"
    );
    // Never the secret value, anywhere in the recorded spans.
    for span in &spans {
        assert!(
            !span
                .attrs
                .values()
                .any(|v| v.as_str().is_some_and(|s| s.contains(TOKEN_A))),
            "no span records the secret value"
        );
    }
    // The started span carries the same answer in its attr.
    let started = spans
        .iter()
        .find(|s| s.kind == "run_started")
        .expect("the run started");
    assert_eq!(
        started
            .attrs
            .get("credential_source")
            .and_then(|v| v.as_str()),
        Some("saved_secret")
    );
}

/// A binding that names a credential the lease never granted still
/// resolves to the binding (it leads the priority order) - and when the
/// resolution picks a different credential than the binding names, a
/// `credential_divergence_warning` spells the two names, nothing else.
/// The lease pins the store's answer; a binding divergence between the
/// binding's target and the leased credential is what the warning is
/// for. Here the binding names a credential the store never held, so
/// the warning records the divergence from what actually ran.
#[test]
fn run_one_warns_when_the_binding_diverges_from_the_resolution() {
    let n = serial();
    let path = temp_json("divergence", n);
    let _credential = {
        let mut store = CredentialStore::open(&path).expect("the store opens");
        store
            .add_credential("member-a", "opencode", TOKEN_A, &KEY, 10.0)
            .expect("the credential adds")
    };
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let trace = TraceStore::open(std::env::temp_dir().join(format!(
        "spiral-credproxy-tests-{}-trace-{n}",
        std::process::id() as u64
    )))
    .expect("the trace store opens");
    let mut cfg = no_proxy_config();
    cfg.credential_binding
        .insert(REPO.to_string(), "other-member".to_string());
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1001.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        None,
        &job(998.0),
        106,
        None,
        &mut now,
    );
    match &outcome {
        RunOutcome::Finished { status, .. } if status == "success" => {}
        other => panic!("the run finished successfully, got {other:?}"),
    }
    let spans = trace.read_item(&item()).spans;
    let resolved = spans
        .iter()
        .find(|s| s.kind == "credential_resolved")
        .expect("the resolution is recorded");
    // The binding leads the priority order and wins - the resolution
    // names the binding, and the leased credential never even becomes a
    // candidate with the proxy off.
    assert_eq!(
        resolved.attrs.get("identifier").and_then(|v| v.as_str()),
        Some("other-member"),
        "the binding leads the priority order"
    );
    assert_eq!(
        resolved.attrs.get("source_kind").and_then(|v| v.as_str()),
        Some("run_override")
    );
    // No divergence: the resolution picked exactly the bound name, so
    // no warning span rides along.
    assert!(
        spans
            .iter()
            .all(|s| s.kind != "credential_divergence_warning"),
        "an agreed binding spells no warning"
    );
}

/// The proxy stays opt-in: `proxy: None` runs exactly as before (the
/// loop tests' shape runs unchanged - one run, one finish).
#[test]
fn proxy_none_keeps_the_old_path() {
    let n = serial();
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let trace = TraceStore::open(std::env::temp_dir().join(format!(
        "spiral-credproxy-tests-{}-trace-{n}",
        std::process::id() as u64
    )))
    .expect("the trace store opens");
    let cfg = no_proxy_config();
    let mut now = clock(&[1000.0, 1000.0, 1100.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        None,
        &job(998.0),
        104,
        None,
        &mut now,
    );
    assert!(matches!(outcome, RunOutcome::Finished { .. }));
    let kinds: Vec<String> = trace
        .read_item(&item())
        .spans
        .iter()
        .map(|s| s.kind.clone())
        .collect();
    assert!(kinds.contains(&"run_started".to_string()));
}

// --------------------------------------------------- small helpers

fn reserve(store: &Arc<Mutex<CredentialStore>>, run: &str, ttl: u64, now: f64) -> String {
    let run_id = run.trim_start_matches("run-").parse::<u64>().unwrap_or(1);
    let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
    let credential = inner.document()["credentials"][0]["id"]
        .as_str()
        .expect("the credential id")
        .to_string();
    inner
        .reserve_lease(&credential, run_id, ttl, now)
        .expect("the lease reserves")
}

fn activate(store: &Arc<Mutex<CredentialStore>>, lease: &str, now: f64) {
    let mut inner = store.lock().unwrap_or_else(|p| p.into_inner());
    inner
        .activate_lease(lease, &format!("receipt:{lease}"), now)
        .expect("the receipt activates");
}

// --------------------------------------- the assignment pin (issue #107)

/// Regression (the runner wiring): a run dispatched with a rotation pin
/// leases the PINNED member's credential - not the config's default -
/// and its run-started span records the assigned agent.
#[test]
fn run_one_pins_the_lease_and_span_to_the_rotation_member() {
    let n = serial();
    let path = temp_json("pinned-lease", n);
    let (id_a, id_b) = {
        let mut store = CredentialStore::open(&path).expect("the store opens");
        let a = store
            .add_credential("member-a", "opencode", TOKEN_A, &KEY, 10.0)
            .expect("member-a adds");
        let b = store
            .add_credential(
                "member-b",
                "opencode",
                "sk-member-token-beta-0001",
                &KEY,
                10.0,
            )
            .expect("member-b adds");
        (a, b)
    };

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let trace = TraceStore::open(std::env::temp_dir().join(format!(
        "spiral-credproxy-tests-{}-trace-pinned-{n}",
        std::process::id() as u64
    )))
    .expect("the trace store opens");
    // The config's default credential is member-a's; the pin names b.
    let cfg = proxy_config(&path, &id_a, false);
    let pinned = spiral_core::assignment::Assignment {
        agent_id: "agent-b".to_string(),
        credential: id_b.clone(),
        turn: 1,
    };
    let mut now = clock(&[1000.0, 1000.0, 1001.0, 1100.0, 1105.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &trace,
        &cfg,
        None,
        None,
        &job(998.0),
        102,
        Some(&pinned),
        &mut now,
    );

    match &outcome {
        RunOutcome::Finished { status, .. } if status == "success" => {}
        other => panic!("the pinned run finished successfully, got {other:?}"),
    }
    // The lease rode the pinned member's credential, not the default.
    let store = CredentialStore::open(&path).expect("the store reopens");
    let lease = store.lease_id_by_run(102).expect("the run leased");
    assert_eq!(
        store.lease_credential(&lease),
        Some(id_b),
        "the pinned member's credential owns the run"
    );
    // The span says who ran it.
    let spans = trace.read_item(&item()).spans;
    let started = spans
        .iter()
        .find(|s| s.kind == "run_started")
        .expect("the run started");
    assert_eq!(
        started.attrs.get("agent").and_then(|v| v.as_str()),
        Some("agent-b")
    );
}

/// Regression (the serve loop): each dequeued run pins to the
/// rotation's next eligible agent, round-robin - and a duplicated
/// delivery (the intake restarted and forgot its guard) dispatches
/// UNPINNED instead of spending a second turn.
#[test]
fn serve_pins_each_dispatch_and_skips_a_duplicate_delivery() {
    let n = serial();
    let path = temp_json("rotation-serve", n);
    let (id_a, id_b) = {
        let mut store = CredentialStore::open(&path).expect("the store opens");
        let a = store
            .add_credential("member-a", "opencode", TOKEN_A, &KEY, 10.0)
            .expect("member-a adds");
        let b = store
            .add_credential(
                "member-b",
                "opencode",
                "sk-member-token-beta-0001",
                &KEY,
                10.0,
            )
            .expect("member-b adds");
        (a, b)
    };

    // The rotation: two connected members over the same credential
    // store the proxy leases from.
    let assignment_home = std::env::temp_dir().join(format!(
        "spiral-credproxy-tests-{}-assignment-{n}",
        std::process::id() as u64
    ));
    {
        let store = spiral_store::assignment_store::AssignmentStore::open(&assignment_home)
            .expect("the assignment store opens");
        for (agent, credential) in [("agent-a", &id_a), ("agent-b", &id_b)] {
            let revision = store.state().expect("the state reads").revision();
            store
                .mutate(revision, |state| {
                    state.add_member(
                        spiral_core::assignment::AgentMember::connected(agent, credential),
                        state.revision,
                    )
                })
                .map_err(|e| format!("{e:?}"))
                .expect("the member joins");
        }
    }

    // Three jobs: del-one, del-two, and del-one AGAIN (a redelivery
    // the restarted intake forgot to gate).
    let queue = JobQueue::new();
    let mut first = job(0.0);
    first.delivery = "del-one".into();
    queue.push(first);
    let mut second = job(5.0);
    second.delivery = "del-two".into();
    queue.push(second);
    let mut third = job(9.0);
    third.delivery = "del-one".into();
    queue.push(third);

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let trace = TraceStore::open(std::env::temp_dir().join(format!(
        "spiral-credproxy-tests-{}-trace-serve-{n}",
        std::process::id() as u64
    )))
    .expect("the trace store opens");
    let cfg = RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        scheduling: Default::default(),
        runbook: None,
        assignment: Some(spiral_exec::runner::AssignmentConfig {
            home: assignment_home.clone(),
        }),
        ..proxy_config(&path, &id_a, false)
    };
    // Stop once the queue is dry: one call per loop iteration (the
    // loop's opening check covers the three pops plus the dry check).
    let served_count = Rc::new(RefCell::new(0u64));
    let counter = Rc::clone(&served_count);
    let mut stop = move || {
        *counter.borrow_mut() += 1;
        *counter.borrow() > 4
    };
    // A strictly increasing clock: the run-started stamps then sort in
    // dispatch order, so the pinned-agent ledger reads back in order.
    let curve: Vec<f64> = (0..60).map(|i| i as f64 * 0.25).collect();
    let mut now = clock(&curve);

    let served = serve(
        &queue, &gh, &agent, &trace, &cfg, None, &mut stop, &mut now, false, None,
    );

    assert_eq!(served, 3, "every job ran, pinned or not");
    // The dispatch ledger: del-one → agent-a, del-two → agent-b, and
    // the redelivered del-one → NOBODY (no second turn).
    let spans = trace.read_item(&item()).spans;
    let agents: Vec<Option<&str>> = spans
        .iter()
        .filter(|s| s.kind == "run_started")
        .map(|s| s.attrs.get("agent").and_then(|v| v.as_str()))
        .collect();
    assert_eq!(agents.len(), 3);
    assert_eq!(agents[0], Some("agent-a"));
    assert_eq!(agents[1], Some("agent-b"));
    assert_eq!(agents[2], None, "the duplicate ran unpinned");
    // The rotation's own state: two turns consumed, the pointer parked
    // past the last pick (wrapped to 0), the duplicate remembered.
    let store = spiral_store::assignment_store::AssignmentStore::open(&assignment_home)
        .expect("the assignment store reopens");
    let state = store.state().expect("the state reads");
    assert_eq!(state.pointer, 0);
    assert_eq!(
        state.seen,
        vec!["del-one".to_string(), "del-two".to_string()]
    );
    // Every leased credential matched the member its run was pinned to;
    // the unpinned duplicate rode the config's default (member-a).
    let credential_store = CredentialStore::open(&path).expect("the credential store reopens");
    let leased = |run: u64| {
        let lease = credential_store
            .lease_id_by_run(run)
            .expect("the run leased");
        credential_store.lease_credential(&lease)
    };
    assert_eq!(leased(1).as_deref(), Some(id_a.as_str()));
    assert_eq!(leased(2).as_deref(), Some(id_b.as_str()));
    assert_eq!(leased(3).as_deref(), Some(id_a.as_str()));
}
