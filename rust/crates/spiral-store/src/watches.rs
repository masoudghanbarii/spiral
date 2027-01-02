//! The projects whose lines start by themselves, and how each trigger does
//! (issue #3998): `watches.json` in the store home. The canvas shows a
//! trigger's mode and health from here.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// By the project's folder.
pub type Watches = BTreeMap<String, Watched>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Watched {
    /// The person turned it on.
    pub on: bool,
    /// When a webhook last came for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hooked: Option<u64>,
    /// By the trigger's own key.
    pub triggers: BTreeMap<String, Health>,
    /// What is wrong with the file itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// How one trigger does.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Health {
    /// How it hears of work, in a person's words.
    pub mode: String,
    /// When it last looked, and when it does next.
    pub looked: u64,
    pub next: u64,
    /// How far the clock stood from UTC at the last look.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<i64>,
    /// The seconds between the two.
    pub wait: u64,
    /// When it last started a run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
    /// Why it does not work now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The issues it knows. `None` before its first look.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known: Option<BTreeSet<String>>,
    /// The service's own mark for its last answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

fn path(home: &Path) -> PathBuf {
    home.join("watches.json")
}

pub fn read(home: &Path) -> io::Result<Watches> {
    match std::fs::read_to_string(path(home)) {
        Ok(text) => serde_json::from_str(&text).map_err(io::Error::from),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Watches::new()),
        Err(error) => Err(error),
    }
}

/// Change the file in one go; a second program that does waits.
pub fn change<T>(home: &Path, change: impl FnOnce(&mut Watches) -> T) -> io::Result<T> {
    std::fs::create_dir_all(home)?;
    let lock = std::fs::File::create(home.join("watches.lock"))?;
    lock.lock()?;
    let mut all = read(home)?;
    let out = change(&mut all);
    let text = serde_json::to_string_pretty(&all).map_err(io::Error::from)?;
    let staged = home.join("watches.tmp");
    let mut file = std::fs::File::create(&staged)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&staged, path(home))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_kept_and_a_broken_file_is_not_written_over() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        change(home.path(), |all| {
            all.entry("/p".into()).or_default().on = true;
        })?;
        assert!(read(home.path())?.get("/p").is_some_and(|one| one.on));
        std::fs::write(path(home.path()), "{")?;
        assert!(change(home.path(), Watches::clear).is_err());
        assert_eq!(std::fs::read_to_string(path(home.path()))?, "{");
        Ok(())
    }
}
