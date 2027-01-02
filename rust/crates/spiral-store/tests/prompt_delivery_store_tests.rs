//! Durable prompt holding store regression tests (issue #6119).

use std::fs;
use std::io;

use spiral_core::prompt_delivery::{HoldingStore, PromptState, RestoreReason};
use spiral_core::span::ItemRef;
use spiral_store::prompt_delivery::{PromptHoldingStore, FILE_NAME};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn item() -> ItemRef {
    ItemRef {
        owner: "o".into(),
        repo: "r".into(),
        issue: 6119,
    }
}

#[test]
fn durable_store_survives_reload_and_only_removes_on_delivery() -> TestResult {
    let tmp = TempDir::new()?;
    let store = PromptHoldingStore::open(tmp.path())?;
    assert_eq!(store.load()?, HoldingStore::default());

    let who = item();
    let note = "Review note with unicode ✨\nand a second line that must survive.\n";
    let mut state = store.load()?;
    state.hold(&who, 1, note, "2027-01-02T10:00:00Z");
    store.save(&state)?;

    let reloaded = PromptHoldingStore::new(tmp.path()).load()?;
    let first = reloaded.held(&who, 1).ok_or("held after reload")?;
    assert_eq!(first.note, note);
    assert_eq!(first.state, PromptState::Pending);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(store.path())?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "holding file is private");
    }

    state.restore(
        &who,
        1,
        RestoreReason::SignInFailure,
        "please run login",
        "2027-01-02T10:00:05Z",
    );
    store.save(&state)?;
    let reloaded = store.load()?;
    let held = reloaded.held(&who, 1).ok_or("restored held")?;
    assert_eq!(held.state, PromptState::Restored);
    assert_eq!(held.reason, Some(RestoreReason::SignInFailure));
    assert_eq!(held.note, note);

    let mut state = reloaded;
    state.hold(&who, 2, "second", "2027-01-02T10:00:06Z");
    store.save(&state)?;
    state.confirm(&who, 2, 777, "2027-01-02T10:00:10Z");
    store.save(&state)?;
    let reloaded = store.load()?;
    assert!(reloaded.held(&who, 2).is_none());
    let rec2 = reloaded.record(&who, 2).ok_or("delivered receipt")?;
    assert_eq!(rec2.state, PromptState::Delivered);
    assert!(reloaded.held(&who, 1).is_some());

    let leftovers: Vec<String> = fs::read_dir(tmp.path())?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name != FILE_NAME)
        .collect();
    assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");
    Ok(())
}

#[test]
fn corrupt_holding_file_fails_loudly_instead_of_wiping_notes() -> TestResult {
    let tmp = TempDir::new()?;
    let store = PromptHoldingStore::open(tmp.path())?;
    let broken = b"{not valid json - operator note was here";
    fs::write(store.path(), broken)?;

    let err = store
        .load()
        .expect_err("corrupt file must not read as empty");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(store.path())?, broken);
    Ok(())
}
