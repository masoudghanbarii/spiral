//! The unattended run's environment (issue #5197): an agent's commands
//! raise no window and wait on no prompt. Stand-ins for the desktop's
//! launchers sit first on `PATH`; each refuses, says why on stderr and
//! leaves one line in the run's record.
//!
//! This is a default, not a sandbox: a command that names
//! `/usr/bin/open` by path, or a login shell that reorders `PATH`, gets
//! past it.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where a stand-in records what it refused.
const LOG_VAR: &str = "SPIRAL_WINDOW_LOG";
/// The stand-in `BROWSER` names.
const BROWSER: &str = "spiral-browser";
/// Every name a stand-in answers to, with the reason it is refused.
const STAND_INS: [(&str, &str); 5] = [
    (BROWSER, "browser"),
    ("sensible-browser", "browser"),
    ("x-www-browser", "browser"),
    ("open", "desktop handler"),
    ("xdg-open", "desktop handler"),
];
/// The most of a record that is read, and the most attempts kept from it.
const READ: u64 = 64 * 1024;
const KEPT: usize = 20;

const SCRIPT: &str = r#"#!/bin/sh
name=${0##*/}
if [ -n "$SPIRAL_WINDOW_LOG" ]; then
  said=$(printf '%s' "$*" | tr '\n\t' '  ' | cut -c1-300)
  printf '%s\t%s\n' "$name" "$said" >> "$SPIRAL_WINDOW_LOG"
fi
echo "spiral: blocked '$name': this run is unattended and opens no window. Read the text in the terminal (cat, curl, man) and report a link instead of opening it." >&2
exit 1
"#;

/// One refused attempt to open a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub command: String,
    pub reason: &'static str,
}

/// The record that goes with a run's transcript.
pub fn record_beside(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_os_string();
    name.push(".windows");
    PathBuf::from(name)
}

/// Write the stand-ins into `dir`.
#[cfg(unix)]
fn install(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(dir)?;
    for (name, _) in STAND_INS {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).is_ok_and(|held| held == SCRIPT) {
            continue;
        }
        // Written aside and renamed: another run may be executing it.
        let aside = dir.join(format!(".{name}.{}", std::process::id()));
        std::fs::write(&aside, SCRIPT)?;
        std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&aside, &path)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn install(_dir: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("no stand-ins on this system"))
}

/// Make `command` headless. The stand-ins live under `home`; attempts go
/// to `record` when there is one. Where the stand-ins cannot be written
/// the variables still apply.
pub fn apply(command: &mut Command, home: &Path, record: Option<&Path>) {
    for name in ["DISPLAY", "WAYLAND_DISPLAY"] {
        command.env_remove(name);
    }
    for name in ["PAGER", "GIT_PAGER", "GH_PAGER", "MANPAGER"] {
        command.env(name, "cat");
    }
    // An editor would wait for a person: fail the command instead.
    for name in ["EDITOR", "VISUAL", "GIT_EDITOR", "GIT_SEQUENCE_EDITOR"] {
        command.env(name, "false");
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .env("BROWSER", "false")
        .env("GH_BROWSER", "false")
        .env_remove(LOG_VAR);
    let dir = home.join("headless");
    if let Err(error) = install(&dir) {
        eprintln!("spiral: no window stand-ins for this run: {error}");
        return;
    }
    let held = command
        .get_envs()
        .find(|(name, _)| *name == "PATH")
        .and_then(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let mut path = dir.clone().into_os_string();
    if !held.is_empty() {
        path.push(":");
        path.push(held);
    }
    let browser = dir.join(BROWSER);
    command
        .env("PATH", path)
        .env("BROWSER", &browser)
        .env("GH_BROWSER", &browser);
    if let Some(record) = record {
        command.env(LOG_VAR, record);
    }
}

/// Read the record and remove it. The agent can write this file, so it
/// is read only as a plain file, never through a link, and each line is
/// bounded and redacted.
pub fn take(record: &Path) -> Vec<Attempt> {
    let plain = std::fs::symlink_metadata(record).is_ok_and(|held| held.is_file());
    let mut bytes = Vec::new();
    if plain {
        if let Ok(file) = std::fs::File::open(record) {
            if let Err(error) = file.take(READ).read_to_end(&mut bytes) {
                eprintln!("spiral: the window record is unread: {error}");
            }
        }
    }
    // A record that never was has nothing to remove.
    let _ = std::fs::remove_file(record);
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(attempt)
        .take(KEPT)
        .collect()
}

fn attempt(line: &str) -> Option<Attempt> {
    let (name, said) = line.split_once('\t')?;
    let (name, reason) = STAND_INS.iter().find(|(known, _)| *known == name)?;
    // A link's query and login are where its secrets ride.
    let said: Vec<String> = said.split_whitespace().take(40).map(bare).collect();
    let command = format!("{name} {}", said.join(" "));
    let command = spiral_core::redact::redact(command.trim_end());
    Some(Attempt {
        command: command.chars().take(300).collect(),
        reason,
    })
}

fn bare(word: &str) -> String {
    let Some((scheme, rest)) = word.split_once("://") else {
        return word.to_string();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = host.rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host}{path}")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn home(name: &str) -> std::io::Result<PathBuf> {
        let dir =
            std::env::temp_dir().join(format!("spiral-headless-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn a_window_is_refused_said_and_recorded() -> std::io::Result<()> {
        let home = home("refused")?;
        let record = home.join("run.log.windows");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "open notes.zzz; xdg-open 'https://u:p@example.com/a?t=1'; \"$BROWSER\" https://example.com/help",
        ]);
        command.env("DISPLAY", ":0");
        apply(&mut command, &home, Some(&record));
        let out = command.output()?;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("blocked 'open'"));
        let seen: Vec<(String, &str)> = take(&record)
            .into_iter()
            .map(|a| (a.command, a.reason))
            .collect();
        assert_eq!(
            seen,
            [
                ("open notes.zzz".into(), "desktop handler"),
                ("xdg-open https://example.com/a".into(), "desktop handler"),
                ("spiral-browser https://example.com/help".into(), "browser"),
            ]
        );
        assert!(!record.exists());
        std::fs::remove_dir_all(home)
    }

    #[test]
    fn every_command_inherits_the_quiet_defaults() -> std::io::Result<()> {
        let home = home("defaults")?;
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "printf '%s,' \"${DISPLAY-none}\" \"$PAGER\" \"$GIT_EDITOR\" \"$GH_PROMPT_DISABLED\"",
        ]);
        command.env("DISPLAY", ":0").env("PAGER", "less");
        apply(&mut command, &home, None);
        let out = command.output()?;
        assert_eq!(String::from_utf8_lossy(&out.stdout), "none,cat,false,1,");
        std::fs::remove_dir_all(home)
    }

    #[test]
    fn a_record_behind_a_link_is_not_read() -> std::io::Result<()> {
        let home = home("link")?;
        let held = home.join("held");
        std::fs::write(&held, "open\tprivate\n")?;
        let record = home.join("run.log.windows");
        std::os::unix::fs::symlink(&held, &record)?;
        assert_eq!(take(&record), []);
        assert!(held.exists());
        std::fs::remove_dir_all(home)
    }
}
