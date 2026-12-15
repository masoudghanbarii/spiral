//! spiral-exec::format_check — the delivery playbook's format-check
//! step (issue #231): the step a run executes to place a passing
//! `runbook_step` outcome on the item's trail, so the delivery gate
//! (the decide loop's verify→merge check) can release the transition.
//!
//! The shape is the same one `spiral_core::runbook` prescribes: the
//! gate reads recorded outcomes; this module records one, honestly —
//! the walk includes every file on disk (untracked included, the
//! pitfall issue #231 names) and the tool's answer is the step's
//! answer, never the run's wish.
//!
//! The formatting boundary is the [`Formatter`] trait: production
//! runs [`RustFmt`], a real `rustfmt --check`; tests bring their own
//! recording fake — no test in this crate spawns a process (ADR-0001
//! D2).

use spiral_store::workspace_files;
use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;

/// The formatting boundary: how the format check judges files.
/// Production uses [`RustFmt`]; tests bring their own recording fake
/// (no test spawns a process, ADR-0001 D2).
pub trait Formatter {
    /// Check `files` (paths relative to `root`), `root` the working
    /// directory the check runs in. `Ok(())` when every file is
    /// formatted; `Err(the report)` when the tool refuses or fails.
    fn check(&self, root: &Path, files: &[PathBuf]) -> Result<(), String>;
}

/// The production formatter: `rustfmt --check` over the walked files,
/// reading the repo's `rustfmt.toml` at the root when one rides — the
/// repo's format opinions rule, the walker's list decides what the
/// opinions judge.
pub struct RustFmt {
    /// The Rust edition the check declares when the repo carries no
    /// `rustfmt.toml` (a config file sets its own edition). Read from
    /// the repo's configuration per run — see [`repo_rs_edition`].
    pub edition: String,
}

impl Formatter for RustFmt {
    fn check(&self, root: &Path, files: &[PathBuf]) -> Result<(), String> {
        if files.is_empty() {
            return Ok(());
        }
        let mut command = std::process::Command::new("rustfmt");
        command
            .arg("--check")
            .arg("--edition")
            .arg(&self.edition)
            .args([
                "--config-path",
                &root.join("rustfmt.toml").to_string_lossy(),
            ]);
        // The command line has its length limit; the walk's file count
        // has none. Batches of 400 keep every invocation short of the
        // limit while the answer stays the union's: one refused batch
        // refuses the step.
        for batch in files.chunks(400) {
            let output = command
                .args(batch)
                .current_dir(root)
                .output()
                .map_err(|e| format!("rustfmt: {e}"))?;
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stdout).into_owned());
            }
        }
        Ok(())
    }
}

/// The format-check step, executed in the run's worktree (issue
/// #231): walk the workspace — untracked files included — keep the
/// `.rs` files, and hand them to the formatter. `Ok(())` is a passing
/// step's outcome; `Err` a failing one — the caller records either as
/// the item's `runbook_step` span.
pub fn run(root: &Path, formatter: &dyn Formatter) -> Result<(), String> {
    let files = workspace_files::rs_files(root).map_err(|e| format!("workspace walk: {e}"))?;
    formatter.check(root, &files)
}

/// The `.rs` keepsake of [`run`]'s filter, as the tests name it.
pub fn is_rs(path: &Path) -> bool {
    path.extension() == Some(OsStr::new("rs"))
}

/// The Rust edition the format check runs under, from the repo's own
/// configuration (issue #231): the repo's `rustfmt.toml` edition first
/// (a config file sets its own), then the manifest's `[package]`
/// edition — a Cargo workspace's is the first one its `[[package]]`
/// rows name — then the era's default `"2021"`. Best-effort by design:
/// a repo whose configuration cannot be read is checked, not skipped,
/// under the default.
pub fn repo_rs_edition(root: &Path) -> String {
    let read = |relative: &str| std::fs::read_to_string(root.join(relative)).ok();
    for config in ["rustfmt.toml", ".rustfmt.toml"] {
        if let Some(text) = read(config) {
            if let Some(edition) = declared_edition(&text) {
                return edition;
            }
        }
    }
    if let Some(manifest) = read("Cargo.toml") {
        if let Some(edition) = declared_edition(&manifest) {
            return edition;
        }
    }
    "2021".into()
}

/// The first `edition = "..."` line of a configuration or manifest, as
/// the value names it — quotes stripped.
fn declared_edition(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter_map(|line| {
            let rest = line.strip_prefix("edition")?;
            let rest = rest.trim().strip_prefix('=')?.trim();
            Some(rest.trim_matches('"').to_string())
        })
        .find(|value| !value.is_empty())
}
