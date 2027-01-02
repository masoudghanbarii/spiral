//! The proposed changes of factory lines (#4959 W91, W93):
//! `proposals/<id>.json` in the store home, one file each. A change is made
//! under a lock, so two windows cannot both decide.

use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use spiral_core::factory_line::proposal::Proposal;
use spiral_core::factory_line::{is_name, FILE_NAME};

pub fn folder(home: &Path) -> PathBuf {
    home.join("proposals")
}

fn file(home: &Path, id: &str) -> io::Result<PathBuf> {
    match is_name(id) {
        true => Ok(folder(home).join(format!("{id}.json"))),
        false => Err(io::Error::new(ErrorKind::InvalidInput, "no proposal's id")),
    }
}

/// The proposals that read, newest first, and how many do not.
#[derive(Debug, Default)]
pub struct All {
    pub proposals: Vec<Proposal>,
    pub unreadable: usize,
}

pub fn all(home: &Path) -> io::Result<All> {
    let mut all = All::default();
    let entries = match fs::read_dir(folder(home)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(all),
        Err(error) => return Err(error),
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().is_none_or(|kind| kind != "json") {
            continue;
        }
        match read(&path) {
            Ok(one) => all.proposals.push(one),
            Err(_) => all.unreadable += 1,
        }
    }
    all.proposals
        .sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.id.cmp(&b.id)));
    Ok(all)
}

fn read(path: &Path) -> io::Result<Proposal> {
    serde_json::from_slice(&fs::read(path)?).map_err(io::Error::from)
}

/// Write `bytes` to `path`, whole or not at all.
fn put(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let part = path.with_extension(format!("{}.part", std::process::id()));
    let done = (|| {
        fs::write(&part, bytes)?;
        if let Ok(old) = fs::metadata(path) {
            fs::set_permissions(&part, old.permissions())?;
        }
        fs::rename(&part, path)
    })();
    done.inspect_err(|_| {
        let _ = fs::remove_file(&part);
    })
}

/// Put `text` in the factory file of the project in `dir`, whole or not at
/// all. A link goes on pointing where it did.
pub fn write_line(dir: &Path, text: &str) -> io::Result<()> {
    let named = dir.join(FILE_NAME);
    let file = fs::canonicalize(&named).unwrap_or(named);
    put(&file, text.as_bytes())
}

fn lock(home: &Path) -> io::Result<File> {
    fs::create_dir_all(folder(home))?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder(home).join(".lock"))?;
    file.lock()?;
    Ok(file)
}

/// Keep a new proposal. One with this id is never written over.
pub fn add(home: &Path, one: &Proposal) -> io::Result<()> {
    let path = file(home, &one.id)?;
    let _held = lock(home)?;
    if path.exists() {
        return Err(ErrorKind::AlreadyExists.into());
    }
    put(&path, &serde_json::to_vec_pretty(one)?)
}

/// Read the proposal `id`, let `change` work on it and keep the result, all
/// under the lock. Nothing is written when `change` refuses.
pub fn change<T>(
    home: &Path,
    id: &str,
    change: impl FnOnce(&mut Proposal) -> Result<T, String>,
) -> Result<T, String> {
    let words = |error: io::Error| format!("The proposal cannot be kept: {error}");
    let path = file(home, id).map_err(words)?;
    let _held = lock(home).map_err(words)?;
    let mut one = read(&path).map_err(|error| format!("The proposal cannot be read: {error}"))?;
    let out = change(&mut one)?;
    let bytes = serde_json::to_vec_pretty(&one).map_err(|error| words(error.into()))?;
    put(&path, &bytes).map_err(words)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(id: &str, created: u64) -> Proposal {
        Proposal {
            id: id.into(),
            project: "p".into(),
            signature: "s".into(),
            title: "t".into(),
            reasoning: "r".into(),
            base: "a".into(),
            text: "b".into(),
            created,
            decision: None,
            applied: None,
        }
    }

    #[test]
    fn a_proposal_is_kept_decided_and_read_again() -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        assert!(all(home.path())?.proposals.is_empty());
        add(home.path(), &one("first", 1))?;
        add(home.path(), &one("second", 2))?;
        assert!(add(home.path(), &one("first", 3)).is_err());
        assert!(add(home.path(), &one("../out", 3)).is_err());
        change(home.path(), "first", |p| p.decide(false, "me", 9))?;
        assert!(change(home.path(), "first", |p| p.decide(true, "me", 10)).is_err());
        fs::write(folder(home.path()).join("bad.json"), "{")?;
        let read = all(home.path())?;
        assert_eq!(read.unreadable, 1);
        let ids: Vec<&str> = read.proposals.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["second", "first"]);
        let by = read.proposals[1].decision.as_ref().map(|d| d.by.as_str());
        assert_eq!(by, Some("me"));
        Ok(())
    }
}
