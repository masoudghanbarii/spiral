//! What is connected: `connections.json` in the store home. It holds who is
//! signed in, what was granted and for which projects. A key is never in it:
//! keys stand in the system's keychain (issue #3997).

use serde::{Deserialize, Serialize};
use spiral_core::connectors::Connections;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub fn path(home: &Path) -> PathBuf {
    home.join("connections.json")
}

/// No file is no connection; one that does not read is an error, so nothing
/// writes over it.
pub fn read(home: &Path) -> io::Result<Connections> {
    match std::fs::read_to_string(path(home)) {
        Ok(text) => serde_json::from_str(&text).map_err(io::Error::from),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Connections::new()),
        Err(error) => Err(error),
    }
}

/// Change the file and put it in its place in one go. A second program that
/// changes it at the same time waits.
pub fn change<T>(home: &Path, change: impl FnOnce(&mut Connections) -> T) -> io::Result<T> {
    std::fs::create_dir_all(home)?;
    let lock = std::fs::File::create(home.join("connections.lock"))?;
    lock.lock()?;
    let mut all = read(home)?;
    let out = change(&mut all);
    let text = serde_json::to_string_pretty(&all).map_err(io::Error::from)?;
    let staged = home.join(format!("connections.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&staged)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&staged, path(home))?;
    Ok(out)
}

/// How one renewal of a key ended. It holds no key, address or answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refresh {
    pub at: u64,
    pub id: String,
    /// The reason's category; `None` when the key was renewed.
    pub failed: Option<String>,
}

/// The log is put aside (one earlier file stays) when it grows past this.
const LOG_LIMIT: u64 = 1 << 20;

pub fn refresh_log_path(home: &Path) -> PathBuf {
    home.join("connection-refreshes.jsonl")
}

/// Add one line to the log of key renewals.
pub fn log_refresh(home: &Path, one: &Refresh) -> io::Result<()> {
    let path = refresh_log_path(home);
    if std::fs::metadata(&path).is_ok_and(|found| found.len() > LOG_LIMIT) {
        std::fs::rename(&path, path.with_extension("jsonl.old"))?;
    }
    let mut line = serde_json::to_string(one).map_err(io::Error::from)?;
    line.push('\n');
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(line.as_bytes())
}

/// The newest renewal of one connection's key. A line that does not read
/// (a cut-off write) is passed over.
pub fn last_refresh(home: &Path, id: &str) -> Option<Refresh> {
    let text = std::fs::read_to_string(refresh_log_path(home)).ok()?;
    let lines = text.lines().rev();
    let mut all = lines.filter_map(|line| serde_json::from_str::<Refresh>(line).ok());
    all.find(|one| one.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::connectors::{Connection, Reach};

    #[test]
    fn a_change_is_there_when_it_is_read_again() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        assert!(read(home.path())?.is_empty());
        let one = Connection {
            reach: Reach::Projects(vec!["/p".into()]),
            scopes: vec!["github-pr".into()],
            account: "ada".into(),
            ..Connection::default()
        };
        change(home.path(), |all| all.insert("github".into(), one.clone()))?;
        assert_eq!(read(home.path())?.get("github"), Some(&one));
        std::fs::write(path(home.path()), "{ broken")?;
        assert!(change(home.path(), |all| all.clear()).is_err());
        assert_eq!(std::fs::read_to_string(path(home.path()))?, "{ broken");
        Ok(())
    }
}
