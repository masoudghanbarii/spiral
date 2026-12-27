//! Who has the run's folder. A container has it alone, and until what it left
//! was looked through no other step gets it: git runs what a `.git` names,
//! and a container may have written one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::hands::Desk;
use super::tree::{git, read, remove, strip, LEFT};
use super::Trouble;
use crate::harness::{find, Group};

/// How long the program that runs containers may take to end one.
const ENDS: Duration = Duration::from_secs(20);
/// Blocks that only ask a service, some for hours: the folder is not theirs.
const AWAY: [&str; 7] = [
    "gate.ci",
    "integration.slack",
    "integration.jira",
    "integration.linear",
    "integration.rest",
    "notify.slack",
    "notify.webhook",
];

/// How many steps work in each folder; `None` is a container, alone.
#[derive(Default)]
pub struct Holds(Mutex<BTreeMap<PathBuf, Option<usize>>>);

pub struct Hold<'a> {
    all: &'a Holds,
    folder: PathBuf,
}

impl Holds {
    fn take(&self, folder: &Path, alone: bool) -> Option<Hold<'_>> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let next = match (all.get(folder), alone) {
            (None, true) => None,
            (None, false) => Some(1),
            (Some(Some(count)), false) => Some(count + 1),
            _ => return None,
        };
        all.insert(folder.into(), next);
        Some(Hold {
            all: self,
            folder: folder.into(),
        })
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        let mut all = self.all.0.lock().unwrap_or_else(PoisonError::into_inner);
        match all.get_mut(&self.folder) {
            Some(Some(count)) if *count > 1 => *count -= 1,
            _ => drop(all.remove(&self.folder)),
        }
    }
}

/// What must be known to clean the folder after a container, also when Spiral
/// itself was cut off. It lies beside the folder while a container has it.
#[derive(Serialize, Deserialize)]
pub struct Mark {
    pub docker: String,
    pub container: String,
    /// What the folder's own `.git` says.
    pub link: String,
}

impl Mark {
    fn path(folder: &Path) -> PathBuf {
        folder.join("tree.container")
    }

    pub fn there(folder: &Path) -> bool {
        Mark::path(folder).symlink_metadata().is_ok()
    }

    pub fn write(&self, folder: &Path) -> std::io::Result<()> {
        // Whole or not at all: half a mark could never be cleaned.
        let new = folder.join("tree.container.new");
        std::fs::write(&new, serde_json::to_string(self)?)?;
        std::fs::rename(new, Mark::path(folder))
    }

    /// End the container, then take out what git could run. Nothing calls git
    /// in the folder before this went well. Says whether there was something.
    pub fn look(&self, folder: &Path) -> Result<bool, String> {
        ended(&self.docker, &self.container)?;
        let dir = folder.join("tree");
        let link = dir.join(".git");
        let plain = link.symlink_metadata().is_ok_and(|one| one.is_file());
        let same = std::fs::read(&link).is_ok_and(|now| now == self.link.as_bytes());
        let moved = !plain || !same;
        if moved {
            let _ = remove(&link);
            std::fs::write(&link, &self.link)
                .map_err(|error| format!("{}: {error}", link.display()))?;
        }
        Ok(strip(&dir)? || moved)
    }

    /// The same, and drop what is not committed. Then the folder is free.
    pub fn clean(folder: &Path) -> Result<(), String> {
        let path = Mark::path(folder);
        let words = |error: std::io::Error| format!("{}: {error}", path.display());
        let text = std::fs::read_to_string(&path).map_err(words)?;
        let mark: Mark = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        mark.look(folder)?;
        let dir = folder.join("tree");
        git(&dir, &["reset", "-q", "--hard"])?;
        git(&dir, &["clean", "-ffdq"])?;
        std::fs::remove_file(&path).map_err(words)
    }
}

impl Desk<'_> {
    /// The run's folder for as long as the step works. Until it is free the
    /// step waits, and a person can read why.
    pub(super) fn hold(&self) -> Result<Option<Hold<'_>>, Trouble> {
        if AWAY.contains(&self.work.step.block.as_str()) {
            return Ok(None);
        }
        let folder = self.work.folder;
        let busy = || Trouble::Blocked(vec!["Another step works in the run's folder".into()]);
        let take = |alone| self.hands.holds.take(folder, alone).ok_or_else(busy);
        if Mark::there(folder) {
            let _alone = take(true)?;
            if Mark::there(folder) {
                Mark::clean(folder).map_err(|why| {
                    Trouble::Blocked(vec![format!(
                        "A container left the run's folder unfit, and it could not be cleaned: {why}"
                    )])
                })?;
            }
        }
        let hold = take(self.work.step.block == "local.docker")?;
        match Mark::there(folder) {
            true => Err(busy()),
            false => Ok(Some(hold)),
        }
    }
}

/// End a container, whether it is there or not.
pub fn ended(docker: &str, name: &str) -> Result<(), String> {
    let mut end = Command::new(find(docker).unwrap_or_else(|| docker.into()));
    end.args(["rm", "--force", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut group = Group::start(&mut end).map_err(|error| format!("{docker}: {error}"))?;
    let said = read(group.0.stderr.take());
    let until = Instant::now() + ENDS;
    let status = loop {
        match group.0.try_wait().map_err(|error| error.to_string())? {
            Some(status) => break status,
            None if Instant::now() >= until => {
                return Err(format!("{docker} does not answer"));
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let said = said.text(Instant::now() + LEFT);
    let gone = said.to_lowercase().contains("no such container");
    match status.success() || gone {
        true => Ok(()),
        false => Err(format!(
            "{docker} did not end the container `{name}`: {}",
            spiral_core::redact::redact(said.trim())
        )),
    }
}
