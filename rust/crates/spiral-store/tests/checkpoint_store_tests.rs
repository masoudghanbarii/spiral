//! Tests for the checkpoint store (issue #160): the round trip, the
//! per-record document layout, the owner-only perms, the unknown
//! schema's fail-closed refusal, and the listing that skips what it
//! does not read. The pause's record is the resume's promise — no
//! field may be lost between save and load.

use spiral_core::checkpoint::{CheckpointRecord, CheckpointRequest, CheckpointStatus};
use spiral_store::checkpoint_store::{CheckpointStore, CheckpointStoreError};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

const ITEM: &str = "masoudghanbarii/spiral#160";

fn tmp_home(tag: &str) -> std::path::PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "spiral-checkpointstore-{}-{}-{}-{}",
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

fn request() -> CheckpointRequest {
    CheckpointRequest {
        question: "Which branch does this land on?".into(),
        position: "after the fold arms".into(),
        timeout_s: Some(3600),
    }
}

fn record(token: &str) -> CheckpointRecord {
    CheckpointRecord::open(
        &item(),
        7,
        token.into(),
        &request(),
        "2026-12-10T21:00:00Z",
        Some("spiral-run-7".into()),
        Some(("2026-12-10T22:00:00Z".into(), 1_000.0)),
    )
}

// ------------------------------------------------------ the round trip

/// Save and load: every field the pause wrote the resume reads back —
/// the token, the item, the run, the question, the position, the
/// worktree, both deadline halves, the status, the stamps.
#[test]
fn a_record_survives_the_save_and_load_whole() {
    let home = tmp_home("roundtrip");
    let store = CheckpointStore::open(&home).expect("the store opens");
    let record = record("cp-a1");
    store.save(&record).expect("the record saves");

    let read = store
        .load("cp-a1")
        .expect("the load reads")
        .expect("the record exists");
    assert_eq!(read, record);
    assert_eq!(read.status, CheckpointStatus::Open);
    assert_eq!(read.item, ITEM);
    assert_eq!(read.run, 7);
    assert_eq!(read.question, request().question);
    assert_eq!(read.position, request().position);
    assert_eq!(read.worktree.as_deref(), Some("spiral-run-7"));
    assert_eq!(read.deadline.as_deref(), Some("2026-12-10T22:00:00Z"));
    assert_eq!(read.deadline_epoch, Some(1_000.0));
    assert_eq!(read.created_at, "2026-12-10T21:00:00Z");
}

/// A token with no record loads `None` — the unknown token's refusal
/// starts here.
#[test]
fn a_token_with_no_record_loads_none() {
    let home = tmp_home("missing");
    let store = CheckpointStore::open(&home).expect("the store opens");
    let read = store.load("cp-none").expect("the load reads");
    assert_eq!(read, None);
}

/// The resume's rewrite: the same token's record, closed `resumed`
/// with the answer, replaces the open one — and only that one; a
/// second pause's record never moves.
#[test]
fn a_later_save_replaces_the_record_and_only_it() {
    let home = tmp_home("rewrite");
    let store = CheckpointStore::open(&home).expect("the store opens");
    let open = record("cp-b1");
    store.save(&open).expect("the first save");
    let other = record("cp-b2");
    store.save(&other).expect("the second save");

    let mut resumed = open.clone();
    resumed.close(CheckpointStatus::Resumed, Some("the fold arms"), "now1");
    store.save(&resumed).expect("the rewrite");

    let read = store
        .load("cp-b1")
        .expect("the load reads")
        .expect("exists");
    assert_eq!(read.status, CheckpointStatus::Resumed);
    assert_eq!(read.answer.as_deref(), Some("the fold arms"));
    assert_eq!(read.ended_at.as_deref(), Some("now1"));
    // The other record untouched.
    let untouched = store
        .load("cp-b2")
        .expect("the load reads")
        .expect("exists");
    assert_eq!(untouched.status, CheckpointStatus::Open);
    assert_eq!(store.list().expect("the listing").len(), 2);
}

/// The staging file's leftovers never masquerade as records: every
/// staged write left an atomic rename behind, no half document the
/// reader could ever meet.
#[test]
fn a_record_is_never_a_partial_document() {
    let home = tmp_home("atomic");
    let store = CheckpointStore::open(&home).expect("the store opens");
    store.save(&record("cp-c1")).expect("the record saves");
    // The directory carries exactly the record's document — the
    // staging name never survives into the listing.
    let names: Vec<_> = fs::read_dir(home.join("checkpoints"))
        .expect("the listing")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, ["cp-c1.json"]);
}

/// The listing: every record, any order; an empty store lists empty.
#[test]
fn the_listing_names_every_record() {
    let home = tmp_home("listing");
    let store = CheckpointStore::open(&home).expect("the store opens");
    assert_eq!(store.list().expect("the listing"), Vec::new());
    for token in ["cp-d2", "cp-d1", "cp-d3"] {
        store.save(&record(token)).expect("the record saves");
    }
    let tokens: Vec<_> = store
        .list()
        .expect("the listing")
        .into_iter()
        .map(|record| record.token)
        .collect();
    assert_eq!(tokens.len(), 3);
    assert!(tokens.contains(&"cp-d1".to_string()));
    assert!(tokens.contains(&"cp-d2".to_string()));
    assert!(tokens.contains(&"cp-d3".to_string()));
}

// ---------------------------------------------------- the fail-closed

/// A record stamped with an unknown schema is refused — never
/// reinterpreted, never reset: the fail-closed precedent.
#[test]
fn an_unknown_schema_is_refused_fail_closed() {
    let home = tmp_home("schema");
    let store = CheckpointStore::open(&home).expect("the store opens");
    fs::write(
        store.path("cp-e1"),
        r#"{"schema": 99, "token": "cp-e1", "item": "x/y#1", "run": 1,
            "question": "q", "position": "p", "status": "open",
            "created_at": "now"}"#,
    )
    .expect("the foreign record");
    assert_eq!(
        store.load("cp-e1"),
        Err(CheckpointStoreError::Schema(99)),
        "the load refuses, the file stays"
    );
    assert!(store.path("cp-e1").exists(), "the record is never reset");
    // The listing skips it: one honest record at a time.
    let listed = store.list().expect("the listing");
    assert!(listed.is_empty());
}

/// A corrupt document is an I/O error on load and skipped by the
/// listing — the reader never meets a half record as a record.
#[test]
fn a_corrupt_document_reads_an_error_and_skips_the_listing() {
    let home = tmp_home("corrupt");
    let store = CheckpointStore::open(&home).expect("the store opens");
    store.save(&record("cp-f1")).expect("the record saves");
    fs::write(store.path("cp-f2"), "{not json").expect("the corrupt doc");
    assert!(matches!(
        store.load("cp-f2"),
        Err(CheckpointStoreError::Io(_))
    ));
    let listed = store.list().expect("the listing");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].token, "cp-f1");
}

// -------------------------------------------------- the owner-only perms

/// The store's directory is owner-only, the records too (ADR-0001
/// D12): the record names the work item's repository facts.
#[test]
fn the_store_is_owner_only() {
    let home = tmp_home("perms");
    let store = CheckpointStore::open(&home).expect("the store opens");
    store.save(&record("cp-g1")).expect("the record saves");
    let dir_mode = fs::metadata(home.join("checkpoints"))
        .expect("the dir")
        .permissions()
        .mode();
    assert_eq!(dir_mode & 0o777, 0o700, "the directory is owner-only");
    let file_mode = fs::metadata(store.path("cp-g1"))
        .expect("the file")
        .permissions()
        .mode();
    assert_eq!(file_mode & 0o777, 0o600, "the record is owner-only");
}
