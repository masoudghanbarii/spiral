//! The New agent conversation's unsent prompts (issue #5086), one per
//! project, kept in Spiral's home so that a restart does not lose them.

use spiral_core::redact::redact;
use spiral_core::serde_json;
use std::collections::BTreeMap;
use std::path::Path;

const FILE: &str = "gpui-drafts.json";

/// Unsent words by project, as `owner/repo`; `""` is the window in none.
pub type Drafts = BTreeMap<String, String>;

/// The drafts kept. Nothing kept is no error; a file that does not read is,
/// and it is left as it is.
pub fn read(home: &Path) -> Result<Drafts, String> {
    let file = home.join(FILE);
    let said = |why: &dyn std::fmt::Display| format!("{}: {why}", file.display());
    match std::fs::read(&file) {
        Ok(text) => {
            let drafts: Drafts = serde_json::from_slice(&text).map_err(|why| said(&why))?;
            // A file written before keys were struck out is put right.
            let struck = struck(&drafts);
            if struck != drafts {
                write(home, &struck)?;
            }
            Ok(struck)
        }
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => Ok(Drafts::new()),
        Err(why) => Err(said(&why)),
    }
}

/// The drafts with the keys struck out, as `sessions.json` has them.
fn struck(drafts: &Drafts) -> Drafts {
    let all = drafts.iter();
    all.map(|(project, words)| (project.clone(), redact(words)))
        .collect()
}

/// Keep `drafts` in place of what was there, whole or not at all. Keys are
/// struck out.
pub fn write(home: &Path, drafts: &Drafts) -> Result<(), String> {
    let said = |why: std::io::Error| format!("{}: {why}", home.join(FILE).display());
    let text = serde_json::to_vec(&struck(drafts)).map_err(|why| why.to_string())?;
    std::fs::create_dir_all(home).map_err(said)?;
    let part = home.join(format!("{FILE}.{}.part", std::process::id()));
    write_private(&part, &text).map_err(said)?;
    std::fs::rename(&part, home.join(FILE)).map_err(said)
}

/// Prompts can hold anything a person types: the file is theirs alone.
fn write_private(file: &Path, text: &[u8]) -> std::io::Result<()> {
    // One left by a failed write would keep the mode it had.
    match std::fs::remove_file(file) {
        Err(why) if why.kind() != std::io::ErrorKind::NotFound => return Err(why),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(file)?, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_are_read_back_and_a_broken_file_is_said() -> Result<(), String> {
        let home = std::env::temp_dir().join(format!("spiral-drafts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(read(&home)?, Drafts::new());
        assert!(!home.exists(), "reading creates nothing");
        let kept = Drafts::from([("o/r".into(), "fix the gate\n".into())]);
        write(&home, &kept)?;
        assert_eq!(read(&home)?, kept);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = std::fs::metadata(home.join(FILE)).map_err(|why| why.to_string())?;
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
        }
        let token = format!("ghp_{}", "a1B2".repeat(9));
        let pushed = Drafts::from([("o/r".into(), format!("push with {token}"))]);
        write(&home, &pushed)?;
        let text = std::fs::read_to_string(home.join(FILE)).map_err(|why| why.to_string())?;
        assert!(!text.contains(&token));
        // One left by an earlier version is struck when it is read.
        let raw = serde_json::to_vec(&pushed).map_err(|why| why.to_string())?;
        std::fs::write(home.join(FILE), raw).map_err(|why| why.to_string())?;
        assert_eq!(read(&home)?, struck(&pushed));
        let text = std::fs::read_to_string(home.join(FILE)).map_err(|why| why.to_string())?;
        assert!(!text.contains(&token));
        std::fs::write(home.join(FILE), "nope").map_err(|why| why.to_string())?;
        assert!(read(&home).is_err());
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }
}
