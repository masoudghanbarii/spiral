//! Regression tests for the credential lifecycle (issue #282): the
//! auth-kind interface (API key, OAuth token, subscription token),
//! automatic renewal before expiry, version tracking on reconnect,
//! generation-based login concurrency, and the credential-scoped
//! environment one agent run receives. All fixtures live in temporary
//! directories; the master key is a literal in the test.

use spiral_store::credentials::{
    auth_header_for, credential_env_pairs, AuthHeader, CredError, CredentialKind, CredentialStore,
    KeySource, ScopedEnv, CREDENTIAL_LIFETIME_S,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary store file, unique per construction, removed on drop -
/// even when the test body panics.
struct TempStore {
    path: PathBuf,
}

impl TempStore {
    fn new(label: &str) -> TempStore {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "spiral-credential-lifecycle-{}-{label}-{id}",
            std::process::id() as u64 + id * 1_000_000,
        ));
        // The system uses process ids again: an old run may have left this one.
        let _ = std::fs::remove_dir_all(&dir);
        // `drop` removes the folder of the file, so the file has its own.
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("store");
        TempStore { path }
    }

    fn open(&self) -> CredentialStore {
        CredentialStore::open(&self.path).expect("the store opens")
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        if let Some(parent) = self.path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }
}

const KEY: KeySource = KeySource::Key([11u8; 32]);

// ------------------------------------------------------------- kinds

/// #282: the store carries several auth kinds through one interface,
/// and a legacy record (no `kind` field) still reads as its original
/// subscription kind.
#[test]
fn kinds_are_unified_in_one_store_and_legacy_records_keep_the_subscription_kind() {
    let temp = TempStore::new("kinds");
    let mut store = temp.open();
    let api = store
        .add_credential_kind(
            "member-a",
            "openai",
            CredentialKind::ApiKey,
            "sk-live-api",
            None,
            &KEY,
            10.0,
        )
        .expect("api key seals");
    let oauth = store
        .add_credential_kind(
            "member-b",
            "anthropic",
            CredentialKind::OAuthToken,
            "oauth-token",
            None,
            &KEY,
            10.0,
        )
        .expect("oauth token seals");
    let sub = store
        .add_credential_kind(
            "member-c",
            "provider",
            CredentialKind::SubscriptionToken,
            "sub-token",
            None,
            &KEY,
            10.0,
        )
        .expect("subscription token seals");
    // Pre-#282 records read as subscription tokens.
    let legacy = store
        .add_credential("member-legacy", "openai", "old-token", &KEY, 10.0)
        .expect("legacy seals");

    assert_eq!(
        store.credential_kind(&api).expect("kind"),
        CredentialKind::ApiKey
    );
    assert_eq!(
        store.credential_kind(&oauth).expect("kind"),
        CredentialKind::OAuthToken
    );
    assert_eq!(
        store.credential_kind(&sub).expect("kind"),
        CredentialKind::SubscriptionToken
    );
    assert_eq!(
        store.credential_kind(&legacy).expect("kind"),
        CredentialKind::SubscriptionToken
    );
}

/// #282: the right auth header per kind - an OAuth token is never
/// passed as an API key.
#[test]
fn auth_headers_map_by_kind_and_oauth_never_becomes_an_api_key() {
    assert_eq!(auth_header_for(CredentialKind::ApiKey), AuthHeader::XApiKey);
    assert_eq!(
        auth_header_for(CredentialKind::OAuthToken),
        AuthHeader::Bearer
    );
    assert_eq!(
        auth_header_for(CredentialKind::SubscriptionToken),
        AuthHeader::SubscriptionLease
    );
    // The env pairs respect the split too.
    let oauth = credential_env_pairs(CredentialKind::OAuthToken, "anthropic", "tok", None);
    assert_eq!(
        oauth,
        vec![("ANTHROPIC_OAUTH_TOKEN".to_string(), "tok".to_string())]
    );
    let api = credential_env_pairs(CredentialKind::ApiKey, "openai", "tok", None);
    assert_eq!(api, vec![("OPENAI_API_KEY".to_string(), "tok".to_string())]);
    // No OAuth pair lands in an API-key variable.
    assert!(
        !oauth.iter().any(|(name, _)| name.ends_with("_API_KEY")),
        "an OAuth token must never ride an API-key variable: {oauth:?}"
    );
    // The subscription scheme rides the proxy, never a raw provider call.
    let sub = credential_env_pairs(
        CredentialKind::SubscriptionToken,
        "provider-x",
        "tok",
        Some("lease-1"),
    );
    assert_eq!(
        sub,
        vec![
            (
                "PROVIDER_X_SUBSCRIPTION_TOKEN".to_string(),
                "tok".to_string()
            ),
            ("PROVIDER_X_PROXY".to_string(), "127.0.0.1".to_string()),
            ("X_SPIRAL_LEASE".to_string(), "lease-1".to_string()),
        ]
    );
}

/// #282: secrets are accessible to shell-based agent invocations -
/// the credential manager's pairs are environment-variable shaped
/// (UPPERCASE + underscores) and carry the token.
#[test]
fn the_pairs_are_environment_shaped_for_shell_agent_invocations() {
    for (kind, provider, token) in [
        (CredentialKind::ApiKey, "openai", "sk-live"),
        (CredentialKind::OAuthToken, "provider with space", "oa"),
    ] {
        let pairs = credential_env_pairs(kind, provider, token, None);
        assert_eq!(pairs.len(), 1, "{kind:?}");
        let (name, value) = &pairs[0];
        assert!(value == token, "the token reaches the run: {pairs:?}");
        assert!(
            name.chars().all(|c| c.is_ascii_uppercase() || c == '_') && !name.trim().is_empty(),
            "a valid env var name: {name}"
        );
    }
}

// ------------------------------------------------------------ renewal

/// #282: the automatic renewal - nothing due in the clear, due inside
/// the renewal window, refused as expired past the deadline, and the
/// version bump is what a reconnect picks up.
#[test]
fn renewal_is_automatic_before_expiry_and_reports_when_it_happened() {
    let temp = TempStore::new("renewal");
    let mut store = temp.open();
    let year = 365.0 * 24.0 * 3600.0;
    let id = store
        .add_credential_kind(
            "member-a",
            "openai",
            CredentialKind::ApiKey,
            "tok-1",
            Some(1000.0 + year),
            &KEY,
            1000.0,
        )
        .expect("seals");
    // Far from the window, nothing renews.
    let not_due = 1000.0 + year - 340.0 * 24.0 * 3600.0;
    assert!(!store.renewal_due(&id, not_due).expect("reads"));
    assert_eq!(
        store
            .renew_credential_if_due(&id, "tok-1b", &KEY, not_due)
            .expect("nothing due"),
        None,
    );
    assert_eq!(store.credential_version(&id).expect("version"), 1);
    // Inside the window (less than the week remains).
    let due = 1000.0 + year - 3.0 * 24.0 * 3600.0;
    assert!(store.renewal_due(&id, due).expect("reads"));
    let version = store
        .renew_credential_if_due(&id, "tok-2", &KEY, due)
        .expect("renews")
        .expect("a version was produced");
    assert_eq!(version, 2);
    // The version tracking on reconnect: a reconnect that pins the
    // stale version 1 is refused with the current version named.
    assert!(matches!(
        store.reconnect_credential(&id, 1),
        Err(CredError::StaleGeneration(2))
    ));
    assert_eq!(
        store.reconnect_credential(&id, 2).expect("current"),
        (2, CredentialKind::ApiKey)
    );
    // The expiry pushed out by the full lifetime.
    let expires = store.document()["credentials"][0]["expires_at"]
        .as_f64()
        .expect("expiry set");
    assert!((expires - (due + CREDENTIAL_LIFETIME_S)).abs() < 1.0);
    // Past the deadline the renewal is refused as expired, not silent.
    let late = expires + 1.0;
    assert!(store.credential_expired(&id, late).expect("reads"));
    assert!(matches!(
        store.renew_credential_if_due(&id, "tok-3", &KEY, late),
        Err(CredError::Expired)
    ));
}

// ------------------------------------------------- login generations

/// #282: generation-based concurrency control - a concurrent login
/// attempt never drives a login off a stale generation identifier.
#[test]
fn concurrent_login_attempts_cannot_ride_a_stale_generation() {
    let mut store = CredentialStore::open_memory();
    // The first login reads generation 0 and begins.
    let first = store
        .begin_login("member-a", "openai", 0)
        .expect("first wins");
    assert_eq!(first, 1);
    // The concurrent attempt still on generation 0 is refused with the
    // current one named.
    match store.begin_login("member-a", "openai", 0) {
        Err(CredError::StaleGeneration(current)) => assert_eq!(current, 1),
        other => panic!("expected StaleGeneration, got {other:?}"),
    }
    // A retry on the observed generation succeeds.
    assert_eq!(
        store.begin_login("member-a", "openai", 1).expect("retried"),
        2
    );
    // The (member, provider) counters are independent.
    assert_eq!(store.login_generation("member-a", "openai"), 2);
    assert_eq!(store.login_generation("member-b", "openai"), 0);
    assert_eq!(
        store
            .begin_login("member-b", "openai", 0)
            .expect("other member"),
        1
    );
    assert_eq!(store.login_generation("member-a", "openai"), 2);
    // A stale-generation claim for a fresh key is refused too.
    match store.begin_login("member-b", "anthropic", 3) {
        Err(CredError::StaleGeneration(current)) => assert_eq!(current, 0),
        other => panic!("expected StaleGeneration, got {other:?}"),
    }
}

// ------------------------------------------------- env scope changes

/// #282: environment isolation - one run's credential context does not
/// leak into the next: the transition unsets the previous run's
/// variables before setting the new run's.
#[test]
fn environments_do_not_leak_between_agent_runs() {
    let run_a = ScopedEnv::from_pairs(&credential_env_pairs(
        CredentialKind::ApiKey,
        "openai",
        "sk-a",
        None,
    ));
    let run_b = ScopedEnv::from_pairs(&credential_env_pairs(
        CredentialKind::OAuthToken,
        "anthropic",
        "oa-b",
        None,
    ));
    let (unset, set) = ScopedEnv::transition(&run_a, &run_b);
    assert_eq!(
        unset,
        vec!["OPENAI_API_KEY".to_string()],
        "the previous run's variable is unset"
    );
    assert_eq!(
        set,
        vec![("ANTHROPIC_OAUTH_TOKEN".to_string(), "oa-b".to_string())]
    );
    // Nothing from run A remains once run B applies.
    let applied: std::collections::BTreeMap<String, String> =
        run_b.values.iter().cloned().collect();
    for name in &run_a.owned {
        assert!(
            !applied.contains_key(name),
            "{name} leaked from run A into run B"
        );
    }
    // Same-variable renewals unset nothing (the variable is set again).
    let run_b_renewed =
        ScopedEnv::from_pairs(&[("ANTHROPIC_OAUTH_TOKEN".to_string(), "oa-c".into())]);
    let (unset, set) = ScopedEnv::transition(&run_b, &run_b_renewed);
    assert!(
        unset.is_empty(),
        "a set-again variable is not unset: {unset:?}"
    );
    assert_eq!(
        set,
        vec![("ANTHROPIC_OAUTH_TOKEN".to_string(), "oa-c".to_string())]
    );
}

// ------------------------------------------------- lease classification

/// #282: the proxy edges classify a lease's auth through its
/// credential kind before a request leaves.
#[test]
fn a_lease_carries_its_credential_kind_to_the_proxy_edge() {
    let temp = TempStore::new("lease-kind");
    let mut store = temp.open();
    let api = store
        .add_credential_kind(
            "member-a",
            "openai",
            CredentialKind::ApiKey,
            "sk-live-api",
            None,
            &KEY,
            10.0,
        )
        .expect("seals");
    store
        .reserve_lease(&api, 7, 300, 10.5)
        .expect("the lease reserves");
    let lease = store.lease_id_by_run(7).expect("the lease id");
    assert_eq!(
        store.lease_credential_kind(&lease).expect("classifies"),
        (CredentialKind::ApiKey, api)
    );
}
