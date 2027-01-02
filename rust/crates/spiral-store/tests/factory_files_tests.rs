//! spiral_store::factory_files - loading `factory/` from a checkout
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
    let dir = std::env::temp_dir().join(format!(
        "spiral-factory-files-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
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
/// pairs - the same walk the loader does, written independently.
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

// ------------------------------------------------------- skills (issue #153)

use spiral_store::factory_files::{load_principles, load_skills, load_skillset};

#[test]
fn the_committed_skill_and_principle_registries_load() {
    let skills = load_skills(&repo_root()).expect("the committed skills load");
    let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
    assert!(names.contains(&"plan-feature"));
    assert!(names.contains(&"code-review"));
    assert!(names.contains(&"self-improvement"));

    let principles = load_principles(&repo_root()).expect("the committed principles load");
    assert!(principles.len() >= 3, "at least three principles");

    let skillset = load_skillset(&repo_root()).expect("the two registries load together");
    assert_eq!(skillset.skills.len(), skills.len());
    assert_eq!(skillset.principles.len(), principles.len());
}

#[test]
fn a_root_without_the_registry_directories_loads_an_empty_registry() {
    let root = temp_dir("no-registries");
    fs::create_dir_all(root.join("factory")).expect("factory dir");
    let skills = load_skills(&root).expect("a missing skills/ is no files");
    let principles = load_principles(&root).expect("a missing principles/ is no files");
    assert!(skills.is_empty());
    assert!(principles.is_empty());
    let skillset = load_skillset(&root).expect("both absent load empty");
    assert!(skillset.skills.is_empty() && skillset.principles.is_empty());
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_bad_skill_file_fails_the_load_naming_the_file() {
    let root = temp_dir("bad-skill");
    let skills_dir = root.join("factory/skills");
    fs::create_dir_all(&skills_dir).expect("skills dir");
    fs::write(
        skills_dir.join("unbounded.toml"),
        r#"
schema = 1
name = "unbounded"
version = 1
priority = 5
description = "No stop rules anywhere."
[[selection]]
label = "anything"
"#,
    )
    .expect("skill file");
    let err = load_skills(&root).expect_err("a skill without stop rules");
    assert_eq!(err.errors.len(), 1);
    assert!(
        err.errors[0].starts_with("skills/unbounded.toml"),
        "{err:?}"
    );
    assert!(err.errors[0].contains("stop rules are empty"), "{err:?}");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn two_skills_sharing_a_name_fail_the_load_together() {
    let root = temp_dir("dup-skills");
    let skills_dir = root.join("factory/skills");
    fs::create_dir_all(&skills_dir).expect("skills dir");
    fs::write(
        skills_dir.join("one.toml"),
        r#"
schema = 1
name = "same-name"
version = 1
priority = 5
description = "The first twin."
[[selection]]
label = "anything"
[[stop_rules]]
runs_reached = 1
"#,
    )
    .expect("one");
    fs::write(
        skills_dir.join("two.toml"),
        r#"
schema = 1
name = "same-name"
version = 2
priority = 6
description = "The second twin."
[[selection]]
label = "anything-else"
[[stop_rules]]
runs_reached = 2
"#,
    )
    .expect("two");
    let err = load_skills(&root).expect_err("duplicate names");
    assert_eq!(err.errors.len(), 1);
    assert!(err.errors[0].contains("duplicate skill name"), "{err:?}");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_bad_principle_file_fails_the_load_naming_the_file() {
    let root = temp_dir("bad-principle");
    let dir = root.join("factory/principles");
    fs::create_dir_all(&dir).expect("principles dir");
    fs::write(
        dir.join("conflated.toml"),
        r#"
schema = 1
id = "p-900"
version = 1
statement = "A principle carrying skill machinery."
[[selection]]
label = "anything"
"#,
    )
    .expect("conflated file");
    let err = load_principles(&root).expect_err("unknown selection key in a principle");
    assert_eq!(err.errors.len(), 1);
    assert!(
        err.errors[0].starts_with("principles/conflated.toml"),
        "{err:?}"
    );
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_non_toml_file_in_a_registry_directory_is_ignored() {
    let root = temp_dir("readme-ignored");
    let skills_dir = root.join("factory/skills");
    let principles_dir = root.join("factory/principles");
    fs::create_dir_all(&skills_dir).expect("dirs");
    fs::create_dir_all(&principles_dir).expect("dirs");
    fs::write(skills_dir.join("README.md"), "no skills yet").expect("readme");
    let skills = load_skills(&root).expect("only .toml files participate");
    assert!(skills.is_empty());
    fs::remove_dir_all(&root).ok();
}
