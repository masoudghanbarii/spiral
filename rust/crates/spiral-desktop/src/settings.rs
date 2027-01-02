//! spiral-app::settings - the app's own settings file (design system D6,
//! issue #50): `settings.json` under the Spiral home. The one file the
//! onboarding flow ever writes (the trace store stays strictly read-only,
//! ADR-0001 D15) - `save` exists for [`spiral_core::app::Effect::SaveSettings`],
//! `load` for the shell's startup read that folds the values back through
//! `Msg::SettingsLoaded`. An invalid value costs its own field alone, and a
//! file that cannot be parsed reads as the defaults and is never replaced.

use std::io;
use std::path::Path;

use spiral_core::app::Settings;
use spiral_core::serde_json::{self, Value};
use spiral_store::settings_file;

/// Read the settings, with the words to show the operator when something
/// in the file was not used (issue #5278).
pub fn load(home: &Path) -> (Settings, Option<String>) {
    match settings_file::read(home) {
        Ok(fields) => {
            let (settings, defaulted) = Settings::from_fields(fields.unwrap_or_default());
            let notice = (!defaulted.is_empty()).then(|| {
                format!(
                    "settings.json: invalid {}, using the default",
                    defaulted.join(", ")
                )
            });
            (settings, notice)
        }
        Err(error) => (
            Settings::default(),
            Some(format!(
                "settings.json is not read and will not be changed: {error}"
            )),
        ),
    }
}

/// Write the settings over the file's own fields: unknown keys stay, and so
/// does an invalid value the operator has not since replaced. The dashboard
/// port is `spiral serve`'s, so one already in the file wins over the app's
/// startup copy of it.
pub fn save(home: &Path, settings: &Settings) -> io::Result<()> {
    let Value::Object(mut fields) = serde_json::to_value(settings)? else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    let defaults = serde_json::to_value(Settings::default())?;
    settings_file::update(home, |file| {
        let (_, invalid) = Settings::from_fields(file.clone());
        for key in &invalid {
            if fields.get(key) == defaults.get(key) {
                fields.remove(key);
            }
        }
        if file.contains_key("dashboard_port") {
            fields.remove("dashboard_port");
        }
        // An empty queue is left out of the fields, so the old one goes.
        if !invalid.iter().any(|key| key == "offline_queue") {
            file.remove("offline_queue");
        }
        file.append(&mut fields);
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use spiral_core::app::CursorStyle;

    const FILE_NAME: &str = "settings.json";

    /// The settings alone; the notice has its own tests.
    fn load(home: &Path) -> Settings {
        super::load(home).0
    }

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

        // The settings file and its lock are all this module writes, and it
        // created their directory.
        assert_eq!(fs::read_dir(&home).unwrap().count(), 2);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn saved_efforts_survive_the_file_and_a_model_leaving_the_listing() {
        // Issue #105's UI persistence: the operator's effort config is
        // settings-file state - it survives app restarts - and a model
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
        // `model_efforts` at all: the serde default reads it as empty -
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
        // identity is settings-file state - the same `GitIdentity`
        // struct the app wrote, read back whole - and a settings.json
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
        // Issue #360: the operator's lifecycle grouping is persisted -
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
        let loaded = load(&home);
        assert_eq!(loaded.group_by, spiral_core::app::GroupBy::Status);
        assert!(loaded.onboarding_done, "the other fields are kept");
        let _ = fs::remove_dir_all(&home);
    }

    /// A home holding this settings file.
    fn home_with(name: &str, text: &str) -> PathBuf {
        let home = temp_home(name);
        assert!(fs::create_dir_all(&home).is_ok());
        assert!(fs::write(home.join(FILE_NAME), text).is_ok());
        home
    }

    fn on_disk(home: &Path) -> Value {
        let text = fs::read_to_string(home.join(FILE_NAME)).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or_default()
    }

    #[test]
    fn one_invalid_value_defaults_its_own_field_and_is_reported() {
        let home = home_with(
            "one-bad",
            r#"{"onboarding_done": true, "shell": "/bin/zsh", "cursor": "Beam"}"#,
        );
        let (settings, notice) = super::load(&home);
        assert!(settings.onboarding_done);
        assert_eq!(settings.shell, "/bin/zsh");
        assert_eq!(settings.cursor, CursorStyle::default());
        assert_eq!(
            notice.as_deref(),
            Some("settings.json: invalid cursor, using the default")
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_save_keeps_unknown_keys_the_port_and_an_untouched_invalid_value() {
        let home = home_with(
            "keep",
            r#"{"later": 1, "cursor": "Beam", "dashboard_port": 9001,
                "offline_queue": [{"key": "shell", "value": "1", "ts": 1}]}"#,
        );
        // The app's copy of the port is older than the file's.
        let settings = Settings {
            dashboard_port: Some(9000),
            ..Settings::default()
        };
        assert!(save(&home, &settings).is_ok());
        let file = on_disk(&home);
        assert_eq!(file["later"], 1);
        assert_eq!(file["cursor"], "Beam");
        assert_eq!(file["dashboard_port"], 9001);
        assert_eq!(file.get("offline_queue"), None, "a drained queue goes");

        // A choice the operator makes replaces the invalid value.
        let chosen = Settings {
            cursor: CursorStyle::Bar,
            ..settings
        };
        assert!(save(&home, &chosen).is_ok());
        assert_eq!(on_disk(&home)["cursor"], "Bar");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_malformed_file_is_reported_and_no_save_replaces_it() {
        let home = home_with("malformed", "{not json");
        let (settings, notice) = super::load(&home);
        assert!(notice.is_some_and(|words| words.contains("will not be changed")));
        assert!(save(&home, &settings).is_err());
        assert_eq!(
            fs::read_to_string(home.join(FILE_NAME)).unwrap_or_default(),
            "{not json"
        );
        let _ = fs::remove_dir_all(&home);
    }
}
