//! What is connected: `connections.json` in the store home. It holds who is
//! signed in, what was granted and for which projects. A key is never in it:
//! keys stand in the system's keychain (issue #3997).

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
