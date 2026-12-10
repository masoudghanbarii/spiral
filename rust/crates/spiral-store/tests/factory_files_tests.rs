//! spiral_store::factory_files — loading `factory/` from a checkout
//! (issue #15, ADR-0001 D9): the committed files load and validate, every
//! regular file under `factory/` takes part in the version (recursively,
//! `/`-separated relative paths), and every problem is reported together.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use spiral_core::factory::factory_version;
use spiral_store::factory_files::load_factory;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path, cleaned up between tests by the OS temp dir
/// conventions (no cross-test shared state; each test has its own).
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-factory-files-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ))
}

/// The committed checkout: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

#[test]
fn the_committed_factory_files_load_and_validate() {
    let (factory, invariants, version) =
        load_factory(&repo_root()).expect("the committed factory definition loads");

    // The version is exactly the factory_version of the files on disk.
    let mut files = Vec::new();
    collect(
        &repo_root().join("factory"),
        &repo_root().join("factory"),
        &mut files,
    );
    assert_eq!(version, factory_version(&files));
    assert_eq!(version.len(), 12);

    // And the parsed pair is the committed factory (A D10 spot check).
    assert_eq!(factory.modes.verify, spiral_core::factory::Mode::On);
    assert_eq!(factory.trusted_authors, vec!["masoudghanbarii"]);
    assert_eq!(invariants.ceilings.run_minutes, 60);
}

/// Every regular file under `dir`, as `(path relative to `base`)`
/// pairs — the same walk the loader does, written independently.
fn collect(dir: &Path, base: &Path, files: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).expect("dir").flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, base, files);
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base)
                .expect("under base")
                .to_string_lossy()
                .replace('\\', "/");
            files.push((rel, fs::read_to_string(&path).expect("content")));
        }
    }
}

#[test]
fn a_missing_factory_directory_is_one_clear_error() {
    let root = temp_dir("nowhere");
    let err = load_factory(&root).expect_err("no factory/ here");
    assert_eq!(err.errors.len(), 1);
    assert!(err.errors[0].contains("factory/ is missing"), "{err:?}");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_missing_toml_file_is_reported_by_name() {
    let root = temp_dir("missing-invariants");
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir).expect("factory dir");
    fs::write(
        factory_dir.join("factory.toml"),
        fs::read_to_string(repo_root().join("factory/factory.toml")).expect("committed file"),
    )
    .expect("factory.toml");
    let err = load_factory(&root).expect_err("invariants.toml is missing");
    assert!(
        err.errors.iter().any(|e| e.contains("invariants.toml")),
        "{err:?}"
    );
    fs::remove_dir_all(&root).ok();
}

#[test]
fn every_regular_file_participates_in_the_version() {
    let root = temp_dir("extra-files");
    let factory_dir = root.join("factory");
    fs::create_dir_all(factory_dir.join("prompts/nested")).expect("factory tree");
    fs::write(
        factory_dir.join("factory.toml"),
        fs::read_to_string(repo_root().join("factory/factory.toml")).expect("committed file"),
    )
    .expect("factory.toml");
    fs::write(
        factory_dir.join("invariants.toml"),
        fs::read_to_string(repo_root().join("factory/invariants.toml")).expect("committed file"),
    )
    .expect("invariants.toml");
    fs::write(factory_dir.join("prompts/note.md"), "prompt text\n").expect("note");
    fs::write(factory_dir.join("prompts/nested/deep.toml"), "x = 1\n").expect("deep");

    let (_, _, with_extra) = load_factory(&root).expect("loads");
    let mut files = Vec::new();
    collect(&factory_dir, &factory_dir, &mut files);
    assert_eq!(
        with_extra,
        factory_version(&files),
        "nested files are hashed"
    );

    // With the nested file removed, the version changes.
    fs::remove_file(factory_dir.join("prompts/nested/deep.toml")).expect("remove");
    let (_, _, without) = load_factory(&root).expect("loads");
    assert_ne!(
        with_extra, without,
        "a nested file change changes the version"
    );
    fs::remove_dir_all(&root).ok();
}

#[test]
fn problems_are_reported_together() {
    let root = temp_dir("invalid");
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir).expect("factory dir");
    let mut factory_text =
        fs::read_to_string(repo_root().join("factory/factory.toml")).expect("committed file");
    factory_text.push_str("surprise = true\n"); // unknown key
    let invariants_text =
        fs::read_to_string(repo_root().join("factory/invariants.toml")).expect("committed file");

    fs::write(factory_dir.join("factory.toml"), &factory_text).expect("factory.toml");
    fs::write(factory_dir.join("invariants.toml"), &invariants_text).expect("invariants.toml");
    let err = load_factory(&root).expect_err("an unknown key");
    assert!(
        err.errors.iter().any(|e| e.contains("factory.toml")),
        "{err:?}"
    );

    // And a budget above its ceiling reports the validation problem, with
    // no other problem lost.
    let factory_text = factory_text
        .replace("retries_per_item = 3", "retries_per_item = 99")
        .replace("surprise = true\n", "");
    fs::write(factory_dir.join("factory.toml"), &factory_text).expect("factory.toml");
    let err = load_factory(&root).expect_err("a budget above its ceiling");
    assert!(
        err.errors
            .iter()
            .any(|e| e.contains("retries_per_item")
                && e.contains("above the invariants.toml ceiling")),
        "{err:?}"
    );
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_non_regular_entry_is_skipped() {
    let root = temp_dir("skipped");
    let factory_dir = root.join("factory");
    fs::create_dir_all(factory_dir.join("empty")).expect("factory tree");
    fs::write(
        factory_dir.join("factory.toml"),
        fs::read_to_string(repo_root().join("factory/factory.toml")).expect("committed file"),
    )
    .expect("factory.toml");
    fs::write(
        factory_dir.join("invariants.toml"),
        fs::read_to_string(repo_root().join("factory/invariants.toml")).expect("committed file"),
    )
    .expect("invariants.toml");
    // An empty subdirectory is not a regular file; the load succeeds.
    let (_, _, version) = load_factory(&root).expect("an empty dir is skipped");
    assert_eq!(version.len(), 12);
    fs::remove_dir_all(&root).ok();
}
