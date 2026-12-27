//! spiral_exec::format_check's tests (issue #231): fakes only - no
//! test spawns a process (ADR-0001 D2). The format-check step's shape,
//! one pitfall at a time: the walk includes the untracked file
//! (pitfall 3's runtime half), the `.rs` filter keeps the walk's noise
//! out, a violation fails the step, and a formatted tree passes it.

use spiral_exec::format_check::{run, Formatter};
use spiral_store::workspace_files::walk;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp directory: the checkout under test.
fn temp_root(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-format-check-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the root creates");
    dir
}

fn touch(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("the parent creates");
    }
    fs::write(&path, contents).expect("the file writes");
}

/// The recording fake: the real walk runs (the real part of the step),
/// the fake answers with the check's verdicts - and carries what it
/// was handed for the assertions.
#[derive(Clone, Default)]
struct FakeFormatter {
    /// Every file the step handed the formatter, in relative paths.
    checked: Arc<Mutex<Vec<PathBuf>>>,
    /// The files the step must fail on, matched by relative path.
    refusing: Arc<Mutex<Vec<PathBuf>>>,
}

impl Formatter for FakeFormatter {
    fn check(&self, root: &Path, files: &[PathBuf]) -> Result<(), String> {
        let mut checked = self
            .checked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        checked.extend(files.iter().cloned());
        let refusing = self
            .refusing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for refused in refusing {
            if files.contains(&refused) {
                return Err(format!(
                    "the walk's own listing said {} is unformatted",
                    refused.display()
                ));
            }
        }
        let _ = root;
        Ok(())
    }
}

#[test]
fn the_step_hands_the_untracked_file_to_the_formatter() {
    // Pitfall 3 of issue #231, at the step: the walk names the file
    // git has never seen, and the step checks it - untracked is on
    // disk, and an unformatted untracked file is a failing step.
    let root = temp_root("untracked-step");
    touch(&root, "Cargo.toml", "[package]\nname = \"demo\"\n");
    touch(&root, "src/main.rs", "fn main() {}\n");
    touch(&root, "src/invented/untracked.rs", "fn main() {}\n");
    let walk_files = walk(&root).expect("the walk reads");
    assert!(
        walk_files.contains(&PathBuf::from("src/invented/untracked.rs")),
        "the untracked file is walked"
    );

    let formatter = FakeFormatter::default();
    let outcome = run(&root, &formatter);
    assert!(outcome.is_ok(), "a formatted tree passes: {outcome:?}");
    let checked = formatter
        .checked
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(
        *checked,
        vec![
            PathBuf::from("src/invented/untracked.rs"),
            PathBuf::from("src/main.rs"),
        ],
        "the step hands every walked .rs file over - the untracked one included\n{checked:?}"
    );
}

#[test]
fn an_unformatted_file_fails_the_step_with_the_report() {
    let root = temp_root("violation");
    touch(&root, "src/lib.rs", "fn main() {}\n");
    touch(&root, "src/broken.rs", "fn   main() { }\n");
    let formatter = FakeFormatter::default();
    *formatter
        .refusing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = vec![PathBuf::from("src/broken.rs")];

    let outcome = run(&root, &formatter);
    let Err(report) = outcome else {
        panic!("the refusing file fails the step, {outcome:?}")
    };
    assert!(
        report.contains("src/broken.rs"),
        "the report names the file: {report}"
    );
}

#[test]
fn a_clean_tree_passes_and_the_non_rs_files_stay_out() {
    let root = temp_root("clean");
    touch(&root, "src/lib.rs", "fn main() {}\n");
    touch(&root, "README.md", "words\n");
    touch(&root, "data/table.csv", "a,b\n");
    let formatter = FakeFormatter::default();
    let outcome = run(&root, &formatter);
    assert!(outcome.is_ok(), "{outcome:?}");
    let checked = formatter
        .checked
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // The walk's non-RS files take part in the walk but not in the
    // check: only `src/lib.rs` went to the formatter.
    assert_eq!(*checked, vec![PathBuf::from("src/lib.rs")], "{checked:?}",);
}
