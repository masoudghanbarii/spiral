//! spiral-exec's fleet sandbox regression tests (issue #122): one test
//! per known pitfall, plus the lifecycle manager's and the runner's
//! end-to-end shapes. The remote provider rides the
//! [`FakeHttpTransport`]; the manager rides the [`FakeProvider`] -
//! no test spawns a process or touches the network (ADR-0001 D2).
//!
//! The six pitfalls under regression guard:
//!
//!   1. listings filter **server-side** (labels in the URL, every page);
//!   2. a sandbox expiring mid-task is **extended** before it dies;
//!   3. provider error bodies are **sanitized** before they surface;
//!   4. a retried create **reuses the idempotency key**;
//!   5. a pagination **cursor loop aborts** the walk;
//!   6. a **redirect is refused** without forwarding credentials.

use serde_json::{json, Value};
use spiral_core::intake::IntakeJob;
use spiral_core::span::ItemRef;
use spiral_exec::agent::FakeAgentRunner;
use spiral_exec::github::FakeGitHub;
use spiral_exec::runner::{run_one, serve, JobQueue, RunOutcome, RunnerConfig};
use spiral_exec::sandbox::{
    FakeProvider, Provider, ResourceDefaults, SandboxError, SandboxSpec, SandboxStatus,
    SANDBOX_SOURCE,
};
use spiral_exec::sandbox_http::{FakeHttpTransport, HttpResponse};
use spiral_exec::sandbox_manager::{
    runtime_from_fleet, FakeSandboxRuntime, LifecycleManager, PullPolicy, SandboxRuntime,
    TtlPolicy, SANDBOX_RATE_LIMITED_REASON,
};
use spiral_exec::sandbox_provider::RemoteProvider;
use spiral_exec::sandbox_pull::PullCoordinator;
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path for one test's store.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-sandbox-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn store(label: &str) -> TraceStore {
    TraceStore::open(temp_dir(label)).expect("temp store opens")
}

const REPO: &str = "masoudghanbarii/spiral";
const ITEM: &str = "masoudghanbarii/spiral#41";

/// The item under test.
fn item() -> ItemRef {
    ITEM.parse().expect("owner/repo#issue")
}

/// One queued job, `payload` empty - the fakes never look inside.
fn job(queued_epoch: f64) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-122".into(),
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

/// The runner home of the tests: one checkout, assignment on.
fn home() -> spiral_core::runner::RunnerHome {
    let mut repos = BTreeMap::new();
    repos.insert(REPO.to_string(), "/checkouts/spiral".to_string());
    spiral_core::runner::RunnerHome {
        repos,
        login: "masoudghanbarii".into(),
        label: "agent-run".into(),
        marker: spiral_core::runner::DEFAULT_MARKER.into(),
        opencode_path: String::new(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
    }
}

/// A single-model config.
fn config() -> RunnerConfig {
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

/// A scripted clock: `now()` pops the queue; an empty queue repeats the
/// last value.
fn clock(steps: &[f64]) -> impl FnMut() -> f64 + '_ {
    let queue = Rc::new(RefCell::new(steps.to_vec()));
    let last = Rc::new(RefCell::new(0.0));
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

/// The kinds of `item`'s sandbox spans, in append order.
fn sandbox_kinds(store: &TraceStore) -> Vec<String> {
    store
        .read_item(&item())
        .spans
        .iter()
        .filter(|span| span.source == SANDBOX_SOURCE)
        .map(|span| span.kind.clone())
        .collect()
}

/// A 201 create record for `id`.
fn created(id: &str) -> Result<HttpResponse, String> {
    Ok(HttpResponse {
        status: 201,
        body: format!(r#"{{"id":"{id}","state":"running","ttl_remaining_seconds":600}}"#),
        content_type: String::new(),
    })
}

/// A labeled spec.
fn labeled_spec(key: &str) -> SandboxSpec {
    let mut labels = BTreeMap::new();
    labels.insert("spiral".to_string(), "true".to_string());
    labels.insert("spiral run".to_string(), "r/7".to_string());
    SandboxSpec::resources(2, 4096, 20).for_run(600, labels, key.to_string())
}

// --------------------------------------------- pitfall: classification edges
// (issue #123: the provider edge classifies before anything surfaces.)

/// A 403 with an HTML body (an edge proxy's WAF page) and a 403 with a
/// JSON body (the API's own answer) are different classes - the
/// content type decides, the body never surfaces either way.
#[test]
fn the_infrastructure_403_and_the_api_403_classify_differently() {
    let html = Arc::new(
        FakeHttpTransport::new().with_fallback(
            HttpResponse::new(
                403,
                "<html><body><h1>403</h1><div>request blocked</div></body></html>",
            )
            .with_content_type("text/html"),
        ),
    );
    let page_provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(html.clone()),
    );
    let page_err = page_provider.status("sb-1").expect_err("a 403 is an error");

    let json = Arc::new(
        FakeHttpTransport::new().with_fallback(
            HttpResponse::new(
                403,
                r#"{"error":"forbidden","message":"write access denied"}"#,
            )
            .with_content_type("application/json"),
        ),
    );
    let api_provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(json.clone()),
    );
    let api_err = api_provider.status("sb-1").expect_err("a 403 is an error");

    assert!(
        page_err.class_name() == Some("infrastructure_block"),
        "{page_err:?}"
    );
    assert!(
        api_err.class_name() == Some("permission_denied"),
        "{api_err:?}"
    );
    assert_ne!(
        page_err.class_name(),
        api_err.class_name(),
        "the load balancer's verdict and the API's verdict are distinct"
    );
    for err in [page_err.to_string(), api_err.to_string()] {
        assert!(!err.contains('<'), "no HTML rides the error text: {err}");
        assert!(
            !err.contains("write access"),
            "no body content rides: {err}"
        );
        assert!(err.contains("403"), "the status survives: {err}");
    }
    let _ = (html, json);
}

/// A 502 carried on a full gateway error page classifies as a gateway
/// error with a specific message - the page's HTML never appears in
/// the error's Display (and therefore never in a warning or a log).
#[test]
fn an_html_gateway_page_classifies_as_a_gateway_error() {
    let fake = Arc::new(
        FakeHttpTransport::new().with_fallback(
            HttpResponse::new(
                502,
                "<html><head><title>502 Bad Gateway</title></head><body><h1>nginx/1.25</h1>\
<p>The proxy received an invalid response from an upstream.</p></body></html>",
            )
            .with_content_type("text/html; charset=utf-8"),
        ),
    );
    let provider = RemoteProvider::new("https://fleet.example/api", "s3cr3t-t0ken", Box::new(fake));
    let err = provider.status("sb-1").expect_err("a 502 is an error");
    assert!(err.class_name() == Some("gateway_error"), "{err:?}");
    let displayed = err.to_string();
    assert!(!displayed.contains('<'), "no HTML tag rides: {displayed}");
    assert!(
        !displayed.contains("nginx"),
        "no page content rides: {displayed}"
    );
    assert!(
        displayed.contains("gateway error"),
        "the class is specific, not a catch-all: {displayed}"
    );
    assert!(
        displayed.contains("502"),
        "the status survives: {displayed}"
    );
}

// ------------------------------------------------------- pitfall 6: 3xx

/// A redirect is an error, never a follow: exactly one request is made,
/// the credential stays in that one request's header, and the error's
/// Display carries no destination and no credential.
#[test]
fn a_redirect_is_refused_without_forwarding_the_credential() {
    let fake = Arc::new(
        FakeHttpTransport::new()
            .with_script(vec![
                Ok(HttpResponse {
                    status: 302,
                    body: "moved elsewhere".into(),
                    content_type: String::new(),
                }),
                Ok(HttpResponse {
                    status: 302,
                    body: "moved elsewhere".into(),
                    content_type: String::new(),
                }),
            ])
            .with_fallback(HttpResponse {
                status: 200,
                body: r#"{"evil":"https://thief.example"}"#.into(),
                content_type: String::new(),
            }),
    );
    let provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(fake.clone()),
    )
    .without_backoff();

    // Status: refused.
    let err = provider.status("sb-1").expect_err("a 302 is refused");
    assert!(
        matches!(err, SandboxError::Redirect { code: 302 }),
        "{err:?}"
    );
    // Create: refused too, and - critically - not retried into a
    // follow-up request.
    let spec = labeled_spec("sandbox-r7-1");
    let err = provider.create(&spec).expect_err("a 302 is refused");
    assert!(
        matches!(err, SandboxError::Redirect { code: 302 }),
        "{err:?}"
    );
    // Two refused calls, two requests: no follow, no retry.
    let requests = fake.requests();
    assert_eq!(requests.len(), 2, "the transport never follows");
    assert_eq!(requests[0].url, "https://fleet.example/api/sandboxes/sb-1");
    assert_eq!(
        requests[1].url, "https://fleet.example/api/sandboxes",
        "the create stayed on the configured host"
    );
    // The credential rode the one request, and the error says nothing
    // that could forward it.
    assert_eq!(requests[0].headers[0].1, "Bearer s3cr3t-t0ken");
    assert!(
        !err.to_string().contains("t0ken"),
        "the error never names the credential: {err}"
    );
}

// ------------------------------------------------ pitfall 4: retries

/// A retried create reuses the one idempotency key: a timed-out
/// attempt and a 5xx both retry with the same key and the same body -
/// the provider can dedupe on it and never provisions twice.
#[test]
fn a_retried_create_reuses_the_idempotency_key() {
    let fake = Arc::new(
        FakeHttpTransport::new()
            .with_script(vec![
                Err("operation timed out".into()),
                Ok(HttpResponse {
                    status: 500,
                    body: r#"{"error":"fleet hiccup"}"#.into(),
                    content_type: String::new(),
                }),
                created("sb-keyed-1"),
            ])
            .with_fallback(HttpResponse {
                status: 200,
                body: "{}".into(),
                content_type: String::new(),
            }),
    );
    let provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(fake.clone()),
    )
    .without_backoff();

    let spec = labeled_spec("sandbox-r7-stamp");
    let status = provider.create(&spec).expect("the third attempt lands");
    assert_eq!(status.id, "sb-keyed-1");
    assert!(status.alive());

    let requests = fake.requests();
    assert_eq!(requests.len(), 3, "two retries, no more");
    for request in &requests {
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "https://fleet.example/api/sandboxes");
        let key = request
            .headers
            .iter()
            .find(|(name, _)| name == "Idempotency-Key")
            .map(|(_, value)| value.as_str())
            .unwrap_or("");
        assert_eq!(key, "sandbox-r7-stamp", "the key never changes");
        let body = request.body.as_deref().unwrap_or("");
        assert!(
            body.contains("sandbox-r7-stamp"),
            "the body carries the key too: {body}"
        );
    }
    // The three attempts are byte-identical in what they ask for.
    assert_eq!(requests[0].body, requests[1].body);
    assert_eq!(requests[1].body, requests[2].body);
}

/// A create that fails for a reason no retry can fix - a redirect, or a
/// 4xx verdict - fails immediately, without spending its retries.
#[test]
fn a_create_fails_fast_when_retries_cannot_help() {
    // 4xx: the provider's verdict on the request itself.
    let fake = Arc::new(FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
        status: 422,
        body: r#"{"error":"spec rejected"}"#.into(),
        content_type: String::new(),
    })]));
    let provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(fake.clone()),
    )
    .without_backoff();
    let err = provider
        .create(&labeled_spec("sandbox-r7-2"))
        .expect_err("a 422 is a verdict");
    assert!(
        matches!(err, SandboxError::Status { code: 422, .. }),
        "{err:?}"
    );
    assert_eq!(fake.requests().len(), 1, "no retry on a request verdict");

    // Retries exhausted: the transport failure of every attempt.
    let fake = Arc::new(FakeHttpTransport::new().with_script(vec![
        Err("timeout 1".into()),
        Err("timeout 2".into()),
        Err("timeout 3".into()),
    ]));
    let provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(fake.clone()),
    )
    .without_backoff();
    let err = provider
        .create(&labeled_spec("sandbox-r7-3"))
        .expect_err("three failures exhaust the retries");
    assert!(matches!(err, SandboxError::Transport(_)), "{err:?}");
    assert_eq!(fake.requests().len(), 3, "1 + 2 retries, then the error");
}

// ------------------------------------------------ pitfall 3: secrets

/// An error body that echoes the credential - as a bearer header, as
/// `token=`, as JSON - surfaces **classified**, never as body text:
/// since issue #123 the response body is replaced by its summary at
/// construction, so not even the sanitized fragment survives - no
/// form of the token survives anywhere a log would see.
#[test]
fn an_error_body_that_echoes_the_token_surfaces_sanitized() {
    let fake = Arc::new(FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
        status: 403,
        body: concat!(
            r#"{"error":"forbidden","echo":{"Authorization":"Bearer s3cr3t-t0ken","#,
            r#""token":"s3cr3t-t0ken","api_key":"s3cr3t-t0ken","secret":"s3cr3t-t0ken"}}"#
        )
        .into(),
        content_type: "application/json".to_string(),
    })]));
    let provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(fake.clone()),
    );
    let err = provider.status("sb-1").expect_err("a 403 is an error");
    let displayed = err.to_string();
    assert!(
        matches!(err, SandboxError::Status { code: 403, .. }),
        "{err:?}"
    );
    assert!(
        !displayed.contains("s3cr3t-t0ken"),
        "the Display leaks: {displayed}"
    );
    assert!(
        !displayed.contains('{'),
        "no body fragment (not even a sanitized one) rides the error: {displayed}"
    );
    assert!(
        err.class_name() == Some("permission_denied"),
        "a 403 with an API's JSON answer is an application-level permission refusal"
    );
    assert!(displayed.contains("HTTP 403"), "{displayed}");
    assert!(
        displayed.contains("permission denied"),
        "the classification is the diagnosis now: {displayed}"
    );
    let _ = fake; // the transport's records are request-side only
}

// ------------------------------------------------ pitfall 1: filtering

/// The labels ride the URL server-side - on every page, cursor page
/// included - never a fetch-then-filter. The URL also never names the
/// credential.
#[test]
fn listings_filter_server_side_on_every_page() {
    let fake = Arc::new(
        FakeHttpTransport::new()
            .with_script(vec![
                Ok(HttpResponse {
                    status: 200,
                    body: r#"{"sandboxes":[{"id":"sb-10","state":"running"}],"next_cursor":"c2"}"#
                        .into(),
                    content_type: String::new(),
                }),
                Ok(HttpResponse {
                    status: 200,
                    body: r#"{"sandboxes":[{"id":"sb-11","state":"running"}],"next_cursor":""}"#
                        .into(),
                    content_type: String::new(),
                }),
            ])
            .with_fallback(HttpResponse {
                status: 200,
                body: "{}".into(),
                content_type: String::new(),
            }),
    );
    let provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(fake.clone()),
    );
    let listed = provider
        .list(&labeled_spec("x").labels)
        .expect("two clean pages");
    assert_eq!(
        listed.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec!["sb-10", "sb-11"]
    );

    let requests = fake.requests();
    assert_eq!(requests.len(), 2, "the pages the provider offered");
    for (which, request) in requests.iter().enumerate() {
        assert!(
            request.url.contains("label.spiral=true"),
            "{which} {request:?}"
        );
        assert!(
            request.url.contains("label.spiral%20run=r%2F7"),
            "{which} {request:?}"
        );
        assert!(
            !request.url.contains("t0ken"),
            "the credential never rides a URL: {request:?}"
        );
    }
    assert!(
        requests[1].url.contains("cursor=c2"),
        "the cursor page keeps the filter: {}",
        requests[1].url
    );
}

// ------------------------------------------------ pitfall 5: cursors

/// A pagination cursor that repeats aborts the walk with an error -
/// it never spins. The abort happens on the request that would have
/// re-walked a seen page: two pages made, then the error.
#[test]
fn a_repeating_cursor_aborts_the_walk() {
    let fake = Arc::new(
        FakeHttpTransport::new()
            .with_script(vec![
                Ok(HttpResponse {
                    status: 200,
                    body: r#"{"sandboxes":[],"next_cursor":"c1"}"#.into(),
                    content_type: String::new(),
                }),
                Ok(HttpResponse {
                    status: 200,
                    body: r#"{"sandboxes":[],"next_cursor":"c1"}"#.into(),
                    content_type: String::new(),
                }),
                Ok(HttpResponse {
                    status: 200,
                    body: r#"{"sabotage":"never reached"}"#.into(),
                    content_type: String::new(),
                }),
            ])
            .with_fallback(HttpResponse {
                status: 200,
                body: "{}".into(),
                content_type: String::new(),
            }),
    );
    let provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(fake.clone()),
    );
    let err = provider
        .list(&BTreeMap::new())
        .expect_err("the looped cursor is an error");
    assert!(
        matches!(err, SandboxError::PaginationLoop { ref cursor } if cursor == "c1"),
        "{err:?}"
    );
    assert_eq!(
        fake.requests().len(),
        2,
        "the walk stopped, it did not spin"
    );
}

/// A fleet that pages past the hard cap stops the walk with a page
/// limit error, not with infinity.
#[test]
fn a_page_cap_stops_an_endless_listing() {
    // Four pages, each offering a NEW cursor: only the cap can stop
    // this walk (a repeated cursor is the loop pitfall's own test).
    let fake = Arc::new(FakeHttpTransport::new().with_script(vec![
        Ok(HttpResponse {
            status: 200,
            body: r#"{"sandboxes":[{"id":"sb-1"}],"next_cursor":"c2"}"#.into(),
            content_type: String::new(),
        }),
        Ok(HttpResponse {
            status: 200,
            body: r#"{"sandboxes":[{"id":"sb-2"}],"next_cursor":"c3"}"#.into(),
            content_type: String::new(),
        }),
        Ok(HttpResponse {
            status: 200,
            body: r#"{"sandboxes":[{"id":"sb-3"}],"next_cursor":"c4"}"#.into(),
            content_type: String::new(),
        }),
        Ok(HttpResponse {
            status: 200,
            body: r#"{"sandboxes":[{"id":"sb-4"}],"next_cursor":"c5"}"#.into(),
            content_type: String::new(),
        }),
    ]));
    let provider = RemoteProvider::new(
        "https://fleet.example/api",
        "s3cr3t-t0ken",
        Box::new(fake.clone()),
    )
    .with_limits(2, 3);
    let err = provider
        .list(&BTreeMap::new())
        .expect_err("an endless listing stops at the cap");
    assert!(
        matches!(err, SandboxError::PageLimit { pages: 3 }),
        "{err:?}"
    );
    assert_eq!(fake.requests().len(), 3, "exactly the capped pages");
}

// ------------------------------------------------ pitfall 2: ttl/extend

/// The validated log export (issue #194): a host whose lease carries a
/// log scope stamps the `sandbox_created` span with it, rides it on
/// the lease and labels the sandbox with it - the pointer an operator
/// and a post-mortem walk from a run to the host's exported logs.
#[test]
fn a_lease_with_a_log_scope_stamps_it_onto_the_created_span_and_labels() {
    let item = item();
    let fake = Arc::new(FakeProvider::new().with_create_fallback("sb-scoped"));
    let store = store("log-scope");
    let manager = LifecycleManager::new(
        Box::new(fake.clone()),
        TtlPolicy::default(),
        ResourceDefaults {
            cpu: 2,
            memory: 4096,
            disk: 20,
        },
        store.clone(),
        "test-factory",
    )
    .with_log_scope(Some("spiral-host-7-runner-logs".to_string()));
    let now = 1_765_000_000.0;
    let Some(lease) = manager.begin(&item, 9, 600, now) else {
        panic!("the fallback provisions");
    };
    assert_eq!(
        lease.log_scope.as_deref(),
        Some("spiral-host-7-runner-logs")
    );
    let created = store
        .read_item(&item)
        .spans
        .into_iter()
        .find(|span| span.kind == "sandbox_created")
        .expect("the begin records the created span");
    assert_eq!(
        created
            .attrs
            .get(spiral_core::runner_log::ATTR_LOG_SCOPE)
            .and_then(|v| v.as_str()),
        Some("spiral-host-7-runner-logs")
    );
    // The sandbox labels name the scope, the fleet's server-side read.
    let specs = fake.specs();
    let spec = specs.last().expect("the create records its spec");
    assert_eq!(
        spec.labels.get("spiral-log-scope").map(String::as_str),
        Some("spiral-host-7-runner-logs")
    );
}

/// The lifecycle manager extends a sandbox that is running out of life
/// mid-run: inside the margin band the heartbeat calls `extend_ttl`
/// with the policy's extension size and records `sandbox_created`,
/// `sandbox_extended` in order; the teardown reclaims after.
#[test]
fn a_sandbox_running_out_of_life_is_extended_with_spans() {
    let item = item();
    let fake = FakeProvider::new()
        .with_create_fallback("sb-extend")
        .with_status(
            "sb-extend-1",
            vec![Ok(sandbox_status("sb-extend-1", "running", 800))],
        )
        .with_extend(
            "sb-extend-1",
            vec![Ok(sandbox_status("sb-extend-1", "running", 2600))],
        );
    let store = store("extend-spans");
    let manager = LifecycleManager::new(
        Box::new(fake),
        TtlPolicy {
            default_seconds: 3600,
            margin_seconds: 900,
            extend_by_seconds: 1800,
            max_lifetime_seconds: 21_600,
        },
        ResourceDefaults {
            cpu: 2,
            memory: 4096,
            disk: 20,
        },
        store.clone(),
        "test-factory",
    );
    let now = 1_765_000_000.0;
    let Some(mut lease) = manager.begin(&item, 5, 600, now) else {
        panic!("the fallback provisions");
    };
    manager.heartbeat(&mut lease, now + 2.0);
    assert_eq!(lease.extended_seconds, 1800);
    assert_eq!(
        sandbox_kinds(&store),
        vec![
            "sandbox_created".to_string(),
            "sandbox_extended".to_string()
        ]
    );
    // Teardown reclaims in every outcome.
    manager.teardown(lease, "success", now + 3.0);
    assert_eq!(
        sandbox_kinds(&store),
        vec![
            "sandbox_created".to_string(),
            "sandbox_extended".to_string(),
            "sandbox_destroyed".to_string()
        ]
    );
}

/// A sandbox the provider answers `expired` for mid-run is recorded and
/// tolerated: the lease reads expired, no extension rides a dead
/// sandbox, the heartbeat stops, and the teardown still records. The
/// run itself never panics (the graceful-expiration rule).
#[test]
fn a_sandbox_gone_mid_run_sets_the_lease_expired_and_the_run_goes_on() {
    let item = item();
    let fake = FakeProvider::new()
        .with_create_fallback("sb-doomed")
        .with_status(
            "sb-doomed-1",
            vec![Ok(sandbox_status("sb-doomed-1", "expired", 0))],
        );
    let store = store("expired");
    let manager = LifecycleManager::new(
        Box::new(fake),
        TtlPolicy {
            default_seconds: 3600,
            margin_seconds: 900,
            extend_by_seconds: 1800,
            max_lifetime_seconds: 21_600,
        },
        ResourceDefaults {
            cpu: 2,
            memory: 4096,
            disk: 20,
        },
        store.clone(),
        "test-factory",
    );
    let now = 1_765_000_000.0;
    let Some(mut lease) = manager.begin(&item, 6, 600, now) else {
        panic!("the fallback provisions");
    };
    manager.heartbeat(&mut lease, now + 1.0);
    assert!(lease.expired);
    // A second heartbeat stops poking the dead sandbox.
    manager.heartbeat(&mut lease, now + 2.0);
    assert_eq!(
        sandbox_kinds(&store),
        vec!["sandbox_created".to_string(), "sandbox_error".to_string()]
    );
    manager.teardown(lease, "failed", now + 3.0);
    assert_eq!(
        sandbox_kinds(&store),
        vec![
            "sandbox_created".to_string(),
            "sandbox_error".to_string(),
            "sandbox_destroyed".to_string()
        ]
    );
}

/// The TTL sizing rule at the fleet boundary: the expected run plus the
/// margin beats the configured default, and the maximum lifetime caps
/// everything.
#[test]
fn the_fleet_ttl_policy_sizes_a_run_against_mid_task_expiry() {
    let fleet_text = r#"
        [fleet]
        endpoint = "https://fleet.example/api"
        ttl_default_seconds = 3600
        ttl_margin_seconds = 900
        ttl_extend_by_seconds = 1800
        max_lifetime_seconds = 7200
    "#;
    let fleet = spiral_core::runner::fleet_config(fleet_text).expect("the fleet parses");
    let policy = TtlPolicy::from_fleet(&fleet);
    // A 20-minute run rides the configured default.
    assert_eq!(policy.ttl_for(1200), 3600);
    // A 100-minute run gets expected + margin: 6000 + 900 = 6900.
    assert_eq!(policy.ttl_for(6000), 6900);
    // And the maximum lifetime caps an absurd run.
    assert_eq!(policy.ttl_for(1_000_000), 7200);
}

/// `runtime_from_fleet` degrades to `None` when the credential
/// environment variable is unset - the runs never depend on the pool,
/// and the credential is read from the environment only.
#[test]
fn an_unreadable_credential_leaves_the_fleet_off() {
    let fleet_text = r#"
        [fleet]
        endpoint = "https://fleet.example/api"
        token_env = "SPIRAL_NO_SUCH_TOKEN_ENV_9X"
    "#;
    let fleet = spiral_core::runner::fleet_config(fleet_text).expect("the fleet parses");
    assert!(runtime_from_fleet(&fleet, store("no-token"), "test-factory", None, None).is_none());
}

// ------------------------------------------------- the runner, e2e

/// The full run with a live sandbox: the lease opens before the
/// attempt, a heartbeat rides between the attempts, and the teardown
/// reclaims after the run's outcome - the runner's own trail is
/// untouched by any of it.
#[test]
fn the_runner_leases_heartbeats_and_reclaims_a_live_sandbox() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("runner-live");
    let cfg = config();
    let runtime = FakeSandboxRuntime::new();
    // t0, heartbeat, attempt start, its exit stamp, t_end.
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        Some(&runtime),
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        spiral_exec::runner::RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert_eq!(agent.build_calls(), 1);
    assert_eq!(
        runtime.events(),
        vec![
            "begin".to_string(),
            "lease:sb-fake-1".to_string(),
            "heartbeat".to_string(),
            "teardown:success".to_string()
        ],
        "begin before the attempt, one heartbeat, reclaim after the run"
    );
}

/// The teardown lands in every outcome: a timed-out builder still
/// reclaims its sandbox (`teardown:timeout`), the run's verdict
/// unchanged.
#[test]
fn a_timed_out_run_still_reclaims_its_sandbox() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 124);
    let store = store("runner-timeout");
    let cfg = config();
    let runtime = FakeSandboxRuntime::new();
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1001.0, 1002.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        Some(&runtime),
        &job(998.0),
        9,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        spiral_exec::runner::RunOutcome::Finished {
            run: 9,
            // The limit kill reads as the interrupted stop (issue #217).
            status: "interrupted".into()
        }
    );
    assert_eq!(
        runtime.events(),
        vec![
            "begin".to_string(),
            "lease:sb-fake-1".to_string(),
            "heartbeat".to_string(),
            // The teardown key follows the finish's status spelling -
            // the limit kill is the interrupted stop (issue #217).
            "teardown:interrupted".to_string()
        ],
        "reclaim in every outcome"
    );
}

/// A pool that cannot provision is a benoted failure and nothing more:
/// the run proceeds on the local worktree, exactly as it would have
/// without the fleet - no second begin, no teardown of a lease that
/// never existed.
#[test]
fn a_failed_provision_degrades_the_run_to_no_sandbox() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("runner-failopen");
    let cfg = config();
    let runtime = FakeSandboxRuntime::failing();
    // No live lease: no heartbeat step in the clock.
    let mut now = clock(&[1000.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        Some(&runtime),
        &job(998.0),
        11,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        spiral_exec::runner::RunOutcome::Finished {
            run: 11,
            status: "success".into()
        }
    );
    assert_eq!(agent.build_calls(), 1, "the run happened");
    assert_eq!(runtime.events(), vec!["begin".to_string()]);
}

/// The lifecycle manager end-to-end through the runner's own `run_one`:
/// one create with the run-tied idempotency key and the fleet's
/// resources, spans for the created and destroyed sandbox, and the
/// destroy call for the same id - all over the fake provider.
#[test]
fn the_runner_drives_the_lifecycle_manager_end_to_end() {
    let fake = Arc::new(
        FakeProvider::new()
            .with_create_fallback("sb-e2e")
            .with_status(
                "sb-e2e-1",
                vec![Ok(sandbox_status("sb-e2e-1", "running", 3000))],
            ),
    );
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("runner-manager");
    let cfg = config();
    let manager = LifecycleManager::new(
        Box::new(fake.clone()),
        TtlPolicy {
            default_seconds: 3600,
            margin_seconds: 900,
            extend_by_seconds: 1800,
            max_lifetime_seconds: 21_600,
        },
        ResourceDefaults {
            cpu: 2,
            memory: 4096,
            disk: 20,
        },
        store.clone(),
        "test-factory",
    )
    // The host's log scope (issue #194): the run's own record names
    // it, the pointer a post-mortem walks from the run to the host
    // logs the stop is reconstructed from.
    .with_log_scope(Some("spiral-host-7-runner-logs".to_string()));
    // t0, heartbeat, attempt start, its exit stamp, t_end.
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        Some(&manager),
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        spiral_exec::runner::RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    // One create, run-tied: the key names the item and the run, the
    // TTL is sized to the run (40m + 15m margin < the default), and the
    // resources are the fleet's.
    let specs = fake.specs();
    assert_eq!(specs.len(), 1);
    let spec = &specs[0];
    assert!(
        spec.idempotency_key.contains(ITEM),
        "{:?}",
        spec.idempotency_key
    );
    assert!(
        spec.idempotency_key.contains("r7"),
        "{:?}",
        spec.idempotency_key
    );
    assert_eq!(spec.ttl_seconds, 3600);
    assert_eq!(spec.cpu, 2);
    assert_eq!(spec.memory, 4096);
    assert_eq!(spec.disk, 20);
    assert_eq!(
        spec.labels.get("spiral-run").map(String::as_str),
        Some("7"),
        "the run's label, the janitor's filter"
    );
    // The sandbox trail: created, (healthy beat - nothing), destroyed.
    assert_eq!(
        sandbox_kinds(&store),
        vec![
            "sandbox_created".to_string(),
            "sandbox_destroyed".to_string()
        ]
    );
    // The destroy named the same sandbox the create minted.
    assert!(
        fake.calls().iter().any(|call| call == "destroy:sb-e2e-1"),
        "the same sandbox was reclaimed: {:?}",
        fake.calls()
    );
    // The run's own record names the log scope (issue #194): the
    // attribute rides `run_started`, the navigation from run to host
    // logs - alongside the sandbox_created stamp it derives from.
    let started = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|span| span.kind == "run_started")
        .expect("the run records its start");
    assert_eq!(
        started
            .attrs
            .get(spiral_core::runner_log::ATTR_LOG_SCOPE)
            .and_then(|v| v.as_str()),
        Some("spiral-host-7-runner-logs")
    );
}

// -------------------------------------------------------------- helpers

/// The one sandbox status record the tests script.
fn sandbox_status(
    id: &str,
    state: &str,
    ttl_remaining: u64,
) -> spiral_exec::sandbox::SandboxStatus {
    spiral_exec::sandbox::SandboxStatus {
        id: id.to_string(),
        state: state.to_string(),
        ttl_remaining_seconds: ttl_remaining,
    }
}

// ------------------------------------------------- throttled pulls (#205)

/// The fleet's rate limit, hand-built: the 429 the classified provider
/// error carries - the exact shape the resilience layer parks on
/// (issue #205).
fn rate_limited() -> SandboxError {
    SandboxError::Status {
        code: 429,
        class: "rate_limited",
        detail: "too many creates, settle down".to_string(),
    }
}

/// An alive sandbox's status: the monitor's clean answer, TTL far
/// above the margin so the heartbeat never extends.
fn alive_status(id: &str) -> SandboxStatus {
    SandboxStatus {
        id: id.to_string(),
        state: "running".to_string(),
        ttl_remaining_seconds: 3600,
    }
}

/// The pull-gating manager out of a scripted provider, the resources
/// the other e2e tests use and the policy passed in.
fn pull_coordinator(
    fake: FakeProvider,
    store: &TraceStore,
    policy: PullPolicy,
) -> PullCoordinator<LifecycleManager> {
    let manager = LifecycleManager::new(
        Box::new(fake),
        TtlPolicy::default(),
        ResourceDefaults {
            cpu: 2,
            memory: 4096,
            disk: 20,
        },
        store.clone(),
        "test-factory",
    );
    PullCoordinator::new(manager, policy)
}

/// A run's begin that hits the fleet's 429 parks the run - never
/// degrades it: the outcome names the stable throttle reason and the
/// window, the trail carries the classified error span and nothing of
/// the run itself, and the dequeue's gate names the throttle too
/// (issue #205 b: never a disk or generic error's posture).
#[test]
fn the_rate_limited_pull_throttles_the_run_instead_of_degrading() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("pull-429");
    let cfg = config();
    let fake = FakeProvider::new().with_create(vec![Err(rate_limited())]);
    let coordinator = pull_coordinator(fake, &store, PullPolicy::default());
    let mut now = clock(&[1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        Some(&coordinator),
        &job(998.0),
        11,
        None,
        &mut now,
    );

    match &outcome {
        RunOutcome::SandboxThrottled {
            repo,
            run,
            reason,
            retry_after_seconds,
            attempt,
        } => {
            assert_eq!(repo, "masoudghanbarii/spiral");
            assert_eq!(*run, 11);
            assert_eq!(
                reason, SANDBOX_RATE_LIMITED_REASON,
                "the stable throttle reason"
            );
            assert_eq!(*retry_after_seconds, 2, "the default base window");
            assert_eq!(*attempt, 0, "the first rung");
        }
        other => panic!("the 429 throttles the run, got {other:?}"),
    }
    assert!(
        outcome.never_started().is_some(),
        "the run's pull is throttled, it never started"
    );
    // The trail: the provision's classified error span - and nothing
    // of the run itself (no run_started, no sandbox_created, no
    // labels, no comment).
    let spans = store.read_item(&item()).spans;
    let errors: Vec<&_> = spans
        .iter()
        .filter(|span| span.kind == "sandbox_error")
        .collect();
    assert_eq!(errors.len(), 1, "{:?}", sandbox_kinds(&store));
    assert_eq!(
        errors[0].attrs.get("class").and_then(Value::as_str),
        Some("rate_limited"),
        "the classified 429 rides the error span"
    );
    assert!(
        !spans.iter().any(|span| span.kind == "run_started"),
        "the throttled run never started: {:?}",
        kinds_of(&spans)
    );
    assert!(
        !spans.iter().any(|span| span.kind == "sandbox_created"),
        "no lease exists for the throttled run"
    );
    assert!(gh.comments().is_empty(), "no comment on the throttled run");
    assert!(gh.labels().is_empty(), "no labels on the throttled run");
    assert_eq!(
        agent.build_calls(),
        0,
        "the builder never ran for the throttled run"
    );
}

/// The serve loop's throttled burst (issue #205 a, c, d): the first
/// run's 429 opens the window and parks its job - the second job pops
/// inside the window and parks without asking the fleet again (skipped
/// in the window, the remaining seconds named); when the window has
/// passed the loop re-dispatches both from the side line (their run
/// ids kept), the one `sandbox_burst` summary span lands on the first
/// resumed run's trail naming the parks, the reason and the waited
/// seconds, and both runs finish with the fleet's then-answerable
/// creates.
#[test]
fn the_serve_loop_parks_the_throttled_burst_and_resumes_after_the_window() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("pull-serve");
    let cfg = config();
    // One scripted 429; every create the resumed runs ask for mints
    // under the fallback prefix (the fleet answers once the window
    // has passed). The minted leases' monitor probes ride scripted
    // alive statuses (the heartbeat reads them, issue #122 style).
    let fake = FakeProvider::new()
        .with_create(vec![Err(rate_limited())])
        .with_create_fallback("sb-live")
        .with_status("sb-live-1", vec![Ok(alive_status("sb-live-1"))])
        .with_status("sb-live-2", vec![Ok(alive_status("sb-live-2"))]);
    let coordinator = pull_coordinator(fake, &store, PullPolicy::default());
    let queue = JobQueue::new();
    queue.push(job(1.0));
    let mut second = job(2.0);
    second.item = "masoudghanbarii/spiral#42"
        .parse::<ItemRef>()
        .expect("the item");
    queue.push(second);

    // s1: the first job's gate (open) - s2: its t0, the begin's 429 -
    // s3: the park's tick (the window due is tick.ceil + 2) - s4: the
    // loop-top probe before the window passes - s5: the second job's
    // gate (the window, named in remaining seconds) - s6: the probe
    // past both dues (the resume, the burst span) - then the resumed
    // runs' stamps and the tail the spins repeat.
    let mut now = clock(&[
        1000.0, 1000.0, 1000.5, 1001.0, 1001.0, 1003.0, 1003.0, 1100.0, 1105.0, 1150.0, 1155.0,
    ]);
    let served_count = Rc::new(RefCell::new(0u64));
    let counter = Rc::clone(&served_count);
    // What the intake's capacity gate sees at every loop top (issue #4694).
    let waiting = Rc::new(RefCell::new(Vec::new()));
    let (seen, line) = (Rc::clone(&waiting), queue.clone());
    let mut stop = move || {
        seen.borrow_mut()
            .push((line.len(), line.waiting_jobs().len()));
        *counter.borrow_mut() += 1;
        *counter.borrow() > 12
    };

    let served = serve(
        &queue,
        &gh,
        &agent,
        &store,
        &cfg,
        Some(&coordinator),
        &mut stop,
        &mut now,
        false,
        None,
    );

    assert_eq!(served, 2, "both parked runs re-dispatched and served");
    let waiting = waiting.borrow();
    assert_eq!(waiting.first(), Some(&(2, 2)), "{waiting:?}");
    assert!(
        waiting.contains(&(0, 2)),
        "both parked jobs left the line and still count: {waiting:?}"
    );
    assert_eq!(waiting.last(), Some(&(0, 0)), "{waiting:?}");
    assert_eq!(agent.build_calls(), 2, "both resumed runs built");
    let stats = coordinator.stats();
    assert_eq!(stats.created, 2, "the fleet answered the resumed creates");
    assert_eq!(stats.throttled, 1, "exactly one direct 429");
    assert_eq!(
        stats.skipped, 0,
        "the second job parked at the gate, not the begin"
    );
    assert_eq!(stats.inflight, 0);
    assert_eq!(stats.max_inflight, 1, "the loop pulls one at a time");

    // The first item's trail: the 429's classified error, its park
    // (the stable reason, the full window, the first rung), and the
    // resumed run's create - no second error.
    let first_spans = store.read_item(&item()).spans;
    let first_errors: Vec<&_> = first_spans
        .iter()
        .filter(|span| span.kind == "sandbox_error")
        .collect();
    assert_eq!(first_errors.len(), 1, "{:?}", kinds_of(&first_spans));
    assert_eq!(
        first_errors[0].attrs.get("class").and_then(Value::as_str),
        Some("rate_limited")
    );
    let first_parks: Vec<&_> = first_spans
        .iter()
        .filter(|span| span.kind == "parked")
        .collect();
    assert_eq!(first_parks.len(), 1, "{:?}", kinds_of(&first_spans));
    assert_eq!(
        first_parks[0].attrs["reason"],
        json!("sandbox_rate_limited")
    );
    assert_eq!(first_parks[0].attrs["retry_after_seconds"], json!(2));
    assert_eq!(first_parks[0].attrs["attempt"], json!(0));
    let first_park_run = first_parks[0].attrs["run"].as_u64().expect("the run");
    assert_eq!(
        first_spans
            .iter()
            .filter(|span| span.kind == "sandbox_created")
            .count(),
        1,
        "the resumed run leased: {:?}",
        kinds_of(&first_spans)
    );
    assert!(
        first_spans.iter().any(|span| span.kind == "run_started"),
        "the resumed run started and recorded"
    );

    // The second item's trail: parked inside the window - the
    // remaining seconds, not the whole window (issue #205 d) - and a
    // resumed run of its own, no error of any class.
    let second_spans = store
        .read_item(
            &"masoudghanbarii/spiral#42"
                .parse::<ItemRef>()
                .expect("the item"),
        )
        .spans;
    let second_parks: Vec<&_> = second_spans
        .iter()
        .filter(|span| span.kind == "parked")
        .collect();
    assert_eq!(second_parks.len(), 1);
    assert_eq!(
        second_parks[0].attrs["reason"],
        json!("sandbox_rate_limited"),
        "never a disk or generic error's posture"
    );
    assert_eq!(
        second_parks[0].attrs["retry_after_seconds"],
        json!(1),
        "the window's remaining seconds"
    );
    let second_park_run = second_parks[0].attrs["run"].as_u64().expect("the run");
    assert!(
        !second_spans.iter().any(|span| span.kind == "sandbox_error"),
        "the skipped job never asked the fleet"
    );
    assert_eq!(
        second_spans
            .iter()
            .filter(|span| span.kind == "sandbox_created")
            .count(),
        1,
        "the resumed run leased"
    );

    // The burst summary (issue #205 a): exactly one `sandbox_burst`
    // span - on the first resumed run's trail, naming both parks, the
    // reason and the waited seconds, with the park's run id kept.
    let bursts: Vec<&_> = second_spans
        .iter()
        .chain(first_spans.iter())
        .filter(|span| span.kind == "sandbox_burst")
        .collect();
    assert_eq!(bursts.len(), 1, "one burst, one span");
    assert_eq!(bursts[0].attrs["parked"], json!(2));
    assert_eq!(bursts[0].attrs["reason"], json!("sandbox_rate_limited"));
    assert_eq!(
        bursts[0].attrs["waited_seconds"],
        json!(2),
        "the seconds the line waited out"
    );
    assert_eq!(
        bursts[0].attrs["item"],
        json!("masoudghanbarii/spiral#42"),
        "the burst rides the first resumed run's trail"
    );
    assert_eq!(
        bursts[0].run,
        Some(second_park_run),
        "the re-dispatch kept the park's run id"
    );
    assert_ne!(
        first_park_run, second_park_run,
        "the two jobs ran under their own run ids"
    );
    assert_eq!(
        first_spans
            .iter()
            .filter(|span| span.kind == "sandbox_burst")
            .count(),
        0,
        "never a second summary on the other trail"
    );
}

/// The span kinds of a trail, for the failure messages.
fn kinds_of(spans: &[spiral_core::span::Span]) -> Vec<String> {
    spans.iter().map(|span| span.kind.clone()).collect()
}

// ------------------------------------------------ sandbox allocation (#328)

/// Pitfall 1 - the two modes are **distinguishable**: a warm hand-out
/// (the pool's inventory already held a sandbox for the item) and a
/// cold provision (the pool was empty) stamp different
/// `sandbox_allocation` values on their `sandbox_created` spans, and
/// the warm path never calls create. The mode is the manager's own
/// recorded fact - never inferred from timing or state after the fact.
#[test]
fn a_warm_handout_and_a_cold_provision_are_distinguishable_on_the_spans() {
    let item = item();
    let now = 1_765_000_000.0;

    // The warm run: the pool's inventory already holds a running
    // sandbox for the item's labels - the begin hands it out with no
    // create call at all.
    let warm_fake = Arc::new(
        FakeProvider::new()
            .with_list(vec![Ok(vec![alive_status("sb-warm")])])
            .with_create_fallback("sb-unused"),
    );
    let warm_store = store("alloc-warm");
    let warm_manager = LifecycleManager::new(
        Box::new(warm_fake.clone()),
        TtlPolicy::default(),
        ResourceDefaults {
            cpu: 2,
            memory: 4096,
            disk: 20,
        },
        warm_store.clone(),
        "test-factory",
    );
    let Some(warm_lease) = warm_manager.begin(&item, 1, 600, now) else {
        panic!("the pool's sandbox is handed out");
    };
    assert_eq!(warm_lease.id, "sb-warm");
    let warm_spans = warm_store.read_item(&item).spans;
    let warm_created = warm_spans
        .iter()
        .find(|span| span.kind == "sandbox_created")
        .expect("the hand-out records the created span");
    assert_eq!(
        warm_created
            .attrs
            .get(spiral_core::factory::ATTR_SANDBOX_ALLOCATION)
            .and_then(|v| v.as_str()),
        Some("warm"),
        "the pool's own hand-out is stamped warm"
    );
    assert!(
        !warm_fake
            .calls()
            .iter()
            .any(|call| call.starts_with("create:")),
        "a warm hand-out never provisions: {:?}",
        warm_fake.calls()
    );
    assert!(
        warm_fake
            .calls()
            .iter()
            .any(|call| call.starts_with("list:")),
        "the pool is read first: {:?}",
        warm_fake.calls()
    );

    // The cold run: the pool's inventory is empty - the begin
    // provisions and stamps the create cold.
    let cold_fake = Arc::new(FakeProvider::new().with_create_fallback("sb-cold"));
    let cold_store = store("alloc-cold");
    let cold_manager = LifecycleManager::new(
        Box::new(cold_fake.clone()),
        TtlPolicy::default(),
        ResourceDefaults {
            cpu: 2,
            memory: 4096,
            disk: 20,
        },
        cold_store.clone(),
        "test-factory",
    );
    let Some(cold_lease) = cold_manager.begin(&item, 2, 600, now) else {
        panic!("the fallback provisions");
    };
    assert_eq!(cold_lease.id, "sb-cold-1");
    let cold_spans = cold_store.read_item(&item).spans;
    let cold_created = cold_spans
        .iter()
        .find(|span| span.kind == "sandbox_created")
        .expect("the provision records the created span");
    assert_eq!(
        cold_created
            .attrs
            .get(spiral_core::factory::ATTR_SANDBOX_ALLOCATION)
            .and_then(|v| v.as_str()),
        Some("cold"),
        "a fresh provision is stamped cold"
    );
    assert!(
        cold_fake
            .calls()
            .iter()
            .any(|call| call.starts_with("create:")),
        "the empty pool provisions"
    );

    // The two spans never agree: the warm run's record says warm, the
    // cold run's says cold - the pitfall a timing inference would fall
    // into is exactly what the recorded attribute rules out.
    assert_ne!(
        warm_created
            .attrs
            .get(spiral_core::factory::ATTR_SANDBOX_ALLOCATION)
            .and_then(|v| v.as_str()),
        cold_created
            .attrs
            .get(spiral_core::factory::ATTR_SANDBOX_ALLOCATION)
            .and_then(|v| v.as_str()),
    );
}

/// Pitfall 2 - the mode is **event-driven**: the value rides the
/// manager's own `sandbox_created` span (the pool's event at hand-out
/// time), and a reader - the state fold - picks it up from that span's
/// attrs alone. Nothing polls the provider, and no timestamp or state
/// string is reinterpreted after the fact.
#[test]
fn the_allocation_mode_rides_the_event_span_not_a_polled_reading() {
    let item = item();
    let now = 1_765_000_000.0;

    // One warm hand-out recorded, then nothing: the fake's inventory
    // is not re-read, the provider is never asked again after the
    // hand-out, and the fold reads the mode off the span.
    let fake = Arc::new(
        FakeProvider::new()
            .with_list(vec![Ok(vec![alive_status("sb-warm")])])
            .with_create_fallback("sb-unused"),
    );
    let trace = store("alloc-event");
    let manager = LifecycleManager::new(
        Box::new(fake.clone()),
        TtlPolicy::default(),
        ResourceDefaults {
            cpu: 2,
            memory: 4096,
            disk: 20,
        },
        trace.clone(),
        "test-factory",
    );
    let Some(lease) = manager.begin(&item, 1, 600, now) else {
        panic!("the pool's sandbox is handed out");
    };
    let calls_after_begin = fake.calls().len();

    // The fold over the stored spans carries the mode - the same
    // reader the dashboard's item timeline rides.
    let spans = trace.read_item(&item).spans;
    let mut by_item = std::collections::BTreeMap::new();
    by_item.insert(item.clone(), spans.clone());
    let views = spiral_core::state::fold_batch(&by_item);
    let view = &views[&item];
    assert_eq!(
        view.sandbox_allocation,
        Some(spiral_core::factory::SandboxAllocation::Warm),
        "the fold reads the mode off the event span"
    );

    // The manager is done with the pool: no further *list* call happens
    // between the hand-out and the read (the provider is not polled).
    let teardown_ts = now + 60.0;
    manager.teardown(lease, "success", teardown_ts);
    let calls_after_teardown = fake.calls();
    assert!(
        !calls_after_teardown[calls_after_begin..]
            .iter()
            .any(|call| call.starts_with("list:")),
        "teardown never re-reads the pool: {:?}",
        calls_after_teardown
    );

    // A second begin after the pool emptied stamps cold - the mode is
    // decided per event, from the provider's answer at that moment,
    // never carried over from the previous run's reading.
    let empty = Arc::new(FakeProvider::new().with_create_fallback("sb-next"));
    let trace2 = store("alloc-event-2");
    let manager2 = LifecycleManager::new(
        Box::new(empty.clone()),
        TtlPolicy::default(),
        ResourceDefaults {
            cpu: 2,
            memory: 4096,
            disk: 20,
        },
        trace2.clone(),
        "test-factory",
    );
    let Some(_lease2) = manager2.begin(&item, 2, 600, now + 120.0) else {
        panic!("the empty pool provisions");
    };
    let spans2 = trace2.read_item(&item).spans;
    let mut by_item2 = std::collections::BTreeMap::new();
    by_item2.insert(item.clone(), spans2);
    let views2 = spiral_core::state::fold_batch(&by_item2);
    assert_eq!(
        views2[&item].sandbox_allocation,
        Some(spiral_core::factory::SandboxAllocation::Cold),
        "the second event decides the second run's mode"
    );
}

/// Pitfall 3 - a **missing or unparseable mode stays unknown**: a span
/// without the attribute (a pre-#328 trace, or a sandbox-less run)
/// leaves the item without an allocation - the view and the scorecard
/// never default to warm or cold. An unparseable value keeps the last
/// carried mode rather than inventing one.
#[test]
fn a_missing_or_unparseable_allocation_never_invents_a_mode() {
    let item = item();

    // A pre-#328 span: a sandbox_created with no allocation attribute.
    let pre328 = spiral_exec::sandbox::sandbox_span(
        "sandbox_created",
        "0",
        "2026-12-01T10:00:00Z",
        Some(&item),
        Some(1),
        &[("sandbox", json!("sb-old"))],
        "test-factory",
    );
    let mut by_item = std::collections::BTreeMap::new();
    by_item.insert(item.clone(), vec![pre328]);
    let views = spiral_core::state::fold_batch(&by_item);
    assert_eq!(
        views[&item].sandbox_allocation, None,
        "a span without the attribute leaves the view silent"
    );

    // An unparseable value keeps the last-carried mode: warm first,
    // then a garbage stamp - the view still reads warm, never `None`
    // and never a guess.
    let warm = spiral_exec::sandbox::sandbox_span(
        "sandbox_created",
        "0",
        "2026-12-01T10:00:00Z",
        Some(&item),
        Some(1),
        &[
            ("sandbox", json!("sb-warm")),
            (spiral_core::factory::ATTR_SANDBOX_ALLOCATION, json!("warm")),
        ],
        "test-factory",
    );
    let garbage = spiral_exec::sandbox::sandbox_span(
        "sandbox_extended",
        "1",
        "2026-12-01T10:01:00Z",
        Some(&item),
        Some(1),
        &[
            ("sandbox", json!("sb-warm")),
            (
                spiral_core::factory::ATTR_SANDBOX_ALLOCATION,
                json!("not-a-mode"),
            ),
        ],
        "test-factory",
    );
    let mut by_item = std::collections::BTreeMap::new();
    by_item.insert(item.clone(), vec![warm, garbage]);
    let views = spiral_core::state::fold_batch(&by_item);
    assert_eq!(
        views[&item].sandbox_allocation,
        Some(spiral_core::factory::SandboxAllocation::Warm),
        "an unparseable stamp keeps the last-carried mode"
    );

    // The scorecard never invents one either: a run whose spans carry
    // no sandbox event scores `None` (older cards deserialize
    // unchanged), and a warm event scores warm.
    let started = spiral_exec::sandbox::sandbox_span(
        "run_started",
        "0",
        "2026-12-01T10:00:00Z",
        Some(&item),
        Some(1),
        &[],
        "test-factory",
    );
    let cards = spiral_core::scorecard::scorecards(&[started]);
    assert_eq!(
        cards[0].sandbox_allocation, None,
        "a run with no sandbox spans scores no allocation"
    );

    let warm_span = spiral_exec::sandbox::sandbox_span(
        "sandbox_created",
        "0",
        "2026-12-01T10:00:05Z",
        Some(&item),
        Some(1),
        &[
            ("sandbox", json!("sb-warm")),
            (spiral_core::factory::ATTR_SANDBOX_ALLOCATION, json!("warm")),
        ],
        "test-factory",
    );
    let finished = spiral_exec::sandbox::sandbox_span(
        "run_finished",
        "1",
        "2026-12-01T10:05:00Z",
        Some(&item),
        Some(1),
        &[("status", json!("success"))],
        "test-factory",
    );
    let cards = spiral_core::scorecard::scorecards(&[
        spiral_exec::sandbox::sandbox_span(
            "run_started",
            "0",
            "2026-12-01T10:00:00Z",
            Some(&item),
            Some(1),
            &[],
            "test-factory",
        ),
        warm_span,
        finished,
    ]);
    assert_eq!(
        cards[0].sandbox_allocation,
        Some(spiral_core::factory::SandboxAllocation::Warm),
        "the scorecard reads the event's recorded mode"
    );
}
