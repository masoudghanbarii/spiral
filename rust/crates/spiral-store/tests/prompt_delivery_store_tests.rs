//! Durable prompt holding store regression tests (issue #6119).

use std::fs;
use std::io;

use spiral_core::prompt_delivery::{HoldingStore, PromptState, RestoreReason};
use spiral_core::span::ItemRef;
use spiral_store::prompt_delivery::{PromptHoldingStore, FILE_NAME};
use tempfile::TempDir;

fn item() -> ItemRef {
    ItemRef {
        owner: "o".into(),
        repo: "r".into(),
        issue: 6119,
    }
}

#[test]
fn durable_store_survives_reload_and_only_removes_on_delivery() {
    let tmp = TempDir::new().unwrap();
    let store = PromptHoldingStore::open(tmp.path()).unwrap();
    assert_eq!(store.load().unwrap(), HoldingStore::default());

    let who = item();
    let note = "Review note with unicode ✨\nand a second line that must survive.\n";
    let mut state = store.load().unwrap();
    state.hold(&who, 1, note, "2027-01-02T10:00:00Z");
    store.save(&state).unwrap();

    // A brand-new handle (fresh process equivalent) reads the exact note.
    let reloaded = PromptHoldingStore::new(tmp.path()).load().unwrap();
    assert_eq!(reloaded.held(&who, 1).unwrap().note, note);
    assert_eq!(reloaded.held(&who, 1).unwrap().state, PromptState::Pending);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "holding file is private");
    }

    // Restore keeps it in the holding area with its reason and detail.
    state.restore(
        &who,
        1,
        RestoreReason::SignInFailure,
        "please run login",
        "2027-01-02T10:00:05Z",
    );
    store.save(&state).unwrap();
    let reloaded = store.load().unwrap();
    let held = reloaded.held(&who, 1).unwrap();
    assert_eq!(held.state, PromptState::Restored);
    assert_eq!(held.reason, Some(RestoreReason::SignInFailure));
    assert_eq!(held.note, note);

    // Delivery removes from holding area and persists that fact.
    let mut state = reloaded;
    state.hold(&who, 2, "second", "2027-01-02T10:00:06Z");
    store.save(&state).unwrap();
    state.confirm(&who, 2, 777, "2027-01-02T10:00:10Z");
    store.save(&state).unwrap();
    let reloaded = store.load().unwrap();
    assert!(reloaded.held(&who, 2).is_none());
    assert_eq!(
        reloaded.record(&who, 2).unwrap().state,
        PromptState::Delivered
    );
    assert!(
        reloaded.held(&who, 1).is_some(),
        "other item attempt still held"
    );

    // No stray temp files left behind by atomic writes.
    let leftovers: Vec<String> = fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name != FILE_NAME)
        .collect();
    assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");
}

#[test]
fn corrupt_holding_file_fails_loudly_instead_of_wiping_notes() {
    let tmp = TempDir::new().unwrap();
    let store = PromptHoldingStore::open(tmp.path()).unwrap();
    let broken = b"{not valid json - operator note was here";
    fs::write(store.path(), broken).unwrap();

    let err = store
        .load()
        .expect_err("corrupt file must not read as empty");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        fs::read(store.path()).unwrap(),
        broken,
        "corrupt bytes never overwritten"
    );
}
