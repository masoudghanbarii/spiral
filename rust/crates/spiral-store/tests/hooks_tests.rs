//! Tests for the file-backed hook ledger (issue #108): the round trip,
//! the owner-only perms, the atomic save (a corrupt document degrades to
//! empty; the reader never meets a partial write), the delivery
//! recording, and the concurrent-provision/cleanup test that shows the
//! short-claim transactions never lock across worker turns.

use spiral_core::hooks::{
    apply_hook_created, apply_retired, cleanup_plan, encrypt_secret, new_signing_secret,
    provision_plan, recover, reset_stale_claims, CleanupPlan, HookLedger, HookState, ProvisionPlan,
};
use spiral_store::hooks::{load_hook_ledger, save_hook_ledger, HookStore};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

fn tmp_home(tag: &str) -> std::path::PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "spiral-hookstore-{}-{}-{}-{}",
        std::process::id(),
        tag,
        N.fetch_add(1, Ordering::SeqCst),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&dir).expect("temp home");
    dir
}

/// One completed provisioning, as the edge would drive it: the plan
/// (which takes the claim), the fake repository answer, the apply.
fn provision(repo: &str, hook_id: u64, ledger: &mut HookLedger, now: f64) {
    let plan = provision_plan(
        ledger,
        repo,
        "http://127.0.0.1:8321/relay",
        "ws",
        "worker",
        now,
    );
    if let ProvisionPlan::Create { .. } = plan {
        let key = "store-key";
        let cipher =
            encrypt_secret(key, &new_signing_secret(key, now), now as u64).expect("encrypts");
        apply_hook_created(ledger, repo, "worker", hook_id, cipher, now).expect("claim held");
    }
}

/// The round trip: the whole record — hook, secret ciphertext, claim,
/// workspaces, delivery — survives a save and a load byte for byte, and
/// the document stays owner-only (ADR-0001 D12).
#[test]
fn ledger_round_trips_owner_only() {
    let home = tmp_home("roundtrip");
    let mut ledger = HookLedger::new();
    provision("acme/widgets", 7001, &mut ledger, 100.0);
    let plan = cleanup_plan(&mut ledger, "acme/widgets", "ws", "worker", 110.0);
    assert!(matches!(plan, CleanupPlan::Retire { .. }), "{plan:?}");
    assert!(ledger.record_delivery("acme/widgets", 200.0));
    // The claim shape the cleanup left: the worker still holds the slot.
    assert!(ledger
        .get("acme/widgets")
        .and_then(|r| r.claim.clone())
        .is_some());

    let path = save_hook_ledger(&home, &ledger).expect("saves");
    assert_eq!(
        fs::metadata(&path).expect("exists").permissions().mode() & 0o777,
        0o600,
        "the ledger document is owner-only"
    );
    assert_eq!(
        fs::metadata(home.join("hooks"))
            .expect("exists")
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "the ledger directory is owner-only"
    );

    let loaded = load_hook_ledger(&home);
    assert_eq!(loaded, ledger, "the round trip preserves the ledger");

    // The ciphertext is the only secret form on disk; the plaintext is
    // nowhere.
    let text = fs::read_to_string(&path).expect("read");
    assert!(text.contains("enc.v1."));
    assert!(!text.contains(&new_signing_secret("store-key", 100.0)));
}

/// A missing file is an empty ledger; a corrupt file degrades to one —
/// the reader never crashes, and the next save rebuilds the document.
#[test]
fn missing_or_corrupt_ledger_degrades_to_empty() {
    let home = tmp_home("corrupt");
    assert_eq!(
        load_hook_ledger(&home),
        HookLedger::new(),
        "missing is empty"
    );
    fs::create_dir_all(home.join("hooks")).expect("dir");
    fs::write(home.join("hooks/hooks.json"), "{not json").expect("corrupt");
    assert_eq!(load_hook_ledger(&home), HookLedger::new());
    let mut ledger = HookLedger::new();
    provision("acme/rebuilt", 7002, &mut ledger, 10.0);
    save_hook_ledger(&home, &ledger).expect("rebuilds");
    assert!(load_hook_ledger(&home).get("acme/rebuilt").is_some());
}

/// Issue #108 handoff 11: concurrent provisioning and cleanup. Two
/// workers drive the store at once — each of their repository-API calls
/// (faked here with a sleep) runs *outside* the short claim
/// transaction, so their cycles interleave and both finish in bounded
/// turns with no contention and a coherent final ledger.
#[test]
fn concurrent_provisioning_and_cleanup_never_content() {
    let home = tmp_home("concurrent");
    let store = HookStore::open(&home).expect("opens");

    // Worker A provisions; worker B claims the cleanup of a workspace
    // that is already retired elsewhere. Both loop with fresh ledger
    // loads until their job lands; the only serialization is the short
    // write window.
    let a = store.clone();
    let worker_a = std::thread::spawn(move || {
        for turn in 0..500 {
            let plan = a
                .with_ledger(|ledger| {
                    let stale = reset_stale_claims(ledger, 100.0 + turn as f64);
                    let _ = stale;
                    provision_plan(
                        ledger,
                        "aceme/x",
                        "http://127.0.0.1:8321/relay",
                        "ws",
                        "worker-a",
                        100.0 + turn as f64,
                    )
                })
                .expect("tx");
            match plan {
                ProvisionPlan::Create { .. } => {
                    // The repository call — slow, unguarded: this is the
                    // window the guard must never cover.
                    std::thread::sleep(Duration::from_micros(30));
                    let key = "worker-a";
                    let cipher = encrypt_secret(key, &new_signing_secret(key, turn as f64), turn)
                        .expect("encrypts");
                    a.with_ledger(|ledger| {
                        apply_hook_created(
                            ledger,
                            "aceme/x",
                            "worker-a",
                            7003 + turn,
                            cipher,
                            150.0,
                        )
                        .is_ok()
                    })
                    .expect("tx");
                    return turn;
                }
                ProvisionPlan::Blocked { .. } => {
                    std::thread::sleep(Duration::from_micros(20));
                }
                ProvisionPlan::Shared { .. } => {
                    return turn;
                }
            }
        }
        u64::MAX // never landed — the test fails below
    });
    let b = store.clone();
    let worker_b = std::thread::spawn(move || {
        for turn in 0..500 {
            let plan = b
                .with_ledger(|ledger| {
                    cleanup_plan(
                        ledger,
                        "aceme/x",
                        "gone-ws",
                        "worker-b",
                        100.0 + turn as f64,
                    )
                })
                .expect("tx");
            match plan {
                CleanupPlan::Done { .. } => return turn,
                CleanupPlan::Blocked { .. } | CleanupPlan::Retire { .. } => {
                    // Retire waits for the provisioner; blocked waits for
                    // the slot. Either way: yield and look again.
                    if let CleanupPlan::Retire { .. } = plan {
                        b.with_ledger(|ledger| {
                            apply_retired(ledger, "aceme/x", 0, "worker-b", 0.0).is_err()
                        })
                        .expect("tx");
                    }
                    std::thread::sleep(Duration::from_micros(20));
                }
            }
        }
        u64::MAX
    });

    let a_turn = worker_a.join().expect("worker A");
    let b_turn = worker_b.join().expect("worker B");
    assert_ne!(a_turn, u64::MAX, "worker A must land within its turns");
    assert_ne!(b_turn, u64::MAX, "worker B must land within its turns");

    // The final ledger is coherent: the hook is either active or back to
    // an unclaimed provisioning state, never half-recorded; the recovery
    // sweep closes whatever the race left open.
    let final_ledger = load_hook_ledger(&home);
    let swept = {
        let mut swept = final_ledger.clone();
        recover(&mut swept, 1000.0);
        swept
    };
    let record = swept.get("aceme/x").expect("the repository has a record");
    assert!(
        record.claim.is_none(),
        "the sweep closed every open claim: {record:?}"
    );
    assert!(
        record.state == HookState::Active
            || (record.state == HookState::Provisioning && record.hook_id.is_none()),
        "a coherent end state only: {record:?}"
    );
}

/// The short claim transaction's window is exactly one cycle: the gate
/// is process-local, so two queued writes see each other's results —
/// the second's `with_ledger` reads what the first saved.
#[test]
fn short_claim_transactions_see_each_others_writes() {
    let home = tmp_home("gate");
    let store = HookStore::open(&home).expect("opens");
    let first = store
        .with_ledger(|ledger| {
            provision("acme/one", 7004, ledger, 100.0);
            ledger.get("acme/one").map(|record| record.hook_id)
        })
        .expect("tx");
    assert_eq!(first, Some(Some(7004)), "the applied hook landed");
    let second = store
        .with_ledger(|ledger| ledger.get("acme/one").map(|record| record.workspaces.len()))
        .expect("tx");
    assert_eq!(second, Some(1));
    // The delivery recording convenience lands in the same ledger.
    assert!(store.record_delivery("acme/one", 300.0));
    assert_eq!(
        store.read().get("acme/one").and_then(|r| r.last_delivery_s),
        Some(300.0)
    );
}
