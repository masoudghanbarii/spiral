//! spiral_store::workspace_files — the working tree reader (issue #231):
//! the whole workspace a run works in, one file at a time, git's index
//! deliberately unconsulted.
//!
//! The delivery playbook's format-check step walks this module's list,
//! and the walk is the point: a filesystem walk sees what is on disk,
//! and an untracked file **is** on disk. Git's index has no vote —
//! issue #231's pitfall where an unformed, untracked file hides beside
//! the tracked tree cannot happen here. Deterministic: sorted path
//! order, so the same directory walks to the same list, and a gate and
//! a test agree on what was checked.
//!
//! File I/O only (ADR-0001 D2): no process spawning, no network.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The directory names the walk never descends into: git's own store,
/// build output and vendored dependency trees. Everything else —
/// hidden directories included — is walked.
pub const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules", ".venv"];

/// The maximum depth the walk descends to, measured from `root`. A
/// pathological tree (a dependency vendoring a dependency) stops here.
pub const MAX_DEPTH: usize = 24;

/// Walk `root` recursively and return every regular file, as a path
/// relative to `root`, in sorted order — untracked files included,
/// [`SKIPPED_DIRS`] never descended and symlinks never followed (a
/// symlink's target may be anywhere; the walk stays inside the root).
///
/// The list feeds the format-check step: the same tree every time, so
/// the check's answer is about the work, never about the walk.
pub fn walk(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    walk_dir(root, root, 0, &mut files)?;
    files.sort();
    Ok(files)
}

/// The walk's step: read `dir`'s entries and either collect a regular
/// file or descend, never past [`MAX_DEPTH`] and never into
/// [`SKIPPED_DIRS`]. A descendant file's path is relative to `root`.
fn walk_dir(root: &Path, dir: &Path, depth: usize, files: &mut Vec<PathBuf>) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // A directory that vanished between the walk's steps (a build
        // cleaning up behind itself) is not an error: its entries are
        // simply not on disk anymore.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            // One unreadable entry never takes the whole walk down;
            // the tree's readable rest still walks.
            Err(_) => continue,
        };
        let path = entry.path();
        let relative = match path.strip_prefix(root) {
            Ok(relative) => relative.to_path_buf(),
            Err(_) => continue,
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let name = relative
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if SKIPPED_DIRS.contains(&name) {
                continue;
            }
            walk_dir(root, &path, depth + 1, files)?;
        } else if file_type.is_file() {
            files.push(relative);
        }
    }
    Ok(())
}

/// The walk's `.rs` files only — the format check's input (issue
/// #231): everything else keeps its own format opinions.
pub fn rs_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(walk(root)?
        .into_iter()
        .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("rs"))
        .collect())
}
