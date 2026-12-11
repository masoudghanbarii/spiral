//! spiral-app::settings — the app's own settings file (design system D6,
//! issue #50): `settings.json` under the Spiral home. The one file the
//! onboarding flow ever writes (the trace store stays strictly read-only,
//! ADR-0001 D15) — `save` exists for [`spiral_core::app::Effect::SaveSettings`],
//! `load` for the shell's startup read that folds the values back through
//! `Msg::SettingsLoaded`. Every read failure — no home, no file, JSON the
//! app cannot parse — is answered with the defaults, which is what makes
//! a broken file behave like a first launch.

use std::fs;
use std::io;
use std::path::Path;

use spiral_core::app::Settings;
use spiral_core::serde_json;

/// The settings file's name under the Spiral home.
const FILE_NAME: &str = "settings.json";

/// Read the settings, defaults on anything that goes wrong: first-launch
/// behaviour is the honest answer to file the app cannot read.
pub fn load(home: &Path) -> Settings {
    match fs::read_to_string(home.join(FILE_NAME)) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Settings::default(),
    }
}

/// Write the settings, creating the settings file's own directory when it
/// does not exist yet. The error is the caller's toast; onboarding never
/// turns a failed write into a broken app.
pub fn save(home: &Path, settings: &Settings) -> io::Result<()> {
    fs::create_dir_all(home)?;
    let text = serde_json::to_string_pretty(settings)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    fs::write(home.join(FILE_NAME), text)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use spiral_core::app::CursorStyle;

    /// A unique throwaway home for a settings test: `std` only (ADR-0001
    /// D13 leaves no tempfile crate on the list).
    fn temp_home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!(
            "spiral-settings-{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&home);
        home
    }

    #[test]
    fn an_unreadable_home_reads_as_the_defaults() {
        assert_eq!(
            load(&PathBuf::from("/nonexistent-spiral-home-abcdefg")),
            Settings::default(),
            "no settings file is a first launch"
        );
    }

    #[test]
    fn a_broken_file_reads_as_the_defaults() {
        let home = temp_home("broken");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join(FILE_NAME), "{not json").unwrap();
        assert_eq!(load(&home), Settings::default());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_save_roundtrips_through_load() {
        let home = temp_home("roundtrip");
        let settings = Settings {
            onboarding_done: true,
            shell: "/bin/zsh".into(),
            cursor: CursorStyle::Bar,
            project: Some(PathBuf::from("~/spiral")),
            ..Settings::default()
        };

        save(&home, &settings).expect("the save must succeed");
        assert_eq!(load(&home), settings);

        // The settings file is the one thing this module writes, and it
        // created its own directory for it.
        assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&home);
    }
}
