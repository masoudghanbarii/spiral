//! The unattended run's environment (issue #5197): an agent's commands
//! raise no window and wait on no prompt. Stand-ins for the desktop's
//! launchers sit first on `PATH`; each refuses, says why on stderr and
//! leaves one line in the run's record. The one `BROWSER` names exits 0:
//! a caller that sees it fail, as Python's `webbrowser` does, goes on to
//! the system's own launcher.
//!
//! This is a default, not a sandbox: a command that names
//! `/usr/bin/open` by path, or a login shell that reorders `PATH`, gets
//! past it.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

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
# A browser that fails sends its caller on to the next one.
[ "$name" = spiral-browser ] && exit 0
exit 1
"#;

/// The browser names the mock-keychain rule stands in front of.
const BROWSERS: [&str; 5] = [
    "chrome",
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
];

/// Judges one launch, then hands it to the next program of that name.
const BROWSER_SCRIPT: &str = r#"#!/bin/sh
name=${0##*/}
real=
old_ifs=$IFS
IFS=:
set -f
# Not only this stand-in: another run's would hand the launch straight back.
for dir in $PATH; do
  case ${dir%/} in */headless-browsers) continue ;; esac
  if [ -x "$dir/$name" ]; then real=$dir/$name; break; fi
done
set +f
IFS=$old_ifs
headless=
mock=
for word in "$@"; do
  case $word in
    --headless|--headless=*) headless=1 ;;
    --use-mock-keychain) mock=1 ;;
  esac
done
temporary=
case $HOME/ in
  /tmp/*|/private/tmp/*|/var/folders/*|/private/var/folders/*) temporary=1 ;;
esac
if [ -n "$TMPDIR" ]; then
  case $HOME/ in "${TMPDIR%/}"/*) temporary=1 ;; esac
fi
if [ -n "$headless" ] && [ -n "$temporary" ] && [ -z "$mock" ]; then
  if [ -n "$SPIRAL_WINDOW_LOG" ]; then
    said=$(printf '%s' "$*" | tr '\n\t' '  ' | cut -c1-300)
    printf '%s\t%s\n' "$name" "$said" >> "$SPIRAL_WINDOW_LOG"
  fi
  echo "spiral: blocked '$name': a headless browser under a temporary HOME needs --use-mock-keychain." >&2
  exit 1
fi
[ -n "$real" ] || { echo "$name: command not found" >&2; exit 127; }
exec "$real" "$@"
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
fn install<'a>(
    dir: &Path,
    names: impl IntoIterator<Item = &'a str>,
    script: &str,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    // Tells apart the files that two threads write aside at once.
    static ASIDE: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir)?;
    for name in names {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).is_ok_and(|held| held == script) {
            continue;
        }
        // Written aside and renamed: another run may be executing it.
        let turn = ASIDE.fetch_add(1, Ordering::Relaxed);
        let aside = dir.join(format!(".{name}.{}.{turn}", std::process::id()));
        std::fs::write(&aside, script)?;
        std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&aside, &path)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn install<'a>(
    _dir: &Path,
    _names: impl IntoIterator<Item = &'a str>,
    _script: &str,
) -> std::io::Result<()> {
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
        .env("BROWSER", "true")
        .env("GH_BROWSER", "true")
        .env_remove(LOG_VAR);
    // Absolute: the agent runs in another directory than this process.
    let installed = std::path::absolute(home.join("headless")).and_then(|dir| {
        install(&dir, STAND_INS.iter().map(|(name, _)| *name), SCRIPT).map(|()| dir)
    });
    let dir = match installed {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("spiral: no window stand-ins for this run: {error}");
            return;
        }
    };
    prepend(command, dir);
    // The bare name: `gh` splits these as a shell would, and the default
    // home has a space in it.
    command.env("BROWSER", BROWSER).env("GH_BROWSER", BROWSER);
    if let Some(record) = record {
        command.env(LOG_VAR, record);
    }
}

/// Put `dir` ahead of the `PATH` the command would run with.
fn prepend(command: &mut Command, dir: PathBuf) {
    let held = command
        .get_envs()
        .find(|(name, _)| *name == "PATH")
        .and_then(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let mut path = dir.into_os_string();
    if !held.is_empty() {
        path.push(":");
        path.push(held);
    }
    command.env("PATH", path);
}

/// Put the browser rule in front of `command` (issue #5239). Only a launch
/// by name is judged: one by full path is not seen. An error means the
/// rule is not in place, so the run must not start.
pub fn require_mock_keychain(command: &mut Command, home: &Path) -> std::io::Result<()> {
    let dir = std::path::absolute(home.join("headless-browsers"))?;
    install(&dir, BROWSERS, BROWSER_SCRIPT)?;
    prepend(command, dir);
    Ok(())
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
    let browsers = BROWSERS.map(|name| (name, "browser without --use-mock-keychain"));
    let (name, reason) = STAND_INS
        .iter()
        .chain(&browsers)
        .find(|(known, _)| *known == name)?;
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
        // A space, as the default home on macOS has.
        let dir =
            std::env::temp_dir().join(format!("spiral headless {name} {}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn a_headless_browser_is_judged_launch_by_launch() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let home = home("keychain")?;
        let real = home.join("real");
        std::fs::create_dir_all(&real)?;
        std::fs::write(real.join("chromium"), "#!/bin/sh\necho \"ran $*\"\n")?;
        std::fs::set_permissions(
            real.join("chromium"),
            std::fs::Permissions::from_mode(0o755),
        )?;
        let record = home.join("run.log.windows");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "chromium --headless=new --use-mock-keychain a; chromium --headless b; \
             chromium c; HOME=/Users/someone chromium --headless d",
        ]);
        command
            .env("HOME", &home)
            .env("PATH", format!("{}:/usr/bin:/bin", real.display()));
        apply(&mut command, &home, Some(&record));
        require_mock_keychain(&mut command, &home)?;
        let out = command.output()?;
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "ran --headless=new --use-mock-keychain a\nran c\nran --headless d\n"
        );
        let seen: Vec<(String, &str)> = take(&record)
            .into_iter()
            .map(|a| (a.command, a.reason))
            .collect();
        assert_eq!(
            seen,
            [(
                "chromium --headless b".into(),
                "browser without --use-mock-keychain"
            )]
        );
        std::fs::remove_dir_all(home)
    }

    #[test]
    fn another_runs_stand_in_is_passed_over() -> std::io::Result<()> {
        let home = home("nested")?;
        let mut command = Command::new("/bin/sh");
        // `exec`, so that a loop is one process the deadline can end.
        command.args(["-c", "exec chromium --version"]);
        command.env("PATH", "/usr/bin:/bin");
        require_mock_keychain(&mut command, &home.join("outer"))?;
        require_mock_keychain(&mut command, &home.join("inner"))?;
        let mut child = command.stderr(std::process::Stdio::null()).spawn()?;
        let began = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if began.elapsed() > std::time::Duration::from_secs(10) {
                child.kill()?;
                child.wait()?;
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(status.and_then(|status| status.code()), Some(127));
        std::fs::remove_dir_all(home)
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
    fn the_browser_is_a_bare_name_that_succeeds() -> std::io::Result<()> {
        let home = home("browser")?;
        let record = home.join("run.log.windows");
        let mut command = Command::new("/bin/sh");
        // Unquoted, as a caller that splits the value would run it.
        command.args([
            "-c",
            "printf '%s %s ' \"$BROWSER\" \"$GH_BROWSER\"; $BROWSER https://example.com",
        ]);
        apply(&mut command, &home, Some(&record));
        let out = command.output()?;
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "spiral-browser spiral-browser "
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("blocked 'spiral-browser'"));
        assert_eq!(take(&record).len(), 1);
        std::fs::remove_dir_all(home)
    }

    #[test]
    fn a_relative_home_still_gives_an_absolute_path() -> std::io::Result<()> {
        let home = PathBuf::from(format!("headless-relative-{}", std::process::id()));
        let mut command = Command::new("/bin/sh");
        apply(&mut command, &home, None);
        let path = command
            .get_envs()
            .find(|(name, _)| *name == "PATH")
            .and_then(|(_, value)| value)
            .unwrap_or_default();
        let first = std::env::split_paths(path).next().unwrap_or_default();
        assert!(first.is_absolute(), "{first:?}");
        std::fs::remove_dir_all(home)
    }

    #[test]
    fn threads_install_at_once() -> std::io::Result<()> {
        let home = home("threads")?;
        let dir = home.join("headless");
        std::thread::scope(|scope| {
            let all: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| install(&dir, STAND_INS.iter().map(|(name, _)| *name), SCRIPT))
                })
                .collect();
            all.into_iter()
                .try_for_each(|one| one.join().map_err(|_| std::io::Error::other("panic"))?)
        })?;
        assert_eq!(std::fs::read_dir(&dir)?.count(), STAND_INS.len());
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
