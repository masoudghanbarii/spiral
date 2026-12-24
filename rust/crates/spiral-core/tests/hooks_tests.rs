//! Regression tests for the webhook hook lifecycle manager (issue #108)
//! — the secrets that never log in plaintext, the claims that time out,
//! the stale cleanups that abort, the interrupted work that recovers,
//! the shared hooks that retire only when their last reference does,
//! and the manual sync fallback.

use spiral_core::hooks::{
    acquire_claim, apply_hook_created, apply_hook_shared, apply_retired, cleanup_plan,
    decrypt_secret, encrypt_secret, force_provision, new_signing_secret, provision_plan, readiness,
    recover, reset_stale_claims, ClaimAcquire, CleanupPlan, EncryptedSecret, HookLedger, HookState,
    ProvisionPlan, RecoveryAction, SecretError,
};

const SECRET_KEY: &str = "spiral-at-rest-key";
const URL: &str = "http://127.0.0.1:8321/relay";

/// Provision a workspace the quick way: plan, fake repository API, and
/// the apply. Returns the plaintext signing secret it encrypted, so a
/// test can assert the ledger carries only the ciphertext.
fn provision(
    ledger: &mut HookLedger,
    repo: &str,
    workspace: &str,
    holder: &str,
    hook_id: u64,
    now: f64,
) -> String {
    match provision_plan(ledger, repo, URL, workspace, holder, now) {
        ProvisionPlan::Create { .. } => {
            let plain = new_signing_secret(&format!("{SECRET_KEY}/{repo}"), now);
            let cipher = encrypt_secret(SECRET_KEY, &plain, now as u64).expect("encrypts");
            apply_hook_created(ledger, repo, holder, hook_id, cipher, now)
                .expect("claim still held");
            plain
        }
        ProvisionPlan::Shared { .. } => {
            apply_hook_shared(ledger, repo, holder, now).expect("claim still held");
            new_signing_secret(&format!("{SECRET_KEY}/{repo}"), now)
        }
        other => panic!("unexpected plan: {other:?}"),
    }
}

/// Strip an apply away — the mid-provision shape: the plan landed, the
/// create never did (or is yet to). Used by the recovery tests.
fn unland(ledger: &mut HookLedger, repo: &str) {
    if let Some(record) = ledger.hooks.get_mut(repo) {
        record.hook_id = None;
        record.secret = None;
        record.state = HookState::Provisioning;
    }
}

// ------------------------------------------------------- secrets at rest

/// Issue #108 handoff 10: encrypted signing secrets are never written to
/// logs or span records in plaintext — the ledger carries only the
/// ciphertext, every Debug prints `<redacted>`, and errors name classes.
#[test]
fn secrets_never_reach_logs_spans_or_errors_in_plaintext() {
    let mut ledger = HookLedger::new();
    let plaintext = provision(&mut ledger, "acme/widgets", "w1", "worker-a", 7001, 100.0);
    let record = ledger.get("acme/widgets").expect("recorded");

    // The stored form under the key is the ciphertext; decrypting it
    // back under the key yields exactly the plaintext, and the plaintext
    // never appears in the ledger's own forms.
    let cipher = record.secret.as_ref().expect("configured");
    assert!(cipher.ciphertext_form().starts_with("enc.v1."));
    assert_eq!(
        decrypt_secret(SECRET_KEY, cipher).expect("decrypts"),
        plaintext
    );
    let ledger_json = serde_json::to_string(&ledger).expect("serialises");
    assert!(ledger_json.contains("enc.v1."), "{ledger_json}");
    assert!(!ledger_json.contains(&plaintext), "{ledger_json}");
    let record_debug = format!("{record:?}");
    let ledger_debug = format!("{ledger:?}");
    assert!(record_debug.contains("<redacted>"), "{record_debug}");
    assert!(!record_debug.contains(&plaintext), "{record_debug}");
    assert!(!ledger_debug.contains(&plaintext), "{ledger_debug}");

    // A span built from a daemon log line that carries the hook secret
    // in its attrs drops the key — the ingest's redaction holds for
    // hook traffic too.
    let span = spiral_core::ingest_daemon::daemon_line_to_span(
        r#"{"ts":"2026-12-13T00:00:00Z","kind":"hook_provision","repo":"acme/widgets","secret":"hook-signing-plaintext","hook_secret":"hook-signing-plaintext"}"#,
        "test",
        None,
    )
    .expect("converts")
    .expect("is a record");
    let span_text = serde_json::to_string(&span).expect("serialises");
    assert!(!span_text.contains("hook-signing-plaintext"), "{span_text}");
    assert!(!span_text.contains("hook-signing"), "{span_text}");

    // Errors name classes, never bytes.
    let bad: Result<EncryptedSecret, SecretError> = Err(SecretError::WrongKey);
    let bad_text = format!("{:?}", bad);
    assert!(bad_text.contains("WrongKey") && !bad_text.contains(&plaintext));
}

/// The at-rest codec: the round trip restores the plaintext, a wrong key
/// fails loudly, an empty key is a hard error, and two nonces never
/// agree.
#[test]
fn secret_codec_round_trips_and_gates() {
    let first = encrypt_secret(SECRET_KEY, "hook-signing", 1).expect("encrypts");
    let second = encrypt_secret(SECRET_KEY, "hook-signing", 2).expect("encrypts");
    assert_ne!(
        first.ciphertext_form(),
        second.ciphertext_form(),
        "two nonces must differ"
    );
    assert_eq!(
        decrypt_secret(SECRET_KEY, &first).expect("decrypts"),
        "hook-signing"
    );
    assert_eq!(
        decrypt_secret("wrong-key", &first).expect_err("wrong key"),
        SecretError::WrongKey
    );
    assert_eq!(encrypt_secret("", "x", 1), Err(SecretError::EmptyKey));
    assert_eq!(
        decrypt_secret(
            "wrong-key",
            &EncryptedSecret::from_form("enc.v1.0123456789abcdef.aaaa.bbbb").expect("form")
        ),
        Err(SecretError::BadFormat)
    );
}

// ------------------------------------------------------------- claims

/// Issue #108 handoff 12: a claim older than two minutes is reset — the
/// lazy path frees the slot for a new worker, the sweep reports what it
/// reset — and the new worker can acquire the claim and proceed.
#[test]
fn stale_claims_reset_after_two_minutes() {
    let mut ledger = HookLedger::new();
    provision_plan(&mut ledger, "acme/widgets", URL, "ws", "worker-a", 100.0);
    assert_eq!(
        acquire_claim(&mut ledger, "acme/widgets", "worker-b", 150.0),
        ClaimAcquire::Held {
            holder: "worker-a".to_string(),
            retry_after_s: 70.0,
        },
        "inside the two-minute window the claim holds"
    );
    assert_eq!(
        acquire_claim(&mut ledger, "acme/widgets", "worker-b", 220.5),
        ClaimAcquire::Acquired,
        "past the two-minute window the stale claim resets"
    );
    assert_eq!(
        ledger
            .get("acme/widgets")
            .and_then(|record| record.claim.as_ref())
            .map(|claim| claim.holder.clone()),
        Some("worker-b".to_string())
    );

    // The sweep form: every stale claim resets and is reported.
    let mut ledger = HookLedger::new();
    provision_plan(&mut ledger, "acme/one", URL, "ws", "worker-a", 100.0);
    provision_plan(&mut ledger, "acme/two", URL, "ws", "worker-b", 100.0);
    let reset = reset_stale_claims(&mut ledger, 300.0);
    assert_eq!(reset.len(), 2, "{reset:?}");
    assert!(reset
        .iter()
        .any(|r| r.repo == "acme/one" && r.holder == "worker-a"));
    assert!(reset
        .iter()
        .any(|r| r.repo == "acme/two" && r.holder == "worker-b"));
    assert_eq!(
        acquire_claim(&mut ledger, "acme/one", "worker-c", 300.0),
        ClaimAcquire::Acquired,
        "after the sweep the slot is takeable"
    );
}

// -------------------------------------------------- stale cleanup guard

/// Issue #108 handoff 13: worker A holds the claim on a retirement,
/// worker B times it out (past the two-minute window) and takes over;
/// A's delete comes back — the updated-at guard rejects it, and B's
/// claim is not clobbered. B then finishes with its own touch.
#[test]
fn takeover_rejects_the_stale_worker_cleanup() {
    let mut ledger = HookLedger::new();
    provision(&mut ledger, "acme/widgets", "w1", "worker-a", 7001, 100.0);
    provision(&mut ledger, "acme/widgets", "w2", "worker-a", 7001, 101.0);
    // The references drop to zero; the retiring plan carries the claim
    // touch worker A must present when its delete returns.
    let _ = cleanup_plan(&mut ledger, "acme/widgets", "w1", "worker-a", 110.0);
    let plan = cleanup_plan(&mut ledger, "acme/widgets", "w2", "worker-a", 120.0);
    let CleanupPlan::Retire {
        hook_id,
        claim_updated_at,
        ..
    } = &plan
    else {
        panic!("expected a retire plan, got {plan:?}")
    };
    assert_eq!(*hook_id, 7001);

    // Worker B's takeover: the claim times out at 240.0, B takes over
    // at 260.0 and its own touch becomes the current one.
    assert_eq!(
        acquire_claim(&mut ledger, "acme/widgets", "worker-b", 260.0),
        ClaimAcquire::Acquired,
        "the timed-out claim of A lets B in"
    );

    // A's delete finally answers and presents the old touch: rejected.
    let result = apply_retired(
        &mut ledger,
        "acme/widgets",
        7001,
        "worker-a",
        *claim_updated_at,
    );
    assert!(
        result.is_err(),
        "a stale worker's cleanup must be rejected: {result:?}"
    );
    assert_eq!(
        ledger
            .get("acme/widgets")
            .and_then(|record| record.claim.as_ref())
            .map(|claim| claim.holder.clone()),
        Some("worker-b".to_string()),
        "no clobbering of the newer worker's claim"
    );

    // B finishes: the matching touch retires the record.
    let fresh_touch = ledger
        .get("acme/widgets")
        .and_then(|record| record.claim.as_ref())
        .map(|claim| claim.updated_at)
        .expect("B holds the claim");
    apply_retired(&mut ledger, "acme/widgets", 7001, "worker-b", fresh_touch)
        .expect("the current holder's retirement lands");
    assert!(ledger.get("acme/widgets").is_none());
}

/// Issue #108 handoff 15: two workspaces share one hook. Removing the
/// first reference leaves the hook for the second; removing the second
/// retires the hook.
#[test]
fn shared_hook_persists_until_the_last_reference() {
    let mut ledger = HookLedger::new();
    let _ = provision(
        &mut ledger,
        "acme/widgets",
        "workspace-a",
        "worker-a",
        7001,
        100.0,
    );
    let plan = provision_plan(
        &mut ledger,
        "acme/widgets",
        URL,
        "workspace-b",
        "worker-b",
        110.0,
    );
    assert_eq!(
        plan,
        ProvisionPlan::Shared {
            repo: "acme/widgets".to_string(),
            hook_id: 7001,
        },
        "{plan:?}"
    );
    apply_hook_shared(&mut ledger, "acme/widgets", "worker-b", 110.0).expect("held");
    let record = ledger.get("acme/widgets").expect("record");
    assert_eq!(record.workspaces.len(), 2, "{record:?}");

    // The first workspace's cleanup: the reference drops, the hook
    // persists for the second.
    let plan = cleanup_plan(
        &mut ledger,
        "acme/widgets",
        "workspace-a",
        "worker-a",
        120.0,
    );
    assert_eq!(
        plan,
        CleanupPlan::Done {
            repo: "acme/widgets".to_string(),
        },
        "{plan:?}"
    );
    let record = ledger.get("acme/widgets").expect("record");
    assert_eq!(record.hook_id, Some(7001));
    assert_eq!(record.state, HookState::Active);
    assert_eq!(
        record.workspaces.iter().collect::<Vec<_>>(),
        ["workspace-b"]
    );

    // The second workspace's cleanup reaches zero references and the
    // hook retires.
    let plan = cleanup_plan(
        &mut ledger,
        "acme/widgets",
        "workspace-b",
        "worker-b",
        130.0,
    );
    let CleanupPlan::Retire {
        hook_id,
        claim_updated_at,
        ..
    } = &plan
    else {
        panic!("expected a retire plan, got {plan:?}")
    };
    assert_eq!(*hook_id, 7001);
    apply_retired(
        &mut ledger,
        "acme/widgets",
        7001,
        "worker-b",
        *claim_updated_at,
    )
    .expect("the current holder retires");
    assert!(ledger.get("acme/widgets").is_none());
}

// ------------------------------------------------------------ recovery

/// Issue #108 handoff 14: a process killed mid-provisioning — the claim
/// held, the create never landed — and a process killed just after its
/// create answered. On restart the sweep resets and completes or rolls
/// back, with no manual intervention.
#[test]
fn interrupted_provisioning_is_recovered() {
    // Killed mid-provision: a stale claim, no hook id, no secret.
    let mut ledger = HookLedger::new();
    let _ = provision_plan(&mut ledger, "acme/crash", URL, "ws", "worker-a", 100.0);
    unland(&mut ledger, "acme/crash");
    let actions = recover(&mut ledger, 300.0);
    assert!(actions.contains(&RecoveryAction::ResetClaim {
        repo: "acme/crash".to_string(),
        holder: "worker-a".to_string(),
    },));
    assert!(actions.contains(&RecoveryAction::RollbackProvision {
        repo: "acme/crash".to_string(),
    }));
    let record = ledger.get("acme/crash").expect("record");
    assert!(record.claim.is_none());
    assert!(record.hook_id.is_none());
    assert_eq!(record.state, HookState::Provisioning);
    // The next pass provisions again with no manual step.
    provision(&mut ledger, "acme/crash", "ws", "worker-b", 7101, 310.0);
    let record = ledger.get("acme/crash").expect("record");
    assert_eq!(record.state, HookState::Active);
    assert!(record.secret.is_some());

    // Killed just after the create answered: the id and the secret
    // landed, the state and claim trailed. The sweep completes it.
    let mut ledger = HookLedger::new();
    ledger.add_workspace("acme/late", URL, "ws", 100.0);
    let record = ledger.hooks.get_mut("acme/late").expect("record");
    record.hook_id = Some(7201);
    record.secret = Some(encrypt_secret(SECRET_KEY, "s", 1).expect("encrypts"));
    record.claim = Some(spiral_core::hooks::Claim {
        holder: "worker-a".to_string(),
        claimed_at: 100.0,
        updated_at: 100.0,
    });
    let actions = recover(&mut ledger, 300.0);
    assert!(actions.contains(&RecoveryAction::CompleteProvision {
        repo: "acme/late".to_string(),
    }));
    let record = ledger.get("acme/late").expect("record");
    assert_eq!(record.state, HookState::Active);
    assert!(record.claim.is_none());
    assert!(record.secret.is_some());
}

/// An interrupted cleanup is visible as `retiring` and the sweep hands
/// the edge the delete; a retirement whose references re-appeared rolls
/// back to active.
#[test]
fn interrupted_cleanup_is_finished_or_rejoined() {
    let mut ledger = HookLedger::new();
    provision(&mut ledger, "acme/dangling", "w1", "worker-a", 7301, 100.0);
    let plan = cleanup_plan(&mut ledger, "acme/dangling", "w1", "worker-a", 110.0);
    assert!(
        matches!(plan, CleanupPlan::Retire { .. }),
        "expected a retire plan, got {plan:?}"
    );
    // The process crashes before the delete; the record waits in
    // `retiring`. On restart the sweep reports the finishing work.
    let actions = recover(&mut ledger, 300.0);
    assert!(actions.contains(&RecoveryAction::FinishRetire {
        repo: "acme/dangling".to_string(),
        hook_id: 7301,
    }));
    let record = ledger.get("acme/dangling").expect("record");
    assert_eq!(record.state, HookState::Retiring);

    // A reference re-appeared between the crash and the restart: the
    // retirement rolls back to active.
    let mut ledger = HookLedger::new();
    provision(&mut ledger, "acme/rejoin", "w1", "worker-a", 7302, 100.0);
    let _ = cleanup_plan(&mut ledger, "acme/rejoin", "w1", "worker-a", 110.0);
    ledger.add_workspace("acme/rejoin", URL, "w2", 112.0);
    let actions = recover(&mut ledger, 300.0);
    assert!(actions.contains(&RecoveryAction::RejoinRetiring {
        repo: "acme/rejoin".to_string(),
    }));
    let record = ledger.get("acme/rejoin").expect("record");
    assert_eq!(record.state, HookState::Active);
    assert_eq!(record.workspaces.len(), 1);
}

// ------------------------------------------------------ manual fallback

/// Issue #108 handoff 16: a provisioning failure (the create call died
/// and its claim lingers) — the manual sync fallback clears the
/// blockage on demand and the hook configuration is restored.
#[test]
fn manual_sync_fallback_restores_the_hook() {
    let mut ledger = HookLedger::new();
    // Worker a's create 'failed' and never answered; the claim lingers.
    let plan = provision_plan(&mut ledger, "acme/broken", URL, "w1", "worker-a", 100.0);
    assert!(matches!(plan, ProvisionPlan::Create { .. }), "{plan:?}");
    assert!(matches!(
        provision_plan(&mut ledger, "acme/broken", URL, "w2", "worker-b", 101.0),
        ProvisionPlan::Blocked { .. }
    ));
    // The operator's manual sync: force clears the blockage — inside
    // the claim window, so this is the fallback, not the timeout — and
    // the report names the displaced holder.
    let displaced = force_provision(&mut ledger, "acme/broken", 130.0);
    assert_eq!(displaced.as_deref(), Some("worker-a"));
    // The next provision takes the slot immediately and lands the hook.
    provision(&mut ledger, "acme/broken", "w1", "manual-sync", 7401, 131.0);
    let record = ledger.get("acme/broken").expect("record");
    assert_eq!(record.state, HookState::Active);
    assert_eq!(record.hook_id, Some(7401));
    assert!(record.secret.is_some());

    // Force on a record nobody claimed only marks it for
    // re-provisioning; the report is honest about that too.
    let displaced = force_provision(&mut ledger, "acme/broken", 140.0);
    assert_eq!(displaced, None, "no claim was held after the apply");
    assert_eq!(
        ledger.get("acme/broken").map(|record| record.state),
        Some(HookState::Provisioning)
    );
}

// ------------------------------------------------- delivery + readiness

/// Deliveries record on managed hooks only, and the readiness
/// projection reads a mixed fleet exactly as its records say (issue
/// #108 step 8).
#[test]
fn readiness_reports_a_mixed_fleet() {
    let mut ledger = HookLedger::new();
    provision(&mut ledger, "acme/live", "w1", "worker-a", 7001, 100.0);
    provision(&mut ledger, "acme/pending", "w1", "worker-a", 7002, 101.0);
    unland(&mut ledger, "acme/pending");
    assert!(ledger.record_delivery("acme/live", 5000.0));
    assert!(!ledger.record_delivery("acme/ghost", 5000.0));

    let report = readiness(&ledger, 6000.0, 1800.0);
    let live = report
        .repos
        .iter()
        .find(|row| row.repo == "acme/live")
        .expect("row");
    assert!(live.hook_exists && live.secret_configured && live.ready);
    assert_eq!(live.delivery_age_s, Some(1000.0));
    assert_eq!(live.delivery_fresh, Some(true));
    let pending = report
        .repos
        .iter()
        .find(|row| row.repo == "acme/pending")
        .expect("row");
    assert!(!pending.hook_exists && !pending.ready);
    assert_eq!(pending.state, "provisioning");
    assert_eq!(pending.last_delivery_s, None);
    assert_eq!(pending.delivery_fresh, None);
    // A delivery older than the window is not fresh.
    let aged = readiness(&ledger, 9000.0, 1800.0);
    assert_eq!(
        aged.repos
            .iter()
            .find(|row| row.repo == "acme/live")
            .and_then(|row| row.delivery_fresh),
        Some(false)
    );
}
