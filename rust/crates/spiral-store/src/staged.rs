//! A write staged beside its file and renamed over it leaves nothing
//! behind when it fails (issue #6032).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary name beside `path` that no other writer holds.
pub(crate) fn beside(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut name = path.as_os_str().to_os_string();
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".{}-{next}.tmp", std::process::id()));
    name.into()
}

/// Run `write`, which fills `staged` and renames it into place. When it
/// fails, `staged` is removed and `write`'s own error comes back.
pub(crate) fn or_remove(staged: &Path, write: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let result = write();
    if result.is_err() {
        match fs::remove_file(staged) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                eprintln!("spiral: could not remove {}: {error}", staged.display());
            }
            _ => {}
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_write_leaves_the_old_file_and_no_other() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("state.json");
        fs::write(&path, "old")?;
        let staged = beside(&path);
        let failed = or_remove(&staged, || {
            fs::write(&staged, "ha")?;
            Err(io::Error::other("disk full"))
        });
        assert_eq!(failed.map_err(|e| e.to_string()), Err("disk full".into()));
        assert_eq!(fs::read_to_string(&path)?, "old");
        assert_eq!(fs::read_dir(home.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_failed_removal_does_not_hide_the_write_error() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let staged = beside(&home.path().join("state.json"));
        // A folder in its place: `remove_file` cannot take it away.
        let failed = or_remove(&staged, || {
            fs::create_dir(&staged)?;
            Err(io::Error::other("disk full"))
        });
        assert_eq!(failed.map_err(|e| e.to_string()), Err("disk full".into()));
        Ok(())
    }
}
