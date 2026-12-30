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

/// The round trip: the whole record - hook, secret ciphertext, claim,
/// workspaces, delivery - survives a save and a load byte for byte, and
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

/// A missing file is an empty ledger; a corrupt file degrades to one -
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
/// workers drive the store at once - each of their repository-API calls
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
                    // The repository call - slow, unguarded: this is the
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
        u64::MAX // never landed - the test fails below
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
/// is process-local, so two queued writes see each other's results -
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

fn asides(home: &std::path::Path) -> std::io::Result<Vec<Vec<u8>>> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(home.join("hooks"))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("hooks.json.corrupt-") {
            all.push(std::fs::read(entry.path())?);
        }
    }
    Ok(all)
}

#[test]
fn a_corrupt_ledger_is_moved_aside_before_a_write() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let store = HookStore::open(home.path())?;
    let path = home.path().join("hooks/hooks.json");
    std::fs::write(&path, b"{ broken \xff")?;
    // A look alone leaves the file where it is.
    assert_eq!(store.read(), HookLedger::new());
    assert_eq!(std::fs::read(&path)?, b"{ broken \xff");
    store.with_ledger(|_| ())?;
    assert_eq!(asides(home.path())?, [b"{ broken \xff".to_vec()]);
    assert_eq!(load_hook_ledger(home.path()), HookLedger::new());
    Ok(())
}

#[test]
fn an_empty_ledger_file_is_not_corrupt() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let store = HookStore::open(home.path())?;
    std::fs::write(home.path().join("hooks/hooks.json"), b"")?;
    store.with_ledger(|_| ())?;
    assert!(asides(home.path())?.is_empty());
    Ok(())
}

#[test]
fn a_ledger_that_cannot_be_read_refuses_the_write() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let store = HookStore::open(home.path())?;
    let path = home.path().join("hooks/hooks.json");
    let newer = br#"{"schema":99,"hooks":[]}"#;
    std::fs::write(&path, newer)?;
    assert!(store.with_ledger(|_| ()).is_err());
    assert!(!store.record_delivery("acme/repo", 1.0));
    assert_eq!(std::fs::read(&path)?, newer);
    // Too large.
    std::fs::File::create(&path)?.set_len((16 << 20) + 1)?;
    assert!(store.with_ledger(|_| ()).is_err());
    assert_eq!(std::fs::metadata(&path)?.len(), (16 << 20) + 1);
    // A read that fails: a folder stands where the file should.
    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?;
    assert!(store.with_ledger(|_| ()).is_err());
    assert!(path.is_dir());
    assert!(asides(home.path())?.is_empty());
    Ok(())
}

#[test]
fn only_the_newest_corrupt_copies_stay() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let store = HookStore::open(home.path())?;
    for count in 0..8 {
        std::fs::write(
            home.path().join("hooks/hooks.json"),
            format!("broken {count}"),
        )?;
        store.with_ledger(|_| ())?;
    }
    assert_eq!(asides(home.path())?.len(), 5);
    Ok(())
}

#[test]
fn writers_of_separate_stores_take_turns_over_a_corrupt_ledger() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let first = HookStore::open(home.path())?;
    let second = HookStore::open(home.path())?;
    std::fs::write(home.path().join("hooks/hooks.json"), b"broken")?;
    let (entered, inside) = std::sync::mpsc::channel();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let other = scope.spawn(move || {
            // The first writer is between its read and its save.
            inside.recv().map_err(std::io::Error::other)?;
            let out = second.with_ledger(|_| ());
            let _ = done.send(());
            out
        });
        first.with_ledger(|_| {
            let _ = entered.send(());
            let waited = finished.recv_timeout(std::time::Duration::from_millis(300));
            assert!(waited.is_err(), "the second writer did not wait");
        })?;
        other
            .join()
            .map_err(|_| std::io::Error::other("fell over"))?
    })?;
    assert_eq!(asides(home.path())?, [b"broken".to_vec()]);
    Ok(())
}

#[test]
fn equal_corrupt_ledgers_of_one_second_are_both_kept() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let store = HookStore::open(home.path())?;
    for _ in 0..2 {
        std::fs::write(home.path().join("hooks/hooks.json"), b"broken")?;
        store.with_ledger(|_| ())?;
    }
    assert_eq!(asides(home.path())?.len(), 2);
    Ok(())
}
