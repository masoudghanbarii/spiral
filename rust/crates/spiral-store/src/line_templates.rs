//! The factory lines a person keeps to start other projects from (issue
//! #3999): `templates/<name>.yaml` in the store home. The shared ones are in
//! `spiral_core::factory_line::draft`.

use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

pub fn folder(home: &Path) -> PathBuf {
    home.join("templates")
}

/// Every template of the person's own, by name.
pub fn all(home: &Path) -> io::Result<Vec<(String, String)>> {
    let entries = match std::fs::read_dir(folder(home)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut all = Vec::new();
    for path in entries.flatten().map(|entry| entry.path()) {
        let name = path.file_stem().and_then(|name| name.to_str());
        let yaml = path.extension().is_some_and(|kind| kind == "yaml");
        // One that does not read must not hide the others.
        if let (true, Some(name), Ok(text)) = (yaml, name, std::fs::read_to_string(&path)) {
            all.push((name.to_string(), text));
        }
    }
    all.sort();
    Ok(all)
}

/// Keep `text` under `name`. One that is there already stays as it is, and
/// that is an error.
pub fn keep(home: &Path, name: &str, text: &str) -> io::Result<PathBuf> {
    if !spiral_core::factory_line::is_name(name) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "this is no line's name",
        ));
    }
    std::fs::create_dir_all(folder(home))?;
    let path = folder(home).join(format!("{name}.yaml"));
    let mut file = std::fs::File::create_new(&path)?;
    let wrote = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    if let Err(error) = wrote {
        // Half a template would hold the name.
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_template_is_never_written_over() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        assert!(all(home.path())?.is_empty());
        keep(home.path(), "ship", "one")?;
        let again = keep(home.path(), "ship", "two").map_err(|error| error.kind());
        assert_eq!(again.err(), Some(ErrorKind::AlreadyExists));
        assert!(keep(home.path(), "../ship", "x").is_err());
        std::fs::write(folder(home.path()).join("notes.txt"), "x")?;
        assert_eq!(all(home.path())?, [("ship".to_string(), "one".to_string())]);
        Ok(())
    }
}
