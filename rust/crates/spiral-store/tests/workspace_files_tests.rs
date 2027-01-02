//! spiral_store::workspace_files - the working tree reader (issue #231):
//! the walk sees what is on disk - untracked files included - skips
//! build and dependency trees, and sorts what it finds.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use spiral_store::workspace_files::{rs_files, walk};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp directory, created; the OS temp-dir conventions clean
/// between runs, and each test has its own.
fn temp_root(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-walk-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the root creates");
    dir
}

fn touch(root: &Path, relative: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("the parent creates");
    }
    fs::write(&path, format!("// {relative}\n")).expect("the file writes");
}

#[test]
fn the_walk_names_untracked_files_the_same_way_tracked_ones_come() {
    // Pitfall 3 of issue #231, at the walk: a file git has never seen
    // (no stage, no commit) is on disk, and the walk names it beside
    // the tracked ones - a same-shaped listing, one tree.
    let root = temp_root("untracked");
    let tracked = root.join("tracked.rs");
    fs::create_dir_all(root.join(".git")).expect("the git dir creates");
    fs::write(&tracked, "// tracked\n").expect("the tracked file writes");
    touch(&root, "untracked.rs");

    let files = walk(&root).expect("the walk reads");
    assert_eq!(
        files,
        vec![PathBuf::from("tracked.rs"), PathBuf::from("untracked.rs"),],
        "the untracked file is on the list, sorted"
    );
}

#[test]
fn the_walk_descends_everything_but_the_trees_it_must_not() {
    let root = temp_root("skips");
    for name in [".git", "target", "node_modules", ".venv"] {
        touch(&root, &format!("{name}/ignored.rs"));
    }
    touch(&root, "src/lib.rs");
    touch(&root, "src/deep/nested/one.rs");
    touch(&root, "docs/notes.md");
    touch(&root, ".factory/cache.dat");

    let files = walk(&root).expect("the walk reads");
    assert_eq!(
        files,
        vec![
            PathBuf::from(".factory/cache.dat"),
            PathBuf::from("docs/notes.md"),
            PathBuf::from("src/deep/nested/one.rs"),
            PathBuf::from("src/lib.rs"),
        ],
        "the skipped trees are out, the hidden dirs stay in, sorted"
    );
}

#[test]
fn the_rs_filter_keeps_the_format_checks_input_only() {
    let root = temp_root("rs");
    touch(&root, "src/lib.rs");
    touch(&root, "src/one.txt");
    touch(&root, "notes.md");

    let files = rs_files(&root).expect("the walk reads");
    assert_eq!(
        files,
        vec![PathBuf::from("src/lib.rs")],
        "only the Rust files stay"
    );
}

#[test]
fn a_missing_root_walks_to_nothing() {
    let absent = std::env::temp_dir().join("spiral-walk-absent-never-made");
    let files = walk(&absent).expect("an absent root is not an error");
    assert!(files.is_empty());
}
