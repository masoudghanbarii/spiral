//! spiral-exec::recovery's tests (issue #114, the additional pitfalls):
//! fakes only - no test touches the network (ADR-0001 D2). Each of the
//! further pitfalls the issue's review added is paired with its
//! regression test, numbered to the comment:
//!
//! 1. non-execution item events never arm recovery; a genuine tool
//!    execution does;
//! 2. the three refresh failure modes classify distinctly;
//! 3. the refresh budget is the refresh's own, never the task's;
//! 4. a refreshed credential recovers a transient failure without
//!    re-invoking the tool;
//! 5. a secret never prints - no log, no error, no `{:?}`;
//! 6. a renewal cannot escalate the token's scopes;
//! 7. a task that outlives its startup TTL completes through the
//!    proactive renewal;
//! 8. a failed publication names its step and restores the prior
//!    token - nothing half-published, nothing discarded.

use spiral_exec::recovery::{
    classify, recover_on_event, recover_transient, scrub, Recovery, RefreshClass, RunEvent,
};
use spiral_exec::rotation::{
    parse_authority_response, Authority, AuthorityError, BindMount, ExecutionState, Issued,
    ReceiptMode, RotationConfig, RotationFail, RotationTicket, TokenAuthority, ToolError,
    TOKEN_TTL_SECONDS,
};
use std::cell::Cell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

// ------------------------------------------------------------ fixtures

static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A unique temp directory for one test's credentials and store.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-recovery-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The epoch under test: at the token's issue and the task's start.
const EPOCH: f64 = 1000.0;

/// The task assignment under test.
const TASK: &str = "del-77";

/// A scripted authority: each `issue` pops the next entry; an empty
/// script repeats the last one. Every call is recorded.
struct FakeAuthority {
    script: Mutex<VecDeque<Result<Issued, AuthorityError>>>,
    calls: Mutex<Vec<(String, String)>>,
}

impl FakeAuthority {
    fn new(entries: Vec<Result<Issued, AuthorityError>>) -> Arc<FakeAuthority> {
        Arc::new(FakeAuthority {
            script: Mutex::new(entries.into()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn granted(token: &str, expires_in: Option<f64>) -> Result<Issued, AuthorityError> {
        Self::granted_scoped(token, expires_in, Vec::new())
    }

    fn granted_scoped(
        token: &str,
        expires_in: Option<f64>,
        scopes: Vec<&str>,
    ) -> Result<Issued, AuthorityError> {
        Ok(Issued {
            token: token.to_string(),
            expires_in_seconds: expires_in,
            scopes: scopes.into_iter().map(str::to_string).collect(),
        })
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl TokenAuthority for FakeAuthority {
    fn issue(&self, runner: &str, task: &str) -> Result<Issued, AuthorityError> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((runner.to_string(), task.to_string()));
        let mut script = self.script.lock().unwrap_or_else(|e| e.into_inner());
        match script.len() {
            // Two or more entries: this ask consumes the next one.
            2.. => script.pop_front().expect("len checked"),
            // One entry: it repeats - the fake never invents an answer
            // the test did not script, nor runs out silently.
            1 => script.front().expect("len checked").clone(),
            0 => Err(AuthorityError::Down {
                status: 0,
                detail: None,
            }),
        }
    }
}

/// The sleeps the code ordered, recorded - never really slept.
type SleepLog = Rc<Cell<Vec<f64>>>;

fn recorder() -> (SleepLog, impl FnMut(f64)) {
    let log: SleepLog = Rc::new(Cell::new(Vec::new()));
    let sink = Rc::clone(&log);
    let record = move |secs: f64| {
        let mut done = sink.take();
        done.push(secs);
        sink.set(done);
    };
    (log, record)
}

/// A scripted clock: pops a value per read, repeats the last one when
/// the queue runs dry.
fn clock(steps: &[f64]) -> impl FnMut() -> f64 + '_ {
    let queue = Rc::new(std::cell::RefCell::new(steps.to_vec()));
    let last = Rc::new(std::cell::RefCell::new(EPOCH));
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

/// The default rotation config under one `dir`: the injected authority,
/// the five-minute TTL with the 60% renewal point, the inline receipt,
/// the credentials directory's read-only bind-mount.
fn config(dir: &Path, authority: Arc<dyn TokenAuthority>) -> RotationConfig {
    RotationConfig {
        authority: Authority::shared(authority),
        runner: "runner-1".into(),
        ttl_seconds: TOKEN_TTL_SECONDS,
        renewal_fraction: 0.6,
        receipt_timeout_seconds: 30.0,
        max_attempts: 4,
        backoff_base_seconds: 2.0,
        refresh_budget_seconds: 30.0,
        token_path: dir.join("token"),
        receipt_path: dir.join("receipt"),
        receipt: ReceiptMode::Inline,
        mounts: vec![BindMount::readonly(
            dir.display().to_string(),
            "/run/spiral/credentials",
        )],
    }
}

fn acquire(
    cfg: &RotationConfig,
    steps: &[f64],
) -> (Result<RotationTicket, RotationFail>, SleepLog) {
    let mut now = clock(steps);
    let (log, mut sleep) = recorder();
    let result = RotationTicket::acquire(cfg, TASK, ExecutionState::Active, &mut now, &mut sleep);
    (result, log)
}

fn renewed_ticket(
    authority: Arc<dyn TokenAuthority>,
    acquire_steps: &[f64],
) -> (RotationTicket, PathBuf) {
    let dir = temp_dir("renewable");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let cfg = config(&dir, authority);
    let (ticket, _) = acquire(&cfg, acquire_steps);
    (ticket.expect("the first grant lands"), dir)
}

// --------------------------- pitfall 1: events never masquerade as work

/// Emit a sequence of reasoning / progress / status events followed by
/// a genuine tool-execution event: recovery is *not* triggered by the
/// non-execution events - no call made, no credential touched - and is
/// triggered by the execution event (whose 401 renews and retries).
#[test]
fn pit1_non_execution_events_do_not_arm_recovery_but_an_execution_does() {
    // The gated side: three non-execution events, a probe that would
    // fail loudly if it ran, an authority that would fail loudly if it
    // was asked.
    let authority = FakeAuthority::new(vec![FakeAuthority::granted("s2", None)]);
    let (ticket, _dir) = renewed_ticket(authority.clone(), &[EPOCH]);
    let bogus =
        |_: &str| -> Result<(), ToolError> { panic!("a non-execution event called the tool") };
    let mut now = clock(&[EPOCH + 100.0]);
    let (log, mut sleep) = recorder();
    let mut bogus = bogus;
    for event in [RunEvent::Reasoning, RunEvent::Progress, RunEvent::Status] {
        let (outcome, value) = recover_on_event(&ticket, &event, &mut now, &mut sleep, &mut bogus)
            .expect("a gated event is not a failure");
        assert_eq!(outcome, Recovery::Gated);
        assert_eq!(value, None);
    }
    assert_eq!(authority.call_count(), 1, "only the acquisition asked");
    assert!(log.take().is_empty(), "a gated event ordered no wait");

    // The armed side: a genuine tool execution whose endpoint answers
    // 401, then succeeds on the retry - the renewal fired and the call
    // happened exactly twice.
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        FakeAuthority::granted("s2", None),
    ]);
    let (ticket, _dir) = renewed_ticket(authority.clone(), &[EPOCH]);
    let calls = Rc::new(Cell::new(0u32));
    let counter = Rc::clone(&calls);
    let mut probe = move |token: &str| -> Result<&'static str, ToolError> {
        counter.set(counter.get() + 1);
        if token == "s1" {
            Err(ToolError::Unauthorized)
        } else {
            Ok("done")
        }
    };
    let mut now = clock(&[EPOCH + 1.0]);
    let (log, mut sleep) = recorder();
    let event = RunEvent::ToolExecution {
        tool: "github-comment".to_string(),
    };
    let (outcome, value) = recover_on_event(&ticket, &event, &mut now, &mut sleep, &mut probe)
        .expect("the retry lands");
    assert_eq!(outcome, Recovery::Retried);
    assert_eq!(value, Some("done"));
    assert_eq!(calls.get(), 2, "the refuse and the retry, once each");
    assert_eq!(authority.call_count(), 2, "exactly one renewal");
    assert_eq!(ticket.renewals(), 1);
    assert!(log.take().is_empty(), "a clean renewal ordered no backoff");
}

// ---------------- pitfall 2: the failure modes never blur into one blob

/// Inject each of the three failure modes independently - a permanent
/// grant rejection, a temporary refresh failure, connection contention
/// and read three distinct classifications: codes apart, user-facing
/// messages apart, each guidance its own.
#[test]
fn pit2_the_three_refresh_failure_modes_classify_distinctly() {
    // The classifications map the authority's refusals.
    let modes = [
        (
            AuthorityError::Forbidden { detail: None },
            RefreshClass::GrantRejected,
        ),
        (
            AuthorityError::Down {
                status: 503,
                detail: None,
            },
            RefreshClass::RefreshUnavailable,
        ),
        (
            AuthorityError::Down {
                status: 0,
                detail: None,
            },
            RefreshClass::ConnectionContended,
        ),
    ];
    let mut codes = Vec::new();
    let mut messages = Vec::new();
    for (error, want) in modes {
        assert_eq!(classify(&error), want, "{error:?}");
        codes.push(want.code());
        messages.push(want.message());
    }
    // The codes are distinct, and so are the messages.
    for i in 0..codes.len() {
        for j in (i + 1)..codes.len() {
            assert_ne!(codes[i], codes[j]);
            assert_ne!(messages[i], messages[j]);
        }
    }
    // Each message carries the guidance its mode promises.
    assert!(
        messages[0].contains("invalid_grant") && messages[0].contains("re-authorize"),
        "the permanent mode points at re-authorizing"
    );
    assert!(
        messages[1].contains("wait") && messages[1].contains("retry"),
        "the temporary mode points at waiting"
    );
    assert!(
        messages[2].contains("contended") && messages[2].contains("back off"),
        "the contention mode points at backing off"
    );

    // And the classification rides the recovery path itself: each mode
    // injected into a fresh ticket's renewal comes back labelled.
    let injected = [
        (
            AuthorityError::Forbidden { detail: None },
            RefreshClass::GrantRejected,
        ),
        (
            AuthorityError::Down {
                status: 503,
                detail: None,
            },
            RefreshClass::RefreshUnavailable,
        ),
        (
            AuthorityError::Down {
                status: 0,
                detail: None,
            },
            RefreshClass::ConnectionContended,
        ),
        (
            AuthorityError::Unauthorized { detail: None },
            RefreshClass::RefreshUnavailable,
        ),
    ];
    for (error, want) in injected {
        let authority = FakeAuthority::new(vec![FakeAuthority::granted("s1", None), Err(error)]);
        let (ticket, dir) = renewed_ticket(authority, &[EPOCH]);
        let mut now = clock(&[EPOCH + 1.0]);
        let (_, mut sleep) = recorder();
        let result = recover_transient(&ticket, &mut now, &mut sleep);
        assert_eq!(result.expect_err("the injected mode refuses"), want);
        ticket.finish();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ------------------- pitfall 3: the budget belongs to the refresh alone

/// A task with a long expected duration that hits a credential expiry
/// mid-task still renews - and succeeds - inside the refresh's own
/// budget: two temporary refusals, two backoffs, the grant. The task
/// having run 7200 seconds never shortened the window.
#[test]
fn pit3_the_refresh_budget_is_the_refreshs_own_not_the_tasks() {
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        Err(AuthorityError::Down {
            status: 503,
            detail: None,
        }),
        Err(AuthorityError::Down {
            status: 503,
            detail: None,
        }),
        FakeAuthority::granted("s2", None),
    ]);
    let (ticket, dir) = renewed_ticket(authority.clone(), &[EPOCH]);
    // The task has run long: the checkpoint is read 7200 seconds into
    // the task, past the token's due point by hours.
    let mut now = clock(&[EPOCH + 7200.0]);
    let (log, mut sleep) = recorder();
    ticket
        .checkpoint(&mut now, &mut sleep)
        .expect("the refresh succeeds within its own window");
    assert_eq!(ticket.renewals(), 1);
    assert_eq!(authority.call_count(), 4);
    // The waits are the plain exponential rhythm - the budget (30s)
    // never cut them, because it started whole at the refresh.
    assert_eq!(log.take(), vec![2.0, 4.0]);
    // The refreshed token carries the refresh moment's own lifetime:
    // the task continues long past the original expiry without
    // rejection.
    let current = ticket.current();
    assert!((current.expires() - (EPOCH + 7200.0 + 300.0)).abs() < 1e-9);
    assert!(current
        .accept("runner-1", TASK, ExecutionState::Active, EPOCH + 7300.0)
        .is_ok());
    ticket.finish();
    let _ = std::fs::remove_dir_all(&dir);

    // The window closes, too: a budget of three seconds against a
    // 2-4-8 backoff spends itself on the second wait - a third retry
    // is refused with the window spent, the budget honoured.
    let authority = FakeAuthority::new(vec![Err(AuthorityError::Down {
        status: 503,
        detail: None,
    })]);
    let dir = temp_dir("budget-exhausted");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let mut cfg = config(&dir, authority.clone());
    cfg.refresh_budget_seconds = 3.0;
    let (ticket, _) = acquire(&cfg, &[EPOCH]);
    let ticket = ticket.expect_err("the tiny budget spends itself on the acquisition");
    assert!(matches!(
        ticket,
        RotationFail::Authority(AuthorityError::Down {
            status: 503,
            detail: None,
        })
    ));
    assert_eq!(
        authority.call_count(),
        3,
        "two waits, then the window is spent"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------- pitfall 4: a refresh never re-executes the tool's work

/// A transient failure - the tool may already have executed - followed
/// by a successful credential refresh: the tool is *not* re-executed.
/// The refreshed credential stands ready; the caller resumes with it,
/// nothing runs twice.
#[test]
fn pit4_a_transient_failure_refreshes_without_reinvoking_the_tool() {
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        FakeAuthority::granted("s2", None),
    ]);
    let (ticket, dir) = renewed_ticket(authority.clone(), &[EPOCH]);
    // The original tool execution, which broke mid-flight.
    let calls = Cell::new(0u32);
    let original = |token: &str| -> Result<&'static str, ToolError> {
        calls.set(calls.get() + 1);
        assert_eq!(token, "s1");
        Err(ToolError::Other(
            "the connection broke after the request was sent".to_string(),
        ))
    };
    original(ticket.current().token()).expect_err("the transient break refuses");
    assert_eq!(calls.get(), 1);

    // The recovery: the credential refreshes, and the tool is not
    // re-invoked - the call count stays exactly one.
    let mut now = clock(&[EPOCH + 1.0]);
    let (log, mut sleep) = recorder();
    recover_transient(&ticket, &mut now, &mut sleep)
        .expect("the refresh succeeds and nothing re-runs");
    assert_eq!(calls.get(), 1, "the tool was never re-executed");
    assert_eq!(ticket.renewals(), 1);
    // The refreshed credential is in place - the file carries the new
    // secret, so the caller resumes on it rather than replaying work.
    let delivered = std::fs::read_to_string(dir.join("token")).expect("the token file reads");
    assert_eq!(delivered, "s2");
    assert_ne!(ticket.current().token(), "s1");
    assert_eq!(authority.call_count(), 2);
    assert!(log.take().is_empty());
    ticket.finish();
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------ pitfall 5: nothing logs a raw secret

/// A credential-bearing path with verbose debug and failure text:
/// neither the token's `{:?}` nor an issuing grant's `{:?}` carries the
/// secret, and a failure reason that somehow echoes it is scrubbed
/// before it reaches a log line - the digest appears instead.
#[test]
fn pit5_no_secret_prints_in_debug_or_failure_text() {
    let secret = "sk-rot-9f2e0d1c-raw-token";
    let token =
        spiral_exec::rotation::ScopedToken::new(secret, "runner-1", TASK, EPOCH, EPOCH + 300.0);
    let debug = format!("{token:?}");
    assert!(!debug.contains(secret), "{debug}");
    assert!(debug.contains("sha256:"), "the digest correlates, {debug}");
    // The released token's shape too.
    assert!(
        !format!("{:?}", spiral_exec::rotation::ScopedToken::released()).contains("token: \"\"")
    );

    // An issuance result keeps the secret out of its debug shape.
    let granted = parse_authority_response(
        format!("HTTP/1.1 200 OK\r\n\r\n{{\"token\":\"{secret}\",\"expires_in\":120}}",).as_bytes(),
    )
    .expect("the grant parses");
    assert!(!format!("{granted:?}").contains(secret));

    // A failure reason that echoes the secret (a misbehaving tool
    // message) is scrubbed before it is logged: the raw value is gone,
    // the digest correlates.
    let fail = RotationFail::Tool(ToolError::Other(format!(
        "the endpoint said: token {secret} rejected"
    )));
    let reason = fail.reason();
    assert!(
        reason.contains(secret),
        "the raw echo is in the fail: {reason}"
    );
    let logged = scrub(&reason, secret);
    assert!(!logged.contains(secret), "{logged}");
    assert!(logged.contains("sha256:"), "{logged}");
    assert!(
        logged.contains("rejected"),
        "the diagnosis survives the scrub"
    );
}

// ------------------- pitfall 6: renewal cannot escalate the grant's scope

/// A read-only credential renewed into a broader grant is refused
/// *before* anything is delivered: the escalated token never lands,
/// the previous token stays, the fault is recorded. A renewal within
/// the original scopes renews as usual; a narrowed one is fine too.
#[test]
fn pit6_renewal_cannot_escalate_the_grants_scope() {
    // The escalation is refused.
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted_scoped("s1", None, vec!["tools:read"]),
        FakeAuthority::granted_scoped("s2", None, vec!["tools:read", "tools:write"]),
    ]);
    let (ticket, dir) = renewed_ticket(authority, &[EPOCH]);
    let (log, mut sleep) = recorder();
    let result = ticket.renew(EPOCH + 100.0, &mut sleep);
    assert_eq!(
        result.expect_err("the escalation refuses"),
        RotationFail::ScopeEscalation {
            original: "tools:read".to_string(),
            granted: "tools:read, tools:write".to_string(),
        },
    );
    assert!(matches!(
        ticket.fault(),
        Some(RotationFail::ScopeEscalation { .. }),
    ));
    assert_eq!(ticket.renewals(), 0, "nothing renewed");
    assert!(
        log.take().is_empty(),
        "the escalation refusals ordered no wait"
    );
    // The escalated token never reached the file; the original stands.
    let delivered = std::fs::read_to_string(dir.join("token")).expect("the token file reads");
    assert_eq!(delivered, "s1", "the original token still serves");
    assert_eq!(ticket.current().token(), "s1");
    ticket.finish();
    let _ = std::fs::remove_dir_all(&dir);

    // A renewal inside the ceiling renews; a narrowed one does too.
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted_scoped("s1", None, vec!["tools:read", "tools:list"]),
        FakeAuthority::granted_scoped("s2", None, vec!["tools:read", "tools:list"]),
    ]);
    let (ticket, dir) = renewed_ticket(authority, &[EPOCH]);
    let (log, mut sleep) = recorder();
    ticket
        .renew(EPOCH + 100.0, &mut sleep)
        .expect("the same scopes renew");
    assert_eq!(ticket.renewals(), 1);
    let authority = FakeAuthority::new(vec![FakeAuthority::granted_scoped(
        "s3",
        None,
        vec!["tools:read"],
    )]);
    let dir2 = temp_dir("scopenarrow");
    std::fs::create_dir_all(&dir2).expect("the dir creates");
    let cfg = config(&dir2, authority);
    let (ticket2, _) = acquire(&cfg, &[EPOCH]);
    let ticket2 = ticket2.expect("the scoped acquisition lands");
    ticket2
        .renew(EPOCH + 100.0, &mut sleep)
        .expect("the narrower grant renews");
    assert_eq!(ticket2.renewals(), 1);
    assert!(log.take().is_empty());
    ticket.finish();
    ticket2.finish();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

// -------- pitfall 7: the task outliving the startup TTL still completes

/// A task whose duration passes the startup credential's whole TTL:
/// the proactive renewal fired before the expiry (at the 60% point the
/// checkpoints watch), so work continuing past the original expiry is
/// accepted - never an expiry failure at the first authenticated call.
#[test]
fn pit7_a_task_outliving_the_startup_ttl_still_completes() {
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        FakeAuthority::granted("s2", None),
    ]);
    let (ticket, dir) = renewed_ticket(authority.clone(), &[EPOCH]);
    // The startup token is live at the task's start - and would die at
    // EPOCH+300, mid-task.
    assert!(ticket
        .current()
        .accept("runner-1", TASK, ExecutionState::Active, EPOCH + 10.0)
        .is_ok());
    assert!((ticket.current().expires() - (EPOCH + 300.0)).abs() < 1e-9);

    // The task runs on; the first checkpoint past the 60% points
    // (EPOCH+180) renews *before* the expiry - never after it.
    let mut now = clock(&[EPOCH + 240.0]);
    let (log, mut sleep) = recorder();
    ticket
        .checkpoint(&mut now, &mut sleep)
        .expect("the proactive renewal fired before the expiry");
    assert_eq!(ticket.renewals(), 1);
    assert_eq!(authority.call_count(), 2);
    assert!(log.take().is_empty(), "a clean renewal ordered no backoff");

    // Work continues past the original TTL's end: the continued calls
    // are accepted - the task completes.
    let current = ticket.current();
    assert!((current.expires() - (EPOCH + 540.0)).abs() < 1e-9);
    assert!(
        current
            .accept("runner-1", TASK, ExecutionState::Active, EPOCH + 320.0)
            .is_ok(),
        "the first authenticated call past the startup TTL succeeds",
    );
    ticket.finish();
    let _ = std::fs::remove_dir_all(&dir);
}

// ------ pitfall 8: a failed publication names its step and restores

/// The publication step (the receipt handshake) fails after the
/// renewed token was delivered: the error names the failed step
/// ("receipt"), and the previously confirmed token is restored to the
/// file - the completed change is not silently discarded, and nothing
/// half-published is left for the runner environment to read.
#[test]
fn pit8_a_failed_publication_names_its_step_and_restores_the_prior_token() {
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        FakeAuthority::granted("s2", None),
    ]);
    let (ticket, dir) = renewed_ticket(authority, &[EPOCH]);
    // The receipt path can no longer accept a write: the publication
    // step breaks after the token delivery.
    std::fs::remove_file(dir.join("receipt")).expect("the receipts file clears");
    std::fs::create_dir(dir.join("receipt")).expect("the receipt path is now a directory");
    let (log, sleep) = recorder();
    let mut sleep = sleep;
    let result = ticket.renew(EPOCH + 100.0, &mut sleep);
    match result.expect_err("the publication step refuses") {
        RotationFail::Delivery(text) => {
            assert!(
                text.contains("receipt step failed"),
                "the failed step is named: {text}"
            );
            assert!(text.contains("delivered"), "the state is explained: {text}");
        }
        other => panic!("a delivery-side failure was expected, got {other:?}"),
    }
    assert!(matches!(ticket.fault(), Some(RotationFail::Delivery(_))));
    assert_eq!(ticket.renewals(), 0, "the renewed token was never adopted");
    // The prior, confirmed token holds the file again: nothing
    // half-published, nothing discarded.
    let delivered = std::fs::read_to_string(dir.join("token")).expect("the token file reads");
    assert_eq!(delivered, "s1", "the prior credential was restored");
    assert_eq!(ticket.current().token(), "s1");
    assert!(log.take().is_empty(), "the refusal carried no backoff");
    let _ = std::fs::remove_dir_all(&dir);
}
