//! Name a journal (a daemon log or the ledger) that cannot be read or
//! parsed (issue #6057): one line per file version, carrying the path and a
//! coarse reason and never a byte of the file.

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// Why a journal could not be used.
pub const INVALID_JSON: &str = "invalid_json";
pub const WRONG_SHAPE: &str = "wrong_shape";

/// The reason of a failed read. The error's own text is never used.
pub fn io_reason(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::PermissionDenied => "permission_denied",
        io::ErrorKind::InvalidData => "not_utf8",
        _ => "io_error",
    }
}

/// Size, modification time and inode: zeros when the file cannot be asked.
type Version = (u64, i64, i64, u64);

/// The last reported version of each path, for this process.
static REPORTED: Mutex<Option<HashMap<PathBuf, Version>>> = Mutex::new(None);

/// The diagnostic line. The path is quoted, so it cannot add a line.
fn line(path: &Path, reason: &str) -> String {
    format!("spiral: unreadable journal path={path:?} reason={reason}")
}

/// Write the line to stderr unless this version of the file was already
/// named. Returns whether it wrote.
pub fn report(path: &Path, reason: &'static str) -> bool {
    let version = std::fs::metadata(path).map_or((0, 0, 0, 0), |meta| {
        (meta.len(), meta.mtime(), meta.mtime_nsec(), meta.ino())
    });
    let mut held = REPORTED.lock().unwrap_or_else(PoisonError::into_inner);
    let seen = held.get_or_insert_with(HashMap::new);
    let new = seen.insert(path.to_path_buf(), version) != Some(version);
    if new {
        eprintln!("{}", line(path, reason));
    }
    new
}

#[cfg(test)]
mod tests {
    use super::*;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn one_line_per_file_version() -> Tested {
        let path = std::env::temp_dir().join(format!("spiral-fault-{}", std::process::id()));
        std::fs::write(&path, "{broken")?;
        assert!(report(&path, INVALID_JSON));
        assert!(!report(&path, INVALID_JSON));
        std::fs::write(&path, "{broken again")?;
        assert!(report(&path, INVALID_JSON));
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn the_line_is_the_path_and_the_reason_only() {
        assert_eq!(
            line(Path::new("/a\nb/ledger.json"), INVALID_JSON),
            "spiral: unreadable journal path=\"/a\\nb/ledger.json\" reason=invalid_json"
        );
        let secret = io::Error::new(io::ErrorKind::InvalidData, "SECRET");
        assert_eq!(io_reason(&secret), "not_utf8");
    }
}
