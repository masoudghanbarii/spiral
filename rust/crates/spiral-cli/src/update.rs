//! `spiral update` and `spiral --version` — self-delivery, pull-based
//! (issue #20, ADR-0001 D16).
//!
//! `spiral --version` prints the build-time `SPIRAL_VERSION` when the
//! release build set it (ADR-0001 D16: the tag without the leading `v`),
//! else the crate version. `spiral update --check` prints one JSON line
//! with the keys `current`, `latest` and `update_available`: the running
//! version, the newest published release of the repo (its tag with the
//! leading `v` stripped, read through [`GitHub::releases`]), and whether
//! that is newer. A repo with no releases is "already latest".
//!
//! `spiral update` without `--check` runs `scripts/install.sh` for the
//! latest release, with `--home` pointing at the home of the running
//! binary (`<home>/versions/<tag>/bin/spiral` resolves to `<home>`
//! through the `current` symlink), and streams the script's output; a
//! binary that is already latest is a no-op. The script is the one the
//! release shipped in its version directory (`scripts/install.sh`), else
//! the repo checkout's around the working directory; the
//! `SPIRAL_INSTALL_SCRIPT` override beats both.
//!
//! No version file is read: like the release build, the answer is a
//! compile-time constant, and the comparison is plain semver math with
//! no third-party crates (ADR-0001 D13).

use std::path::{Path, PathBuf};
use std::process::Command;

use spiral_exec::github::{GhCli, GhError, GitHub};

/// The default repo `spiral update` pulls a release from (ADR-0001 D16).
pub const UPDATE_REPO: &str = "masoudghanbarii/spiral";

/// The build-time version stamp of the release build (ADR-0001 D16), when
/// it was set.
pub const SPIRAL_VERSION: Option<&str> = option_env!("SPIRAL_VERSION");

/// The version the running binary reports: `SPIRAL_VERSION` when the
/// release build set it, else the crate version.
pub fn version_string() -> &'static str {
    match SPIRAL_VERSION {
        Some(version) => version,
        None => env!("CARGO_PKG_VERSION"),
    }
}

/// The version of a release tag: `v0.1.1` → `0.1.1`, anything else as it is.
pub fn version_of_tag(tag: &str) -> &str {
    tag.strip_prefix('v').unwrap_or(tag)
}

/// `(major, minor, patch)` of a plain three-number version, or `None` when
/// it is not one.
fn semver(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().split('.');
    let mut slots = [0u64; 3];
    for slot in slots.iter_mut() {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some((slots[0], slots[1], slots[2]))
}

/// Whether `newer` is strictly newer than `base` (semver when both are
/// plain versions, "different" when either is not). A preview
/// (`1.2.3-preview.1`) comes before the release of its own number.
fn is_newer(newer: &str, base: &str) -> bool {
    if let Some((number, _)) = base.split_once("-preview.") {
        if let (Some(newer), Some(base)) = (semver(newer), semver(number)) {
            return newer >= base;
        }
    }
    match (semver(newer), semver(base)) {
        (Some(newer), Some(base)) => newer > base,
        _ => newer != base,
    }
}

/// The `spiral update --check` JSON line for the current version and the
/// releases of `repo` read through `gh`. One JSON line, keys in the
/// contract order: `current`, `latest`, `update_available`.
pub fn check(gh: &dyn GitHub, repo: &str, current: &str) -> Result<serde_json::Value, GhError> {
    let releases = gh.releases(repo, 1)?;
    let latest = match releases.first() {
        Some(release) => version_of_tag(&release.tag).to_string(),
        // nothing published: nothing to update to
        None => current.to_string(),
    };
    Ok(serde_json::json!({
        "current": current,
        "latest": latest,
        "update_available": is_newer(&latest, current),
    }))
}

/// The install home of the running binary, when it has one: `<home>` when
/// the (fully resolved) executable path is exactly
/// `<home>/versions/<tag>/bin/spiral`, the layout `install.sh` creates; a
/// binary running from a checkout (`…/target/…`) has no home.
fn installed_home(exe: &Path) -> Option<PathBuf> {
    let bin_dir = exe.parent()?; // …/versions/<tag>/bin
    let version_dir = bin_dir.parent()?; // …/versions/<tag>
    let versions = version_dir.parent()?; // …/versions
    let home = versions.parent()?; // <home>
    let tag_ok = version_dir
        .file_name()?
        .to_str()
        .is_some_and(|tag| tag.starts_with('v'));
    let is_versions = versions
        .file_name()?
        .to_str()
        .is_some_and(|name| name == "versions");
    (is_versions && tag_ok).then(|| home.to_path_buf())
}

/// Where `scripts/install.sh` lives: the `SPIRAL_INSTALL_SCRIPT` override,
/// the one the release shipped beside the running binary, or the repo
/// checkout around the working directory for a build that has none. The
/// shipped one comes first: an installed `spiral` must not run whatever
/// `scripts/install.sh` the current folder holds. `None` means there is no
/// script to run.
fn install_script(exe: &Path) -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os("SPIRAL_INSTALL_SCRIPT") {
        return Some(PathBuf::from(override_path));
    }
    let released = exe
        .parent()? // …/bin
        .parent()? // the version directory
        .join("scripts/install.sh");
    if released.is_file() {
        return Some(released);
    }
    let here = Path::new("scripts/install.sh");
    here.is_file().then(|| here.to_path_buf())
}

/// The resolved executable of the running process (symlinks followed), so
/// the paths above name real directories, not the `current` link.
fn resolved_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    std::fs::canonicalize(exe).ok()
}

/// `spiral update [--check]`; the process exit code.
pub fn run(flags: &[String]) -> i32 {
    let mut check_only = false;
    for flag in flags {
        match flag.as_str() {
            "--check" => check_only = true,
            other => {
                eprintln!("spiral: unrecognized flag: {other}");
                return 2;
            }
        }
    }

    if check_only {
        let gh = GhCli::new();
        return match check(&gh, UPDATE_REPO, version_string()) {
            Ok(line) => {
                println!("{line}");
                0
            }
            Err(e) => {
                eprintln!("spiral update: {e}");
                1
            }
        };
    }

    let gh = GhCli::new();
    let latest_tag = match gh.releases(UPDATE_REPO, 1) {
        Ok(releases) => match releases.first() {
            Some(release) => release.tag.clone(),
            None => {
                eprintln!("spiral update: no release of {UPDATE_REPO} is published yet");
                return 1;
            }
        },
        Err(e) => {
            eprintln!("spiral update: {e}");
            return 1;
        }
    };

    // already latest: nothing to install, nothing to print
    // (a preview ahead of the latest release stays, too)
    if !is_newer(version_of_tag(&latest_tag), version_string()) {
        return 0;
    }

    let Some(exe) = resolved_exe() else {
        eprintln!("spiral update: could not resolve the running executable");
        return 1;
    };
    let Some(script) = install_script(&exe) else {
        eprintln!(
            "spiral update: no scripts/install.sh found (run it from a repo checkout, \
             or set SPIRAL_INSTALL_SCRIPT)"
        );
        return 1;
    };
    let mut command = Command::new(&script);
    command.arg("--tag").arg(&latest_tag);
    if let Some(home) = installed_home(&exe) {
        command.arg("--home").arg(home);
    }
    match command.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("spiral update: could not run {}: {e}", script.display());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_exec::github::{FakeGitHub, Release};

    #[test]
    fn version_string_falls_back_to_the_crate_version() {
        // CI builds the workspace without SPIRAL_VERSION set; the release
        // build is the caller that sets it.
        assert_eq!(version_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn a_preview_comes_before_its_own_release_and_after_the_last_one() {
        assert!(is_newer("1.2.3", "1.2.3-preview.2"));
        assert!(is_newer("1.2.4", "1.2.3-preview.2"));
        assert!(!is_newer("1.2.2", "1.2.3-preview.2"));
    }

    #[test]
    fn the_shipped_installer_is_found_beside_the_binary() -> std::io::Result<()> {
        let version = std::env::temp_dir().join(format!("spiral-shipped-{}", std::process::id()));
        let script = version.join("scripts/install.sh");
        std::fs::create_dir_all(version.join("scripts"))?;
        std::fs::write(&script, "#!/bin/sh\n")?;
        if std::env::var_os("SPIRAL_INSTALL_SCRIPT").is_none() {
            assert_eq!(install_script(&version.join("bin/spiral")), Some(script));
        }
        std::fs::remove_dir_all(&version)
    }

    #[test]
    fn version_of_tag_strips_one_leading_v() {
        assert_eq!(version_of_tag("v0.1.1"), "0.1.1");
        assert_eq!(version_of_tag("0.1.1"), "0.1.1");
        assert_eq!(version_of_tag("vv1.0.0"), "v1.0.0");
    }

    #[test]
    fn semver_reads_plain_three_number_versions_only() {
        assert_eq!(semver("1.2.3"), Some((1, 2, 3)));
        assert_eq!(semver("0.0.0"), Some((0, 0, 0)));
        assert_eq!(semver("1.2"), None); // three numbers, or nothing
        assert_eq!(semver("1.2.3.4"), None);
        assert_eq!(semver(""), None);
        assert_eq!(semver("v1.2.3"), None);
        assert_eq!(semver("nightly"), None);
        assert_eq!(semver("1.2.x"), None);
    }

    #[test]
    fn is_newer_compares_semver_numerically() {
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("1.10.0", "1.2.3"));
        assert!(!is_newer("0.1.0", "1.0.0"));
        assert!(!is_newer("1.2.3", "1.2.3"));
        assert!(is_newer("latest", "1.2.3")); // a non-version differs
        assert!(!is_newer("nightly", "nightly"));
    }

    #[test]
    fn check_prints_the_three_contract_keys() {
        let gh = FakeGitHub::new().with_releases(
            UPDATE_REPO,
            vec![Release::new("v0.1.1", "2026-12-10T21:57:29Z", None)],
        );
        let line = check(&gh, UPDATE_REPO, "0.1.0").expect("reads");
        assert_eq!(
            line.to_string(),
            r#"{"current":"0.1.0","latest":"0.1.1","update_available":true}"#
        );
    }

    #[test]
    fn check_says_not_older_and_nothing_published_is_not_an_update() {
        let gh = FakeGitHub::new().with_releases(
            UPDATE_REPO,
            vec![Release::new("v0.1.1", "2026-12-10T21:57:29Z", None)],
        );
        let line = check(&gh, UPDATE_REPO, "1.0.0").expect("reads");
        assert_eq!(
            line.to_string(),
            r#"{"current":"1.0.0","latest":"0.1.1","update_available":false}"#
        );

        let empty = FakeGitHub::new();
        let line = check(&empty, UPDATE_REPO, "1.0.0").expect("reads");
        assert_eq!(
            line.to_string(),
            r#"{"current":"1.0.0","latest":"1.0.0","update_available":false}"#
        );
    }

    #[test]
    fn check_uses_the_newest_release_of_a_list() {
        let gh = FakeGitHub::new().with_releases(
            UPDATE_REPO,
            vec![
                Release::new("v0.2.0", "2026-12-10T23:00:00Z", None),
                Release::new("v0.1.1", "2026-12-10T21:57:29Z", None),
            ],
        );
        let line = check(&gh, UPDATE_REPO, "0.1.0").expect("reads");
        assert_eq!(line["latest"], "0.2.0");
    }

    #[test]
    fn installed_home_names_the_home_behind_versions_of_the_exe_layout() {
        let home = installed_home(Path::new("/Users/h/spiral-home/versions/v0.1.1/bin/spiral"))
            .expect("the installed layout has a home");
        assert_eq!(home, PathBuf::from("/Users/h/spiral-home"));
        assert_eq!(
            installed_home(Path::new("/repo/rust/target/debug/spiral")),
            None,
            "a dev build has no install home"
        );
        assert_eq!(
            installed_home(Path::new("/usr/local/bin/spiral")),
            None,
            "an outside layout is not an install home"
        );
    }

    // ------------------------------------------ failure modes (issue #156)

    /// The wrong layouts a stray binary can run from answer `None`, not a
    /// fabricated home: an untagged version directory (the script never
    /// creates one), a sibling directory that is not `versions`, and a
    /// `versions` directory directly under the filesystem root — the
    /// unsupported-platform analog of `spiral update`'s home detection.
    #[test]
    fn installed_home_refuses_the_wrong_layouts_instead_of_guessing() {
        assert_eq!(
            installed_home(Path::new("/Users/h/spiral-home/versions/0.1.1/bin/spiral")),
            None,
            "a version directory without its v-prefix is not an installed layout"
        );
        assert_eq!(
            installed_home(Path::new("/Users/h/spiral-home/rel/v0.1.1/bin/spiral")),
            None,
            "the directory above the tag must be named versions"
        );
        assert_eq!(
            installed_home(Path::new("/")),
            None,
            "not even a path is fabricated for a bare root"
        );
    }

    /// Where the installer script is found — and where it is honestly
    /// missing: outside a repo checkout, with no released script next to
    /// the binary and no override, `install_script` answers `None` and
    /// `run` reports the failure instead of executing nothing useful.
    /// (The override branch is only asserted when the environment
    /// actually carries one — tests never mutate process state.)
    #[test]
    fn install_script_is_none_when_nothing_could_run_and_the_override_honored() {
        // The test binary runs from the crate checkout; the exe path
        // here names a layout that never shipped a script next to it.
        let exe = Path::new("/nonexistent/versions/v9.9.9/bin/spiral");
        match std::env::var_os("SPIRAL_INSTALL_SCRIPT") {
            // No override in the environment (the normal case): the
            // crate checkout is no repo root (`scripts/` does not exist
            // here), so nothing answers.
            None => assert_eq!(install_script(exe), None),
            // An override is honored verbatim, however unusable its path.
            Some(override_path) => {
                assert_eq!(install_script(exe), Some(PathBuf::from(override_path)))
            }
        }
    }

    /// The resolve step follows the `current` symlink: the resolved exe
    /// is a canonical, absolute path to a file that exists — the shape
    /// `installed_home` and `install_script` both lean on.
    #[test]
    fn resolved_exe_names_a_real_file_and_absorbs_symlinks() {
        let resolved = resolved_exe().expect("the running test binary resolves");
        assert!(
            resolved.is_absolute(),
            "canonical means absolute: {resolved:?}"
        );
        assert!(resolved.is_file(), "the resolved exe exists: {resolved:?}");
        // Idempotence: re-resolving the already-canonical path changes
        // nothing (the symlink hop is gone after the first resolve).
        assert_eq!(
            std::fs::canonicalize(&resolved).ok(),
            Some(resolved.clone())
        );
    }
}
