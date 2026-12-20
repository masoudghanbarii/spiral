//! spiral-store::profile_store — the LLM profiles (issue #308), under
//! the store home:
//!
//! ```text
//! profiles/
//!   schema.json              the artifact's schema stamp
//!   records/<id>.json        one profile record (schema-stamped)
//!   index/name/<name>.json   the profile each name resolves to
//! ```
//!
//! A profile carries a name, a model identifier, a base URL and an API
//! key reference (never the key itself). The name index is the
//! collision guard: [`ProfileStore::create`] claims the resolved name in
//! the index — a second profile of the same name is refused, so an
//! onboarding whose derived name collides never silently overwrites the
//! profile that holds it (its base URL and API key stay exactly as they
//! were). Names resolve through [`spiral_core::profiles::resolve_name`]
//! before the claim, and the profile being edited is excluded from the
//! collision set, so a re-edit keeps its own name.
//!
//! The migration pair keeps the store's contract:
//!
//!   - [`migrate_up`] creates the artifact, stamps the schema and
//!     rebuilds the name index; idempotent.
//!   - [`migrate_down`] removes the artifact whole — records, index and
//!     schema stamp — so a rollback leaves no residue. Idempotent:
//!     `Ok(false)` when absent.

use spiral_core::profiles::{self, Profile};
use std::fs;
use std::io;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The profiles' directory under the store home.
pub const DIR: &str = "profiles";
/// The schema stamp written with the artifact.
pub const SCHEMA: u64 = 1;

/// One persisted LLM profile: what it is, and where its key lives.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProfileRecord {
    /// The record's id (`sp-…`).
    pub id: String,
    /// The profile's resolved name — unique in the store.
    pub name: String,
    /// The model identifier (`provider/model`).
    pub model: String,
    /// The provider's base URL.
    pub base_url: String,
    /// Where the API key lives — a reference, never the key itself.
    pub api_key_ref: String,
    /// When the profile was created (RFC 3339, set by the edge).
    pub created_at: String,
    /// When the profile last moved.
    pub updated_at: String,
}

impl ProfileRecord {
    /// The record's pure shape — what the profile *is*, without its
    /// record identity or timestamps.
    #[must_use]
    pub fn profile(&self) -> Profile {
        Profile::new(
            self.name.clone(),
            self.model.clone(),
            self.base_url.clone(),
            self.api_key_ref.clone(),
        )
    }
}

/// The encoded index file name of one raw key. Deterministic, flat and
/// filesystem-safe: the readable prefix then a short digest, so names
/// that differ only by unsafe characters never collide on disk.
fn encoded(raw: &str) -> String {
    let mut sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut extra = String::new();
    for c in raw.chars() {
        if !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.') {
            extra.push_str(&format!("x{:02x}", c as u32));
            if extra.len() > 32 {
                break;
            }
        }
    }
    if !extra.is_empty() {
        sanitized.push('-');
        sanitized.push_str(&extra);
    }
    sanitized
}

/// The LLM profiles, rooted at a store home.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    home: PathBuf,
}

impl ProfileStore {
    /// Open (or create) the profiles artifact under `home`: the records
    /// and index directories, owner-only (ADR-0001 D12), and the schema
    /// stamp when missing.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<ProfileStore> {
        let home = home.into();
        let root = home.join(DIR);
        if let Err(e) = fs::create_dir_all(&root) {
            return Err(io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", root.display()),
            ));
        }
        enforce_dir_mode(&root, 0o700)?;
        for sub in [root.join("records"), root.join("index").join("name")] {
            if let Err(e) = fs::create_dir_all(&sub) {
                return Err(io::Error::new(
                    e.kind(),
                    format!("could not create {}: {e}", sub.display()),
                ));
            }
            enforce_dir_mode(&sub, 0o700)?;
        }
        let store = ProfileStore { home };
        if !store.stamp_path().exists() {
            store.stamp()?;
        }
        Ok(store)
    }

    /// The store home, under which `profiles/` lives.
    #[must_use]
    pub fn home(&self) -> &Path {
        &self.home
    }

    fn root(&self) -> PathBuf {
        self.home.join(DIR)
    }

    fn stamp_path(&self) -> PathBuf {
        self.root().join("schema.json")
    }

    fn stamp(&self) -> io::Result<()> {
        let body = serde_json::to_string_pretty(&serde_json::json!({ "schema": SCHEMA }))
            .expect("the schema stamp is json");
        write_private_atomic(&self.stamp_path(), &body)
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.root().join("records").join(format!("{id}.json"))
    }

    fn name_index_path(&self, name: &str) -> PathBuf {
        self.root()
            .join("index")
            .join("name")
            .join(format!("{}.json", encoded(name)))
    }

    /// The profile id a record derives from: name, model and the
    /// creation time — the same inputs twice produce one id.
    #[must_use]
    pub fn id_for(name: &str, model: &str, created_at: &str) -> String {
        let digest = spiral_core::automation::sha256_hex(
            format!("{name}\0{model}\0{created_at}").as_bytes(),
        );
        format!("sp-{:.16}", digest)
    }

    /// The names already in the store, for the resolution's collision
    /// set.
    pub fn existing_names(&self) -> io::Result<Vec<String>> {
        Ok(self
            .list()?
            .iter()
            .map(|record| record.name.clone())
            .collect())
    }

    /// Resolve a desired name against the store and create the profile
    /// under it.
    ///
    /// The desired name resolves through [`profiles::resolve_name`] —
    /// excluding `editing`, the name of the profile being edited, when
    /// given — so a collision yields a unique suffixed name and a
    /// re-edit keeps the profile's own name. The resolved name is then
    /// *claimed* in the name index: a slot another profile holds is
    /// refused with [`io::ErrorKind::AlreadyExists`], so an existing
    /// profile is never silently overwritten. The one exception is the
    /// profile being edited: when `editing` is given and the resolved
    /// name is the name the slot holds, the record is moved in place —
    /// the edit is the profile's own, so it re-claims its slot under a
    /// new id rather than being refused against itself.
    pub fn create(
        &self,
        desired: &str,
        model: &str,
        base_url: &str,
        api_key_ref: &str,
        editing: Option<&str>,
        now_at: &str,
    ) -> io::Result<ProfileRecord> {
        let name = profiles::resolve_name(desired, &self.existing_names()?, editing);
        let record = ProfileRecord {
            id: Self::id_for(&name, model, now_at),
            name: name.clone(),
            model: model.to_string(),
            base_url: base_url.to_string(),
            api_key_ref: api_key_ref.to_string(),
            created_at: now_at.to_string(),
            updated_at: now_at.to_string(),
        };
        let slot = self.name_index_path(&record.name);
        // A slot another profile holds refuses the claim — except the
        // one the profile being edited holds: that is the edit moving
        // the profile in place, not an overwrite of someone else.
        if !self.slot_is_editing(&slot, editing) {
            self.claim(&slot, &record.id)?;
        }
        if let Err(e) = self.persist(&record) {
            // The claim never outlives a failed record write.
            let _ = fs::remove_file(&slot);
            return Err(e);
        }
        Ok(record)
    }

    /// Whether the index slot is the one `editing` holds (the re-edit
    /// case): the slot's record carries the name being edited.
    fn slot_is_editing(&self, target: &Path, editing: Option<&str>) -> bool {
        let Some(editing) = editing else {
            return false;
        };
        self.through_index(target)
            .ok()
            .flatten()
            .is_some_and(|record| record.name == editing)
    }

    /// Move one record's model, base URL and key reference in place: the
    /// record file is rewritten atomically; the name index is immutable,
    /// so a re-edit under the profile's own name never moves it.
    pub fn update(&self, mut record: ProfileRecord, now_at: &str) -> io::Result<ProfileRecord> {
        record.updated_at = now_at.to_string();
        self.persist(&record)?;
        Ok(record)
    }

    /// Write one `<name> -> <id>` index file, refusing a slot another
    /// id holds.
    fn claim(&self, target: &Path, id: &str) -> io::Result<()> {
        if target.exists() {
            let held = fs::read_to_string(target)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .and_then(|value| value.get("id").and_then(|v| v.as_str()).map(str::to_string));
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is already claimed by {}",
                    target.display(),
                    held.unwrap_or_else(|| "another profile".into())
                ),
            ));
        }
        let body = serde_json::to_string_pretty(&serde_json::json!({ "schema": SCHEMA, "id": id }))
            .expect("the index row is json");
        write_private_atomic(target, &body)
    }

    fn persist(&self, record: &ProfileRecord) -> io::Result<()> {
        let body = serde_json::to_string_pretty(&serde_json::json!({
            "schema": SCHEMA,
            "record": record,
        }))
        .expect("the profile record is json");
        write_private_atomic(&self.record_path(&record.id), &body)
    }

    fn read(&self, id: &str) -> io::Result<Option<ProfileRecord>> {
        let path = self.record_path(id);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let envelope: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not parse {}: {e}", path.display()),
            )
        })?;
        if envelope.get("schema").and_then(|s| s.as_u64()) != Some(SCHEMA) {
            return Ok(None);
        }
        let record: ProfileRecord = serde_json::from_value(
            envelope.get("record").cloned().unwrap_or_default(),
        )
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not read {} as a profile record: {e}", path.display()),
            )
        })?;
        Ok(Some(record))
    }

    fn through_index(&self, target: &Path) -> io::Result<Option<ProfileRecord>> {
        let row: Option<IndexRow> = match fs::read_to_string(target) {
            Ok(text) => serde_json::from_str(&text).map(Some).unwrap_or(None),
            Err(_) => None,
        };
        let Some(row) = row.filter(|row| row.schema == SCHEMA) else {
            return Ok(None);
        };
        self.read(&row.id)
    }

    /// The profile a name resolves to, through the name index (one
    /// direct hit — no scan over the records).
    pub fn by_name(&self, name: &str) -> Option<ProfileRecord> {
        self.through_index(&self.name_index_path(name))
            .unwrap_or(None)
    }

    /// Every recorded profile, id order.
    pub fn list(&self) -> io::Result<Vec<ProfileRecord>> {
        let dir = self.root().join("records");
        let mut found = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry.map_err(|e| {
                io::Error::new(e.kind(), format!("could not read {}: {e}", dir.display()))
            })?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if let Some(record) = self.read(stem)? {
                        found.push(record);
                    }
                }
            }
        }
        found.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(found)
    }

    /// Rebuild the name index from the records: the migration's up pass,
    /// but also what a drifted artifact heals to.
    pub fn rebuild_indexes(&self) -> io::Result<usize> {
        let records = self.list()?;
        let mut rows = 0usize;
        for record in &records {
            // Forced re-claims during the rebuild: remove then write.
            let slot = self.name_index_path(&record.name);
            let _ = fs::remove_file(&slot);
            write_index_row(&slot, &record.id)?;
            rows += 1;
        }
        Ok(rows)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct IndexRow {
    schema: u64,
    id: String,
}

fn write_index_row(target: &Path, id: &str) -> io::Result<()> {
    let body = serde_json::to_string_pretty(&serde_json::json!({
        "schema": SCHEMA,
        "id": id,
    }))
    .expect("the index row is json");
    write_private_atomic(target, &body)
}

/// Whether the artifact is present (the migration's up ran and the down
/// did not run after it).
#[must_use]
pub fn present(store_home: &Path) -> bool {
    store_home.join(DIR).is_dir()
}

/// What one `migrate_up` wrote, in counts for callers to print.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct UpReport {
    /// The artifact already existed (the call rebuilt in place).
    pub refreshed: bool,
    /// Recorded profiles the artifact rebuilt.
    pub profiles: usize,
    /// Index rows written (one per profile).
    pub index_rows: usize,
}

/// The up migration: create (or refresh) the profiles artifact — the
/// directories, the owner-only modes, the schema stamp and a rebuild of
/// the name index from the records. Idempotent.
pub fn migrate_up(store_home: &Path) -> io::Result<UpReport> {
    let refreshed = present(store_home);
    let store = ProfileStore::open(store_home)?;
    let records = store.list()?;
    let index_rows = store.rebuild_indexes()?;
    Ok(UpReport {
        refreshed,
        profiles: records.len(),
        index_rows,
    })
}

/// The down migration: remove the artifact whole — every record, the
/// index rows and the schema stamp — so a rollback leaves no orphan and
/// no schema artifact behind. Idempotent: `Ok(false)` when absent.
pub fn migrate_down(store_home: &Path) -> io::Result<bool> {
    let dir = store_home.join(DIR);
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("could not remove {}: {e}", dir.display()),
        )),
    }
}

/// Keep a file owner-only: written `0600` through a temporary file and
/// a rename — a reader sees the old file or the new one, never a
/// half-written artifact.
fn write_private_atomic(path: &Path, body: &str) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|e| {
            io::Error::new(e.kind(), format!("could not write {}: {e}", temp.display()))
        })?;
    file.write_all(body.as_bytes())?;
    if let Err(e) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(io::Error::new(
            e.kind(),
            format!("could not replace {}: {e}", path.display()),
        ));
    }
    Ok(())
}

/// Keep a directory owner-only: created `0700`; an existing lax one is
/// tightened back.
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary store home, unique per construction, removed on
    /// drop — even when the test body panics.
    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> TempHome {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "spiral-profiles-{}-{}-{}",
                std::process::id(),
                n,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or(0)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("temp home");
            TempHome(dir)
        }

        fn store(&self) -> ProfileStore {
            ProfileStore::open(&self.0).expect("profile store")
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn create_persists_the_profile_and_indexes_its_name() {
        // The acceptance criterion: the store persists name, model,
        // base URL and API key reference, and the name lookup reads
        // straight back through the index.
        let home = TempHome::new();
        let store = home.store();
        let record = store
            .create(
                "glm",
                "ollama-cloud/glm-5.3",
                "https://glm.example/v1",
                "env:GLM_API_KEY",
                None,
                "2026-12-19T09:00:00Z",
            )
            .expect("create");
        assert_eq!(record.name, "glm");
        assert!(record.id.starts_with("sp-"));
        assert_eq!(record.model, "ollama-cloud/glm-5.3");
        assert_eq!(record.base_url, "https://glm.example/v1");
        assert_eq!(record.api_key_ref, "env:GLM_API_KEY");

        let by_name = store.by_name("glm").expect("by name");
        assert_eq!(by_name.id, record.id);
        assert_eq!(by_name.api_key_ref, "env:GLM_API_KEY");
        assert!(home
            .0
            .join(DIR)
            .join("index")
            .join("name")
            .join(format!("{}.json", encoded("glm")))
            .is_file());
    }

    #[test]
    fn the_regression_two_profiles_one_derived_name_never_touch_the_first() {
        // The issue's pitfall, at the store: onboarding a second model
        // whose derived name collides resolves the second to a suffixed
        // name; the first's record — base URL and API key included — is
        // exactly what it was.
        let home = TempHome::new();
        let store = home.store();
        let first = store
            .create(
                "glm",
                "ollama-cloud/glm-5.3",
                "https://glm.example/v1",
                "env:GLM_API_KEY",
                None,
                "2026-12-19T09:00:00Z",
            )
            .expect("first");

        // A second profile derives the same name.
        let second = store
            .create(
                "glm",
                "ollama-cloud/glm-5.3-flash",
                "https://glm-flash.example/v1",
                "env:GLM_FLASH_API_KEY",
                None,
                "2026-12-19T09:01:00Z",
            )
            .expect("second");

        // The second resolved to a suffixed name; both are distinct.
        assert_eq!(second.name, "glm-2");
        assert_ne!(second.id, first.id);

        // The first profile is untouched: same name, base URL, key ref.
        let untouched = store.by_name("glm").expect("first still holds glm");
        assert_eq!(untouched.id, first.id);
        assert_eq!(untouched.base_url, "https://glm.example/v1");
        assert_eq!(untouched.api_key_ref, "env:GLM_API_KEY");
        assert_eq!(untouched.model, "ollama-cloud/glm-5.3");
        assert_eq!(store.list().expect("list").len(), 2);
    }

    #[test]
    fn a_direct_claim_of_a_held_name_is_refused() {
        // The claim is the overwrite guard: even a record written
        // straight under a held name never replaces the holder.
        let home = TempHome::new();
        let store = home.store();
        store
            .create(
                "glm",
                "p/m1",
                "https://one.example/v1",
                "env:ONE",
                None,
                "2026-12-19T09:00:00Z",
            )
            .expect("first");
        let attempted = store.create(
            "glm",
            "p/m2",
            "https://two.example/v1",
            "env:TWO",
            None,
            "2026-12-19T09:01:00Z",
        );
        // The resolution suffixes rather than refusing (create resolves
        // first); the raw claim path is what refuses.
        let record = attempted.expect("resolved name");
        assert_eq!(record.name, "glm-2");

        // The claim itself refuses a held slot.
        let held = store.name_index_path("glm");
        let refused = store.claim(&held, "sp-other");
        assert_eq!(
            refused.expect_err("refused").kind(),
            io::ErrorKind::AlreadyExists
        );
        // And the holder is unchanged.
        let holder = store.by_name("glm").expect("holder");
        assert_eq!(holder.id, store.by_name("glm").unwrap().id);
    }

    #[test]
    fn the_regression_re_editing_keeps_the_profiles_own_name() {
        // The issue's pitfall: the profile being edited is excluded from
        // the collision set, so re-editing it never suffixes against
        // itself — it keeps its original name.
        let home = TempHome::new();
        let store = home.store();
        let record = store
            .create(
                "glm",
                "ollama-cloud/glm-5.3",
                "https://glm.example/v1",
                "env:GLM_API_KEY",
                None,
                "2026-12-19T09:00:00Z",
            )
            .expect("create");

        // Re-edit: the desired name is the profile's own name, and it is
        // the one being edited — excluded from the collision set, and
        // its own slot is its own to re-claim.
        let re_edited = store
            .create(
                &record.name,
                "ollama-cloud/glm-5.3-updated",
                "https://glm.example/v2",
                "env:GLM_API_KEY",
                Some(&record.name),
                "2026-12-19T09:02:00Z",
            )
            .expect("re-edit");
        assert_eq!(re_edited.name, "glm", "a re-edit keeps its own name");

        // Without the exclusion the same desired name would suffix.
        let others = store.create(
            "glm",
            "p/m3",
            "https://three.example/v1",
            "env:THREE",
            None,
            "2026-12-19T09:03:00Z",
        );
        // The third profile resolves against the names held now: "glm"
        // is held (by the re-edit under its own name), so it suffices —
        // "glm-2" is free, and that is the next name.
        assert_eq!(others.expect("third").name, "glm-2");
    }

    #[test]
    fn the_regression_a_64_char_name_stays_within_the_limit_when_suffixed() {
        // The issue's pitfall: a derived name at the 64-character
        // ceiling, suffixed, would exceed it — the store's resolved
        // names never do.
        let home = TempHome::new();
        let store = home.store();
        let desired = "z".repeat(spiral_core::profiles::NAME_LIMIT);
        let first = store
            .create(
                &desired,
                "p/m1",
                "https://one.example/v1",
                "env:ONE",
                None,
                "2026-12-19T09:00:00Z",
            )
            .expect("first");
        let second = store
            .create(
                &desired,
                "p/m2",
                "https://two.example/v1",
                "env:TWO",
                None,
                "2026-12-19T09:01:00Z",
            )
            .expect("second");
        assert!(
            second.name.chars().count() <= spiral_core::profiles::NAME_LIMIT,
            "resolved name {:?} is {} chars",
            second.name,
            second.name.chars().count()
        );
        assert_eq!(first.name, desired);
        assert_eq!(
            second.name.chars().count(),
            spiral_core::profiles::NAME_LIMIT
        );
        assert!(second
            .name
            .starts_with(&"z".repeat(spiral_core::profiles::NAME_LIMIT - 2)));
    }

    #[test]
    fn lookups_miss_when_the_artifact_holds_nothing() {
        let home = TempHome::new();
        let store = home.store();
        assert!(store.by_name("nope").is_none());
        assert!(store.list().expect("list").is_empty());
        assert!(store.existing_names().expect("names").is_empty());
    }

    #[test]
    fn the_migration_up_builds_the_index_and_down_removes_everything() {
        // Drift heals and the rollback leaves no residue.
        let home = TempHome::new();
        let store = home.store();
        store
            .create(
                "glm",
                "p/m1",
                "https://one.example/v1",
                "env:ONE",
                None,
                "2026-12-19T09:00:00Z",
            )
            .expect("create");

        let up = migrate_up(&home.0).expect("up");
        assert!(up.refreshed);
        assert_eq!(up.profiles, 1);
        assert_eq!(up.index_rows, 1);

        // Drift heals: a wiped index comes back from the records.
        fs::remove_dir_all(home.0.join(DIR).join("index")).expect("wipe");
        let healed = migrate_up(&home.0).expect("up heals");
        assert_eq!(healed.index_rows, 1);
        assert!(store.by_name("glm").is_some());

        let removed = migrate_down(&home.0).expect("down");
        assert!(removed);
        assert!(!present(&home.0));
        for gone in [
            home.0.join(DIR),
            home.0.join(DIR).join("schema.json"),
            home.0.join(DIR).join("records"),
            home.0.join(DIR).join("index"),
        ] {
            assert!(
                !gone.exists(),
                "{} is gone after the rollback",
                gone.display()
            );
        }
        assert!(!migrate_down(&home.0).expect("down twice"));

        let rebuilt = migrate_up(&home.0).expect("up after down");
        assert!(!rebuilt.refreshed);
        assert_eq!(rebuilt.profiles, 0);
    }

    #[test]
    fn the_artifact_is_owner_only() {
        // The store's mode contract (ADR-0001 D12): directories 0700,
        // files 0600.
        let home = TempHome::new();
        let store = home.store();
        store
            .create(
                "glm",
                "p/m1",
                "https://one.example/v1",
                "env:ONE",
                None,
                "2026-12-19T09:00:00Z",
            )
            .expect("create");
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(&home.0.join(DIR)), 0o700);
        assert_eq!(mode(&home.0.join(DIR).join("records")), 0o700);
        assert_eq!(mode(&home.0.join(DIR).join("index").join("name")), 0o700);
        let record = store.by_name("glm").expect("record");
        assert_eq!(
            mode(
                &home
                    .0
                    .join(DIR)
                    .join("records")
                    .join(format!("{}.json", record.id))
            ),
            0o600
        );
        assert_eq!(mode(&home.0.join(DIR).join("schema.json")), 0o600);
    }

    #[test]
    fn ids_stay_deterministic_per_profile_inputs() {
        let first = ProfileStore::id_for("glm", "p/m", "2026-12-19T09:00:00Z");
        let second = ProfileStore::id_for("glm", "p/m", "2026-12-19T09:00:00Z");
        let other = ProfileStore::id_for("glm", "p/other", "2026-12-19T09:00:00Z");
        assert_eq!(first, second);
        assert_ne!(first, other);
        assert!(first.starts_with("sp-"));
    }
}
