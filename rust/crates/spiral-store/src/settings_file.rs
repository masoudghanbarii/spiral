//! `settings.json` under the Spiral home, as a JSON object. It has two
//! writers (the app's save and `spiral serve`'s port), so every change
//! goes through [`update`]: one lock, a re-read, one rename (issue #5280).

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use spiral_core::serde_json::{self, Map, Value};

/// The settings file's name under the Spiral home.
const FILE_NAME: &str = "settings.json";

/// The file's fields; `None` when there is no file yet. A file that cannot
/// be read, or is not a JSON object, is an error.
pub fn read(home: &Path) -> io::Result<Option<Map<String, Value>>> {
    let text = match fs::read_to_string(home.join(FILE_NAME)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Change the fields and put the file in its place in one go. A second
/// writer waits. A file [`read`] refuses is left as it is.
pub fn update(home: &Path, change: impl FnOnce(&mut Map<String, Value>)) -> io::Result<()> {
    fs::create_dir_all(home)?;
    let lock = fs::File::create(home.join("settings.lock"))?;
    lock.lock()?;
    let mut fields = read(home)?.unwrap_or_default();
    change(&mut fields);
    let text = serde_json::to_string_pretty(&fields).map_err(io::Error::from)?;
    // A symlinked settings file stays a link: the rename goes to its target.
    let path = home.join(FILE_NAME);
    // A link whose target is not there yet has no canonical path: follow
    // it by hand.
    let path = fs::canonicalize(&path)
        .or_else(|_| fs::read_link(&path).map(|target| home.join(target)))
        .unwrap_or(path);
    let staged = crate::staged::beside(&path);
    crate::staged::or_remove(&staged, || {
        let mut file = fs::File::create(&staged)?;
        if let Ok(old) = fs::metadata(&path) {
            file.set_permissions(old.permissions())?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&staged, &path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temp home")
    }

    #[test]
    fn a_file_it_cannot_parse_is_never_replaced() {
        for broken in ["{not json", "[1]", ""] {
            let home = home();
            let path = home.path().join(FILE_NAME);
            fs::write(&path, broken).unwrap();
            assert!(read(home.path()).is_err());
            assert!(update(home.path(), |_| {}).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), broken);
        }
    }

    #[test]
    fn concurrent_writers_lose_nothing_and_leave_no_temp_file() {
        let home = home();
        fs::write(home.path().join(FILE_NAME), r#"{"unknown": 1}"#).unwrap();
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let home = home.path();
                scope.spawn(move || {
                    for n in 0..10 {
                        update(home, |fields| {
                            fields.insert(format!("{writer}-{n}"), Value::Null);
                        })
                        .unwrap();
                    }
                });
            }
        });
        let fields = read(home.path()).unwrap().unwrap();
        assert_eq!(fields.len(), 81, "every write and the unknown key");
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_with_no_target_yet_is_written_through() {
        let home = home();
        let target = home.path().join("dotfiles.json");
        let link = home.path().join(FILE_NAME);
        std::os::unix::fs::symlink("dotfiles.json", &link).unwrap();
        update(home.path(), |_| {}).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "{}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_stays_a_link_with_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let home = home();
        let target = home.path().join("dotfiles.json");
        fs::write(&target, "{}").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        let link = home.path().join(FILE_NAME);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        update(home.path(), |fields| {
            fields.insert("a".into(), Value::Bool(true));
        })
        .unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(fs::read_to_string(&target).unwrap().contains("true"));
        let mode = fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
