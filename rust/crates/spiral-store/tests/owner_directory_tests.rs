//! `spiral_store::owner_directory` - the durable half of the owner
//! identity resolution's regressions (issue #126): the accounts survive
//! a restart, a fresh holder is `Busy` (retryable, never a blocking
//! wait), a foreign schema is fail-closed, duplicates and non-email
//! addresses are refused - and persisted atomic writes carry the
//! envelope the readers expect. No test touches the network.

use spiral_core::owners::{Account, AccountType, Connection, MemberStatus};
use spiral_store::owner_directory::{OwnerDirectory, OwnerStoreError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp home the OS cleans up between runs.
fn temp_home(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-owner-directory-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// One active connected human (the everyday owner).
fn human(id: u64, email: &str) -> Account {
    Account::human(id, email, "Masoud Ghanbari")
}

#[test]
fn an_uninitialized_store_is_an_empty_directory() {
    let store = OwnerDirectory::open(&temp_home("fresh")).expect("the store opens");
    assert_eq!(
        store.accounts().expect("the empty directory reads"),
        Vec::new()
    );
}

#[test]
fn the_accounts_survive_a_restart() {
    let home = temp_home("restart");
    {
        let store = OwnerDirectory::open(&home).expect("the store opens");
        store
            .add(Account {
                id: 1,
                email: "who@example.com".into(),
                display_name: "Who".into(),
                account_type: AccountType::Human,
                member_status: MemberStatus::Active,
                connection: Connection::Connected,
            })
            .expect("the owner joins");
        store
            .add(human(2, "second@example.com"))
            .expect("the second joins");
        // `remove` takes an account out by email and reports it.
        assert!(store.remove("second@example.com").expect("the remove"));
        assert!(!store
            .remove("absent@example.com")
            .expect("the absent remove"));
    }
    // A fresh store over the same home reads only the survivor.
    let store = OwnerDirectory::open(&home).expect("the reopened store");
    let accounts = store.accounts().expect("the accounts read");
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].id, 1);
    assert_eq!(accounts[0].email, "who@example.com");
    assert_eq!(accounts[0].display_name, "Who");
    assert_eq!(accounts[0].account_type, AccountType::Human);
    assert_eq!(accounts[0].member_status, MemberStatus::Active);
    assert_eq!(accounts[0].connection, Connection::Connected);
}

#[test]
fn a_duplicate_email_or_id_is_refused_and_persists_nothing() {
    let store = OwnerDirectory::open(&temp_home("dupes")).expect("the store opens");
    store
        .add(human(7, "who@example.com"))
        .expect("the owner joins");

    let same_email = store.add(human(8, "who@example.com")).unwrap_err();
    assert!(
        matches!(same_email, OwnerStoreError::Refused(_)),
        "got {same_email:?}"
    );
    assert!(same_email
        .to_string()
        .contains("already in the account directory"));

    let same_id = store.add(human(7, "other@example.com")).unwrap_err();
    assert!(
        matches!(same_id, OwnerStoreError::Refused(_)),
        "got {same_id:?}"
    );
    assert_eq!(store.accounts().expect("the directory reads").len(), 1);
}

#[test]
fn a_non_email_address_is_refused_at_the_door() {
    let store = OwnerDirectory::open(&temp_home("non-email")).expect("the store opens");
    let refused = store.add(human(9, "12345")).unwrap_err();
    assert!(
        matches!(refused, OwnerStoreError::Refused(_)),
        "got {refused:?}"
    );
    assert!(refused.to_string().contains("is not an email address"));
    assert_eq!(
        store.accounts().expect("the directory stays empty"),
        Vec::new()
    );
}

#[test]
fn a_foreign_schema_is_fail_closed() {
    let home = temp_home("schema");
    let store = OwnerDirectory::open(&home).expect("the store opens");
    store
        .add(human(3, "who@example.com"))
        .expect("the owner joins");
    // A future build's document lands in the file: this build never
    // reinterprets it, never resets it.
    std::fs::write(
        home.join("owner_directory/accounts.json"),
        r#"{"schema":99,"accounts":[]}"#,
    )
    .expect("the foreign document lands");
    let refusal = store.accounts().unwrap_err();
    assert!(
        matches!(refusal, OwnerStoreError::Schema(99)),
        "got {refusal:?}"
    );
    // Mutations answer the same refusal - never a destructive rewrite.
    assert!(matches!(
        store.add(human(4, "other@example.com")).unwrap_err(),
        OwnerStoreError::Schema(99)
    ));
}

#[test]
fn the_document_carries_the_schema_envelope() {
    let home = temp_home("envelope");
    let store = OwnerDirectory::open(&home).expect("the store opens");
    store
        .add(human(5, "who@example.com"))
        .expect("the owner joins");
    let text = std::fs::read_to_string(home.join("owner_directory/accounts.json"))
        .expect("the file reads");
    let doc: serde_json::Value = serde_json::from_str(&text).expect("the document is JSON");
    assert_eq!(doc["schema"], serde_json::json!(1));
    assert_eq!(
        doc["accounts"][0]["email"],
        serde_json::json!("who@example.com")
    );
    assert_eq!(doc["accounts"][0]["id"], serde_json::json!(5));
}

// ------------------------------------------------------- the row lock

#[test]
fn a_fresh_holder_is_busy_and_retryable_never_blocking() {
    let home = temp_home("busy");
    let store = OwnerDirectory::open(&home).expect("the store opens");
    store
        .add(human(1, "who@example.com"))
        .expect("the owner joins");

    // Another writer holds the flock right now: the mutation answers at
    // once with the retryable refusal, never a blocking wait.
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false) // the lock file's content and length never matter
        .open(home.join("owner_directory/lock"))
        .expect("the holder opens the lock file");
    holder.try_lock().expect("the holder takes the flock");

    let refused = store.add(human(2, "other@example.com")).unwrap_err();
    assert!(
        matches!(refused, OwnerStoreError::Busy(_)),
        "got {refused:?}"
    );
    let removal = store.remove("who@example.com").unwrap_err();
    assert!(
        matches!(removal, OwnerStoreError::Busy(_)),
        "got {removal:?}"
    );

    // The holder releases (its fd closes): the same add simply succeeds.
    drop(holder);
    store
        .add(human(2, "other@example.com"))
        .expect("the second joins");
    assert_eq!(store.accounts().expect("the directory reads").len(), 2);
}
