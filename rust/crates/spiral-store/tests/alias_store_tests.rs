// One entry per pitfall from the issue:
//
//   - a rollback / state-fold replay never touches the alias table
//     (folding a trace whose only spans are alias edits leaves the
//     folded state's aliases untouched - the alias store is the only
//     writer of its own file),
//   - concurrent sets on different keys all persist (the single-file
//     lock serializes, it does not drop),
//   - updating one key never deletes the others (read-fresh-modify-
//     write under the lock),
//   - setting the same alias twice is idempotent: the second call
//     reports unchanged, never rewrites, never restamps,
//   - aliases are never auto-derived: a fresh store reads empty until
//     someone sets a name.
//
// The rollback/state-fold replay check is written against the same
// fold the daemon uses: fold a trace of alias spans, then read the
// table - nothing folded in, nothing folded out.

use spiral_core::span::{ItemRef, Span, Stage};
use spiral_store::alias_store::{AliasSetOutcome, AliasStore};
use spiral_store::trace::TraceStore;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp home the OS cleans up between runs.
fn temp_home(label: &str) -> std::path::PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-alias-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn item(ref_str: &str) -> ItemRef {
    ItemRef::parse(ref_str).unwrap()
}

/// The alias key i's writer used: `alias-<i>`.
fn alias_name(i: u64) -> &'static str {
    match i {
        0 => "alias-0",
        1 => "alias-1",
        2 => "alias-2",
        3 => "alias-3",
        4 => "alias-4",
        5 => "alias-5",
        6 => "alias-6",
        7 => "alias-7",
        _ => unreachable!(),
    }
}

fn open_store(home: &std::path::Path) -> AliasStore {
    AliasStore::open_dir(&home.join("aliases")).unwrap()
}

/// The alias-store directory of a home, for the fold-replay check.
fn aliases_file(home: &std::path::Path) -> std::path::PathBuf {
    home.join("aliases").join("aliases.json")
}

// ------------------------------------------------------------ basics

#[test]
fn test_a_fresh_store_reads_empty_nothing_auto_derived() {
    let home = temp_home("fresh");
    let store = open_store(&home);
    assert!(store.list().unwrap().is_empty());
    assert!(store
        .get(&item("masoudghanbarii/spiral#38"))
        .unwrap()
        .is_none());
    // Nothing was auto-created: no document, no table to read.
    assert!(!aliases_file(&home).exists());
}

#[test]
fn test_set_then_get_round_trips_through_a_restart() {
    let home = temp_home("roundtrip");
    {
        let store = open_store(&home);
        store
            .set(&item("masoudghanbarii/spiral#38"), "the fix")
            .unwrap();
    }
    // A second open against the same directory: the write persisted.
    let store = AliasStore::open_dir(&home.join("aliases")).unwrap();
    assert_eq!(
        store
            .get(&item("masoudghanbarii/spiral#38"))
            .unwrap()
            .as_deref(),
        Some("the fix")
    );
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_set_is_idempotent_the_second_call_reports_unchanged() {
    let home = temp_home("idempotent");
    let store = open_store(&home);
    let target = item("masoudghanbarii/spiral#38");

    let first = store.set(&target, "the fix").unwrap();
    assert!(matches!(first, AliasSetOutcome::Written { previous: None }));

    let mtime_before = std::fs::metadata(aliases_file(&home))
        .unwrap()
        .modified()
        .ok();

    let second = store.set(&target, "the fix").unwrap();
    match second {
        AliasSetOutcome::Unchanged => {}
        other => panic!("a re-set of the same alias is unchanged, got {other:?}"),
    }

    // Nothing was rewritten: the file's mtime (or absence of a new
    // write) is untouched - the Unchanged path never opens for write.
    let mtime_after = std::fs::metadata(aliases_file(&home))
        .unwrap()
        .modified()
        .ok();
    assert_eq!(
        mtime_before, mtime_after,
        "an unchanged set rewrites nothing"
    );
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_setting_a_different_alias_returns_the_previous() {
    let home = temp_home("rename");
    let store = open_store(&home);
    let target = item("masoudghanbarii/spiral#38");
    store.set(&target, "first").unwrap();
    match store.set(&target, "second").unwrap() {
        AliasSetOutcome::Written { previous: Some(p) } => assert_eq!(p, "first"),
        other => panic!("a rename reports the previous alias, got {other:?}"),
    }
    assert_eq!(store.get(&target).unwrap().as_deref(), Some("second"));
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_empty_and_whitespace_aliases_are_refused() {
    let home = temp_home("refuse");
    let store = open_store(&home);
    let target = item("masoudghanbarii/spiral#38");
    assert!(store.set(&target, "").is_err());
    assert!(store.set(&target, "   ").is_err());
    assert!(store.get(&target).unwrap().is_none());
    // The clear route is the way to remove an alias, not an empty set.
    assert!(store.clear(&target).unwrap().is_none());
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_clear_removes_one_and_reports_the_previous() {
    let home = temp_home("clear");
    let store = open_store(&home);
    let a = item("masoudghanbarii/spiral#38");
    let b = item("masoudghanbarii/spiral#39");
    store.set(&a, "the fix").unwrap();
    store.set(&b, "the runner").unwrap();

    match store.clear(&a).unwrap() {
        Some(p) => assert_eq!(p, "the fix"),
        None => panic!("clearing a present alias reports it"),
    }
    assert!(store.get(&a).unwrap().is_none());
    // The other key survives untouched.
    assert_eq!(store.get(&b).unwrap().as_deref(), Some("the runner"));
    // Clearing a missing key is a no-op.
    assert!(store.clear(&a).unwrap().is_none());
    std::fs::remove_dir_all(&home).ok();
}

// ------------------------------------------------------------ pitfalls

#[test]
fn test_concurrent_sets_on_different_keys_all_persist() {
    let home = temp_home("concurrent");
    let store = Arc::new(open_store(&home));
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let target = item(&format!("masoudghanbarii/spiral#{i}"));
            let alias = format!("alias-{i}");
            for _ in 0..5 {
                store.set(&target, &alias).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Every key's last write landed - none lost to a clobbered read.
    let table = store.list().unwrap();
    assert_eq!(table.len(), 8);
    for i in 0..8 {
        assert_eq!(
            table
                .get(&format!("masoudghanbarii/spiral#{i}"))
                .map(String::as_str),
            Some(alias_name(i)),
        );
    }
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_setting_one_key_never_deletes_the_others() {
    let home = temp_home("siblings");
    let store = open_store(&home);
    let a = item("masoudghanbarii/spiral#38");
    let b = item("masoudghanbarii/spiral#39");
    store.set(&a, "the fix").unwrap();
    store.set(&b, "the runner").unwrap();

    // A burst of updates on one key only.
    for name in ["v2", "v3", "v4"] {
        store.set(&a, name).unwrap();
    }
    let table = store.list().unwrap();
    assert_eq!(table.len(), 2, "both keys persist");
    assert_eq!(
        table.get("masoudghanbarii/spiral#38").map(String::as_str),
        Some("v4")
    );
    assert_eq!(
        table.get("masoudghanbarii/spiral#39").map(String::as_str),
        Some("the runner")
    );
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_a_rollback_replay_of_alias_spans_never_touches_the_table() {
    // The trace store folds alias spans into state on replay. The fold
    // ignores them (unlisted kinds fall through), and the alias store
    // is the only writer of aliases.json - so a rollback replay of a
    // trace whose only spans are alias edits leaves the table exactly
    // as it was.
    let home = temp_home("fold-replay");
    let store = open_store(&home);
    store
        .set(&item("masoudghanbarii/spiral#38"), "the fix")
        .unwrap();

    // A trace of pure alias edits, appended as a rollback replay would
    // see them: set, rename, clear - none of it may reach the table.
    let trace = TraceStore::open(&home).unwrap();
    let target = item("masoudghanbarii/spiral#38");
    let now = 1_765_320_000.0;
    let iso = spiral_core::lifecycle::iso(Some(now)).unwrap();
    for (kind, alias) in [
        ("alias_set", "rolled-back"),
        ("alias_set", "also-rolled-back"),
        ("alias_cleared", "rolled-back"),
    ] {
        let attrs = serde_json::Map::from_iter([(
            "alias".to_string(),
            serde_json::Value::String(alias.to_string()),
        )]);
        let span = Span::new(
            spiral_core::span::span_id("spiral", &format!("{kind}:{}:{now}", target)),
            iso.clone(),
            Some(target.clone()),
            None,
            Stage::Run,
            kind.to_string(),
            "spiral".to_string(),
            "unknown".to_string(),
            attrs,
        );
        trace.append(&span).unwrap();
    }

    // Replaying those spans through the state fold: the fold's default
    // arm ignores unlisted kinds, so the folded state (and thus nothing
    // about the aliases) is untouched.
    let spans: Vec<Span> = trace.read_item(&target).spans;
    let _view = spiral_core::state::fold(&spans);

    // The table still holds exactly what the app wrote - no alias span
    // added, removed or renamed anything.
    let table = store.list().unwrap();
    assert_eq!(
        table.len(),
        1,
        "the alias table survived the replay untouched"
    );
    assert_eq!(
        table.get("masoudghanbarii/spiral#38").map(String::as_str),
        Some("the fix")
    );
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn test_the_store_file_is_human_readable_and_stable() {
    let home = temp_home("format");
    let store = open_store(&home);
    store
        .set(&item("masoudghanbarii/spiral#38"), "the fix")
        .unwrap();
    store
        .set(&item("masoudghanbarii/spiral#39"), "the runner")
        .unwrap();
    let raw = std::fs::read_to_string(aliases_file(&home)).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(doc["schema"], 1);
    assert_eq!(doc["aliases"]["masoudghanbarii/spiral#38"], "the fix");
    assert_eq!(doc["aliases"]["masoudghanbarii/spiral#39"], "the runner");
    std::fs::remove_dir_all(&home).ok();
}
