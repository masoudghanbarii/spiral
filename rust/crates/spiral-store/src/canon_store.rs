//! The canon (issue #5220): `$SPIRAL_HOME/memory/canon.jsonl`, one entry a
//! line, only ever appended to.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use spiral_core::memory_tiers::{canon_entry, CanonEntry};

fn path(home: &Path) -> PathBuf {
    home.join("memory").join("canon.jsonl")
}

/// Every entry, oldest first. A line that does not parse is an error: a
/// canon read in part could show a superseded statement as current.
pub fn read(home: &Path) -> io::Result<Vec<CanonEntry>> {
    let text = match fs::read_to_string(path(home)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(io::Error::other))
        .collect()
}

/// Append one statement, under a lock so two writers cannot share an id.
pub fn append(
    home: &Path,
    subject: &str,
    statement: &str,
    author: &str,
    ts: &str,
    supersedes: Option<u64>,
) -> io::Result<CanonEntry> {
    let file = path(home);
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)?;
    log.lock()?;
    let entry = canon_entry(&read(home)?, subject, statement, author, ts, supersedes)
        .map_err(io::Error::other)?;
    let mut line = serde_json::to_string(&entry).map_err(io::Error::other)?;
    line.push('\n');
    log.write_all(line.as_bytes())?;
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn superseding_appends_and_a_bad_line_is_loud() -> io::Result<()> {
        let home = std::env::temp_dir().join(format!("spiral-canon-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        append(&home, "s", "old", "a", "t", None)?;
        let new = append(&home, "s", "new", "a", "t", Some(1))?;
        assert_eq!(new.id, 2);
        let log = read(&home)?;
        assert_eq!(log[0].statement, "old");
        fs::write(path(&home), "not json\n")?;
        assert!(read(&home).is_err());
        fs::remove_dir_all(&home)
    }
}
