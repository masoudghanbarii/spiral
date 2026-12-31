//! A project's factory file on disk.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use spiral_core::factory_line::FILE_NAME;

/// The file's text; `None` when the project has none. A file that is there
/// and cannot be read is an error, so nothing is written over it.
pub fn read(dir: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(dir.join(FILE_NAME)) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The file as the project's last commit has it.
pub fn committed(dir: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(["show", &format!("HEAD:./{FILE_NAME}")])
        .output()
        .ok()?;
    let text = output.status.success().then_some(output.stdout)?;
    String::from_utf8(text).ok()
}

/// Put `text` in the file, whole or not at all.
pub use spiral_store::line_proposals::write_line as write;

#[cfg(test)]
mod tests {
    use super::{read, write};
    use spiral_core::factory_line::FILE_NAME;

    #[test]
    fn a_file_is_written_whole_and_a_link_stays_a_link() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(format!("spiral-factory-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shared"))?;
        assert_eq!(read(&dir)?, None);
        write(&dir, "one")?;
        assert_eq!(read(&dir)?.as_deref(), Some("one"));
        std::fs::rename(dir.join(FILE_NAME), dir.join("shared/line.yaml"))?;
        std::os::unix::fs::symlink("shared/line.yaml", dir.join(FILE_NAME))?;
        write(&dir, "two")?;
        assert_eq!(
            std::fs::read_to_string(dir.join("shared/line.yaml"))?,
            "two"
        );
        assert!(std::fs::symlink_metadata(dir.join(FILE_NAME))?.is_symlink());
        // Nothing is left beside them.
        assert_eq!(std::fs::read_dir(dir.join("shared"))?.count(), 1);
        // A file that is no text is an error, not an absent one.
        std::fs::write(dir.join("shared/line.yaml"), [0xff, 0xfe])?;
        assert!(read(&dir).is_err());
        std::fs::remove_dir_all(&dir)
    }
}
