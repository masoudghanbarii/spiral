//! What the CI gate has seen of one commit's checks, kept on disk (issue
//! #5262). A check that was running and leaves the list has not ended: the
//! gate waits for it, and after a while says it is lost. A restart reads the
//! same file, so it waits on the same checks.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use spiral_core::ci_poll::Ending;

use super::code::Checked;

/// One check as the gate last knew it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    name: String,
    /// Whether it passed; `None` while it runs.
    passed: Option<bool>,
    /// Since when a running check is off the list, in Unix milliseconds.
    gone: Option<u64>,
}

/// The running checks that are off the list.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Missing {
    /// Still waited for.
    pub waiting: Vec<String>,
    /// Gone for too long. They are forgotten, so a new try looks afresh.
    pub lost: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Watch {
    checks: BTreeMap<String, Entry>,
}

impl Watch {
    fn path(folder: &Path, commit: &str) -> PathBuf {
        folder.join(format!("checks-{commit}.json"))
    }

    /// What is kept of `commit`. A file that cannot be read is an error:
    /// to drop it would forget what is still running.
    pub fn load(folder: &Path, commit: &str) -> io::Result<Watch> {
        match std::fs::read(Watch::path(folder, commit)) {
            Ok(text) => serde_json::from_slice(&text).map_err(io::Error::from),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Watch::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, folder: &Path, commit: &str) -> io::Result<()> {
        let staged = folder.join(format!("checks-{commit}.tmp"));
        std::fs::write(&staged, serde_json::to_vec(self)?)?;
        std::fs::rename(staged, Watch::path(folder, commit))
    }

    /// Take in one list of checks, read at `now`. A running check that is
    /// off the list for `hold` milliseconds is lost.
    pub fn observe(&mut self, listed: &[Checked], now: u64, hold: u64) -> Missing {
        // A rerun has new ids; its workflow and name stay.
        let mut seen: BTreeMap<String, Entry> = BTreeMap::new();
        for one in listed {
            let passed = match one.ending {
                Ending::Passed | Ending::Neutral => Some(true),
                Ending::Failed => Some(false),
                Ending::Running => None,
            };
            let key = format!("{}/{}", one.workflow.unwrap_or(0), one.name);
            let entry = seen.entry(key).or_insert_with(|| Entry {
                name: one.name.clone(),
                passed,
                gone: None,
            });
            // Two of one name: one that runs or failed speaks for both.
            entry.passed = entry.passed.zip(passed).map(|(a, b)| a && b);
        }
        let mut missing = Missing::default();
        self.checks.retain(|key, entry| {
            if seen.contains_key(key) || entry.passed.is_some() {
                return true;
            }
            let since = *entry.gone.get_or_insert(now);
            let lost = now.saturating_sub(since) >= hold;
            match lost {
                true => missing.lost.push(entry.name.clone()),
                false => missing.waiting.push(entry.name.clone()),
            }
            !lost
        });
        self.checks.extend(seen);
        missing
    }

    /// How many checks have ended, as far as it was seen.
    pub fn ended(&self) -> usize {
        let ended = self.checks.values().filter(|one| one.passed.is_some());
        ended.count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str, ending: Ending) -> Checked {
        Checked {
            name: name.into(),
            ending,
            id: None,
            workflow: None,
        }
    }

    #[test]
    fn a_running_check_that_vanishes_is_waited_for_and_then_lost() {
        let mut watch = Watch::default();
        let both = [
            check("fast", Ending::Passed),
            check("slow", Ending::Running),
        ];
        assert_eq!(watch.observe(&both, 0, 100), Missing::default());
        let one = [check("fast", Ending::Passed)];
        assert_eq!(watch.observe(&one, 10, 100).waiting, ["slow"]);
        assert_eq!(watch.observe(&one, 109, 100).waiting, ["slow"]);
        assert_eq!(watch.observe(&one, 110, 100).lost, ["slow"]);
        assert_eq!(watch.observe(&one, 111, 100), Missing::default());
    }

    #[test]
    fn a_check_that_comes_back_starts_its_wait_again() {
        let mut watch = Watch::default();
        let slow = [check("slow", Ending::Running)];
        watch.observe(&slow, 0, 100);
        watch.observe(&[], 10, 100);
        watch.observe(&slow, 50, 100);
        assert_eq!(watch.observe(&[], 120, 100).waiting, ["slow"]);
    }

    #[test]
    fn ended_checks_survive_a_restart_and_leaving_the_list() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let mut watch = Watch::default();
        let listed = [check("a", Ending::Failed), check("b", Ending::Running)];
        watch.observe(&listed, 0, 100);
        watch.save(folder.path(), "abc")?;
        let mut back = Watch::load(folder.path(), "abc")?;
        assert_eq!(back, watch);
        assert_eq!(back.observe(&[], 5, 100).waiting, ["b"]);
        assert_eq!(back.ended(), 1);
        assert_eq!(Watch::load(folder.path(), "other")?, Watch::default());
        std::fs::write(folder.path().join("checks-bad.json"), "{")?;
        assert!(Watch::load(folder.path(), "bad").is_err());
        Ok(())
    }
}
