//! The runs of factory lines (issue #3998): one folder each, under `lines` in
//! the store home. A run keeps the file it runs, so a later change of the
//! project's file does not change it, and an append-only list of what
//! happened. `spiral_core::factory_line::engine` decides from that list
//! alone, so a run goes on after a restart.
//!
//! ```text
//! lines/<id>/run.json      what started it, and for which project
//!            line.yaml     the file it runs
//!            events.jsonl  what happened
//!            blocked.json  what it waits for a person to allow
//!            tree/         its own worktree
//! ```

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use spiral_core::factory_line::engine::{Event, What};

use crate::lock_holder;

/// What a run is for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct About {
    pub id: String,
    /// The line's name.
    pub line: String,
    /// The project's folder.
    pub project: String,
    /// The word for its code home, and its name there: `github`, `o/r`.
    pub code: String,
    pub repo: String,
    /// The git remote chosen when the run began; empty without one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remote: String,
    /// `o/r#12`, `jira:KEY-1` or `linear:ENG-1`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    pub prompt: String,
    /// What started it: `prompt`, `issue`, `schedule`, `webhook`, `line`.
    pub trigger: String,
    /// What makes the start this one; the same one twice is one run.
    pub delivery: String,
    /// The run this one is a part of, and how deep it stands.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub depth: u32,
    pub started: u64,
}

/// Steps that wait for a person to allow something, and what.
pub type Blocked = BTreeMap<String, Vec<String>>;

#[derive(Debug, Clone)]
pub struct LineRuns {
    dir: PathBuf,
}

/// Held by the one program that drives a run.
pub struct Driving {
    _lock: File,
}

impl LineRuns {
    pub fn open(home: &Path) -> LineRuns {
        LineRuns {
            dir: home.join("lines"),
        }
    }

    /// The id a delivery gives a run of this line in this project.
    pub fn id(project: &str, line: &str, delivery: &str) -> String {
        spiral_core::span::span_id("line", &format!("{project}\n{line}\n{delivery}"))
    }

    pub fn folder(&self, id: &str) -> io::Result<PathBuf> {
        let plain = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric());
        match plain {
            true => Ok(self.dir.join(id)),
            false => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{id}` is not a run."),
            )),
        }
    }

    /// Begin a run. `false` when this delivery has one already.
    pub fn begin(&self, about: &About, yaml: &str) -> io::Result<bool> {
        std::fs::create_dir_all(&self.dir)?;
        let folder = self.folder(&about.id)?;
        // Made whole beside its place, then moved there: a stop halfway
        // leaves no half run that would swallow the delivery.
        let staged = self
            .dir
            .join(format!(".{}-{}", about.id, std::process::id()));
        if staged.exists() {
            std::fs::remove_dir_all(&staged)?;
        }
        std::fs::create_dir(&staged)?;
        std::fs::write(staged.join("line.yaml"), yaml)?;
        let text = serde_json::to_string_pretty(about).map_err(io::Error::from)?;
        std::fs::write(staged.join("run.json"), text)?;
        let began = Event {
            at: about.started,
            what: What::Began {
                delivery: about.delivery.clone(),
            },
        };
        std::fs::write(staged.join("events.jsonl"), line_of(&began)?)?;
        // A folder with files in it is never replaced by a rename.
        match std::fs::rename(&staged, &folder) {
            Ok(()) => Ok(true),
            Err(_) if folder.join("run.json").exists() => {
                std::fs::remove_dir_all(&staged)?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub fn about(&self, id: &str) -> io::Result<About> {
        let text = std::fs::read_to_string(self.folder(id)?.join("run.json"))?;
        serde_json::from_str(&text).map_err(io::Error::from)
    }

    /// The file the run runs.
    pub fn yaml(&self, id: &str) -> io::Result<String> {
        std::fs::read_to_string(self.folder(id)?.join("line.yaml"))
    }

    pub fn events(&self, id: &str) -> io::Result<Vec<Event>> {
        let mut file = File::open(self.folder(id)?.join("events.jsonl"))?;
        file.lock_shared()?;
        read(&mut file)
    }

    /// Whether a line of the record does not read, so that [`Self::events`]
    /// leaves something out.
    pub fn damaged(&self, id: &str) -> io::Result<bool> {
        let mut file = File::open(self.folder(id)?.join("events.jsonl"))?;
        file.lock_shared()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut lines = bytes.split(|byte| *byte == b'\n');
        Ok(lines.any(|line| !line.is_empty() && serde_json::from_slice::<Event>(line).is_err()))
    }

    /// Look at what happened and add to it, with nobody in between.
    pub fn add<T>(
        &self,
        id: &str,
        what: impl FnOnce(&[Event]) -> Result<(Vec<Event>, T), String>,
    ) -> io::Result<Result<T, String>> {
        let path = self.folder(id)?.join("events.jsonl");
        let mut file = OpenOptions::new().read(true).append(true).open(path)?;
        file.lock()?;
        let events = read(&mut file)?;
        let (more, out) = match what(&events) {
            Ok(found) => found,
            Err(why) => return Ok(Err(why)),
        };
        let mut text = String::new();
        for event in &more {
            text.push_str(&line_of(event)?);
        }
        if !text.is_empty() {
            // A line a crash cut off must not take the next one with it.
            if !ends_whole(&mut file)? {
                text.insert(0, '\n');
            }
            file.write_all(text.as_bytes())?;
            file.sync_data()?;
        }
        Ok(Ok(out))
    }

    pub fn blocked(&self, id: &str) -> Blocked {
        let text = self
            .folder(id)
            .and_then(|folder| std::fs::read_to_string(folder.join("blocked.json")));
        let text = text.unwrap_or_default();
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn set_blocked(&self, id: &str, blocked: &Blocked) -> io::Result<()> {
        let folder = self.folder(id)?;
        let staged = folder.join("blocked.tmp");
        std::fs::write(
            &staged,
            serde_json::to_string(blocked).map_err(io::Error::from)?,
        )?;
        std::fs::rename(staged, folder.join("blocked.json"))
    }

    /// Take the run to drive it; `None` while another program does.
    pub fn drive(&self, id: &str) -> io::Result<Option<Driving>> {
        // Not truncated on open: the file names the program that holds it.
        let file = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.folder(id)?.join("driver.lock"))?;
        // A program being started holds its parent's locks for a moment, so
        // one that was just given back may not be free yet.
        let end = Instant::now() + Duration::from_secs(1);
        loop {
            match file.try_lock() {
                Ok(()) => {
                    lock_holder::record(&file);
                    return Ok(Some(Driving { _lock: file }));
                }
                Err(TryLockError::WouldBlock) if Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    }

    /// The program that drives the run, as words for a refusal.
    pub fn driver(&self, id: &str) -> String {
        let folder = self.folder(id);
        folder.map_or_else(
            |_| String::new(),
            |folder| lock_holder::words(&folder.join("driver.lock")),
        )
    }

    /// Whether a program drives the run now.
    pub fn driven(&self, id: &str) -> bool {
        let file = self
            .folder(id)
            .and_then(|folder| File::open(folder.join("driver.lock")));
        // Held for no longer than the question; who wants to drive tries for
        // a second.
        file.is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
    }

    /// The newest run a project's line was started for.
    pub fn newest(&self, project: &str, line: &str) -> Option<About> {
        let all = self.all().into_iter();
        let mut own = all.filter(|one| one.parent.is_none() && one.project == project);
        own.find(|one| one.line == line)
    }

    /// Every run, newest first. One that does not read is left out.
    pub fn all(&self) -> Vec<About> {
        let folders = std::fs::read_dir(&self.dir).into_iter().flatten().flatten();
        let names = folders.filter_map(|entry| entry.file_name().into_string().ok());
        let mut all: Vec<About> = names.filter_map(|id| self.about(&id).ok()).collect();
        all.sort_by(|a, b| (b.started, &b.id).cmp(&(a.started, &a.id)));
        all
    }
}

fn line_of(event: &Event) -> io::Result<String> {
    let line = serde_json::to_string(event).map_err(io::Error::from)?;
    Ok(line + "\n")
}

/// A line that does not read is one a crash cut off: what it told did not
/// happen for the run, and is done again.
fn read(file: &mut File) -> io::Result<Vec<Event>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let lines = bytes.split(|byte| *byte == b'\n');
    Ok(lines
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect())
}

fn ends_whole(file: &mut File) -> io::Result<bool> {
    if file.seek(SeekFrom::End(0))? == 0 {
        return Ok(true);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last == *b"\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn about(id: &str) -> About {
        About {
            id: id.into(),
            line: "ship".into(),
            delivery: "one".into(),
            started: 5,
            ..About::default()
        }
    }

    fn heard(event: &str) -> Event {
        Event {
            at: 6,
            what: What::Heard {
                event: event.into(),
            },
        }
    }

    #[test]
    fn one_delivery_is_one_run() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let runs = LineRuns::open(home.path());
        let id = LineRuns::id("/p", "ship", "one");
        assert_ne!(id, LineRuns::id("/p", "ship", "two"));
        assert!(runs.begin(&about(&id), "a")?);
        assert!(!runs.begin(&about(&id), "b")?);
        assert_eq!(runs.yaml(&id)?, "a");
        assert_eq!(runs.all(), [about(&id)]);
        assert!(runs.begin(&about("../up"), "a").is_err());
        let first = runs.drive(&id)?;
        assert!(first.is_some() && runs.drive(&id)?.is_none());
        drop(first);
        assert!(runs.drive(&id)?.is_some());
        Ok(())
    }

    #[test]
    fn a_line_cut_off_costs_only_itself() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let runs = LineRuns::open(home.path());
        runs.begin(&about("a1"), "a")?;
        let path = runs.folder("a1")?.join("events.jsonl");
        let mut file = OpenOptions::new().append(true).open(path)?;
        file.write_all(b"{\"at\":7,\"did\":\"hea")?;
        let added = runs.add("a1", |events| {
            assert_eq!(events.len(), 1);
            Ok((vec![heard("x"), heard("y")], ()))
        })?;
        assert_eq!(added, Ok(()));
        let refused: Result<(), String> = runs.add("a1", |_| Err("no".into()))?;
        assert!(refused.is_err());
        assert_eq!(runs.events("a1")?[1..], [heard("x"), heard("y")]);
        Ok(())
    }
}
