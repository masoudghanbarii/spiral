//! spiral-exec::rotation's tests (issue #114): fakes only - no test
//! touches the network (ADR-0001 D2). The token authority is a
//! scripted fake, the clock and every wait are parameters, so the
//! whole token lifecycle is deterministic: the module-level tests run
//! the contracts one pitfall at a time, the runner-level ones run the
//! run lifecycle around them (`run_one`'s acquire-before-span, the
//! requeue on an unconfirmed receipt, the halt on a failed renewal).

use spiral_core::intake::IntakeJob;
use spiral_core::span::ItemRef;
use spiral_exec::agent::FakeAgentRunner;
use spiral_exec::github::FakeGitHub;
use spiral_exec::rotation::{
    bind_flags, parse_authority_response, receipt_ready, verify_mounts, write_receipt, write_temp,
    write_token_atomic, Authority, AuthorityError, BindMount, ExecutionState, Issued, ReceiptMode,
    RotationConfig, RotationFail, RotationTicket, ScopedToken, TokenAuthority, ToolError,
    TOKEN_TTL_SECONDS,
};
use spiral_exec::runner::{run_one, JobQueue, RunOutcome, RunnerConfig};
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ------------------------------------------------------------ fixtures

static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A unique temp directory for one test's credentials and store.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-rotation-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The epoch under test: three minutes before the renewal point, five
/// before the token dies.
const EPOCH: f64 = 1000.0;

/// The task assignment under test: the queued job's delivery id.
const TASK: &str = "del-41";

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
        Ok(Issued {
            token: token.to_string(),
            expires_in_seconds: expires_in,
            scopes: Vec::new(),
        })
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn tasks(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, task)| task.clone())
            .collect()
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

/// A recording sleeper: every wait lands here, none sleeps for real.
type SleepLog = Rc<RefCell<Vec<f64>>>;

fn recorder() -> (SleepLog, impl FnMut(f64)) {
    let log: SleepLog = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&log);
    let record = move |secs: f64| sink.borrow_mut().push(secs);
    (log, record)
}

/// A scripted clock: pops a value per read, repeats the last one when
/// the queue runs dry.
fn clock(steps: &[f64]) -> impl FnMut() -> f64 + '_ {
    let queue = Rc::new(RefCell::new(steps.to_vec()));
    let last = Rc::new(RefCell::new(EPOCH));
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
/// and the credentials directory's read-only bind-mount.
fn config(dir: &Path, authority: Arc<dyn TokenAuthority>) -> RotationConfig {
    RotationConfig {
        authority: Authority::shared(authority),
        runner: "runner-1".into(),
        ttl_seconds: TOKEN_TTL_SECONDS,
        renewal_fraction: 0.6,
        receipt_timeout_seconds: 30.0,
        max_attempts: 4,
        backoff_base_seconds: 2.0,
        token_path: dir.join("token"),
        receipt_path: dir.join("receipt"),
        receipt: ReceiptMode::Inline,
        refresh_budget_seconds: 30.0,
        mounts: vec![BindMount::readonly(
            dir.display().to_string(),
            "/run/spiral/credentials",
        )],
    }
}

fn acquire(
    cfg: &RotationConfig,
    task: &str,
    state: ExecutionState,
    steps: &[f64],
) -> (Result<RotationTicket, RotationFail>, SleepLog) {
    let mut now = clock(steps);
    let (log, mut sleep) = recorder();
    let result = RotationTicket::acquire(cfg, task, state, &mut now, &mut sleep);
    (result, log)
}

// -------------------------------------------------------------- scopes

/// Pitfall 1 (a): the token lives five minutes - past the TTL it is
/// rejected, whatever carried it; just before, it is accepted.
#[test]
fn a_token_expired_past_ttl_fresh_before() {
    let token = ScopedToken::new("s1", "runner-1", TASK, EPOCH, EPOCH + TOKEN_TTL_SECONDS);
    assert!((token.ttl_left(EPOCH + 299.9) - 0.1).abs() < 1e-9);
    assert!(token.valid_at(EPOCH + 299.9));
    assert!(
        !token.valid_at(EPOCH + TOKEN_TTL_SECONDS),
        "expiry is strict"
    );
    assert!(token
        .accept("runner-1", TASK, ExecutionState::Active, EPOCH + 299.9)
        .is_ok());
    assert_eq!(
        token.accept("runner-1", TASK, ExecutionState::Active, EPOCH + 300.0),
        Err(RotationFail::Expired),
    );
}

/// Pitfall 5 (scope validation): a token bound to one runner/task is
/// rejected by any other - the scope never travels.
#[test]
fn a2_token_scope_bound_to_its_assignment() {
    let token = ScopedToken::new("s1", "runner-1", TASK, EPOCH, EPOCH + 300.0);
    assert!(token.matches("runner-1", TASK));
    assert!(!token.matches("runner-2", TASK));
    assert!(!token.matches("runner-1", "del-42"));
    assert_eq!(
        token.accept("runner-2", TASK, ExecutionState::Active, EPOCH + 1.0),
        Err(RotationFail::Scope {
            bound: "runner-1/del-41".into(),
            want: "runner-2/del-41".into(),
        }),
    );
}

/// Pitfall 6 (acceptance order): the execution state is checked first -
/// a token reaching a cancelled or finished task is stale whatever its
/// clock or scope says.
#[test]
fn f_token_stale_on_cancelled_or_finished() {
    let token = ScopedToken::new("s1", "runner-1", TASK, EPOCH, EPOCH + 300.0);
    // A cancelled task refuses the token while it is still fresh.
    assert_eq!(
        token.accept("runner-1", TASK, ExecutionState::Cancelled, EPOCH + 1.0),
        Err(RotationFail::Execution(ExecutionState::Cancelled)),
    );
    // A finished task refuses it even within its last moment.
    assert_eq!(
        token.accept("runner-1", TASK, ExecutionState::Finished, EPOCH + 299.9),
        Err(RotationFail::Execution(ExecutionState::Finished)),
    );
    // And the ordering: state before expiry - a stale-state refusal is
    // reported as the state, never wrapped as an expiry.
    assert_eq!(
        token.accept("runner-1", TASK, ExecutionState::Cancelled, EPOCH + 400.0),
        Err(RotationFail::Execution(ExecutionState::Cancelled)),
    );
}

// ------------------------------------------------------------- delivery

/// Pitfall 2 (b): the delivery is atomic - an interruption before the
/// promote leaves the target's previous bytes untouched and the temp
/// cleaned up; the promote flips the whole file at once.
#[test]
fn b_interrupted_write_leaves_old_token_whole() {
    let dir = temp_dir("atomic");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let target = dir.join("token");
    std::fs::write(&target, b"old-secret").expect("the old token lands");

    // The interruption: the reservation exists - payload whole, temp
    // beside the target - and drops before promoting.
    let reservation = write_temp(&target, b"new-secret").expect("the temp writes");
    let temp_path = reservation.temp_path().to_path_buf();
    assert!(temp_path.exists());
    assert!(temp_path.starts_with(&dir), "the temp rides the same dir");
    drop(reservation);

    // The target keeps its previous bytes; no partial new token ever
    // appeared there; the temp is gone (no litter).
    assert_eq!(
        std::fs::read(&target).expect("the old token reads"),
        b"old-secret"
    );
    assert!(!temp_path.exists());

    // The promote: the target flips atomically to the new bytes.
    let reservation = write_temp(&target, b"new-secret").expect("the temp writes");
    reservation.promote().expect("the promote renames");
    assert_eq!(
        std::fs::read(&target).expect("the new token reads"),
        b"new-secret"
    );

    // The secret file is private: created 0600, the rename keeps it.
    let mode = std::fs::metadata(&target)
        .expect("the token stats")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "the token file is 0600");

    // A write into a missing directory fails whole: no temp anywhere,
    // the error surfaces to the caller.
    assert!(write_token_atomic(&dir.join("no-such-dir/token"), b"s").is_err());
}

/// Pitfall 6 (receipt): the receipt carries the digest - it confirms
/// exactly this token and nothing else; the secret never rides it.
#[test]
fn e_receipt_carries_the_digest_not_the_secret() {
    let dir = temp_dir("receipt");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let token = ScopedToken::new("s1", "runner-1", TASK, EPOCH, EPOCH + 300.0);
    let receipt = dir.join("receipt");
    write_receipt(&receipt, &token).expect("the receipt writes");
    assert!(receipt_ready(&receipt, &token), "the digest confirms");
    assert_eq!(
        std::fs::read_to_string(&receipt).expect("reads"),
        token.digest()
    );
    assert!(
        !std::fs::read_to_string(&receipt).unwrap().contains("s1"),
        "no secret in the receipt"
    );
    let other = ScopedToken::new("s2", "runner-1", TASK, EPOCH, EPOCH + 300.0);
    assert!(
        !receipt_ready(&receipt, &other),
        "another token is not confirmed"
    );
}

/// Pitfall 6 (e): a delivery the receipt never confirms fails the
/// acquisition when the timeout is spent - through the caller's clock,
/// with zero real sleeps - and the already-delivered token file is
/// retracted. An `External` runner confirming in time passes.
#[test]
fn e2_unconfirmed_receipt_times_out_with_injected_clock() {
    let authority = FakeAuthority::new(vec![FakeAuthority::granted("s1", None)]);
    let dir = temp_dir("receipt-timeout");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let mut cfg = config(&dir, authority);
    cfg.receipt = ReceiptMode::None;
    cfg.receipt_timeout_seconds = 1.0;

    // The clock: the issue stamp, then one poll read two seconds later
    // - past the timeout in the first check, so nothing ever sleeps.
    let (result, sleeps) = acquire(&cfg, TASK, ExecutionState::Pending, &[1000.0, 1002.0]);
    let fail = result.expect_err("no receipt came");
    assert!(
        matches!(fail, RotationFail::Receipt(..)),
        "the refusal is the receipt's: {fail:?}"
    );
    assert!(fail.reason().contains("no receipt within 1s"));
    assert!(sleeps.borrow().is_empty(), "no real wait happened");
    assert!(
        !cfg.token_path.exists(),
        "the delivered-but-unconfirmed token is retracted"
    );

    // The External mode, confirmed in time: the out-of-process runner
    // wrote its receipt before the acquirer's first check - the
    // acquisition passes without a poll and without another clock read.
    let authority = FakeAuthority::new(vec![FakeAuthority::granted("s1", None)]);
    let dir = temp_dir("receipt-external");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let mut cfg = config(&dir, authority);
    cfg.receipt = ReceiptMode::External;
    // The runner's receipt for the scripted token: the digest, written
    // ahead of the handshake (the secret "s1" is the fake's answer).
    write_receipt(
        &cfg.receipt_path,
        &ScopedToken::new("s1", "runner-1", TASK, 0.0, 0.0),
    )
    .expect("the runner's receipt writes");
    let (result, sleeps) = acquire(&cfg, TASK, ExecutionState::Pending, &[1000.0, 1000.0]);
    let ticket = result.expect("the confirmed receipt acquires");
    assert!(sleeps.borrow().is_empty());
    assert!(receipt_ready(&cfg.receipt_path, &ticket.current()));
    ticket.finish();
}

// ---------------------------------------------------------------- mounts

/// Pitfall 7 (g): the startup check refuses a runner whose credential
/// bind-mounts are not read-only - before any token exists.
#[test]
fn g_writable_credential_mount_refuses_the_run() {
    let ro = BindMount::readonly("/home/creds", "/run/spiral/credentials");
    assert_eq!(ro.flag(), "/home/creds:/run/spiral/credentials:ro");
    assert_eq!(
        bind_flags(std::slice::from_ref(&ro)),
        vec![ro.flag().clone()]
    );
    assert!(verify_mounts(std::slice::from_ref(&ro)).is_ok());

    let rw = BindMount {
        host: "/home/creds".into(),
        container: "/run/spiral/credentials".into(),
        read_only: false,
    };
    assert_eq!(rw.flag(), "/home/creds:/run/spiral/credentials:rw");
    let fail = verify_mounts(&[ro, rw.clone()]).expect_err("the writable mount refuses");
    assert!(matches!(fail, RotationFail::Mount(flag) if flag == rw.flag()));

    // The refusal closes at acquire: the authority is never called and
    // no token file appears.
    let authority = FakeAuthority::new(vec![FakeAuthority::granted("s1", None)]);
    let dir = temp_dir("mounts");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let mut cfg = config(&dir, authority.clone());
    cfg.mounts = vec![rw];
    let (result, _) = acquire(&cfg, TASK, ExecutionState::Pending, &[1000.0]);
    let fail = result.expect_err("the mount check refuses");
    assert!(matches!(fail, RotationFail::Mount(..)));
    assert!(!cfg.token_path.exists(), "no token before the check passes");
    assert_eq!(authority.call_count(), 0, "the authority is never asked");
}

// ------------------------------------------------------------- issuance

/// Pitfall 9 (i): a 403 halts immediately - the permanent rejection
/// never retries, and nothing sleeps waiting for it to change.
#[test]
fn i_403_halts_without_retry() {
    let authority = FakeAuthority::new(vec![Err(AuthorityError::Forbidden { detail: None })]);
    let dir = temp_dir("forbidden");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let cfg = config(&dir, authority.clone());
    let (result, sleeps) = acquire(&cfg, TASK, ExecutionState::Pending, &[1000.0]);
    let fail = result.expect_err("the 403 refuses the run");
    assert!(matches!(
        fail,
        RotationFail::Authority(AuthorityError::Forbidden { detail: None })
    ));
    assert!(fail.reason().contains("403"));
    assert!(
        sleeps.borrow().is_empty(),
        "the permanent rejection never waits"
    );
    assert_eq!(authority.call_count(), 1, "one ask, no retry");
    assert!(
        !cfg.token_path.exists(),
        "no secret was issued, none delivered"
    );
}

/// Pitfall 9 (bounded retries): retryable refusals back off
/// exponentially (`base * 2^n`) up to `max_attempts`, then give up.
#[test]
fn i2_retryable_refusals_back_off_exponentially_then_give_up() {
    // Two 401s then a success: two recorded waits of 2s and 4s.
    let authority = FakeAuthority::new(vec![
        Err(AuthorityError::Unauthorized { detail: None }),
        Err(AuthorityError::Unauthorized { detail: None }),
        FakeAuthority::granted("s1", None),
    ]);
    let dir = temp_dir("backoff");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let (result, sleeps) = acquire(
        &config(&dir, authority.clone()),
        TASK,
        ExecutionState::Pending,
        &[1000.0],
    );
    result.expect("the third ask grants");
    assert_eq!(authority.call_count(), 3);
    assert_eq!(*sleeps.borrow(), vec![2.0, 4.0]);

    // Beyond the bound: four 401s, four attempts, the last refusal
    // returned as-is.
    let authority = FakeAuthority::new(vec![Err(AuthorityError::Unauthorized { detail: None })]);
    let dir = temp_dir("backoff-exhausted");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let (result, sleeps) = acquire(
        &config(&dir, authority.clone()),
        TASK,
        ExecutionState::Pending,
        &[1000.0],
    );
    let fail = result.expect_err("the bound exhausts");
    assert_eq!(authority.call_count(), 4, "one try, three retries");
    assert_eq!(*sleeps.borrow(), vec![2.0, 4.0, 8.0]);
    assert!(matches!(
        fail,
        RotationFail::Authority(AuthorityError::Unauthorized { detail: None })
    ));
}

// ------------------------------------------------------------- authority

/// Pitfall 4 (d): a redirect status answered to a token request is
/// refused, never followed - the credential must not travel to a
/// destination the request never named.
#[test]
fn d_token_endpoint_redirects_are_refused_not_followed() {
    for (code, status_text) in [
        (301u16, "Moved Permanently"),
        (302, "Found"),
        (303, "See Other"),
        (307, "Temporary Redirect"),
        (308, "Permanent Redirect"),
    ] {
        let raw = format!(
            "HTTP/1.1 {code} {status_text}\r\nLocation: https://evil.example/token\r\n\r\n"
        );
        let result = parse_authority_response(raw.as_bytes());
        assert_eq!(result, Err(AuthorityError::Redirected(code)), "{code}");
    }
    // The other statuses map to their typed refusals; a grant parses.
    assert_eq!(
        parse_authority_response(b"HTTP/1.1 401 Unauthorized\r\n\r\n"),
        Err(AuthorityError::Unauthorized { detail: None }),
    );
    assert_eq!(
        parse_authority_response(b"HTTP/1.1 403 Forbidden\r\n\r\n"),
        Err(AuthorityError::Forbidden { detail: None }),
    );
    assert_eq!(
        parse_authority_response(b"HTTP/1.1 500 boom\r\n\r\n"),
        Err(AuthorityError::Down {
            status: 500,
            detail: None,
        }),
    );
    let granted = parse_authority_response(
        concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n",
            "{\"token\":\"s1\",\"expires_in\":120}"
        )
        .as_bytes(),
    )
    .expect("the grant parses");
    assert_eq!(
        granted,
        Issued {
            token: "s1".into(),
            expires_in_seconds: Some(120.0),
            scopes: Vec::new(),
        }
    );
    // A grant that declares its authorization names carries them.
    let scoped = parse_authority_response(
        concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n",
            "{\"token\":\"s1\",\"expires_in\":120,\"scopes\":[\"tools:read\",\"tools:list\"]}"
        )
        .as_bytes(),
    )
    .expect("the scoped grant parses");
    assert_eq!(
        scoped.scopes,
        vec!["tools:read".to_string(), "tools:list".to_string()]
    );
    // Shaped wrong: refused, never guessed at.
    assert!(matches!(
        parse_authority_response(b"garbage"),
        Err(AuthorityError::Malformed(..))
    ));
    assert!(matches!(
        parse_authority_response(b"HTTP/1.1 200 OK\r\n\r\n{\"expires_in\":120}"),
        Err(AuthorityError::Malformed(..))
    ));
}

// ------------------------------------------------------------- rotation

/// Pitfall 8 (h): the renewal fires at 60% of the TTL and only there -
/// the old token is still 40% alive when the new one lands, so there
/// is no expiry window the run could fall into.
#[test]
fn h_renewal_fires_at_sixty_percent_of_ttl() {
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        FakeAuthority::granted("s2", None),
    ]);
    let dir = temp_dir("renewal");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let cfg = config(&dir, authority.clone());
    let (ok, _) = acquire(&cfg, TASK, ExecutionState::Pending, &[1000.0, 1000.0]);
    let ticket = ok.expect("the first token acquires");
    let first = ticket.current();
    assert_eq!(first.token(), "s1");
    assert_eq!(first.issued(), 1000.0);
    assert_eq!(first.expires(), 1300.0);
    assert_eq!(ticket.due_at(), 1180.0, "issue + 60% of 300s");

    // At 1179.9 the renewal is not yet due - and the old token still
    // has 120.1s left, the timing-pressure margin the contract buys.
    let mut now = clock(&[1179.9]);
    let (log, mut sleep) = recorder();
    assert_eq!(ticket.renew_if_due(&mut now, &mut sleep), Ok(false));
    drop(log);
    assert_eq!(ticket.renewals(), 0);
    assert!(first.ttl_left(1179.9) > 120.0);

    // At 1180.0 the renewal fires: a fresh token, expiry 1480 - the
    // run never holds a token that expired.
    let mut now = clock(&[1180.0]);
    let (log, mut sleep) = recorder();
    assert_eq!(ticket.renew_if_due(&mut now, &mut sleep), Ok(true));
    drop(log);
    assert_eq!(ticket.renewals(), 1);
    let renewed = ticket.current();
    assert_eq!(renewed.token(), "s2");
    assert_eq!(renewed.issued(), 1180.0);
    assert_eq!(renewed.expires(), 1480.0);
    // The most recent token replaced the file atomically.
    assert_eq!(
        std::fs::read_to_string(&cfg.token_path).expect("the token file reads"),
        "s2"
    );
    // And the old token was in fact alive at the swap: 120s left.
    assert_eq!(first.ttl_left(1180.0), 120.0);
    assert_eq!(
        authority.call_count(),
        2,
        "the renewal asked the authority once"
    );
    ticket.finish();
    assert!(!cfg.token_path.exists(), "finish removes the delivery");
}

/// Pitfall 3 (c): a 401 from the tool endpoint retries once with the
/// most recently renewed token - the renewal itself retried the
/// authority - and the second 401 is the end.
#[test]
fn c_401_retries_once_with_renewed_token() {
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        FakeAuthority::granted("s2", None),
    ]);
    let dir = temp_dir("401-retry");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let cfg = config(&dir, authority);
    let (ok, _) = acquire(&cfg, TASK, ExecutionState::Pending, &[1000.0, 1000.0]);
    let ticket = ok.expect("the token acquires");

    // One 401, then the retry lands: the call ran twice, the renewal
    // happened between, and the file carries the renewed secret.
    let mut now = clock(&[1200.0]);
    let (log, mut sleep) = recorder();
    let attempts = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&attempts);
    let mut call = |token: &str| -> Result<(), ToolError> {
        seen.borrow_mut().push(token.to_string());
        if seen.borrow().len() == 1 {
            Err(ToolError::Unauthorized)
        } else {
            Ok(())
        }
    };
    let result = ticket.with_401_retry(&mut now, &mut sleep, &mut call);
    drop(log);
    assert_eq!(result, Ok(()));
    assert_eq!(*attempts.borrow(), vec!["s1".to_string(), "s2".to_string()]);
    assert_eq!(ticket.renewals(), 1);
    assert_eq!(
        std::fs::read_to_string(&cfg.token_path).expect("reads"),
        "s2",
        "the retry presented the renewed token"
    );

    // The second 401 answers the retry once: refused, no third call.
    // A fresh ticket keeps the scenarios independent.
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        FakeAuthority::granted("s2", None),
    ]);
    let dir = temp_dir("401-retry-second");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let cfg = config(&dir, authority);
    let (ok, _) = acquire(&cfg, TASK, ExecutionState::Pending, &[1000.0, 1000.0]);
    let ticket = ok.expect("the token acquires");
    let mut now = clock(&[1200.0]);
    let (log, mut sleep) = recorder();
    let attempts = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&attempts);
    let mut call = |_: &str| -> Result<(), ToolError> {
        seen.borrow_mut().push(());
        Err(ToolError::Unauthorized)
    };
    let result = ticket.with_401_retry(&mut now, &mut sleep, &mut call);
    drop(log);
    assert_eq!(result, Err(RotationFail::Tool(ToolError::Unauthorized)));
    assert_eq!(seen.borrow().len(), 2, "one retry, not two");
    assert_eq!(ticket.renewals(), 1, "the retry renewed once, then gave up");

    // A non-401 refusal flows through untouched - no renewal, no retry.
    let mut now = clock(&[1200.0]);
    let (log, mut sleep) = recorder();
    let mut call = |_: &str| -> Result<(), ToolError> { Err(ToolError::Other("timeout".into())) };
    let result = ticket.with_401_retry(&mut now, &mut sleep, &mut call);
    drop(log);
    assert_eq!(
        result,
        Err(RotationFail::Tool(ToolError::Other("timeout".into())))
    );
    assert_eq!(ticket.renewals(), 1, "the unrelated refusal never renewed");
    ticket.finish();
}

/// A failed renewal leaves its fault: the checkpoint halts the run -
/// the agent never works on stale or unrenewable credentials - and a
/// renewal past the finish never binds.
#[test]
fn h2_failed_renewal_faults_the_ticket() {
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        Err(AuthorityError::Down {
            status: 503,
            detail: None,
        }),
    ]);
    let dir = temp_dir("renewal-fault");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let mut cfg = config(&dir, authority);
    // max_attempts = 1: the renewal's failure is immediate, no backoff.
    cfg.max_attempts = 1;
    let (ok, sleeps) = acquire(&cfg, TASK, ExecutionState::Pending, &[1000.0, 1000.0]);
    let ticket = ok.expect("the first token acquires");

    // The checkpoint at the due point: the renewal fails, the fault
    // sticks, and every later checkpoint refuses the run.
    let mut now = clock(&[1180.0, 1180.0]);
    let (log, mut sleep) = recorder();
    assert_eq!(
        ticket.checkpoint(&mut now, &mut sleep),
        Err(RotationFail::Authority(AuthorityError::Down {
            status: 503,
            detail: None,
        })),
    );
    drop(log);
    assert!(sleeps.borrow().is_empty());
    assert_eq!(
        ticket.fault(),
        Some(RotationFail::Authority(AuthorityError::Down {
            status: 503,
            detail: None,
        }))
    );
    // The current token still stands - the run keeps exactly what it
    // had, and the very next checkpoint refuses again.
    assert_eq!(ticket.current().token(), "s1");
    let mut now = clock(&[1200.0]);
    let (log, mut sleep) = recorder();
    assert_eq!(
        ticket.checkpoint(&mut now, &mut sleep),
        Err(RotationFail::Authority(AuthorityError::Down {
            status: 503,
            detail: None,
        })),
    );
    drop(log);

    // Finishing marks the run finished: a renewal past it refuses as
    // stale, and the ticket is idempotent about being finished.
    ticket.finish();
    ticket.finish();
    assert_eq!(ticket.run_state(), ExecutionState::Finished);
    let (_, mut sleep) = recorder();
    assert_eq!(
        ticket.renew(1200.0, &mut sleep),
        Err(RotationFail::Execution(ExecutionState::Finished))
    );
    assert!(!cfg.token_path.exists());
    assert!(!cfg.receipt_path.exists());
}

/// The background scheduler renews on the wall clock - the checkpoint
/// policy's twin - and `finish` stops it cleanly: no leak, no renewal
/// after the run.
#[test]
fn h3_scheduler_thread_renews_and_finish_joins_it() {
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        FakeAuthority::granted("s2", None),
    ]);
    let dir = temp_dir("scheduler");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let mut cfg = config(&dir, authority);
    // One-second TTL, 60% renewal point: the scheduler's first fire is
    // 0.6s after the stamp - a bounded real wait for a real clock.
    cfg.ttl_seconds = 1.0;
    let (ok, _) = acquire(&cfg, TASK, ExecutionState::Pending, &[]);
    let ticket = ok.expect("the token acquires");
    ticket.set_run_state(ExecutionState::Active);
    ticket.start_renewal();

    // Bounded real wait: the wall-clock due point is 0.6s out.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while ticket.renewals() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ticket.renewals() >= 1, "the scheduler renewed once due");
    assert_eq!(
        ticket.current().token(),
        "s2",
        "a committed renewal swapped the file"
    );
    ticket.finish();
    assert_eq!(
        ticket.current().token(),
        "",
        "the released ticket holds no secret"
    );
    assert!(!cfg.token_path.exists());
    assert!(!cfg.receipt_path.exists());
    // Finishing idempotently: a second call is a no-op (joined already).
    ticket.finish();
}

// ------------------------------------------------------- run lifecycle

const REPO: &str = "masoudghanbarii/spiral";
const ITEM: &str = "masoudghanbarii/spiral#41";

fn item() -> ItemRef {
    ITEM.parse().expect("owner/repo#issue")
}

fn job(queued_epoch: f64) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: TASK.into(),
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

fn runner_home() -> spiral_core::runner::RunnerHome {
    let mut repos = std::collections::BTreeMap::new();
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

/// The runner config under test: one model, the rotation carried.
fn runner_config(rotation: RotationConfig) -> RunnerConfig {
    RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: None,
        identity_targets: Default::default(),
        identity_settings: None,
        scheduling: Default::default(),
        runbook: None,
        home: runner_home(),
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
        efforts: std::collections::BTreeMap::new(),
        effort: None,
        advisor: None,
        advisors: std::collections::BTreeMap::new(),
        assignment: None,
        rotation: Some(rotation),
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

/// The kinds of `item`'s spans, in append order.
fn item_kinds(store: &TraceStore) -> Vec<String> {
    store
        .read_item(&item())
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect()
}

fn runner_store(label: &str) -> TraceStore {
    TraceStore::open(temp_dir(label)).expect("temp store opens")
}

/// The happy path: the run goes out with its token acquired before it
/// starts, works, and finishes - the token file and receipt removed
/// with it, the scheduler stopped, the trail exactly the success
/// trail. One token was issued: a short run never renews.
#[test]
fn happy_run_takes_a_token_and_clears_it_at_finish() {
    let authority = FakeAuthority::new(vec![FakeAuthority::granted("s1", None)]);
    let dir = temp_dir("run-happy");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let cfg = runner_config(config(&dir, authority.clone()));
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = runner_store("run-happy");
    // The clock: t0, the token's issue stamp, the chain checkpoint
    // (1000 < 1180 - no renewal), the context stamp, the attempt
    // start, the exit stamp, the tail - the last value repeats.
    let mut now = clock(&[1000.0, 1000.0, 1000.0, 1005.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert_eq!(agent.build_calls(), 1);
    assert_eq!(authority.call_count(), 1, "one short run, one token");
    assert_eq!(authority.tasks(), vec![TASK.to_string()]);
    // The trail: start and finish, an agent exit recorded in between.
    let kinds = item_kinds(&store);
    assert_eq!(kinds.first().map(String::as_str), Some("run_started"));
    assert!(kinds.contains(&"agent_exit".to_string()));
    // Nothing long-lived outlives the run.
    assert!(!dir.join("token").exists(), "the token file is cleared");
    assert!(!dir.join("receipt").exists(), "the receipt is cleared");
}

/// An unconfirmed receipt releases the reservation: the job is back at
/// the front of the queue with its run id, the run never went active -
/// no span, no label, no comment, and the delivered token is retracted.
#[test]
fn unconfirmed_receipt_releases_the_reservation_to_the_front() {
    let authority = FakeAuthority::new(vec![FakeAuthority::granted("s1", None)]);
    let dir = temp_dir("run-receipt-timeout");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let mut rotation = config(&dir, authority);
    rotation.receipt = ReceiptMode::None;
    rotation.receipt_timeout_seconds = 1.0;
    let cfg = runner_config(rotation);
    let queue = JobQueue::new();
    let job = job(998.0);
    let (pushed_run, _) = queue.push(job.clone());
    // The queue's serve flow: the runner dequeues, then works.
    let (job, run) = queue.try_pop().expect("the job dequeues");
    assert_eq!(run, pushed_run);
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = runner_store("run-receipt-timeout");
    // The clock: t0, the issue stamp, then one poll read past the
    // one-second timeout - the refusal is immediate.
    let mut now = clock(&[1000.0, 1000.0, 1002.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        Some(&queue),
        None,
        &job,
        run,
        None,
        &mut now,
    );

    let reason = "the token receipt was never confirmed: no receipt within 1s";
    assert_eq!(
        outcome,
        RunOutcome::TokenRefused {
            repo: REPO.to_string(),
            reason: reason.to_string(),
        }
    );
    assert_eq!(gh.calls(), 0, "nothing was labelled or commented");
    assert!(item_kinds(&store).is_empty(), "no span was appended");
    assert_eq!(agent.build_calls(), 0);
    // The released reservation: front of the queue, same run id.
    assert_eq!(queue.len(), 1);
    let popped = queue.try_pop().expect("the job is requeued");
    assert_eq!(popped.1, run, "no new id was taken");
    assert_eq!(popped.0, job);
    // And the delivered-but-unconfirmed token file is retracted.
    assert!(!Path::new(&dir).join("token").exists());
}

/// A refused authority (403) never starts the run: no span, nothing
/// labelled or commented, no agent call - and the job is not requeued,
/// a permanent refusal would fail again.
#[test]
fn refused_authority_never_starts_the_run_or_requeues() {
    let authority = FakeAuthority::new(vec![Err(AuthorityError::Forbidden { detail: None })]);
    let dir = temp_dir("run-403");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let cfg = runner_config(config(&dir, authority));
    let queue = JobQueue::new();
    let job = job(998.0);
    let (pushed_run, _) = queue.push(job.clone());
    // The queue's serve flow: the runner dequeues, then works.
    let (job, run) = queue.try_pop().expect("the job dequeues");
    assert_eq!(run, pushed_run);
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = runner_store("run-403");
    let mut now = clock(&[1000.0, 1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        Some(&queue),
        None,
        &job,
        run,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::TokenRefused {
            repo: REPO.to_string(),
            reason: "the token authority answered 403 - permanently refused".to_string(),
        }
    );
    assert_eq!(gh.calls(), 0, "nothing was labelled or commented");
    assert!(item_kinds(&store).is_empty());
    assert_eq!(agent.build_calls(), 0);
    assert_eq!(queue.len(), 0, "a permanent refusal is not requeued");
}

/// A failed renewal halts the chain before any agent call: the run
/// keeps no token it cannot refresh, the warn comment states it, and
/// the run ends failed with the files cleared.
#[test]
fn failed_renewal_halts_the_run_before_any_agent_call() {
    let authority = FakeAuthority::new(vec![
        FakeAuthority::granted("s1", None),
        Err(AuthorityError::Down {
            status: 503,
            detail: None,
        }),
    ]);
    let dir = temp_dir("run-halt");
    std::fs::create_dir_all(&dir).expect("the dir creates");
    let mut rotation = config(&dir, authority);
    rotation.max_attempts = 1;
    let cfg = runner_config(rotation);
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = runner_store("run-halt");
    // The clock: t0, the issue stamp, then the first checkpoint reads
    // 1200 - past the 1180 renewal point - the renewal fails, the run
    // halts, and the tail reads 1200 again.
    let mut now = clock(&[1000.0, 1000.0, 1200.0, 1200.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "failed".into()
        }
    );
    assert_eq!(
        agent.build_calls(),
        0,
        "no attempt ran on the stalled renewal"
    );
    let comments = gh.comments();
    assert!(
        comments
            .iter()
            .any(|c| c.body.contains("Token renewal failed")),
        "the halt is announced: {comments:?}"
    );
    // The trail: the run started (the token was held), its credential
    // resolution recorded behind the start (issue #357); the finished
    // record is run-scoped, not an item span.
    assert_eq!(
        item_kinds(&store),
        vec!["run_started".to_string(), "credential_resolved".to_string()]
    );
    // Nothing long-lived outlives the halted run.
    assert!(!Path::new(&dir).join("token").exists());
    assert!(!Path::new(&dir).join("receipt").exists());
}
