//! Which state root this process writes to (issue #5254). `SPIRAL_MODE`
//! is `live` (the default) or `dev`; dev keeps its own directory tree and
//! is refused when it names the live one. The check compares paths only,
//! so it holds whether or not a live instance has its lock.

use crate::trace::expand_tilde;
use std::env;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// The variable naming the mode.
pub const MODE_ENV: &str = "SPIRAL_MODE";
/// Where the live instance keeps its state, when that is not the default.
pub const LIVE_HOME_ENV: &str = "SPIRAL_LIVE_HOME";

/// Live state, or a developer's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Live,
    Dev,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Live => "live",
            Mode::Dev => "dev",
        }
    }
}

/// The mode a `SPIRAL_MODE` value names; unset or empty is live.
///
/// # Errors
/// Any other word: a mistyped `dev` must never read as live.
pub fn mode_of(raw: Option<&str>) -> Result<Mode, String> {
    match raw.map(str::trim) {
        None | Some("") | Some("live") => Ok(Mode::Live),
        Some("dev") => Ok(Mode::Dev),
        Some(other) => Err(format!("{MODE_ENV} must be `live` or `dev`, not `{other}`")),
    }
}

/// This process's mode. A value [`check_env`] would refuse reads as dev,
/// which never resolves to the live default.
pub fn mode() -> Mode {
    mode_of(env::var(MODE_ENV).ok().as_deref()).unwrap_or(Mode::Dev)
}

/// The root a mode uses when `SPIRAL_HOME` names none.
pub fn default_root(mode: Mode, home: Option<&str>) -> PathBuf {
    let leaf = match (cfg!(target_os = "macos"), mode) {
        (true, Mode::Live) => "Library/Application Support/spiral",
        (true, Mode::Dev) => "Library/Application Support/spiral-dev",
        (false, Mode::Live) => ".spiral",
        (false, Mode::Dev) => ".spiral-dev",
    };
    match home {
        Some(home) if !home.is_empty() => PathBuf::from(home).join(leaf),
        // No HOME at all: stay relative rather than guess an absolute
        // path. Callers that care always set SPIRAL_HOME.
        _ if mode == Mode::Dev => PathBuf::from(".spiral-dev"),
        _ => PathBuf::from(".spiral"),
    }
}

/// An absolute copy of `path` without `.`, `..` or repeated separators.
fn normalized(path: &Path, cwd: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in cwd.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Whether two configured paths denote one directory: by their text once
/// expanded and normalized, or by the file they reach (a symlink, another
/// letter case). Neither input is rewritten for anyone else.
pub fn same_dir(a: &str, b: &str, home: Option<&str>, cwd: &Path) -> bool {
    let (a, b) = (expand_tilde(a, home), expand_tilde(b, home));
    if normalized(&a, cwd) == normalized(&b, cwd) {
        return true;
    }
    let file = |path: &Path| {
        std::fs::metadata(cwd.join(path))
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    };
    matches!((file(&a), file(&b)), (Some(a), Some(b)) if a == b)
}

/// Refuse a dev run whose root is a live one: the default live root, or
/// the one `SPIRAL_LIVE_HOME` names.
///
/// # Errors
/// An unknown mode, or the two paths that collide.
pub fn check(
    mode: Option<&str>,
    configured: Option<&str>,
    live: Option<&str>,
    home: Option<&str>,
    cwd: &Path,
) -> Result<(), String> {
    if mode_of(mode)? == Mode::Live {
        return Ok(());
    }
    let root = match configured.filter(|raw| !raw.is_empty()) {
        Some(raw) => raw.to_string(),
        None => default_root(Mode::Dev, home).to_string_lossy().into_owned(),
    };
    let default_live = default_root(Mode::Live, home)
        .to_string_lossy()
        .into_owned();
    for live in live.into_iter().chain([default_live.as_str()]) {
        if !live.is_empty() && same_dir(&root, live, home, cwd) {
            return Err(format!(
                "dev mode refuses the live state root: dev root `{root}` is live root `{live}`"
            ));
        }
    }
    Ok(())
}

/// [`check`] on this process's environment, run before anything is opened
/// or locked.
///
/// # Errors
/// As [`check`], or a working directory that cannot be read.
pub fn check_env() -> Result<(), String> {
    let var = |key| env::var(key).ok();
    // A live process needs no working directory, so never read one for it.
    if mode_of(var(MODE_ENV).as_deref())? == Mode::Live {
        return Ok(());
    }
    let cwd = env::current_dir().map_err(|e| format!("could not read the directory: {e}"))?;
    check(
        var(MODE_ENV).as_deref(),
        var("SPIRAL_HOME").as_deref(),
        var(LIVE_HOME_ENV).as_deref(),
        var("HOME").as_deref(),
        &cwd,
    )
}

/// The mode and root, as the API and dashboard show them.
pub fn describe(root: &Path) -> serde_json::Value {
    serde_json::json!({"mode": mode().as_str(), "root": root.to_string_lossy()})
}
