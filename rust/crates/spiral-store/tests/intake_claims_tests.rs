//! spiral_store::intake_claims - the file side of the cross-definition
//! intake registry (issue #127): the append-only `intake/claims.jsonl`
//! log under the store home, the first record for a key as the forever
//! authority, the verdict naming the true claimant either way, and the
//! owner-only file modes of ADR-0001 D12.

use spiral_core::intake_registry::ClaimOutcome;
use spiral_store::intake_claims::IntakeClaimStore;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path, cleaned up between tests by the OS temp dir
/// conventions; each test owns its own.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-intake-claims-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The registry of `home`, failing the test when the open cannot.
fn claims_of(home: &Path) -> IntakeClaimStore {
    match IntakeClaimStore::open(home) {
        Ok(claims) => claims,
        Err(e) => panic!("the intake claim registry opens not: {e}"),
    }
}

/// Claim `key` for `definition` at `ts`, failing the test on store
/// errors (the factory.toml quality budget counts panicking calls, so
/// helpers panic once instead of once per call site).
fn claim_of(store: &IntakeClaimStore, key: &str, definition: &str, ts: &str) -> ClaimOutcome {
    match store.claim(key, definition, ts) {
        Ok(outcome) => outcome,
        Err(e) => panic!("the claim of {key} fails not: {e}"),
    }
}

/// Every claim record of `store`, failing the test on read errors.
fn records_of(store: &IntakeClaimStore) -> Vec<(String, String, String)> {
    match store.claims() {
        Ok(claims) => claims
            .into_iter()
            .map(|c| (c.key, c.definition, c.ts))
            .collect(),
        Err(e) => panic!("the claim log reads not: {e}"),
    }
}

/// The octal permission bits of a path.
fn mode_of(path: &Path) -> u32 {
    match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o777,
        Err(e) => panic!("{} is unstattable: {e}", path.display()),
    }
}

const KEY: &str = "masoudghanbarii/spiral#40:issues:opened";

#[test]
fn the_first_claim_wins_and_writes_one_record() {
    let home = temp_dir("first-wins");
    let store = claims_of(&home);

    // Nothing claimed yet, the log does not even exist.
    assert!(records_of(&store).is_empty());
    assert!(!home.join("intake/claims.jsonl").exists());

    // The fresh key is won, one record, exactly the three fields.
    assert_eq!(
        claim_of(&store, KEY, "/checkouts/a", "2026-12-13T10:00:00Z"),
        ClaimOutcome::Won
    );
    assert_eq!(
        records_of(&store),
        vec![(
            KEY.to_string(),
            "/checkouts/a".to_string(),
            "2026-12-13T10:00:00Z".to_string()
        )],
    );
    // The raw line is the compact `key,definition,ts` record.
    let raw = match fs::read_to_string(home.join("intake/claims.jsonl")) {
        Ok(raw) => raw,
        Err(e) => panic!("the log reads not: {e}"),
    };
    assert_eq!(
        raw,
        "{\"key\":\"masoudghanbarii/spiral#40:issues:opened\",\"definition\":\"/checkouts/a\",\"ts\":\"2026-12-13T10:00:00Z\"}\n",
        "{raw}"
    );
}

#[test]
fn a_second_claim_is_held_by_the_first_claimant() {
    let home = temp_dir("second-held");
    let store = claims_of(&home);
    assert_eq!(
        claim_of(&store, KEY, "/checkouts/a", "t0"),
        ClaimOutcome::Won
    );

    // Another definition asking the same key: held, by the true
    // claimant, and nothing is appended (append-only, no reassignment).
    assert_eq!(
        claim_of(&store, KEY, "/checkouts/b", "t1"),
        ClaimOutcome::Held {
            definition: "/checkouts/a".into()
        },
    );
    assert_eq!(records_of(&store).len(), 1);

    // Even the winner re-asking: held, by itself, still one record - a
    // re-declaration cannot sneak a duplicate or reset the authority.
    assert_eq!(
        claim_of(&store, KEY, "/checkouts/a", "t2"),
        ClaimOutcome::Held {
            definition: "/checkouts/a".into()
        },
    );
    assert_eq!(records_of(&store).len(), 1);

    // A different key is fresh: the authority is per event, the winner
    // keeps winning new keys.
    assert_eq!(
        claim_of(
            &store,
            "masoudghanbarii/spiral#41:issues:opened",
            "/checkouts/b",
            "t3"
        ),
        ClaimOutcome::Won,
    );
}

#[test]
fn the_log_keeps_claim_order_across_definitions() {
    let home = temp_dir("roundtrip");
    let store = claims_of(&home);
    assert_eq!(claim_of(&store, "k/one", "/a", "t1"), ClaimOutcome::Won);
    assert_eq!(claim_of(&store, "k/two", "/b", "t2"), ClaimOutcome::Won);
    assert_eq!(
        claim_of(&store, "k/one", "/c", "t3"),
        ClaimOutcome::Held {
            definition: "/a".into()
        }
    );
    assert_eq!(
        records_of(&store),
        vec![
            ("k/one".into(), "/a".into(), "t1".into()),
            ("k/two".into(), "/b".into(), "t2".into()),
        ]
    );
}

#[test]
fn malformed_lines_are_skipped_never_fatal() {
    let home = temp_dir("malformed");
    fs::create_dir_all(home.join("intake"))
        .unwrap_or_else(|e| panic!("the intake dir makes not: {e}"));
    fs::write(
        home.join("intake/claims.jsonl"),
        "not json at all\n{\"lost\":\"field\"}\n\n{\"key\":\"k/good\",\"definition\":\"/a\",\"ts\":\"t0\"}\n",
    )
    .unwrap_or_else(|e| panic!("the log takes the mixed lines not: {e}"));

    // The malformed lines vanish; the good claim survives and holds.
    let store = claims_of(&home);
    assert_eq!(
        records_of(&store),
        vec![("k/good".into(), "/a".into(), "t0".into())]
    );
    assert_eq!(
        claim_of(&store, "k/good", "/b", "t1"),
        ClaimOutcome::Held {
            definition: "/a".into()
        },
    );

    // And a claim of an unheld key still appends one clean line after
    // the tolerant read: the log remains append-only, order kept.
    assert_eq!(claim_of(&store, "k/new", "/b", "t2"), ClaimOutcome::Won);
    assert_eq!(records_of(&store).len(), 2);
}

#[test]
fn a_preexisting_foreign_claim_holds_a_fresh_registry_handle() {
    // One daemon claims from its own handle; a second daemon (a fresh
    // store open at the same home - the cross-definition case of two
    // checkouts) consults the same file and is held.
    let home = temp_dir("foreign");
    let first = claims_of(&home);
    assert_eq!(
        claim_of(&first, KEY, "/checkouts/first", "t0"),
        ClaimOutcome::Won
    );

    let second = claims_of(&home);
    assert_eq!(
        claim_of(&second, KEY, "/checkouts/second", "t1"),
        ClaimOutcome::Held {
            definition: "/checkouts/first".into()
        },
    );
}

#[test]
fn the_log_and_directories_take_owner_only_modes() {
    let home = temp_dir("modes");
    {
        let store = claims_of(&home);
        assert_eq!(
            claim_of(&store, KEY, "/checkouts/a", "t0"),
            ClaimOutcome::Won
        );
    }
    assert_eq!(mode_of(&home), 0o700);
    assert_eq!(mode_of(&home.join("intake")), 0o700);
    assert_eq!(mode_of(&home.join("intake/claims.jsonl")), 0o600);

    // A lax existing directory is tightened back on the next open.
    fs::set_permissions(&home, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| panic!("the lax mode sets not: {e}"));
    let _ = claims_of(&home);
    assert_eq!(mode_of(&home), 0o700, "a lax home is tightened on open");
}
