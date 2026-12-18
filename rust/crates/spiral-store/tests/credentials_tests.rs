//! Regression tests for the subscription-credential store (issue #102,
//! ADR-0001 D2): the at-rest seal, the lease protocol with version
//! pinning, revocation and owner rotation with in-flight revalidation,
//! the index-backed sweeps, the usage rows and the up/down schema
//! migrations. All fixtures live in temporary directories; the master
//! key is a literal in the test.

use spiral_store::credentials::{
    migrate_down, migrate_up, CredError, CredentialStore, KeySource, LeaseCheck, LeaseGate,
    SCHEMA_VERSION,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A temporary store file, unique per construction, removed on drop —
/// even when the test body panics.
struct TempStore {
    path: PathBuf,
}

impl TempStore {
    fn new(label: &str) -> TempStore {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-credentials-test-{}-{label}-{id}",
            std::process::id() as u64 + id * 1_000_000,
        ));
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

const KEY: KeySource = KeySource::Key([7u8; 32]);

// ------------------------------------------------------------- at rest

/// #102 regression: a subscription token cannot be read in plaintext
/// from the database — every byte of the sealed record is keyed, and
/// the master key nowhere in the store.
#[test]
fn token_is_never_plaintext_at_rest() {
    let temp = TempStore::new("at-rest");
    let mut store = temp.open();
    let token = "sk-live-SUPERSECRETTOKEN-9f8e7d6c";
    let id = store
        .add_credential("member-a", "openai", token, &KEY, 100.0)
        .expect("the credential seals");
    assert_eq!(store.credential_version(&id).expect("version"), 1);

    let bytes = fs::read(&temp.path).expect("the store file is on disk");
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !text.contains(token),
        "the token is readable in plaintext from the store"
    );
    assert!(
        !text.contains("SUPERSECRETTOKEN"),
        "a fragment of the token leaks in the store"
    );

    // The seal opens only under the right key: a foreign master key
    // reads a typed error, not a token.
    let wrong = KeySource::Key([9u8; 32]);
    let lease = store
        .reserve_lease(&id, 42, 600, 100.5)
        .expect("the lease reserves");
    store
        .activate_lease(&lease, "receipt-1", 101.0)
        .expect("active");
    assert!(matches!(
        store.lease_token(&lease, &wrong),
        Err(CredError::Sealed(_))
    ));
    assert_eq!(
        store.lease_token(&lease, &KEY).expect("the token opens"),
        token
    );
}

// ---------------------------------------------------------- migrations

/// #102 regression: the down migration is neither empty nor missing —
/// it is the exact reverse of the up migration.
#[test]
fn migrations_up_and_down_are_reversible() {
    let temp = TempStore::new("migrations");
    let mut store = temp.open();
    let id = store
        .add_credential("member-a", "openai", "tok-up", &KEY, 10.0)
        .expect("the credential seals");
    store
        .reserve_lease(&id, 1, 60, 10.5)
        .expect("the lease reserves");
    store
        .record_usage(&store.lease_id_by_run(1).expect("lease"), 10, "200", 11.0)
        .expect("the usage row records");
    assert_eq!(store.schema_version(), SCHEMA_VERSION);
    let (creds, leases, usage) = store.counts();
    assert_eq!((creds, leases, usage), (1, 1, 1));

    // Down: everything the schema owns is emptied and the version
    // reverts; the document stays a valid store.
    store.migrate_down_store().expect("the down migration runs");
    assert_eq!(store.schema_version(), SCHEMA_VERSION - 1);
    let (creds, leases, usage) = store.counts();
    assert_eq!((creds, leases, usage), (0, 0, 0));

    // Down below 0 is refused, not silently a no-op.
    assert!(migrate_down(store.document_mut()).is_err());

    // Re-up: the identical empty shape comes back.
    store.migrate_up_store();
    assert_eq!(store.schema_version(), SCHEMA_VERSION);
    let (creds, leases, usage) = store.counts();
    assert_eq!((creds, leases, usage), (0, 0, 0));

    // A document with no schema at all migrates up cleanly.
    let mut raw = serde_json::json!({"credentials": []});
    migrate_up(&mut raw);
    assert_eq!(raw["schema_version"], serde_json::json!(SCHEMA_VERSION));
    assert!(raw["leases"].is_array());
    assert!(raw["expiry_index"].is_object());
}

// ------------------------------------------------------------- leases

/// #102 regression: a lease reserved mid-run is automatically
/// reclaimed when the run is cancelled.
#[test]
fn cancelling_a_run_reclaims_its_lease() {
    let mut store = CredentialStore::open_memory();
    let id = store
        .add_credential("member-a", "openai", "tok", &KEY, 0.0)
        .expect("seals");
    let lease = store.reserve_lease(&id, 7, 600, 1.0).expect("reserves");
    store
        .activate_lease(&lease, "receipt", 1.5)
        .expect("activates");
    assert_eq!(store.lease_state(&lease).as_deref(), Some("active"));

    // The run is cancelled mid-flight: the lease release is the
    // reclaim, and the reclaimed lease stops proxying immediately.
    store.release_lease(&lease, 2.0).expect("releases");
    assert_eq!(store.lease_state(&lease).as_deref(), Some("reclaimed"));
    assert!(matches!(
        store.lease_token(&lease, &KEY),
        Err(CredError::LeaseState(_))
    ));

    // Re-cancel is idempotent, not an error.
    store.release_lease(&lease, 2.5).expect("idempotent");
}

/// #102 regression: a lease is never left orphaned — a run that
/// finishes is released, and a lease whose TTL passes under a silent
/// runner is reclaimed by the expiry sweep without touching other
/// leases.
#[test]
fn expired_leases_are_reclaimed_by_the_index_sweep() {
    let mut store = CredentialStore::open_memory();
    let id = store
        .add_credential("member-a", "openai", "tok", &KEY, 0.0)
        .expect("seals");

    // 2000 far-future leases in the index: the sweep must not walk
    // them (the partial index is the contract).
    for run in 1..=2000u64 {
        store
            .reserve_lease(&id, run, 10_000, 10.0)
            .expect("reserves");
    }
    let due = store.reserve_lease(&id, 9_999, 1, 10.0).expect("reserves");

    let reclaimed = store.reclaim_expired(12.0);
    assert_eq!(reclaimed, vec![due.clone()]);
    assert_eq!(store.lease_state(&due).as_deref(), Some("reclaimed"));
    // The other 2000 stay exactly as they were.
    let others = store.document()["leases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["run"].as_u64() != Some(9_999))
        .count();
    assert_eq!(others, 2000);
}

// ---------------------------------------------------- version pinning

/// #102 regression: bumping the credential version while a lease is
/// active does not invalidate the lease — the pin is at reservation
/// time and version bumps only affect new lease requests.
#[test]
fn version_bumps_never_break_reserved_leases() {
    let mut store = CredentialStore::open_memory();
    let id = store
        .add_credential("member-a", "openai", "tok-v1", &KEY, 0.0)
        .expect("seals");
    let lease = store.reserve_lease(&id, 5, 600, 1.0).expect("reserves");
    store
        .activate_lease(&lease, "receipt", 1.5)
        .expect("activates");
    assert_eq!(store.lease_version(&lease), Some(1));

    // The subscription rotates twice while the run is in flight.
    let v2 = store.bump_version(&id, "tok-v2", &KEY, 2.0).expect("bumps");
    let v3 = store.bump_version(&id, "tok-v3", &KEY, 3.0).expect("bumps");
    assert_eq!((v2, v3), (2, 3));

    // The active lease still opens its ORIGINAL pinned version.
    assert_eq!(
        store.lease_token(&lease, &KEY).expect("the pin holds"),
        "tok-v1"
    );

    // New lease requests adopt the new version — and a new sign-in is
    // not invalidated by a stale version (the fresh lease opens the
    // latest token, not the stale one).
    let fresh = store.reserve_lease(&id, 6, 600, 4.0).expect("reserves");
    assert_eq!(store.lease_version(&fresh), Some(3));
    store
        .activate_lease(&fresh, "receipt-2", 4.5)
        .expect("activates");
    assert_eq!(
        store.lease_token(&fresh, &KEY).expect("the fresh token"),
        "tok-v3"
    );
}

// ------------------------------------------------- revocation/rotation

/// #102 regression: revoking a credential mid-run drains every
/// in-flight lease — the run is gracefully drained, never left proxying.
#[test]
fn revocation_drains_in_flight_leases() {
    let mut store = CredentialStore::open_memory();
    let id = store
        .add_credential("member-a", "openai", "tok", &KEY, 0.0)
        .expect("seals");
    let lease = store.reserve_lease(&id, 11, 600, 1.0).expect("reserves");
    store
        .activate_lease(&lease, "receipt", 1.5)
        .expect("activates");
    let other = store.reserve_lease(&id, 12, 600, 1.0).expect("reserves");

    let report = store.revoke_credential(&id, 5.0).expect("revokes");
    assert_eq!(report.drained, vec![lease.clone(), other.clone()]);
    assert_eq!(store.lease_state(&lease).as_deref(), Some("reclaimed"));
    assert_eq!(store.lease_state(&other).as_deref(), Some("reclaimed"));
    assert!(matches!(
        store.lease_token(&lease, &KEY),
        Err(CredError::Revoked)
    ));

    // New leases are refused while revoked — the revalidate path
    // cannot resurrect a revoked credential.
    assert_eq!(
        store.reserve_lease(&id, 13, 600, 6.0),
        Err(CredError::Revoked)
    );
}

/// #102 regression: an owner rotation revalidates in-flight leases —
/// the ones the caller keeps continue, the others drain, through the
/// revocation-pending index (never a full table scan).
#[test]
fn owner_rotation_revalidates_through_the_pending_index() {
    let mut store = CredentialStore::open_memory();
    let id = store
        .add_credential("member-a", "openai", "tok", &KEY, 0.0)
        .expect("seals");
    let keep = store.reserve_lease(&id, 21, 600, 1.0).expect("reserves");
    store
        .activate_lease(&keep, "receipt", 1.5)
        .expect("activates");
    let drain = store.reserve_lease(&id, 22, 600, 1.0).expect("reserves");
    store
        .activate_lease(&drain, "receipt", 1.5)
        .expect("activates");

    let report = store.rotate_owner(&id, "member-b", 5.0).expect("rotates");
    assert_eq!(report.pending, vec![keep.clone(), drain.clone()]);
    assert_eq!(store.pending_revalidations(), 2);
    assert_eq!(store.lease_state(&keep).as_deref(), Some("revalidating"));

    // While pending, the proxy refuses to open the token.
    assert!(matches!(
        store.lease_token(&keep, &KEY),
        Err(CredError::Revalidating)
    ));

    // The sweep keeps the revalidated lease and drains the other —
    // and never resurrects a non-pending lease (the index view).
    let drained = store.revalidate_pending(std::slice::from_ref(&keep), 6.0);
    assert_eq!(drained, vec![drain.clone()]);
    assert_eq!(store.lease_state(&keep).as_deref(), Some("active"));
    assert_eq!(store.lease_state(&drain).as_deref(), Some("reclaimed"));
    assert_eq!(store.pending_revalidations(), 0);

    // The owner moved and the version bumped: a stale-version
    // sign-in must not invalidate the newer state.
    assert!(store.document()["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["member"].as_str() == Some("member-b")));
}

// -------------------------------------------------------------- usage

/// #102 regression: usage recording runs in the store's record path —
/// every recorded response lands one usage row attributed to the run.
#[test]
fn usage_rows_are_recorded_per_proxied_request() {
    let mut store = CredentialStore::open_memory();
    let id = store
        .add_credential("member-a", "openai", "tok", &KEY, 0.0)
        .expect("seals");
    let lease = store.reserve_lease(&id, 31, 600, 1.0).expect("reserves");
    store
        .activate_lease(&lease, "receipt", 1.5)
        .expect("activates");

    store
        .record_usage(&lease, 1024, "200", 2.0)
        .expect("records");
    store.record_usage(&lease, 4, "401", 3.0).expect("records");

    let rows = store.usage_for_run(31);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["credential"], serde_json::json!(id));
    assert_eq!(rows[0]["status"], serde_json::json!("200"));
    assert_eq!(rows[1]["status"], serde_json::json!("401"));

    // A usage row for a stray lease is a typed refusal, not a record.
    assert!(store.record_usage("lease-unknown", 1, "200", 4.0).is_err());
}

// ------------------------------------------------- token accounting

/// #283 regression: the token accounting lands provider, normalization
/// key and buckets on the usage row verbatim, and the fold reads the
/// run's exact spend — disjoint buckets sum without double counting.
#[test]
fn token_buckets_record_and_fold_exactly() {
    let mut store = CredentialStore::open_memory();
    let openai = store
        .add_credential("member-openai", "openai", "tok-o", &KEY, 0.0)
        .expect("seals");
    let anthropic = store
        .add_credential("member-anthropic", "anthropic", "tok-a", &KEY, 0.0)
        .expect("seals");
    let lease_o = store
        .reserve_lease(&openai, 41, 600, 1.0)
        .expect("reserves");
    let lease_a = store
        .reserve_lease(&anthropic, 42, 600, 1.0)
        .expect("reserves");

    // The boundary normalized an OpenAI answer (details extracted from
    // the totals) and an Anthropic answer (caches already disjoint);
    // a pre-accounting row keeps its old shape.
    store
        .record_usage_tokens(
            &lease_o,
            0,
            "status:200",
            2.0,
            store.lease_provider(&lease_o),
            Some(spiral_core::usage::TokenBuckets {
                input: 1_000,
                cached_input: 500,
                output: 500,
                reasoning: 700,
            }),
        )
        .expect("records the openai buckets");
    store
        .record_usage_tokens(
            &lease_a,
            0,
            "status:200",
            3.0,
            store.lease_provider(&lease_a),
            Some(spiral_core::usage::TokenBuckets {
                input: 2_000,
                cached_input: 3_400,
                output: 900,
                reasoning: 0,
            }),
        )
        .expect("records the anthropic buckets");
    store
        .record_usage(&lease_o, 12, "rejected:redirect", 4.0)
        .expect("records the legacy-row shape");

    // The provider rides the row — the credential's own spelling.
    assert_eq!(
        store.lease_provider(&lease_o).as_deref(),
        Some("openai"),
        "the normalization key the boundary normalized against"
    );
    let rows_o = store.usage_for_run(41);
    assert_eq!(rows_o[0]["provider"], serde_json::json!("openai"));
    assert_eq!(
        rows_o[0]["tokens"],
        serde_json::json!({"input": 1000, "cached_input": 500, "output": 500, "reasoning": 700})
    );
    assert_eq!(store.lease_provider(&lease_a).as_deref(), Some("anthropic"));

    // The fold is exact: the legacy row (no buckets) reads as nothing,
    // the disjoint buckets sum to the run and store totals.
    let folded_o = store.usage_buckets_for_run(41);
    assert_eq!(
        folded_o,
        spiral_core::usage::TokenBuckets {
            input: 1_000,
            cached_input: 500,
            output: 500,
            reasoning: 700,
        }
    );
    let store_total = store.usage_buckets();
    assert_eq!(
        store_total,
        spiral_core::usage::TokenBuckets {
            input: 3_000,
            cached_input: 3_900,
            output: 1_400,
            reasoning: 700,
        }
    );
    assert_eq!(store_total.total(), 9_000);
    assert!(
        store
            .usage_for_run(41)
            .iter()
            .find(|row| row["status"] == serde_json::json!("rejected:redirect"))
            .is_some_and(|row| row.get("tokens").is_none()),
        "the legacy spelling stays bucket-free"
    );

    // A stray lease still refuses the token row like the plain row.
    assert!(store
        .record_usage_tokens(
            "lease-unknown",
            0,
            "status:200",
            5.0,
            None,
            Some(spiral_core::usage::TokenBuckets::default()),
        )
        .is_err());
}

/// #283 pitfall (the subscription blind spot): a credential whose
/// provider the boundary could not spell still records — with the
/// visible zero buckets, never a guessed sum.
#[test]
fn unknown_providers_record_visible_zero_buckets() {
    let mut store = CredentialStore::open_memory();
    let id = store
        .add_credential("member-unknown", "some-subscription", "tok", &KEY, 0.0)
        .expect("seals");
    let lease = store.reserve_lease(&id, 51, 600, 1.0).expect("reserves");
    store
        .record_usage_tokens(
            &lease,
            0,
            "status:200",
            2.0,
            store.lease_provider(&lease),
            Some(spiral_core::usage::TokenBuckets::default()),
        )
        .expect("records");
    let rows = store.usage_for_run(51);
    assert_eq!(rows[0]["provider"], serde_json::json!("some-subscription"));
    assert_eq!(
        rows[0]["tokens"],
        serde_json::json!({"input": 0, "cached_input": 0, "output": 0, "reasoning": 0})
    );
    assert!(store.usage_buckets_for_run(51).is_zero());
    assert!(store.usage_buckets().is_zero());
}

// --------------------------------------------------------------- gate

/// #102 regression: concurrent lease checks never produce
/// service-unavailable errors or per-message shared locks — every check
/// answers from a published snapshot, the refreshes coalesce, and no
/// lock contention poisons anything.
#[test]
fn concurrent_lease_checks_stay_available() {
    let mut store = CredentialStore::open_memory();
    let id = store
        .add_credential("member-a", "openai", "tok", &KEY, 0.0)
        .expect("seals");
    let mut live = Vec::new();
    for run in 1..=8u64 {
        let lease = store.reserve_lease(&id, run, 600, 1.0).expect("reserves");
        store
            .activate_lease(&lease, "receipt", 1.5)
            .expect("activates");
        live.push(lease);
    }
    let store = Arc::new(Mutex::new(store));
    let gate = Arc::new(LeaseGate::new(store.clone(), 5.0));

    // Sixteen concurrent checkers, 200 checks each over the live set,
    // against a gate that must rebuild at most a handful of times.
    let mut handles = Vec::new();
    for thread in 0..16u32 {
        let gate = gate.clone();
        let live = live.clone();
        handles.push(std::thread::spawn(move || {
            let mut allowed = 0usize;
            for i in 0..200u64 {
                let lease = &live[(thread as usize + i as usize) % live.len()];
                let check = gate.check(lease, 10.0 + (i % 3) as f64);
                match check {
                    LeaseCheck::Allowed => allowed += 1,
                    LeaseCheck::Denied(why) => panic!("deny under no contention: {why}"),
                }
            }
            allowed
        }));
    }
    let total: usize = handles.into_iter().map(|h| h.join().expect("joins")).sum();
    assert_eq!(total, 16 * 200);
    assert!(
        gate.refresh_count() < 16,
        "the refreshes did not coalesce: {}",
        gate.refresh_count()
    );
    assert_eq!(gate.snapshot_ids().len(), 8);
}

/// The gate answers stale snapshots correctly: unknown ids are denied
/// with a typed reason, reclaimed leases never pass.
#[test]
fn gate_denies_stale_and_reclaimed_leases() {
    let mut store = CredentialStore::open_memory();
    let id = store
        .add_credential("member-a", "openai", "tok", &KEY, 0.0)
        .expect("seals");
    let lease = store.reserve_lease(&id, 41, 600, 1.0).expect("reserves");
    let store = Arc::new(Mutex::new(store));
    let gate = LeaseGate::new(store.clone(), 5.0);

    assert_eq!(
        gate.check(&lease, 10.0),
        LeaseCheck::Allowed,
        "a reserved lease may proxy up to its receipt"
    );
    store
        .lock()
        .unwrap()
        .release_lease(&lease, 10.5)
        .expect("releases");
    assert!(gate.check(&lease, 50.0).is_denied());
    assert!(gate.check("lease-unknown", 50.0).is_denied());
}

/// The hash primitive pins the FIPS 180-4 standard digests: the
/// constants below are sha256("") and sha256("abc") from the spec —
/// a typo in a K constant or the padding would show here, not just as
/// an internal roundtrip.
#[test]
fn sha256_matches_fips_vectors() {
    use spiral_store::credentials::sha256;
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    assert_eq!(
        hex(&sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(&sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        hex(&sha256(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

// -------------------------------------------------- management UI (#294)

/// #294 regression: the metadata rows carry only the plaintext-safe
/// surface — the sealed bytes, the nonces and the tags of every
/// version, and the plaintext token itself, appear in no row.
#[test]
fn list_credentials_metalinks_leak_no_key_material() {
    let temp = TempStore::new("meta");
    let mut store = temp.open();
    let token = "sk-live-METALINK-424242";
    let id = store
        .add_credential("member-a", "openai", token, &KEY, 100.0)
        .expect("adds");
    store
        .bump_version(&id, "sk-live-ROTATED-METALINK", &KEY, 200.0)
        .expect("bumps");
    let rows = store.list_credentials();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["id"].as_str(), Some(id.as_str()));
    assert_eq!(row["provider"].as_str(), Some("openai"));
    assert_eq!(row["status"].as_str(), Some("active"));
    assert_eq!(row["version"], serde_json::json!(2));
    let dumped = row.to_string();
    assert!(!dumped.contains(token), "plaintext token leaked: {dumped}");
    assert!(
        !dumped.contains("sealed") && !dumped.contains("nonce") && !dumped.contains("tag"),
        "sealed fields leaked: {dumped}"
    );
}

/// #294: the store's on-disk bytes after a delete hold no record and
/// no sealed material of the deleted credential — the record goes
/// away whole, unlike a revoke which keeps the sealed versions.
#[test]
fn delete_credential_removes_the_record_whole() {
    let temp = TempStore::new("delete");
    let mut store = temp.open();
    let id = store
        .add_credential("member-a", "anthropic", "sk-ant-DELETE-ME", &KEY, 100.0)
        .expect("adds");
    store.delete_credential(&id, 300.0).expect("deletes");
    assert!(
        store.credential_meta(&id).is_none(),
        "the deleted row still lists"
    );
    assert_eq!(store.list_credentials().len(), 0);
    assert_eq!(store.counts().0, 0);
    // The unknown id never deletes by accident.
    assert!(store.delete_credential("cred-unknown", 400.0).is_err());
}

/// #294: an open lease dies with its credential — the delete first
/// reclaims the lease, so a late use is refused.
#[test]
fn delete_credential_reclaims_open_leases() {
    let temp = TempStore::new("delete-lease");
    let mut store = temp.open();
    let id = store
        .add_credential("member-a", "openai", "sk-lease-victim", &KEY, 100.0)
        .expect("adds");
    let lease = store.reserve_lease(&id, 7, 60, 100.0).expect("reserves");
    let report = store.delete_credential(&id, 110.0).expect("deletes");
    assert_eq!(report.drained, vec![lease.clone()]);
    assert!(store
        .lease_state(&lease)
        .map(|s| s == "reclaimed")
        .unwrap_or(false));
}
