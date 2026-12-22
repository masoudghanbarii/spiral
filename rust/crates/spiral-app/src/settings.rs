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

    #[test]
    fn saved_efforts_survive_the_file_and_a_model_leaving_the_listing() {
        // Issue #105's UI persistence: the operator's effort config is
        // settings-file state — it survives app restarts — and a model
        // the provider's current listing no longer names keeps its row
        // (and stays editable), never silently dropped.
        let home = temp_home("efforts");
        let mut model_efforts = std::collections::BTreeMap::new();
        model_efforts.insert("p/live".to_string(), "high".to_string());
        model_efforts.insert("p/gone".to_string(), "medium".to_string());
        let settings = Settings {
            onboarding_done: true,
            model_efforts,
            ..Settings::default()
        };

        save(&home, &settings).expect("the save must succeed");
        let loaded = load(&home);
        assert_eq!(loaded.model_efforts.len(), 2, "both saved configs persist");
        assert_eq!(
            loaded.model_efforts.get("p/gone").map(String::as_str),
            Some("medium"),
            "the departed model's config is intact"
        );

        // The display over the loaded state: the current listing names
        // only `p/live`, yet both rows read back, `listed` marking the
        // difference.
        let mut catalog = spiral_core::capabilities::ModelCatalog::new();
        catalog.merge_insert(spiral_core::capabilities::ModelEntry {
            efforts: spiral_core::capabilities::Presence::Value(vec![
                spiral_core::capabilities::EffortLevel::Medium,
            ]),
            ..spiral_core::capabilities::ModelEntry::new("p", "live")
        });
        let rows = spiral_core::capabilities::saved_effort_rows(
            &loaded.model_efforts,
            &catalog.model_refs(),
        );
        assert_eq!(rows.len(), 2, "a departed model's row is still shown");
        // BTreeMap key order: `p/gone` first.
        assert!(!rows[0].listed && rows[0].model == "p/gone");
        assert_eq!(rows[0].effort_name, "medium");
        assert!(rows[1].listed && rows[1].model == "p/live");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn an_older_settings_file_without_efforts_loads_empty() {
        // A settings.json written before issue #105 carries no
        // `model_efforts` at all: the serde default reads it as empty —
        // an app upgrade never breaks on the old file.
        let home = temp_home("no-efforts-field");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join(FILE_NAME),
            "{\"onboarding_done\": true, \"shell\": \"/bin/zsh\"}",
        )
        .unwrap();
        let loaded = load(&home);
        assert!(loaded.onboarding_done);
        assert!(loaded.model_efforts.is_empty());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn the_identity_entry_survives_the_file_and_an_old_file_reads_none() {
        // Issue #291's settings persistence: the runner's git commit
        // identity is settings-file state — the same `GitIdentity`
        // struct the app wrote, read back whole — and a settings.json
        // written before the entry existed reads as no identity: the
        // ambient global config stays the pre-#291 spelling.
        let home = temp_home("identity");
        let identity = spiral_core::git_identity::GitIdentity {
            author_name: "Ada Lovelace".into(),
            author_email: "ada@example.com".into(),
            committer_name: "Spiral".into(),
            committer_email: "spiral@example.com".into(),
        };
        let settings = Settings {
            onboarding_done: true,
            identity: Some(identity.clone()),
            ..Settings::default()
        };

        save(&home, &settings).expect("the save must succeed");
        let loaded = load(&home);
        assert_eq!(
            loaded.identity,
            Some(identity),
            "the identity persists whole"
        );
        // The old file (written before #291) carries no entry.
        let older = temp_home("identity-older");
        fs::create_dir_all(&older).unwrap();
        fs::write(
            older.join(FILE_NAME),
            "{\"onboarding_done\": true, \"shell\": \"/bin/zsh\"}",
        )
        .unwrap();
        assert_eq!(load(&older).identity, None);
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&older);
    }

    #[test]
    fn the_grouping_preference_roundtrips_through_the_file() {
        // Issue #360: the operator's lifecycle grouping is persisted —
        // an owner grouping survives a restart, and the file stays the
        // settings file's one shape.
        let home = temp_home("group-by");
        let settings = Settings {
            onboarding_done: true,
            group_by: spiral_core::app::GroupBy::Owner,
            ..Settings::default()
        };

        if save(&home, &settings).is_err() {
            panic!("the save must succeed");
        }
        let loaded = load(&home);
        assert_eq!(loaded.group_by, spiral_core::app::GroupBy::Owner);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_stored_grouping_this_build_does_not_know_reads_as_status() {
        // The validation rule of issue #360's acceptance criteria: a
        // settings file carrying a grouping this build never heard of
        // (a newer build's spelling, garbage) falls back to the status
        // grouping instead of failing the load or the fleet screen.
        let home = temp_home("group-by-unknown");
        if fs::create_dir_all(&home).is_err() || {
            let written = fs::write(
                home.join(FILE_NAME),
                "{\"onboarding_done\": true, \"group_by\": \"cost-centre\"}",
            );
            written.is_err()
        } {
            panic!("the fixture must land on disk");
        }
        // An unknown enum variant fails the whole parse — the defaults
        // read as status grouping, which is exactly the fallback the
        // criterion asks for.
        let loaded = load(&home);
        assert_eq!(loaded.group_by, spiral_core::app::GroupBy::Status);
        let _ = fs::remove_dir_all(&home);
    }
}
