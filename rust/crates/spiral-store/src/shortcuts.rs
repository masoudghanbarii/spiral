//! The person's own keyboard bindings, in `shortcuts.json` under the Spiral
//! home (issue #4692): each changed shortcut's name and its keys.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

const FILE: &str = "shortcuts.json";

/// The bindings as saved. No file means none were changed.
pub fn read(home: &Path) -> io::Result<BTreeMap<String, String>> {
    let text = match std::fs::read(home.join(FILE)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    serde_json::from_slice(&text).map_err(io::Error::other)
}

/// Keep `bindings`, whole or not at all.
pub fn write(home: &Path, bindings: &BTreeMap<String, String>) -> io::Result<()> {
    std::fs::create_dir_all(home)?;
    let text = serde_json::to_vec_pretty(bindings).map_err(io::Error::other)?;
    let next = home.join(format!("{FILE}.{}.tmp", std::process::id()));
    std::fs::write(&next, text)?;
    std::fs::rename(&next, home.join(FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_is_read_back_and_a_broken_file_says_so() -> io::Result<()> {
        let home = std::env::temp_dir().join(format!("spiral-shortcuts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert!(read(&home)?.is_empty());
        let mine = BTreeMap::from([("palette".to_string(), "cmd-shift-p".to_string())]);
        write(&home, &mine)?;
        assert_eq!(read(&home)?, mine);
        std::fs::write(home.join(FILE), "not json")?;
        assert!(read(&home).is_err());
        std::fs::remove_dir_all(home)
    }
}
