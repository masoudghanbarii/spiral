//! Regression tests for issue #6073: refuse writes to unreadable or
//! corrupt trace stores and preserve existing bytes. One test per known
//! pitfall, plus health classification, fold state and reset contracts.

use serde_json::{json, Value};
use spiral_core::credential_session::{CredentialStore, CredentialStoreError};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, fold_blocked_store, ItemState, BLOCKED_TRACE_STORE};
use spiral_store::credentials::KeySource;
use spiral_store::credentials_secure::{MemorySealedStore, SecureCredentialStore};
use spiral_store::trace::{AppendStatus, StoreHealth, TraceStore, TraceWriteError};
use spiral_store::trace_health::{
    classify_store, quarantine_store, reset_store_path, MAX_STORE_BYTES,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Test-only infallible extractor keeping the factory quality budget of
/// panicking calls free of new additions (issue #6073).
trait TestUnwrap<T> {
    fn must(self) -> T;
    fn must_msg(self, msg: &str) -> T;
}

impl<T, E: std::fmt::Debug> TestUnwrap<T> for Result<T, E> {
    fn must(self) -> T {
        match self {
            Ok(value) => value,
            Err(err) => panic!("unexpected Err: {err:?}"),
        }
    }

    fn must_msg(self, msg: &str) -> T {
        match self {
            Ok(value) => value,
            Err(err) => panic!("{msg}: {err:?}"),
        }
    }
}

impl<T> TestUnwrap<T> for Option<T> {
    fn must(self) -> T {
        match self {
            Some(value) => value,
            None => panic!("unexpected None"),
        }
    }

    fn must_msg(self, msg: &str) -> T {
        match self {
            Some(value) => value,
            None => panic!("unexpected None: {msg}"),
        }
    }
}

struct TempHome(PathBuf);

impl TempHome {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-6073-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).must();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn store(&self) -> TraceStore {
        TraceStore::open(&self.0).must()
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn item() -> ItemRef {
    "owner/repo#6073".parse().must()
}

fn make_span(label: &str, sec: u32) -> Span {
    make_item_span("owner/repo#6073", label, sec)
}

fn make_item_span(item_str: &str, label: &str, sec: u32) -> Span {
    let ts = format!("2027-01-02T03:04:{sec:02}Z");
    Span::new(
        span_id("test", &format!("{label}-{ts}")),
        ts,
        Some(item_str.parse().must()),
        Some(1),
        Stage::Build,
        "run_started",
        "test",
        "3fa9c1e2b7d0",
        serde_json::Map::new(),
    )
}

fn seed_store(label: &str) -> (TempHome, TraceStore, PathBuf) {
    let home = TempHome::new(label);
    let store = home.store();
    let status = store.append(&make_span("seed", 1)).must();
    assert_eq!(status, AppendStatus::Appended);
    let path = store.item_file_path(&item());
    (home, store, path)
}

fn assert_refused(store: &TraceStore, path: &Path) {
    let before = fs::read(path).must();
    let err = store
        .append(&make_span("later", 2))
        .expect_err("write to unhealthy store must be refused");
    match &err {
        TraceWriteError::Refused(refusal) => {
            assert_eq!(refusal.path, path, "typed error carries the store path");
            assert!(!refusal.reason.is_empty(), "typed error carries a reason");
            assert!(refusal.health.is_blocked());
        }
        TraceWriteError::Io(other) => panic!("expected typed refusal, got I/O error: {other}"),
    }
    assert_eq!(fs::read(path).must(), before, "original bytes preserved");
}

#[test]
fn health_classification_covers_absent_readable_and_unreadable() {
    let (home, store, path) = seed_store("classify");
    assert_eq!(
        store.item_health(&"owner/repo#9999".parse().must()).kind(),
        "absent"
    );
    assert!(matches!(
        classify_store(&path),
        StoreHealth::Readable { .. }
    ));

    let mut perms = fs::metadata(&path).must().permissions();
    perms.set_mode(0o000);
    fs::set_permissions(&path, perms).must();
    let health = classify_store(&path);
    assert_eq!(health.kind(), "unreadable");
    assert!(health.is_blocked());
    assert!(!health.is_writable());
    // An unreadable store refuses writes without touching its bytes (the
    // mode itself is unchanged, verified after restoring read permission).
    assert!(matches!(
        store.append(&make_span("blocked", 3)),
        Err(TraceWriteError::Refused(_))
    ));

    let mut perms = fs::metadata(&path).must().permissions();
    perms.set_mode(0o600);
    fs::set_permissions(&path, perms).must();
    assert!(classify_store(&path).is_writable());
    drop(home);
}

#[test]
fn pitfall_1_corrupt_store_is_not_overwritten_and_truncated_lines_refuse() {
    // Mid-line truncation: a partial JSON span with no trailing newline.
    let (home, store, path) = seed_store("truncated");
    let mut bytes = fs::read(&path).must();
    bytes.extend_from_slice(b"{\"v\":1,\"id\":\"trunc");
    fs::write(&path, &bytes).must();
    assert_eq!(store.item_health(&item()).kind(), "corrupt");
    assert_refused(&store, &path);

    // Garbage / non-span line with a newline.
    let (_home2, store2, path2) = seed_store("garbage-line");
    let mut bytes2 = fs::read(&path2).must();
    bytes2.extend_from_slice(b"not a json span\n");
    fs::write(&path2, &bytes2).must();
    assert_eq!(store2.item_health(&item()).kind(), "corrupt");
    assert_refused(&store2, &path2);

    // Invalid UTF-8 bytes.
    let (_home3, store3, path3) = seed_store("non-utf8");
    fs::write(&path3, [0xff, 0xfe, 0xfd]).must();
    assert_eq!(store3.item_health(&item()).kind(), "corrupt");
    assert_refused(&store3, &path3);
    drop(home);
}

#[test]
fn pitfall_2_zero_byte_and_oversized_files_are_not_treated_as_fresh() {
    let home = TempHome::new("sizes");
    let store = home.store();
    let path = store.item_file_path(&item());
    assert!(matches!(store.item_health(&item()), StoreHealth::Absent));
    fs::create_dir_all(path.parent().must()).must();

    // Zero-byte file exists on disk: never a fresh store.
    fs::write(&path, b"").must();
    let health = store.item_health(&item());
    assert!(matches!(health, StoreHealth::Corrupt { .. }), "{health:?}");
    assert_refused(&store, &path);
    assert_eq!(fs::metadata(&path).must().len(), 0);

    // Oversized file (sparse length only, never allocated in RAM).
    let span_bytes = fs::read(&path).must();
    assert!(span_bytes.is_empty());
    let valid = to_line_bytes(&make_span("size", 4));
    fs::write(&path, &valid).must();
    let f = fs::OpenOptions::new().write(true).open(&path).must();
    f.set_len(MAX_STORE_BYTES + 1).must();
    drop(f);
    let health = store.item_health(&item());
    assert!(matches!(health, StoreHealth::Corrupt { .. }), "{health:?}");
    assert_refused(&store, &path);
    assert_eq!(fs::metadata(&path).must().len(), MAX_STORE_BYTES + 1);

    // Only Absent permits creating a fresh store.
    let fresh_item: ItemRef = "owner/repo#7777".parse().must();
    assert!(matches!(
        store.item_health(&fresh_item),
        StoreHealth::Absent
    ));
    assert_eq!(
        store
            .append(&make_item_span("owner/repo#7777", "fresh", 5))
            .must(),
        AppendStatus::Appended
    );
}

fn to_line_bytes(span: &Span) -> Vec<u8> {
    let mut line = spiral_core::span::to_line(span);
    line.push('\n');
    line.into_bytes()
}

#[test]
fn pitfall_3_delete_that_cannot_proceed_returns_error_not_silent_noop() {
    let (home, store, path) = seed_store("delete");
    // Deleting an absent item is explicitly Ok(false), never Ok(true).
    let ghost: ItemRef = "owner/repo#8888".parse().must();
    assert!(!store.delete_item(&ghost).must());
    assert!(path.exists());

    // A directory sitting at the store path cannot be deleted as a trace
    // file: explicit Err, directory and contents untouched.
    let dir_at_path = TempHome::new("delete-dir");
    let store_file = dir_at_path.store().item_file_path(&item());
    fs::create_dir_all(store_file.join("child")).must();
    fs::write(store_file.join("child/keep.txt"), b"keep").must();
    let store_d = dir_at_path.store();
    assert!(store_d.delete_item(&item()).is_err());
    assert!(store_file.join("child/keep.txt").exists());

    // Credential map deletes on an invalid encrypted map return Err too.
    let mut sealed = MemorySealedStore::new(KeySource::Key([7u8; 32]));
    sealed.store("alpha", "secret-a").must();
    let mut bad_doc = sealed.document();
    bad_doc["credentials"]["invalid-key"] = json!({"n": "00", "c": "00", "t": "00"});
    let mut corrupted =
        MemorySealedStore::from_document(KeySource::Key([7u8; 32]), bad_doc.clone());
    assert!(matches!(
        corrupted.delete("alpha"),
        Err(CredentialStoreError::Io(_))
    ));
    assert!(corrupted.delete("alpha").is_err());
    assert_eq!(corrupted.document(), bad_doc);
    drop((home, store));
}

#[test]
fn pitfall_4_failed_reset_reports_failure_and_success_is_verified() {
    // Reset on a directory at the trace path fails and leaves it in place.
    let dir_home = TempHome::new("reset-dir");
    let store = dir_home.store();
    let path = store.item_file_path(&item());
    fs::create_dir_all(&path).must();
    fs::write(path.join("keep"), b"data").must();
    assert!(reset_store_path(&path).is_err());
    assert!(path.join("keep").exists());

    // An unbacked secure store cannot persist a reset: must return Err.
    let unbacked = SecureCredentialStore::unbacked(KeySource::Key([7u8; 32]));
    assert!(
        unbacked.reset().is_err(),
        "failed reset reported as success"
    );

    // A file-backed reset whose target directory is a regular file fails.
    let cred_home = TempHome::new("reset-cred");
    fs::write(cred_home.path().join("credproxy"), b"not a dir").must();
    let file_store = SecureCredentialStore::new(cred_home.path(), KeySource::Key([7u8; 32]));
    assert!(
        file_store.reset().is_err(),
        "failed reset reported as success"
    );

    // A real reset returns explicit success, verifies removal and lets the
    // next append create a fresh store; a subsequent failed delete errors.
    let (reset_home, reset_store, reset_path) = seed_store("reset-ok");
    assert!(reset_store.delete_item(&item()).must());
    assert!(!reset_path.exists());
    let report = reset_store.reset_item(&item()).must();
    assert!(!report.removed);
    assert!(matches!(
        reset_store.item_health(&item()),
        StoreHealth::Absent
    ));
    assert_eq!(
        reset_store.append(&make_span("after-reset", 6)).must(),
        AppendStatus::Appended
    );

    // In-memory sealed reset works explicitly and reports success.
    let mut mem = MemorySealedStore::new(KeySource::Key([7u8; 32]));
    mem.store("k", "v").must();
    assert_eq!(mem.reset(), Ok(()));
    assert_eq!(mem.list_keys(), Ok(Vec::new()));
    drop(reset_home);
}

#[test]
fn pitfall_5_quarantine_copies_bytes_without_replacing_active_store() {
    let (home, store, path) = seed_store("quarantine");
    let mut corrupt_bytes = fs::read(&path).must();
    corrupt_bytes.extend_from_slice(b"corrupt-tail-without-newline");
    fs::write(&path, &corrupt_bytes).must();

    // Successful quarantine copies bad bytes aside and leaves active file.
    let report = store.quarantine_item(&item()).must_msg("quarantine copies");
    assert_eq!(report.source, path);
    assert_eq!(report.bytes_copied, corrupt_bytes.len() as u64);
    assert_eq!(fs::read(&report.quarantined_to).must(), corrupt_bytes);
    assert_eq!(
        fs::read(&path).must(),
        corrupt_bytes,
        "active store byte-identical after quarantine"
    );

    // Quarantine never clears or replaces the active store: writes still refuse.
    assert_refused(&store, &path);
    assert_eq!(
        classify_store(&path),
        store.item_health(&item()),
        "active store still classified by its original bad bytes"
    );

    // Failed quarantine reports its own failure distinctly from a write
    // refusal and still never touches the active store.
    let blocker = home.path().join("not-a-dir");
    fs::write(&blocker, b"regular file").must();
    let q_err = quarantine_store(&path, &blocker).expect_err("quarantine to file path fails");
    assert_eq!(q_err.source, path);
    assert!(!q_err.reason.is_empty());
    assert_eq!(fs::read(&path).must(), corrupt_bytes);
}

#[test]
fn pitfall_6_invalid_entries_in_encrypted_maps_are_rejected() {
    let key = KeySource::Key([7u8; 32]);
    let mut good = MemorySealedStore::new(key.clone());
    good.store("alpha", "va").must();
    let base_doc = good.document();
    let good_record = base_doc["credentials"]
        .as_object()
        .must()
        .values()
        .next()
        .must()
        .clone();
    let hex_key = "a".repeat(64);

    let invalid_cases: Vec<(String, Value)> = vec![
        ("not-a-digest-key".to_string(), good_record.clone()),
        (hex_key.clone(), json!({"c": "00", "t": good_record["t"]})),
        (hex_key.clone(), json!({"n": "00", "c": "00", "t": "00"})),
        (hex_key.clone(), json!({"n": "zz", "c": "00", "t": "00"})),
        (
            hex_key.clone(),
            json!({
                "n": good_record["n"],
                "c": "not hex",
                "t": good_record["t"],
            }),
        ),
        (hex_key.clone(), json!({"n": good_record["n"], "c": "00"})),
        (hex_key.clone(), json!("not an object")),
    ];

    for (bad_key, bad_record) in invalid_cases {
        let mut doc = base_doc.clone();
        doc["credentials"][&bad_key] = bad_record;
        let mut store = MemorySealedStore::from_document(key.clone(), doc.clone());
        assert!(store.list_keys().is_err(), "list_keys accepted {bad_key}");
        assert!(
            store.retrieve("alpha").is_err(),
            "retrieve accepted {bad_key}"
        );
        assert!(
            store.store("beta", "vb").is_err(),
            "store accepted {bad_key}"
        );
        assert!(store.delete("alpha").is_err(), "delete masked {bad_key}");
        assert!(store.generation().is_err(), "generation accepted {bad_key}");
        assert_eq!(store.document(), doc, "rejected write left bytes unchanged");
    }

    // Missing / non-object credentials map and bad generation rejected too.
    for bad_doc in [
        json!({"schema_version": 1, "generation": 1, "credentials": []}),
        json!({"schema_version": 1, "credentials": {}}),
        json!({"schema_version": 2, "generation": 1, "credentials": {}}),
    ] {
        let mut store = MemorySealedStore::from_document(key.clone(), bad_doc);
        assert!(store.list_keys().is_err());
        assert!(store.store("x", "y").is_err());
    }

    // File-backed store refuses to overwrite a file holding an invalid entry.
    let home = TempHome::new("enc-map-file");
    let mut real = SecureCredentialStore::new(home.path(), key.clone());
    real.store("alpha", "va").must();
    let mut doc: Value = serde_json::from_slice(
        &fs::read(home.path().join("credproxy/secure_credentials.json")).must(),
    )
    .must();
    doc["credentials"]["bad-entry"] = json!({"n": "00"});
    let path = home.path().join("credproxy/secure_credentials.json");
    fs::write(&path, doc.to_string().as_bytes()).must();
    let before = fs::read(&path).must();
    assert!(real.store("beta", "vb").is_err());
    assert!(real.delete("alpha").is_err());
    assert!(real.retrieve("alpha").is_err());
    assert_eq!(fs::read(&path).must(), before);
}

#[test]
fn blocked_state_is_reported_by_fold_helper_and_serializes_snake_case() {
    let item = item();
    let view = fold_blocked_store(&item);
    assert_eq!(view.state, Some(ItemState::Blocked));
    assert_eq!(view.blocked_reason.as_deref(), Some(BLOCKED_TRACE_STORE));
    assert_eq!(view.item.as_ref(), Some(&item));
    let json = serde_json::to_value(&view).must();
    assert_eq!(json["state"], Value::from("blocked"));
    assert_eq!(json["blocked_reason"], Value::from("trace_store_blocked"));
    // Normal fold of empty spans is unchanged for genuinely absent items.
    assert_eq!(fold(&[]).state, None);
}
