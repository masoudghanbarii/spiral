//! Tests for the retry store (issue #158): the round trip, the
//! per-record document layout, the owner-only perms, the unknown
//! schema's fail-closed refusal, and the listing that skips what it
//! does not read. The pause's record is the retry's promise — no
//! field may be lost between save and load.

use spiral_core::quota::{QuotaExhausted, RetryCheckpoint, RetryStatus};
use spiral_store::retry_store::{RetryStore, RetryStoreError};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

const ITEM: &str = "masoudghanbarii/spiral#158";

fn tmp_home(tag: &str) -> std::path::PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "spiral-retrystore-{}-{}-{}-{}",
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

fn item() -> spiral_core::span::ItemRef {
    ITEM.parse().expect("owner/repo#issue")
}

fn signal() -> QuotaExhausted {
    QuotaExhausted {
        model: "ollama-cloud/glm".into(),
        provider: "ollama-cloud".into(),
        marker: "insufficient_quota",
        reset_hint_seconds: Some(120),
    }
}

fn record(token: &str) -> RetryCheckpoint {
    RetryCheckpoint::open(
        &item(),
        7,
        token.into(),
        1,
        &signal(),
        &["glm:1".into()],
        Some("spiral-run-7".into()),
        None,
        120,
        ("2026-12-10T21:02:00Z".into(), 120.0),
        ("2026-12-10T21:12:00Z".into(), 720.0),
        "2026-12-10T21:00:00Z",
    )
}

// ------------------------------------------------------ the round trip

/// Save and load: every field the pause wrote the resume reads back —
/// the token, the item, the run, the attempt, the model and provider
/// that named the quota, the marker, the tried steps, the worktree,
/// both window halves, the status, the stamps.
#[test]
fn a_record_survives_the_save_and_load_whole() {
    let home = tmp_home("roundtrip");
    let store = RetryStore::open(&home).expect("the store opens");
    let record = record("qr-a1");
    store.save(&record).expect("the record saves");

    let read = store
        .load("qr-a1")
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read, record);
    assert_eq!(read.status, RetryStatus::Open);
    assert_eq!(read.item, ITEM);
    assert_eq!(read.run, 7);
    assert_eq!(read.attempt, 1);
    assert_eq!(read.model, "ollama-cloud/glm");
    assert_eq!(read.provider, "ollama-cloud");
    assert_eq!(read.marker, "insufficient_quota");
    assert_eq!(read.worktree.as_deref(), Some("spiral-run-7"));
    assert_eq!(read.wait_seconds, 120);
    assert_eq!(read.reset_at, "2026-12-10T21:02:00Z");
    assert_eq!(read.reset_at_epoch, 120.0);
    assert_eq!(read.created_at, "2026-12-10T21:00:00Z");
}

/// A token with no record loads `None` — the unknown token's refusal
/// starts here.
#[test]
fn a_token_with_no_record_loads_none() {
    let home = tmp_home("missing");
    let store = RetryStore::open(&home).expect("the store opens");
    let read = store.load("qr-none").expect("the load reads");
    assert_eq!(read, None);
}

/// The resume's rewrite: the same token's record, closed `resumed`,
/// replaces the open one — and only that one; a second pause's
/// record never moves.
#[test]
fn a_later_save_replaces_the_record_and_only_it() {
    let home = tmp_home("rewrite");
    let store = RetryStore::open(&home).expect("the store opens");
    let open = record("qr-b1");
    store.save(&open).expect("the first save");
    let other = record("qr-b2");
    store.save(&other).expect("the second save");

    let mut resumed = open.clone();
    resumed.close(RetryStatus::Resumed, "now1");
    store.save(&resumed).expect("the rewrite");

    let read = store
        .load("qr-b1")
        .expect("the load reads")
        .expect("exists");
    assert_eq!(read.status, RetryStatus::Resumed);
    assert_eq!(read.ended_at.as_deref(), Some("now1"));
    // The other record untouched.
    let untouched = store
        .load("qr-b2")
        .expect("the load reads")
        .expect("exists");
    assert_eq!(untouched.status, RetryStatus::Open);
    assert_eq!(store.list().expect("the listing").len(), 2);
}

/// The staging file's leftovers never masquerade as records: every
/// staged write left an atomic rename behind, no half document the
/// reader could ever meet.
#[test]
fn a_record_is_never_a_partial_document() {
    let home = tmp_home("atomic");
    let store = RetryStore::open(&home).expect("the store opens");
    store.save(&record("qr-c1")).expect("the record saves");
    // The directory carries exactly the record's document — the
    // staging name never survives into the listing.
    let names: Vec<_> = fs::read_dir(home.join("retry"))
        .expect("the listing")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, ["qr-c1.json"]);
}

/// The listing: every record, any order; an empty store lists empty.
#[test]
fn the_listing_names_every_record() {
    let home = tmp_home("listing");
    let store = RetryStore::open(&home).expect("the store opens");
    assert_eq!(store.list().expect("the listing"), Vec::new());
    for token in ["qr-d2", "qr-d1", "qr-d3"] {
        store.save(&record(token)).expect("the record saves");
    }
    let tokens: Vec<_> = store
        .list()
        .expect("the listing")
        .into_iter()
        .map(|record| record.token)
        .collect();
    assert_eq!(tokens.len(), 3);
    assert!(tokens.contains(&"qr-d1".to_string()));
    assert!(tokens.contains(&"qr-d2".to_string()));
    assert!(tokens.contains(&"qr-d3".to_string()));
}

// ---------------------------------------------------- the fail-closed

/// A record stamped with an unknown schema is refused — never
/// reinterpreted, never reset: the fail-closed precedent.
#[test]
fn an_unknown_schema_is_refused_fail_closed() {
    let home = tmp_home("schema");
    let store = RetryStore::open(&home).expect("the store opens");
    // A real record's document, its schema stamp overwritten: every
    // field parses, the stamp alone refuses — the check lives after
    // the read, not instead of it.
    let mut foreign =
        serde_json::to_string_pretty(&record("qr-e1")).expect("the record serialises");
    foreign = foreign.replace("\"schema\": 1", "\"schema\": 99");
    fs::write(store.path("qr-e1"), foreign).expect("the foreign record");
    assert_eq!(
        store.load("qr-e1"),
        Err(RetryStoreError::Schema(99)),
        "the load refuses, the file stays"
    );
    assert!(store.path("qr-e1").exists(), "the record is never reset");
    // The listing skips it: one honest record at a time.
    let listed = store.list().expect("the listing");
    assert!(listed.is_empty());
}

/// A corrupt document is an I/O error on load and skipped by the
/// listing — the reader never meets a half record as a record.
#[test]
fn a_corrupt_document_reads_an_error_and_skips_the_listing() {
    let home = tmp_home("corrupt");
    let store = RetryStore::open(&home).expect("the store opens");
    store.save(&record("qr-f1")).expect("the record saves");
    fs::write(store.path("qr-f2"), "{not json").expect("the corrupt doc");
    assert!(matches!(store.load("qr-f2"), Err(RetryStoreError::Io(_))));
    let listed = store.list().expect("the listing");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].token, "qr-f1");
}

// -------------------------------------------------- the owner-only perms

/// The store's directory is owner-only, the records too (ADR-0001
/// D12): the record names the work item's repository facts.
#[test]
fn the_store_is_owner_only() {
    let home = tmp_home("perms");
    let store = RetryStore::open(&home).expect("the store opens");
    store.save(&record("qr-g1")).expect("the record saves");
    let dir_mode = fs::metadata(home.join("retry"))
        .expect("the dir")
        .permissions()
        .mode();
    assert_eq!(dir_mode & 0o777, 0o700, "the directory is owner-only");
    let file_mode = fs::metadata(store.path("qr-g1"))
        .expect("the file")
        .permissions()
        .mode();
    assert_eq!(file_mode & 0o777, 0o600, "the record is owner-only");
}
