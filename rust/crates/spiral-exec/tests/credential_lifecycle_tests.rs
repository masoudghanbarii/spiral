//! spiral-exec::credential_lifecycle's tests (issue #214): fakes only —
//! no test touches the network (ADR-0001 D2). The authority is a
//! scripted fake, the clock is a parameter on every step, so the whole
//! lifecycle is deterministic: the issue's agent handoff, one
//! regression test at a time.

use spiral_core::span::ItemRef;
use spiral_exec::credential_lifecycle::{
    classify_refresh_error, credential_span, grant_within_boundary, renewal_scopes, resync_backoff,
    strip_query, AuthorityReject, CredentialAuthority, CredentialLifecycle, EventAction,
    IssuedGrant, LifecycleConfig, LogEntry, PermanentReason, PublicationCredential,
    RecoveryDecision, RefreshBudget, RefreshFailure, RefreshOutcome, RotationOutcome, ScopeRefusal,
    StreamEventKind, ToolTracker, CONTENTION_RETRY_SECONDS, EXPIRY_PROXIMITY_SECONDS,
    PUBLISH_MIN_REMAINING_SECONDS, REFRESH_BUDGET_SECONDS, RESYNC_BASE_SECONDS, RESYNC_CAP_SECONDS,
    RESYNC_MAX_ATTEMPTS, ROTATION_INTERVAL_SECONDS,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

// T0: the epoch's start for every test; the clocks ride on f64 seconds.
const T0: f64 = 1_000_000.0;

// ------------------------------------------------------------ the fake

/// One scripted grant: a unique access token per entry, so the
/// redaction tests can assert on the exact secret strings.
struct Scripted {
    access: String,
    refresh: String,
    ttl: f64,
    scopes: Vec<String>,
}

fn grant(access: &str, refresh: &str, ttl: f64, scopes: &[&str]) -> Scripted {
    Scripted {
        access: access.to_string(),
        refresh: refresh.to_string(),
        ttl,
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
    }
}

impl From<Scripted> for IssuedGrant {
    fn from(g: Scripted) -> IssuedGrant {
        IssuedGrant {
            access: g.access,
            refresh: g.refresh,
            expires_at: T0 + g.ttl,
            scopes: g.scopes,
        }
    }
}

/// The scripted authority (no test touches the network, ADR-0001 D2):
/// each `issue` / `refresh` pops the next entry; an exhausted script
/// answers a status-0 transport failure (the classifier's anti-wipe
/// default — transient). Revocations are recorded.
struct FakeAuthority {
    issues: Mutex<VecDeque<Result<Scripted, (u16, String)>>>,
    refreshes: Mutex<VecDeque<Result<Scripted, (u16, String)>>>,
    revocations: Mutex<Vec<String>>,
}

impl FakeAuthority {
    fn with_issues(entries: Vec<Result<Scripted, (u16, String)>>) -> Arc<FakeAuthority> {
        Arc::new(FakeAuthority {
            issues: Mutex::new(entries.into_iter().collect()),
            refreshes: Mutex::new(VecDeque::new()),
            revocations: Mutex::new(Vec::new()),
        })
    }

    fn with_refreshes(entries: Vec<Result<Scripted, (u16, String)>>) -> Arc<FakeAuthority> {
        Arc::new(FakeAuthority {
            issues: Mutex::new(VecDeque::new()),
            refreshes: Mutex::new(entries.into_iter().collect()),
            revocations: Mutex::new(Vec::new()),
        })
    }

    fn issue_queue_len(&self) -> usize {
        self.issues.lock().expect("the issue queue").len()
    }

    fn revokes(&self) -> Vec<String> {
        self.revocations.lock().expect("the revoke log").clone()
    }
}

impl CredentialAuthority for FakeAuthority {
    fn issue(&self, _runner: &str, _scopes: &[String]) -> Result<IssuedGrant, AuthorityReject> {
        let next = self.issues.lock().expect("the issue queue").pop_front();
        match next {
            Some(Ok(scripted)) => Ok(IssuedGrant::from(scripted)),
            Some(Err((status, body))) => Err(AuthorityReject { status, body }),
            None => Err(AuthorityReject {
                status: 0,
                body: "the issue script ran out".to_string(),
            }),
        }
    }

    fn refresh(
        &self,
        _runner: &str,
        _refresh_token: &str,
        _scopes: &[String],
    ) -> Result<IssuedGrant, AuthorityReject> {
        let next = self
            .refreshes
            .lock()
            .expect("the refresh queue")
            .pop_front();
        match next {
            Some(Ok(scripted)) => Ok(IssuedGrant::from(scripted)),
            Some(Err((status, body))) => Err(AuthorityReject { status, body }),
            None => Err(AuthorityReject {
                status: 0,
                body: "the refresh script ran out".to_string(),
            }),
        }
    }

    fn revoke(&self, _runner: &str, access: &str) -> Result<(), AuthorityReject> {
        self.revocations
            .lock()
            .expect("the revoke log")
            .push(access.to_string());
        Ok(())
    }
}

// ---------------------------------------------------------- the harness

/// A read-write manager whose configured scopes mix read and write.
fn manager(authority: Arc<dyn CredentialAuthority>) -> CredentialLifecycle {
    CredentialLifecycle::new(
        LifecycleConfig::read_write("runner-a", &["read", "write:pr"]),
        authority,
    )
}

/// A read-only manager: its boundary forbids every write scope, even
/// though the configured scope list still names one (the narrowing is
/// the boundary's job, not the caller's).
fn read_only_manager(authority: Arc<dyn CredentialAuthority>) -> CredentialLifecycle {
    CredentialLifecycle::new(
        LifecycleConfig::read_only("runner-a", &["read", "write:pr"]),
        authority,
    )
}

fn stored_access(m: &CredentialLifecycle) -> String {
    m.stored().expect("a credential is stored").access.clone()
}

// --------------------------------------------- 1. the rotation contract

#[test]
fn rotation_fires_on_the_elapsed_interval() {
    let authority = FakeAuthority::with_issues(vec![Ok(grant(
        "fresh-a",
        "fresh-r",
        500_000.0,
        &["read", "write:pr"],
    ))]);
    let mut m = manager(authority.clone());
    m.store("start-a", "start-r", T0 + 900_000.0, T0).unwrap();
    // Just below the interval: not due.
    assert_eq!(
        m.rotate(T0 + ROTATION_INTERVAL_SECONDS - 1.0),
        RotationOutcome::NotDue
    );
    // At the interval: due, and the new pair is installed.
    match m.rotate(T0 + ROTATION_INTERVAL_SECONDS) {
        RotationOutcome::Rotated { remaining_after } => {
            assert_eq!(remaining_after, 500_000.0 - ROTATION_INTERVAL_SECONDS);
        }
        other => panic!("expected Rotated, got {other:?}"),
    }
    assert_eq!(stored_access(&m), "fresh-a");
    assert_eq!(authority.issue_queue_len(), 0, "exactly one issue");
}

#[test]
fn rotation_fires_when_expiry_draws_close() {
    let authority = FakeAuthority::with_issues(vec![Ok(grant(
        "fresh-a",
        "fresh-r",
        3_600.0,
        &["read", "write:pr"],
    ))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 5_000.0, T0).unwrap();
    // 4 minutes of lifetime left: inside EXPIRY_PROXIMITY_SECONDS.
    let now = T0 + 5_000.0 - (EXPIRY_PROXIMITY_SECONDS - 10.0);
    assert!(
        m.rotate(now) != RotationOutcome::NotDue,
        "the proximity trigger fires"
    );
    assert_eq!(stored_access(&m), "fresh-a");
}

#[test]
fn the_old_credential_is_revoked_after_a_successful_rotation() {
    let authority = FakeAuthority::with_issues(vec![Ok(grant(
        "fresh-a",
        "fresh-r",
        3_600.0,
        &["read", "write:pr"],
    ))]);
    let mut m = manager(authority.clone());
    m.store("start-a", "start-r", T0 + 400_000.0, T0).unwrap();
    m.rotate(T0 + ROTATION_INTERVAL_SECONDS);
    assert_eq!(
        authority.revokes(),
        vec!["start-a".to_string()],
        "exactly the old access token, after the new pair was installed"
    );
    assert!(
        m.log().iter().any(|entry| entry.line.contains("revoked")),
        "the revoke is on the log: {:?}",
        m.log()
    );
}

#[test]
fn a_failed_rotation_never_destroys_the_working_credential() {
    let authority = FakeAuthority::with_issues(vec![Err((503, "upstream 503".to_string()))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 400_000.0, T0).unwrap();
    match m.rotate(T0 + ROTATION_INTERVAL_SECONDS) {
        RotationOutcome::Refused { class } => assert_eq!(
            class,
            RefreshFailure::Transient {
                reason: "server error 503".to_string(),
            }
        ),
        other => panic!("expected Refused, got {other:?}"),
    }
    assert_eq!(stored_access(&m), "start-a", "the working pair stands");
}

// ------------------------------------------ 2. the failure classification

#[test]
fn every_handoff_example_classifies_by_bucket() {
    // Transient: DNS failure, connection reset, EOF on body read, 5xx.
    assert_eq!(
        classify_refresh_error("dns lookup of token.example failed", None),
        RefreshFailure::Transient {
            reason: "dns".to_string()
        }
    );
    assert_eq!(
        classify_refresh_error("connection reset by peer", None),
        RefreshFailure::Transient {
            reason: "connection reset".to_string()
        }
    );
    assert_eq!(
        classify_refresh_error("unexpected eof on body read", None),
        RefreshFailure::Transient {
            reason: "eof".to_string()
        }
    );
    assert_eq!(
        classify_refresh_error("", Some(503)),
        RefreshFailure::Transient {
            reason: "server error 503".to_string()
        }
    );
    // Permanent: invalid_grant, revoked token, insufficient scope.
    assert_eq!(
        classify_refresh_error("oauth error: invalid_grant", None),
        RefreshFailure::Permanent {
            reason: PermanentReason::InvalidGrant,
        }
    );
    assert_eq!(
        classify_refresh_error("the token was revoked", None),
        RefreshFailure::Permanent {
            reason: PermanentReason::Revoked,
        }
    );
    assert_eq!(
        classify_refresh_error("insufficient_scope: needs write access", None),
        RefreshFailure::Permanent {
            reason: PermanentReason::InsufficientScope,
        }
    );
    // Contention: a concurrent refresh attempt.
    assert_eq!(
        classify_refresh_error("", Some(409)),
        RefreshFailure::Contention
    );
}

#[test]
fn a_permanent_marker_wins_over_a_transient_one() {
    // A body that reads like both: re-authorization is the safe
    // answer to a mixed signal, the retry is not.
    assert!(matches!(
        classify_refresh_error("connection reset during oauth: invalid_grant", None),
        RefreshFailure::Permanent { .. }
    ));
}

#[test]
fn an_unclassified_failure_defaults_to_preserving_the_tokens() {
    // The anti-wipe default: an unreadable error must not cost the
    // stored tokens.
    let authority = FakeAuthority::with_refreshes(vec![Err((0, "??".to_string()))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 400_000.0, T0).unwrap();
    let outcome = m.refresh(T0 + 10.0);
    assert!(matches!(
        outcome,
        RefreshOutcome::PreservedAwaitingResync { .. }
    ));
    assert_eq!(stored_access(&m), "start-a");
}

// ------------------------------------------ 3. what each bucket changes

#[test]
fn transient_failures_preserve_the_stored_tokens_and_schedule_a_resync() {
    let authority = FakeAuthority::with_refreshes(vec![Err((503, "gateway 503".to_string()))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 400_000.0, T0).unwrap();
    match m.refresh(T0 + 10.0) {
        RefreshOutcome::PreservedAwaitingResync { next_attempt_at } => {
            assert!(next_attempt_at > T0 + 10.0, "a resync was scheduled");
        }
        other => panic!("expected PreservedAwaitingResync, got {other:?}"),
    }
    assert_eq!(
        stored_access(&m),
        "start-a",
        "a network blip never wipes the tokens"
    );
    assert!(
        m.log()
            .iter()
            .any(|entry| entry.line.contains("transient_refresh_failure")),
        "the category is on the log"
    );
}

#[test]
fn permanent_failures_clear_the_credential_for_reauthorization() {
    let authority = FakeAuthority::with_refreshes(vec![Err((401, "invalid_grant".to_string()))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 400_000.0, T0).unwrap();
    assert_eq!(
        m.refresh(T0 + 10.0),
        RefreshOutcome::ReauthorizationRequired
    );
    assert!(
        m.reauthorization_required(),
        "full re-authorization is required"
    );
    assert!(
        m.log()
            .iter()
            .any(|entry| entry.line.contains("permanent_rejection")),
        "the category is on the log"
    );
}

#[test]
fn contention_preserves_the_tokens_and_retries_shortly() {
    let authority = FakeAuthority::with_refreshes(vec![Err((409, "".to_string()))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 400_000.0, T0).unwrap();
    match m.refresh(T0 + 10.0) {
        RefreshOutcome::Contention => {}
        other => panic!("expected Contention, got {other:?}"),
    }
    assert_eq!(
        m.resync().next_attempt_at,
        T0 + 10.0 + CONTENTION_RETRY_SECONDS,
        "the retry waits exactly the contention spacing"
    );
    assert_eq!(
        stored_access(&m),
        "start-a",
        "contention preserves the tokens"
    );
}

// ------------------------------------------ 4. the resync scheduler

#[test]
fn the_resync_backoff_walks_exponentially_and_caps() {
    assert_eq!(resync_backoff(1), RESYNC_BASE_SECONDS);
    assert_eq!(resync_backoff(2), RESYNC_BASE_SECONDS * 2.0);
    assert_eq!(resync_backoff(3), RESYNC_BASE_SECONDS * 4.0);
    assert_eq!(resync_backoff(5), 32.0);
    assert_eq!(resync_backoff(6), RESYNC_CAP_SECONDS, "capped");
    assert_eq!(resync_backoff(9), RESYNC_CAP_SECONDS);
}

#[test]
fn a_transient_sequence_preserves_tokens_until_the_recovery_lands() {
    let authority = FakeAuthority::with_refreshes(vec![
        Err((503, "gateway".to_string())),
        Err((503, "gateway".to_string())),
        Ok(grant(
            "recovered-a",
            "recovered-r",
            3_600.0,
            &["read", "write:pr"],
        )),
    ]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 400_000.0, T0).unwrap();
    // A sequence of transient failures: the tokens stand after each,
    // and the resync is scheduled …
    let mut now = T0 + 10.0;
    for _ in 0..2 {
        assert!(matches!(
            m.refresh(now),
            RefreshOutcome::PreservedAwaitingResync { .. }
        ));
        assert_eq!(stored_access(&m), "start-a", "never wiped");
        now += resync_backoff(m.resync().attempts);
    }
    // … and the recovery lands when the endpoint calms down.
    match m.refresh(now) {
        RefreshOutcome::Renewed { remaining_after } => assert!(remaining_after > 0.0),
        other => panic!("expected Renewed, got {other:?}"),
    }
    assert_eq!(
        stored_access(&m),
        "recovered-a",
        "the resync eventually succeeded"
    );
}

#[test]
fn the_resync_sequence_gives_up_after_the_attempt_bound() {
    // The endpoint is stuck: every attempt fails transiently.
    let authority = FakeAuthority::with_refreshes(vec![Err((503, "gateway".to_string()))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 400_000.0, T0).unwrap();
    let mut now = T0 + 10.0;
    for _ in 0..RESYNC_MAX_ATTEMPTS {
        m.refresh(now);
        now += resync_backoff(m.resync().attempts).max(1.0);
    }
    // The schedule is exhausted and reports `INFINITY` — the runner
    // surfaces the persistent state instead of retrying forever. The
    // tokens stand (the runner is pointed at re-authorization, never
    // silently wiped).
    assert_eq!(m.resync().next_attempt_at, f64::INFINITY);
    assert_eq!(stored_access(&m), "start-a");
}

// ------------------------------------------ 5. the publication gate

#[test]
fn a_long_task_publishes_after_a_proactive_refresh() {
    // The startup credential sits exactly at the gate's threshold: the
    // gate refreshes proactively rather than letting the publish open
    // on a credential it would not sign off on.
    let authority = FakeAuthority::with_refreshes(vec![Ok(grant(
        "midtask-a",
        "midtask-r",
        3_600.0,
        &["read", "write:pr"],
    ))]);
    let mut m = manager(authority);
    m.store(
        "start-a",
        "start-r",
        T0 + PUBLISH_MIN_REMAINING_SECONDS + 80.0,
        T0,
    )
    .unwrap();
    assert_eq!(
        m.ensure_for_publication(T0 + 80.0),
        PublicationCredential::Refreshed
    );
    assert_eq!(stored_access(&m), "midtask-a");
}

#[test]
fn the_gate_stands_down_while_lifetime_is_comfortable() {
    let authority = FakeAuthority::with_refreshes(vec![]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 400_000.0, T0).unwrap();
    assert_eq!(
        m.ensure_for_publication(T0 + 100.0),
        PublicationCredential::Current
    );
    assert_eq!(stored_access(&m), "start-a", "nothing was touched");
}

#[test]
fn the_gate_closes_publication_when_refresh_cannot_land() {
    let authority = FakeAuthority::with_refreshes(vec![Err((503, "gateway".to_string()))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 120.0, T0).unwrap();
    assert_eq!(
        m.ensure_for_publication(T0 + 120.0),
        PublicationCredential::Unusable
    );
    assert_eq!(stored_access(&m), "start-a", "the gate never wipes either");
}

#[test]
fn a_dying_startup_credential_still_publishes_after_an_overnight_task() {
    // The issue's headline scenario (issue #214): the startup
    // credential expires during a long-running task, and publication
    // must still land.
    let authority = FakeAuthority::with_refreshes(vec![Ok(grant(
        "late-a",
        "late-r",
        3_600.0,
        &["read", "write:pr"],
    ))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 600.0, T0).unwrap();
    // The task ran 20 *minutes* past the startup credential's death:
    // the gate refreshes proactively rather than failing the publish.
    assert_eq!(
        m.ensure_for_publication(T0 + 1_800.0),
        PublicationCredential::Refreshed
    );
    assert_eq!(stored_access(&m), "late-a");
}

// ------------------------------------------ 6. redaction and URLs

#[test]
fn no_token_material_reaches_the_log_across_the_full_lifecycle() {
    let authority = FakeAuthority::with_issues(vec![Ok(grant(
        "fresh-a",
        "fresh-r",
        3_600.0,
        &["read", "write:pr"],
    ))]);
    let mut m = manager(authority);
    // The startup secrets are deliberately leak-shaped, and a caller
    // pipes a context line with both a raw token and a URL carrying
    // the token as a query parameter (issue #214, handoff 5).
    m.store(
        "start-a-SECRET-ACCESS-VALUE",
        "start-r-SECRET-REFRESH-VALUE",
        T0 + 400_000.0,
        T0,
    )
    .unwrap();
    m.log_line(
        T0 + 1.0,
        "fetched https://token.example/authorize?access_token=start-a-SECRET-ACCESS-VALUE",
    );
    m.log_line(T0 + 2.0, "retried with start-r-SECRET-REFRESH-VALUE");
    // A full lifecycle passes over the log on the way: rotation …
    m.rotate(T0 + ROTATION_INTERVAL_SECONDS);
    // … and a refresh.
    m.refresh(T0 + ROTATION_INTERVAL_SECONDS + 10.0);
    for entry in m.log() {
        for secret in [
            "start-a-SECRET-ACCESS-VALUE",
            "start-r-SECRET-REFRESH-VALUE",
            "fresh-a",
            "fresh-r",
        ] {
            assert!(
                !entry.line.contains(secret),
                "leaked {secret}: {}",
                entry.line
            );
        }
        assert!(
            !entry.line.contains("?"),
            "no URL query survives: {}",
            entry.line
        );
    }
    assert!(m.log().contains(&LogEntry {
        at: T0 + 1.0,
        line: "fetched https://token.example/authorize".to_string(),
    }));
}

#[test]
fn urls_lose_their_query_parameters() {
    assert_eq!(
        strip_query("https://token.example/authorize?client_id=x&code=y"),
        "https://token.example/authorize"
    );
    assert_eq!(
        strip_query("https://token.example/plain"),
        "https://token.example/plain"
    );
}

// ------------------------------------------ 7. the scope boundaries

#[test]
fn a_read_only_renewal_never_requests_or_accepts_write_scopes() {
    // The request is narrowed to read scopes …
    assert_eq!(
        renewal_scopes(&["read".into(), "write:pr".into()], true),
        Ok(vec!["read".to_string()])
    );
    // … a write-only request is refused before anything goes out …
    assert_eq!(
        renewal_scopes(&["write:pr".into()], true),
        Err(ScopeRefusal::WriteOnlyRequest {
            requested: vec!["write:pr".to_string()],
        })
    );
    // … and an over-grant is never accepted, however the authority
    // phrased it.
    assert!(grant_within_boundary(&["read".into()], true).is_ok());
    assert_eq!(
        grant_within_boundary(&["read".into(), "write:pr".into()], true),
        Err(ScopeRefusal::OverGrant {
            granted: vec!["read".to_string(), "write:pr".to_string()],
        })
    );
}

#[test]
fn a_write_only_startup_credential_dies_at_the_doorstep() {
    // A read-only repository whose configured scopes are write-only:
    // the credential is refused before anything is stored (issue
    // #214, handoff 6).
    let authority = FakeAuthority::with_issues(vec![]);
    let mut m = CredentialLifecycle::new(
        LifecycleConfig::read_only("runner-a", &["write:pr"]),
        authority,
    );
    assert_eq!(
        m.store("start-a", "start-r", T0 + 900_000.0, T0),
        Err(ScopeRefusal::WriteOnlyRequest {
            requested: vec!["write:pr".to_string()],
        })
    );
    assert!(
        m.stored().is_none(),
        "nothing was stored outside the boundary"
    );
}

#[test]
fn the_read_only_boundary_refuses_an_over_scoped_grant() {
    // The request is narrowed at the wire, but the authority
    // over-issues a write scope into the grant: the grant is refused
    // and the stored credential is untouched — the write never
    // reaches the read-only repository's credential (issue #214,
    // handoff 6).
    let authority = FakeAuthority::with_refreshes(vec![Ok(grant(
        "over-a",
        "over-r",
        3_600.0,
        &["read", "write:pr"],
    ))]);
    let mut m = read_only_manager(authority);
    m.store("start-a", "start-r", T0 + 120.0, T0).unwrap();
    assert_eq!(
        m.ensure_for_publication(T0 + 120.0),
        PublicationCredential::Unusable,
        "the over-grant never installs"
    );
    assert_eq!(stored_access(&m), "start-a");
    assert!(
        m.log().iter().any(|entry| entry.line.contains("boundary")),
        "the refusal is explained: {:?}",
        m.log()
    );
}

// -------------------------------- 8. the event-kind discipline

#[test]
fn narration_inside_the_expiry_window_triggers_nothing() {
    let authority = FakeAuthority::with_refreshes(vec![]);
    let mut m = manager(authority);
    // The credential dies 110 seconds from `now`, inside the window.
    m.store("start-a", "start-r", T0 + 110.0, T0).unwrap();
    let now = T0 + 10.0;
    assert_eq!(m.on_run_event("reasoning", now), EventAction::None);
    assert_eq!(m.on_run_event("progress", now), EventAction::None);
    assert_eq!(
        stored_access(&m),
        "start-a",
        "narration never touches the credential"
    );
}

#[test]
fn a_tool_execution_event_fires_the_recovery_when_the_window_closes() {
    let authority = FakeAuthority::with_refreshes(vec![Ok(grant(
        "recovered-a",
        "recovered-r",
        3_600.0,
        &["read", "write:pr"],
    ))]);
    let mut m = manager(authority);
    m.store("start-a", "start-r", T0 + 110.0, T0).unwrap();
    let now = T0 + 10.0;
    assert_eq!(
        m.on_run_event("tool_use", now),
        EventAction::ProactivelyRefreshed
    );
    assert_eq!(stored_access(&m), "recovered-a");
}

#[test]
fn only_tool_execution_triggers_credential_recovery() {
    assert!(!StreamEventKind::Reasoning.triggers_credential_recovery());
    assert!(!StreamEventKind::Progress.triggers_credential_recovery());
    assert!(StreamEventKind::ToolExecution.triggers_credential_recovery());
    assert_eq!(
        StreamEventKind::parse("thinking"),
        Some(StreamEventKind::Reasoning)
    );
    assert_eq!(
        StreamEventKind::parse("tool_execution"),
        Some(StreamEventKind::ToolExecution)
    );
    assert_eq!(StreamEventKind::parse("step"), None);
}

// -------------------------------- 9. the distinct surfaces per category

#[test]
fn every_category_has_its_own_label_message_and_span() {
    let permanent = RefreshFailure::Permanent {
        reason: PermanentReason::Revoked,
    };
    let transient = RefreshFailure::Transient {
        reason: "dns".to_string(),
    };
    let contention = RefreshFailure::Contention;
    let failures = vec![&permanent, &transient, &contention];
    assert_eq!(permanent.label(), "permanent_rejection");
    assert_eq!(transient.label(), "transient_refresh_failure");
    assert_eq!(contention.label(), "connection_contention");
    // Each message is distinct; the transient one advises a retry,
    // the permanent one does not (a retry cannot help there).
    for a in &failures {
        for b in &failures {
            if !std::ptr::eq(a, b) {
                assert_ne!(a.user_message(), b.user_message());
            }
        }
    }
    assert!(permanent.user_message().contains("re-authorization"));
    assert!(transient.user_message().contains("retrying helps"));
    assert!(contention.user_message().contains("waiting"));
    // The trace span carries the category label, the permanent
    // reason, and no token material.
    let item = ItemRef::parse("octo/sp#214").expect("a parseable item ref");
    for failure in &failures {
        let span = credential_span(&item, failure, "2026-12-15T12:00:00Z", "abc123def456");
        assert_eq!(span.kind, "credential_refresh");
        assert_eq!(
            span.attrs.get("category").and_then(|v| v.as_str()),
            Some(failure.label())
        );
        if let RefreshFailure::Permanent { reason } = failure {
            assert_eq!(
                span.attrs.get("reason").and_then(|v| v.as_str()),
                Some(reason.name())
            );
        }
        let dumped = format!("{:?}", span.attrs);
        assert!(!dumped.contains("start-a"), "no token material: {dumped}");
    }
}

// -------------------------------- 10. the budget is its own clock

#[test]
fn the_refresh_budget_ignores_the_tasks_elapsed_time() {
    // The task has been running for a simulated year …
    let task_start = T0;
    let refresh_start = T0 + 31_557_600.0;
    let budget = RefreshBudget::starting(refresh_start);
    assert!(refresh_start - task_start > REFRESH_BUDGET_SECONDS * 1000.0);
    // … and its very first refresh still owns the full budget: the
    // budget measured from the *task's* start would be long spent.
    assert_eq!(budget.remaining(refresh_start), REFRESH_BUDGET_SECONDS);
    assert!(!budget.exhausted(refresh_start));
    assert!(
        budget.remaining(refresh_start + REFRESH_BUDGET_SECONDS / 2.0) > 0.0,
        "half the budget remains at the sequence's midpoint"
    );
    assert!(budget.exhausted(refresh_start + REFRESH_BUDGET_SECONDS + 1.0));
}

// -------------------------------- 11. no duplicated tool side effects

#[test]
fn recovery_waits_for_the_inflight_tool_call() {
    let mut tools = ToolTracker::default();
    assert_eq!(tools.decision(), RecoveryDecision::Proceed);
    let id = tools.begin();
    assert!(tools.anything_in_flight());
    assert_eq!(tools.decision(), RecoveryDecision::Wait);
    // The call completes: recovery may proceed — exactly once.
    assert!(tools.complete(id));
    assert_eq!(tools.decision(), RecoveryDecision::Proceed);
}

#[test]
fn recovery_cancels_the_inflight_call_cleanly_before_retrying() {
    let mut tools = ToolTracker::default();
    let id = tools.begin();
    assert!(tools.cancel_inflight());
    // The recovery gate now tells the path to discard the cancelled
    // call's unverified result …
    assert_eq!(
        tools.decision(),
        RecoveryDecision::CancelledCallDiscardAndProceed
    );
    assert!(!tools.anything_in_flight());
    // … and a completed-after-cancel result commits nothing — the
    // effect is never duplicated.
    assert!(!tools.complete(id), "a cancelled call commits nothing");
    assert_eq!(tools.decision(), RecoveryDecision::Proceed);
}

#[test]
fn the_manager_reports_the_recovery_gate_from_its_tracker() {
    let authority = FakeAuthority::with_refreshes(vec![]);
    let mut m = manager(authority);
    assert_eq!(m.recovery_decision(), RecoveryDecision::Proceed);
    let id = m.on_tool_begin();
    assert_eq!(m.recovery_decision(), RecoveryDecision::Wait);
    assert!(m.on_tool_complete(id));
    assert_eq!(m.recovery_decision(), RecoveryDecision::Proceed);
}
