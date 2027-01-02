//! Regression tests for `spiral_store::custody` (issue #697): encrypted
//! member vault lifecycle, skip-locked claim serialization, pilot config
//! caching and terminal task-record cleanup.

use spiral_core::custody::{
    CustodyTaskRecord, ExpectMsg, TaskAuthorization, ToolPermissionManifest,
};
use spiral_core::state::ItemState;
use spiral_store::custody::{CredentialVault, CustodyError, CustodyTaskStore, PilotConfigCache};
use std::sync::Arc;

#[test]
fn vault_stores_ciphertext_claims_releases_and_clears_ciphertext() {
    let tmp = tempfile::tempdir().expect_msg("temp dir");
    let vault =
        CredentialVault::open(tmp.path()).expect_msg("vault opens with machine-local secret");
    let secret = "sk-owner-subscription-super-secret";

    vault
        .store_credential("member-a", "cred-a", secret)
        .expect_msg("store seals credential");

    // At rest: ciphertext only, never the plaintext token.
    let ciphertext = vault.ciphertext_for("member-a").expect_msg("entry exists");
    assert!(!ciphertext.is_empty(), "sealed ciphertext is stored");
    assert_ne!(ciphertext, secret);
    let persisted = vault.document().to_string();
    assert!(!persisted.contains(secret), "plaintext never persisted");
    assert!(
        persisted.contains(&ciphertext),
        "ciphertext persisted at rest"
    );

    // Claim: opens the seal for the claiming task, exclusive of others.
    let claimed = vault
        .claim("member-a", "task-1")
        .expect_msg("claim succeeds");
    assert_eq!(claimed, secret);
    assert_eq!(
        vault.claim("member-a", "task-2"),
        Err(CustodyError::AlreadyClaimed),
        "a second task cannot claim the same member's credentials"
    );
    assert_eq!(
        vault.release("member-a", "task-2"),
        Err(CustodyError::ClaimMismatch),
        "a non-holder cannot release the active claim"
    );

    // Release clears the ciphertext in the vault.
    vault
        .release("member-a", "task-1")
        .expect_msg("release succeeds");
    assert_eq!(vault.ciphertext_for("member-a"), Some(String::new()));
    assert!(!vault.has_ciphertext("member-a"));
    assert!(
        vault.claim("member-a", "task-1").is_err(),
        "a released credential cannot be reused until re-provisioned"
    );

    // Invalidation also clears ciphertext and refuses future claims.
    vault
        .store_credential("member-a", "cred-a", secret)
        .expect_msg("re-store after release");
    assert!(vault.has_ciphertext("member-a"));
    vault.invalidate("member-a").expect_msg("invalidate");
    assert!(!vault.has_ciphertext("member-a"));
    assert_eq!(
        vault.claim("member-a", "task-1"),
        Err(CustodyError::Invalidated)
    );
}

#[test]
fn concurrent_claims_skip_locked_admit_exactly_one_task() {
    for round in 0..8u32 {
        let tmp = tempfile::tempdir().expect_msg("temp dir");
        let vault = Arc::new(CredentialVault::open(tmp.path()).expect_msg("vault opens"));
        vault
            .store_credential("member-a", "cred-a", "token-xyz")
            .expect_msg("store credential");

        let (ok_count, errs) = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for i in 0..8 {
                let vault = Arc::clone(&vault);
                handles.push(
                    scope.spawn(move || vault.claim("member-a", &format!("task-{round}-{i}"))),
                );
            }
            let mut oks = 0;
            let mut errs = Vec::new();
            for h in handles {
                match h.join().expect_msg("thread joins") {
                    Ok(secret) => {
                        assert_eq!(secret, "token-xyz");
                        oks += 1;
                    }
                    Err(e) => errs.push(e),
                }
            }
            (oks, errs)
        });

        assert_eq!(
            ok_count, 1,
            "round {round}: exactly one claim succeeds, got errors {errs:?}"
        );
        for err in errs {
            assert!(
                matches!(err, CustodyError::Busy | CustodyError::AlreadyClaimed),
                "non-winners fail with skip-locked or already-claimed, got {err:?}"
            );
        }
    }
}

#[test]
fn pilot_config_cache_parses_at_most_once_across_1000_claims() {
    let tmp = tempfile::tempdir().expect_msg("temp dir");
    let config_path = tmp.path().join("pilot.json");
    std::fs::write(
        &config_path,
        r#"{"env": {"PILOT_REGION": "us-west-2"}, "name": "pilot-a"}"#,
    )
    .expect_msg("write pilot config");

    let cache = PilotConfigCache::new(&config_path);
    for _ in 0..1000 {
        let env = cache.env_for_claim().expect_msg("cached config reads");
        assert_eq!(env["PILOT_REGION"], "us-west-2");
    }
    assert_eq!(
        cache.parse_count(),
        1,
        "1000 claims must parse the config file at most once"
    );
    assert_eq!(cache.generation(), 1);

    // Modification time / size change invalidates and re-parses once more.
    std::fs::write(
        &config_path,
        r#"{"env": {"PILOT_REGION": "eu-central-1-updated"}, "name": "pilot-b-longer"}"#,
    )
    .expect_msg("update pilot config");
    for _ in 0..50 {
        let env = cache.env_for_claim().expect_msg("updated config reads");
        assert_eq!(env["PILOT_REGION"], "eu-central-1-updated");
    }
    assert_eq!(cache.parse_count(), 2);
    assert_eq!(cache.generation(), 2);

    // Explicit invalidation forces one re-parse, never per-claim parsing.
    cache.invalidate();
    let _ = cache
        .env_for_claim()
        .expect_msg("after explicit invalidation");
    assert_eq!(cache.parse_count(), 3);
}

fn record_with_auth(task_id: &str, member_id: &str) -> CustodyTaskRecord {
    CustodyTaskRecord::new(
        task_id,
        member_id,
        ItemState::Building,
        TaskAuthorization {
            credential_id: format!("cred-{member_id}"),
            vault_key: member_id.to_string(),
            socket_path: format!("/tmp/{task_id}.sock"),
            lease_id: Some("lease-1".into()),
        },
        ToolPermissionManifest::builder(),
    )
}

#[test]
fn every_terminal_task_transition_clears_authorization_fields() {
    let tmp = tempfile::tempdir().expect_msg("temp dir");
    let store = CustodyTaskStore::open(tmp.path()).expect_msg("task store opens");
    let terminal_states = [
        ItemState::Merged,
        ItemState::Closed,
        ItemState::Failed,
        ItemState::Parked,
        ItemState::RolledBack,
    ];
    for (i, state) in terminal_states.into_iter().enumerate() {
        let task_id = format!("task-{i}");
        store
            .put_task(&record_with_auth(&task_id, "member-a"))
            .expect_msg("bind task");
        let updated = store.transition(&task_id, state).expect_msg("transition");
        assert_eq!(updated.state, state);
        assert!(updated.authorization.is_none());
        assert!(updated.assigned_member_id.is_none());

        let reloaded = store
            .get_task(&task_id)
            .expect_msg("unwrap")
            .expect_msg("persisted task");
        assert!(reloaded.authorization.is_none());
        assert!(reloaded.assigned_member_id.is_none());
        assert_eq!(reloaded.state, state);
    }

    // Non-terminal states keep authorization intact.
    store
        .put_task(&record_with_auth("task-live", "member-a"))
        .expect_msg("bind");
    let live = store
        .transition("task-live", ItemState::Verifying)
        .expect_msg("non-terminal transition");
    assert!(live.authorization.is_some());
}
