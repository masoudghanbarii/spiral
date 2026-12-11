//! spiral-app::discover — what the onboarding flow's Shell and Project
//! screens (design system D6, issue #50) wait on: the shells read from
//! `/etc/shells` plus the operator's `$SHELL`, and the repos found under
//! the home folder. Both sides run on the app's reader thread
//! ([`crate::worker`]), never on the window's paint pass; every failure
//! — no `/etc/shells`, no home, an unreadable directory — is answered
//! with the honest empty, never a panic.

use std::path::{Path, PathBuf};

/// How deep the project scan walks under the home folder (issue #50:
/// "depth-limited to 3").
pub const MAX_PROJECT_DEPTH: usize = 3;

/// At most this many project rows the scan reports: the list's size is
/// bounded, whichever home folder feeds it.
pub const MAX_PROJECTS: usize = 25;

/// The shell rows the Shell screen offers: `/etc/shells`' absolute paths
/// with `$SHELL` merged in, deduped in offer order — `$SHELL` first when
/// the file did not name it. The second half of the pair is `$SHELL`
/// itself, the row preselected.
pub fn shells() -> (Vec<String>, Option<String>) {
    let mut rows = Vec::new();
    if let Some(text) = read("/etc/shells") {
        rows = parse_shells(&text);
    }
    let detected = std::env::var("SHELL")
        .ok()
        .map(|shell| shell.trim().to_owned())
        .filter(|shell| shell.starts_with('/'));
    if let Some(detected) = &detected {
        if !rows.contains(detected) {
            rows.push(detected.clone());
        }
    }
    (rows, detected)
}

/// `/etc/shells`' lines as rows: trimmed, absolute (every real row starts
/// with `/`), no empties, no repeats, kept in the file's order.
pub fn parse_shells(list: &str) -> Vec<String> {
    let mut rows: Vec<String> = list
        .lines()
        .map(str::trim_start)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::trim_end)
        .filter(|line| line.starts_with('/'))
        .map(str::to_owned)
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    rows.retain(|row| seen.insert(row.clone()));
    rows
}

/// The repos the home folder holds (issue #50): any directory at most
/// [`MAX_PROJECT_DEPTH`] levels deep that carries a `Cargo.toml` or a
/// `.git` — a Rust checkout or a git working copy. Hidden directories
/// are skipped (the home's machinery is not a project) and so are
/// symlinks (a link tree is somebody else's tree); the rows come back
/// sorted, deduped and capped at [`MAX_PROJECTS`]. A project root that
/// also nests projects counts once for itself and once per child.
pub fn scan_projects(home: &Path) -> Vec<String> {
    let mut found = std::collections::BTreeSet::new();
    visit_children(home, 1, &mut found);
    found.into_iter().take(MAX_PROJECTS).collect()
}

/// The home folder the scan walks: `$HOME`. `None` when the machine has
/// none (the scan answers with the empty list).
pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.as_os_str() != "")
}

/// Walk one scan level: every child directory is checked as a project
/// and, deeper, walked again — at most [`MAX_PROJECT_DEPTH`] levels in.
fn visit_children(dir: &Path, depth: usize, found: &mut std::collections::BTreeSet<String>) {
    if depth > MAX_PROJECT_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        // An unreadable subtree is not a scan failure: the walk moves on.
        return;
    };
    for entry in entries.flatten() {
        let Some(file_type) = entry.file_type().ok() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if !file_type.is_dir() {
            continue;
        }
        if entry
            .file_name()
            .to_str()
            .is_none_or(|name| name.starts_with('.'))
        {
            continue;
        }
        let child = entry.path();
        if is_project_dir(&child) {
            found.insert(child.display().to_string());
        }
        visit_children(&child, depth + 1, found);
    }
}

/// Does this directory look like a project? A `Cargo.toml` or a `.git`
/// member of its own (issue #50's shape: "a directory with `Cargo.toml`
/// or `.git`").
pub fn is_project_dir(dir: &Path) -> bool {
    dir.join("Cargo.toml").exists() || dir.join(".git").exists()
}

/// Read a file whole, as text. `None` on any failure.
fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::{is_project_dir, parse_shells, scan_projects};

    /// A unique throwaway folder for scan tests: `std` only (ADR-0001
    /// D13 leaves no tempfile crate on the list).
    fn temp_home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!(
            "spiral-discover-{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        home
    }

    #[test]
    fn parse_shells_keeps_absolute_rows_clean_and_in_order() {
        let list = "
# comment lines are dropped
/bin/zsh
/usr/local/bin/bash
not/absolute
/bin/zsh
/path with space
";
        assert_eq!(
            parse_shells(list),
            vec![
                "/bin/zsh".to_string(),
                "/usr/local/bin/bash".to_string(),
                "/path with space".to_string()
            ],
            "trimmed absolute rows, file order, no repeats"
        );
        assert_eq!(parse_shells(""), Vec::<String>::new());
    }

    #[test]
    fn a_project_is_a_directory_with_a_cargo_or_git_member() {
        let home = temp_home("project-kind");
        let cargo = home.join("rust-work");
        let git = home.join("git-work");
        let plain = home.join("plain");
        fs::create_dir_all(&cargo).unwrap();
        fs::create_dir_all(&git).unwrap();
        fs::create_dir_all(&plain).unwrap();
        fs::write(cargo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::create_dir_all(git.join(".git")).unwrap();

        assert!(is_project_dir(&cargo));
        assert!(is_project_dir(&git));
        assert!(!is_project_dir(&plain));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn the_scan_finds_projects_to_its_depth_cap() {
        let home = temp_home("depth");
        // depth 1, 2 and 3 find; depth 4 does not.
        let deep = home.join("a").join("b").join("c").join("d");
        fs::create_dir_all(&deep).unwrap();
        for dir in [
            home.join("a"),
            home.join("a").join("b"),
            home.join("a").join("b").join("c"),
            deep.clone(),
        ] {
            fs::write(dir.join("Cargo.toml"), "").unwrap();
        }

        let found = scan_projects(&home);
        for path in [
            home.join("a"),
            home.join("a").join("b"),
            home.join("a").join("b").join("c"),
        ] {
            assert!(
                found.contains(&path.display().to_string()),
                "{} is within the depth cap and must be found",
                path.display()
            );
        }
        assert!(
            !found.contains(&deep.display().to_string()),
            "depth 4 is past the cap and must be skipped"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn the_scan_skips_hidden_directories_and_sorts_the_rows() {
        let home = temp_home("hidden-sort");
        for name in ["zebra", "alpha", ".cargo"] {
            let dir = home.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(".git"), "").unwrap();
        }
        let found = scan_projects(&home);
        assert_eq!(
            found,
            vec![
                home.join("alpha").display().to_string(),
                home.join("zebra").display().to_string(),
            ],
            "sorted rows, hidden directories skipped"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_missing_home_answers_the_empty_list() {
        assert_eq!(
            scan_projects(&PathBuf::from("/nonexistent-spiral-home-abcdefg")),
            Vec::<String>::new()
        );
    }
}
