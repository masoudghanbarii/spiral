//! The list of added folders on disk (issue #5026): one versioned file,
//! written whole under a lock, with a copy of each state it had and a record
//! of every folder taken off it. A list that does not read is never written
//! over. Only the app calls this: no command an agent can run links it.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use spiral_core::credential_session::format_rfc3339_utc_secs;
use spiral_core::serde_json::{self, json, Value};
use spiral_core::span::{span_id, Span, Stage};
use spiral_store::trace::TraceStore;

use crate::folders::Added;

const LIST: &str = "projects.json";
const LOCK: &str = "projects.lock";
pub const BACKUPS: &str = "projects-backups";
pub const REMOVED: &str = "projects-removed.jsonl";
const VERSION: u64 = 1;
/// How long an earlier list can still be brought back, unless the file says.
const BACKUP_DAYS: u64 = 14;
const DAY_MS: u64 = 24 * 3600 * 1000;

/// Why a folder was taken off the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    /// A person chose Remove.
    Person,
    /// The list brought back does not have it.
    Restore,
}

impl Removal {
    pub fn as_str(self) -> &'static str {
        match self {
            Removal::Person => "removed-by-person",
            Removal::Restore => "replaced-by-restore",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stored {
    version: u64,
    #[serde(default = "backup_days")]
    pub backup_days: u64,
    pub folders: Vec<Added>,
}

fn backup_days() -> u64 {
    BACKUP_DAYS
}

/// The list in `file`. A list from before versions is a bare array.
fn parse(file: &Path, text: &[u8]) -> Result<Stored, String> {
    let said = |why: String| format!("{}: {why}", file.display());
    let value: Value = serde_json::from_slice(text).map_err(|error| said(error.to_string()))?;
    let stored = match value {
        Value::Array(_) => serde_json::from_value(value).map(|folders| Stored {
            version: VERSION,
            backup_days: BACKUP_DAYS,
            folders,
        }),
        _ => serde_json::from_value::<Stored>(value),
    }
    .map_err(|error| said(error.to_string()))?;
    match stored.version {
        VERSION => Ok(stored),
        other => Err(said(format!("version {other} is not one this app reads"))),
    }
}

/// The file's bytes; `None` where there is no file.
fn bytes(file: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(file) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", file.display())),
    }
}

/// The list as it is now. No file is an empty list.
pub fn load(home: &Path) -> Result<Stored, String> {
    let file = home.join(LIST);
    match bytes(&file)? {
        Some(text) => parse(&file, &text),
        None => Ok(Stored {
            version: VERSION,
            backup_days: BACKUP_DAYS,
            folders: Vec::new(),
        }),
    }
}

/// The list names a person's folders: only they read it.
fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Open `file` for writing as one only its owner reads, whether or not it
/// was there.
fn private(options: &mut OpenOptions, file: &Path) -> io::Result<File> {
    let open = options.create(true).mode(0o600).open(file)?;
    open.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(open)
}

/// Hold the list, so that no other window or build writes it meanwhile.
pub fn lock(home: &Path) -> Result<File, String> {
    let said = |why: String| format!("{}: {why}", home.join(LOCK).display());
    private_dir(home).map_err(|error| said(error.to_string()))?;
    let file = private(
        OpenOptions::new().write(true).truncate(false),
        &home.join(LOCK),
    )
    .map_err(|error| said(error.to_string()))?;
    let end = Instant::now() + Duration::from_secs(1);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(said("another Spiral is writing the list".into()))
            }
            Err(TryLockError::Error(error)) => return Err(said(error.to_string())),
        }
    }
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(0))
}

/// The copies kept, oldest first, each with when it was written.
pub fn backups(home: &Path) -> Vec<(u64, PathBuf)> {
    let entries = std::fs::read_dir(home.join(BACKUPS)).into_iter().flatten();
    let mut all: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let at = path.file_name()?.to_str()?.strip_suffix(".json")?;
            Some((at.parse().ok()?, path))
        })
        .collect();
    all.sort();
    all
}

fn write_synced(file: &Path, text: &[u8]) -> io::Result<()> {
    let mut out = private(OpenOptions::new().write(true).truncate(true), file)?;
    out.write_all(text)?;
    out.sync_all()
}

fn back_up(home: &Path, text: &[u8]) -> io::Result<()> {
    private_dir(&home.join(BACKUPS))?;
    let after = backups(home).last().map_or(0, |(at, _)| at + 1);
    let at = now_ms().max(after);
    write_synced(&home.join(BACKUPS).join(format!("{at:013}.json")), text)
}

/// Drop the copies that stopped being the list more than `days` ago.
fn prune(home: &Path, days: u64) {
    let cutoff = now_ms().saturating_sub(days.saturating_mul(DAY_MS));
    for pair in backups(home).windows(2) {
        if let [(_, old), (replaced, _)] = pair {
            if *replaced < cutoff {
                let _ = std::fs::remove_file(old);
            }
        }
    }
}

/// Write the list, whole or not at all. The caller holds [`lock`].
pub fn save(home: &Path, stored: &Stored) -> Result<(), String> {
    let said = |error: io::Error| format!("{}: {error}", home.join(LIST).display());
    let text = serde_json::to_vec_pretty(stored).map_err(|error| error.to_string())?;
    // The list from before there were copies gets one too.
    if backups(home).is_empty() {
        if let Some(before) = bytes(&home.join(LIST))? {
            back_up(home, &before).map_err(said)?;
        }
    }
    back_up(home, &text).map_err(said)?;
    let part = home.join(format!("{LIST}.part"));
    write_synced(&part, &text).map_err(said)?;
    std::fs::rename(&part, home.join(LIST)).map_err(said)?;
    File::open(home)
        .and_then(|dir| dir.sync_all())
        .map_err(said)?;
    prune(home, stored.backup_days);
    Ok(())
}

/// Record that `gone` leave the list, in the log and in the trace. It comes
/// before the save, so that nothing leaves the list unrecorded.
pub fn record(home: &Path, gone: &[Added], reason: Removal) -> Result<(), String> {
    let said = |error: io::Error| format!("the removal was not recorded: {error}");
    for (folder, project) in gone {
        let ms = now_ms();
        let at = format_rfc3339_utc_secs(ms / 1000);
        let attrs = json!({
            "folder": folder.to_string_lossy(),
            "project": project,
            "reason": reason.as_str(),
        });
        let mut line = json!({ "at": at, "removed": attrs }).to_string();
        line.push('\n');
        let mut log =
            private(OpenOptions::new().append(true), &home.join(REMOVED)).map_err(said)?;
        log.write_all(line.as_bytes()).map_err(said)?;
        log.sync_all().map_err(said)?;
        let Value::Object(attrs) = attrs else {
            continue;
        };
        let span = Span::new(
            span_id("projects", &format!("{ms} {line}")),
            at,
            None,
            None,
            Stage::Run,
            "project_removed",
            "spiral",
            env!("CARGO_PKG_VERSION"),
            attrs,
        );
        TraceStore::open(home)
            .and_then(|store| store.append(&span).map_err(std::io::Error::from))
            .map_err(said)?;
    }
    Ok(())
}

/// Bring an earlier list back. It is read as strictly as the list itself. A
/// list that does not read now is set aside, not lost.
pub fn restore(home: &Path, backup: &Path) -> Result<(), String> {
    let _held = lock(home)?;
    let text = bytes(backup)?.ok_or_else(|| format!("{}: not found", backup.display()))?;
    let chosen = parse(backup, &text)?;
    match load(home) {
        Ok(now) => {
            let kept = |one: &Added| chosen.folders.iter().any(|(path, _)| *path == one.0);
            let gone: Vec<Added> = now.folders.into_iter().filter(|one| !kept(one)).collect();
            record(home, &gone, Removal::Restore)?;
        }
        Err(_) => {
            let aside = home.join(format!("{LIST}.unreadable-{}", now_ms()));
            std::fs::read(home.join(LIST))
                .and_then(|unread| write_synced(&aside, &unread))
                .map_err(|error| error.to_string())?;
        }
    }
    save(home, &chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    fn home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("spiral-list-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        home
    }

    fn list(folders: &[&str]) -> Stored {
        let entry = |name: &&str| (PathBuf::from(name), format!("o/{name}"));
        Stored {
            version: VERSION,
            backup_days: BACKUP_DAYS,
            folders: folders.iter().map(entry).collect(),
        }
    }

    #[test]
    fn a_list_that_does_not_read_is_left_as_it_is() -> Tested {
        let home = home("corrupt");
        std::fs::create_dir_all(&home)?;
        for text in ["nonsense", r#"{"version":2,"folders":[]}"#] {
            std::fs::write(home.join(LIST), text)?;
            assert!(load(&home).is_err(), "{text}");
            assert!(crate::folders::add(&home, &home, &[]).is_err());
            assert!(crate::folders::remove(&home, &home, Removal::Person).is_err());
            assert_eq!(std::fs::read_to_string(home.join(LIST))?, text);
        }
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn an_older_list_reads_and_is_copied_before_it_is_rewritten() -> Tested {
        let home = home("older");
        std::fs::create_dir_all(&home)?;
        let older = r#"[["a","o/a"]]"#;
        std::fs::write(home.join(LIST), older)?;
        assert_eq!(load(&home)?.folders, list(&["a"]).folders);
        save(&home, &list(&["a", "b"]))?;
        let copies = backups(&home);
        assert_eq!(copies.len(), 2);
        assert_eq!(std::fs::read_to_string(&copies[0].1)?, older);
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn a_held_list_is_not_written() -> Tested {
        let home = home("held");
        let held = lock(&home)?;
        let said = crate::folders::remove(&home, &home, Removal::Person);
        assert!(said.is_err_and(|why| why.contains("another Spiral")));
        drop(held);
        assert_eq!(
            crate::folders::remove(&home, &home, Removal::Person),
            Ok(())
        );
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn a_removal_is_recorded_with_its_reason_and_can_be_brought_back() -> Tested {
        let home = home("removed");
        {
            let _held = lock(&home)?;
            save(&home, &list(&["a", "b"]))?;
        }
        let before = backups(&home)[0].1.clone();
        crate::folders::remove(&home, Path::new("a"), Removal::Person)?;
        let log = std::fs::read_to_string(home.join(REMOVED))?;
        assert_eq!(log.lines().count(), 1);
        assert!(
            log.contains("removed-by-person") && log.contains("o/a"),
            "{log}"
        );
        let traced = |home: &Path| -> Result<String, io::Error> {
            let mut all = String::new();
            for day in std::fs::read_dir(home.join("traces/_fleet"))? {
                all += &std::fs::read_to_string(day?.path())?;
            }
            Ok(all)
        };
        let spans = traced(&home)?;
        assert!(spans.contains("project_removed") && spans.contains("removed-by-person"));

        // Corrupted by hand: the copy brings it back, the bytes are kept.
        std::fs::write(home.join(LIST), "nonsense")?;
        assert!(restore(&home, &home.join(LIST)).is_err());
        restore(&home, &before)?;
        assert_eq!(load(&home)?.folders, list(&["a", "b"]).folders);
        let aside = std::fs::read_dir(&home)?.flatten().any(|entry| {
            let name = entry.file_name();
            name.to_string_lossy().contains("unreadable")
        });
        assert!(aside);

        // A restore that drops a folder says so.
        let fewer = home.join("fewer.json");
        std::fs::write(&fewer, r#"{"version":1,"folders":[["a","o/a"]]}"#)?;
        restore(&home, &fewer)?;
        assert!(std::fs::read_to_string(home.join(REMOVED))?.contains("replaced-by-restore"));
        assert!(traced(&home)?.contains("replaced-by-restore"));
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn only_the_owner_reads_what_is_written() -> Tested {
        let home = home("private");
        std::fs::create_dir_all(&home)?;
        std::fs::write(home.join(LIST), r#"[["a","o/a"]]"#)?;
        crate::folders::remove(&home, Path::new("a"), Removal::Person)?;
        let mode = |path: &Path| -> io::Result<u32> {
            Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
        };
        for name in [LIST, REMOVED, LOCK] {
            assert_eq!(mode(&home.join(name))?, 0o600, "{name}");
        }
        assert_eq!(mode(&home)?, 0o700);
        assert_eq!(mode(&home.join(BACKUPS))?, 0o700);
        for (_, copy) in backups(&home) {
            assert_eq!(mode(&copy)?, 0o600);
        }
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    /// A copy goes only once it stopped being the list before the window.
    #[test]
    fn copies_are_kept_for_the_days_the_file_names() -> Tested {
        let home = home("pruned");
        let dir = home.join(BACKUPS);
        std::fs::create_dir_all(&dir)?;
        let days_ago = |days: u64| format!("{:013}.json", now_ms() - days * DAY_MS);
        let (oldest, old, recent) = (days_ago(40), days_ago(30), days_ago(3));
        for name in [&oldest, &old, &recent] {
            std::fs::write(dir.join(name), "[]")?;
        }
        prune(&home, BACKUP_DAYS);
        assert!(!dir.join(&oldest).exists());
        assert!(dir.join(&old).exists(), "it was the list 4 days ago");
        assert!(dir.join(&recent).exists());
        prune(&home, 1);
        assert!(!dir.join(&old).exists());
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }
}
