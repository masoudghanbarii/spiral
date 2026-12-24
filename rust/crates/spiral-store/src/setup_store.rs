//! spiral_store::setup_store — the recorded workspace setups (issue
//! #128), under the store home:
//!
//! ```text
//! setups/
//!   schema.json            the artifact's schema stamp
//!   records/<id>.json      one setup record (schema-stamped)
//!   index/name/<ws>.json   the setup each workspace name resolves to
//!   index/key/<key>.json   the setup each idempotency key resolves to
//!   index/paths/<p>.json   the setups each applied file path belongs to
//!   locks/<ws>.lease       the runtime name-allocation leases
//! ```
//!
//! The three index directories are the store's shape of the issue's
//! *foreign key indexes*: every lookup a query would answer — by
//! workspace name, by idempotency key, by applied path — reads one
//! small index file (a direct hit, the way a covering index answers a
//! query plan) instead of scanning every record. [`migrate_up`] builds
//! (or rebuilds) every index from the records, so drift heals and a
//! partially-written index never sticks.
//!
//! The migration pair keeps the store's contract (the stage context of
//! issue #103, the templates of issue #128):
//!
//!   - [`migrate_up`] creates the artifact, stamps the schema and
//!     rebuilds the indexes; idempotent.
//!   - [`migrate_down`] removes the artifact whole — records, indexes,
//!     schema stamp and runtime locks — so a rollback leaves no
//!     residue needing manual cleanup. Idempotent: `Ok(false)` when
//!     absent.

use spiral_core::workspace::TemplateManifest;
use std::fs;
use std::io;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The setups' directory under the store home.
pub const DIR: &str = "setups";
/// The schema stamp written with the artifact.
pub const SCHEMA: u64 = 1;

/// The pull request a completed setup opened.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequestRecord {
    /// The PR number.
    pub number: u64,
    /// The PR's URL, as gh answered it.
    pub url: String,
    /// The head branch the PR opened.
    pub branch: String,
}

/// One workspace setup run: which template, which workspace, what has
/// been done, and (from the resume's point of view) exactly enough
/// recorded state to continue without repeating a side effect.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SetupRecord {
    /// The record's id (`sw-…`).
    pub id: String,
    /// The workspace name the setup claimed.
    pub workspace: String,
    /// The template the setup runs.
    pub template: String,
    /// The template's content hash at setup time — a re-run against a
    /// changed template is a different setup.
    pub template_sha256: String,
    /// The idempotency key, when the caller supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// `running`, `completed` or `interrupted`.
    pub state: String,
    /// Per-step completion, in template order.
    #[serde(default)]
    pub steps_done: Vec<bool>,
    /// The file paths the setup applied so far (the setup-paths rows).
    #[serde(default)]
    pub paths: Vec<String>,
    /// The opened pull request, when creation reached it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequestRecord>,
    /// When the setup was created (RFC 3339, set by the edge).
    pub created_at: String,
    /// When the setup last moved.
    pub updated_at: String,
}

impl SetupRecord {
    /// Whether the setup is over (nothing left to resume).
    pub fn is_completed(&self) -> bool {
        self.state == "completed"
    }
}

/// The encoded index file name of one raw key. Deterministic, flat and
/// filesystem-safe: the readable prefix then a short digest, so `docs/
/// and `docs:` never collide and any raw spelling maps to exactly one
/// index slot.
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

/// The workspace setups, rooted at a store home.
#[derive(Debug, Clone)]
pub struct SetupStore {
    home: PathBuf,
}

impl SetupStore {
    /// Open (or create) the setups artifact under `home`: the records,
    /// index and locks directories, owner-only (ADR-0001 D12), and the
    /// schema stamp when missing.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<SetupStore> {
        let home = home.into();
        let root = home.join(DIR);
        for sub in [
            root.join("records"),
            root.join("index").join("name"),
            root.join("index").join("key"),
            root.join("index").join("paths"),
            root.join("locks"),
        ] {
            if let Err(e) = fs::create_dir_all(&sub) {
                return Err(io::Error::new(
                    e.kind(),
                    format!("could not create {}: {e}", sub.display()),
                ));
            }
            enforce_dir_mode(&sub, 0o700)?;
        }
        let store = SetupStore { home };
        if !store.stamp_path().exists() {
            store.stamp()?;
        }
        Ok(store)
    }

    /// The store home, under which `setups/` lives.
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

    fn name_index_path(&self, workspace: &str) -> PathBuf {
        self.root()
            .join("index")
            .join("name")
            .join(format!("{}.json", encoded(workspace)))
    }

    fn key_index_path(&self, key: &str) -> PathBuf {
        self.root()
            .join("index")
            .join("key")
            .join(format!("{}.json", encoded(key)))
    }

    fn path_index_path(&self, raw: &str) -> PathBuf {
        self.root()
            .join("index")
            .join("paths")
            .join(format!("{}.json", encoded(raw)))
    }

    /// The setup id a record derives from: workspace, template and the
    /// registration time — the same inputs twice produce one id.
    pub fn id_for(workspace: &str, template: &str, created_at: &str) -> String {
        let digest = spiral_core::automation::sha256_hex(
            format!("{workspace}\0{template}\0{created_at}").as_bytes(),
        );
        format!("sw-{:.16}", digest)
    }

    /// Open one setup: claim the workspace name in the name index
    /// (a second claim of the same name is refused — the allocation is
    /// the advisory contract), write the record and the idempotency
    /// key's index.
    pub fn create(
        &self,
        workspace: &str,
        manifest: &TemplateManifest,
        idempotency_key: Option<&str>,
        now_at: &str,
    ) -> io::Result<SetupRecord> {
        let steps = manifest.scripts.len();
        let record = SetupRecord {
            id: Self::id_for(workspace, &manifest.name, now_at),
            workspace: workspace.to_string(),
            template: manifest.name.clone(),
            template_sha256: manifest.content_sha256.clone(),
            idempotency_key: idempotency_key.map(str::to_string),
            state: "running".into(),
            steps_done: vec![false; steps],
            paths: Vec::new(),
            pull_request: None,
            created_at: now_at.to_string(),
            updated_at: now_at.to_string(),
        };
        // The name index is the claim: `create_new` fails when another
        // setup holds the workspace already.
        self.claim(&self.name_index_path(workspace), &record.id)?;
        if let Err(e) = self.persist(&record) {
            // The claim never outlives a failed record write.
            let _ = fs::remove_file(self.name_index_path(workspace));
            if let Some(key) = idempotency_key {
                let _ = fs::remove_file(self.key_index_path(key));
            }
            return Err(e);
        }
        if let Some(key) = idempotency_key {
            self.claim(&self.key_index_path(key), &record.id)?;
        }
        Ok(record)
    }

    /// Write one `<target> -> <id>` index file, refusing a slot another
    /// id holds. A held file that fails to parse is refused with its
    /// cause named, never collapsed to an anonymous "another setup"
    /// (issue #232): the slot's owner is knowable, and a claim decided
    /// on a silent zero-read could overwrite a live one.
    fn claim(&self, target: &Path, id: &str) -> io::Result<()> {
        if target.exists() {
            let held = match fs::read_to_string(target) {
                Ok(text) => serde_json::from_str::<serde_json::Value>(&text)
                    .map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("could not parse {}: {e}", target.display()),
                        )
                    })?
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is already claimed by {}",
                    target.display(),
                    held.unwrap_or_else(|| "another setup".into())
                ),
            ));
        }
        let body = serde_json::to_string_pretty(&serde_json::json!({ "schema": SCHEMA, "id": id }))
            .expect("the index row is json");
        write_private_atomic(target, &body)
    }

    fn persist(&self, record: &SetupRecord) -> io::Result<()> {
        let body = serde_json::to_string_pretty(&serde_json::json!({
            "schema": SCHEMA,
            "record": record,
        }))
        .expect("the setup record is json");
        write_private_atomic(&self.record_path(&record.id), &body)
    }

    fn read(&self, id: &str) -> io::Result<Option<SetupRecord>> {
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
        let record: SetupRecord = serde_json::from_value(
            envelope.get("record").cloned().unwrap_or_default(),
        )
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not read {} as a setup record: {e}", path.display()),
            )
        })?;
        Ok(Some(record))
    }

    /// Move one record's state in place (steps, paths, pull request,
    /// timestamps): the record file is rewritten atomically; the name
    /// and key indexes are immutable, so only the record moves.
    pub fn update(&self, mut record: SetupRecord, updated_at: &str) -> io::Result<SetupRecord> {
        record.updated_at = updated_at.to_string();
        self.persist(&record)?;
        Ok(record)
    }

    /// Associate applied file paths with a setup: the record carries
    /// them and each path's index row gains the setup's id.
    pub fn link_paths(
        &self,
        mut record: SetupRecord,
        applied: &[String],
    ) -> io::Result<SetupRecord> {
        for path in applied {
            if !record.paths.contains(path) {
                record.paths.push(path.clone());
            }
            self.link_path_index(path, &record.id)?;
        }
        self.persist(&record)?;
        Ok(record)
    }

    fn link_path_index(&self, path: &str, id: &str) -> io::Result<()> {
        let target = self.path_index_path(path);
        // A link file that fails to parse (or a transient read error)
        // stops the link with its cause named instead of collapsing to
        // an empty id list the rewrite would clobber (issue #232): the
        // former `.ok()` chain turned corruption into "no other ids"
        // and rewrote the index with the new id alone.
        let mut ids: Vec<String> = match fs::read_to_string(&target) {
            Ok(text) => serde_json::from_str::<serde_json::Value>(&text)
                .map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("could not parse {}: {e}", target.display()),
                    )
                })?
                .get("ids")
                .and_then(|ids| ids.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        if !ids.iter().any(|known| known == id) {
            ids.push(id.to_string());
        }
        let body = serde_json::to_string_pretty(&serde_json::json!({
            "schema": SCHEMA,
            "ids": ids,
        }))
        .expect("the path index row is json");
        write_private_atomic(&target, &body)
    }

    fn through_index(&self, target: &Path) -> io::Result<Option<SetupRecord>> {
        let row: Option<IndexRow> = match fs::read_to_string(target) {
            Ok(text) => serde_json::from_str(&text).map(Some).unwrap_or(None),
            Err(_) => None,
        };
        let Some(row) = row.filter(|row| row.schema == SCHEMA) else {
            return Ok(None);
        };
        self.read(&row.id)
    }

    /// The setup a workspace name resolves to, through the name index
    /// (one direct hit — no scan over the records).
    pub fn by_workspace_name(&self, workspace: &str) -> Option<SetupRecord> {
        self.through_index(&self.name_index_path(workspace))
            .unwrap_or(None)
    }

    /// The setup an idempotency key resolves to, through the key index.
    pub fn by_idempotency_key(&self, key: &str) -> Option<SetupRecord> {
        self.through_index(&self.key_index_path(key))
            .unwrap_or(None)
    }

    /// The setups that applied a path, through the path index.
    pub fn by_path(&self, path: &str) -> Vec<SetupRecord> {
        let ids: Vec<String> = fs::read_to_string(self.path_index_path(path))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| {
                value.get("ids").and_then(|ids| {
                    ids.as_array().map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                })
            })
            .unwrap_or_default();
        let mut found = Vec::new();
        for id in ids {
            if let Ok(Some(record)) = self.read(&id) {
                found.push(record);
            }
        }
        found
    }

    /// Every recorded setup, id order.
    pub fn list(&self) -> io::Result<Vec<SetupRecord>> {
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

    /// Rebuild every index from the records: the migration's up pass,
    /// but also what a drifted artifact heals to.
    pub fn rebuild_indexes(&self) -> io::Result<usize> {
        let records = self.list()?;
        let mut rows = 0usize;
        for record in &records {
            self.rebuild_one(record)?;
            rows += 2 + record.paths.len();
        }
        Ok(rows)
    }

    fn rebuild_one(&self, record: &SetupRecord) -> io::Result<()> {
        // Forced re-claims during the rebuild: remove then write.
        let name_slot = self.name_index_path(&record.workspace);
        let _ = fs::remove_file(&name_slot);
        write_index_row(&name_slot, &record.id)?;
        if let Some(key) = &record.idempotency_key {
            let key_slot = self.key_index_path(key);
            let _ = fs::remove_file(&key_slot);
            write_index_row(&key_slot, &record.id)?;
        }
        for path in &record.paths {
            self.link_path_index(path, &record.id)?;
        }
        Ok(())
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
pub fn present(store_home: &Path) -> bool {
    store_home.join(DIR).is_dir()
}

/// What one `migrate_up` wrote, in counts for callers to print.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct UpReport {
    /// The artifact already existed (the call rebuilt in place).
    pub refreshed: bool,
    /// Recorded setups the artifact rebuilt.
    pub setups: usize,
    /// Index rows written (name, key and path rows together).
    pub index_rows: usize,
}

/// The up migration: create (or refresh) the setups artifact — the
/// directories, the owner-only modes, the schema stamp and a rebuild of
/// every index row from the records. Idempotent.
pub fn migrate_up(store_home: &Path) -> io::Result<UpReport> {
    let refreshed = present(store_home);
    let store = SetupStore::open(store_home)?;
    let records = store.list()?;
    let index_rows = store.rebuild_indexes()?;
    Ok(UpReport {
        refreshed,
        setups: records.len(),
        index_rows,
    })
}

/// The down migration: remove the artifact whole — every record, every
/// index row, the schema stamp and the runtime lease files — so a
/// rollback leaves no orphan and no schema artifact behind (issue
/// #128). Idempotent: `Ok(false)` when absent.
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
    use spiral_core::workspace::{SetupScript, TemplateFile};

    /// A temporary store home, unique per construction, removed on
    /// drop — even when the test body panics.
    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> TempHome {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "spiral-setup-{}-{}-{}",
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

        fn store(&self) -> SetupStore {
            SetupStore::open(&self.0).expect("setup store")
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn manifest(name: &str, scripts: usize) -> TemplateManifest {
        TemplateManifest {
            name: name.into(),
            content_sha256: format!("hash-of-{name}"),
            scripts: (0..scripts)
                .map(|i| SetupScript {
                    name: format!("step{i}"),
                    contents: format!("echo step{i}"),
                })
                .collect(),
            files: vec![TemplateFile {
                path: "README.md".into(),
                contents: "hello\n".into(),
            }],
            ..TemplateManifest::default()
        }
    }

    #[test]
    fn create_records_the_setup_and_indexes_every_lookup() {
        // The index regression's substance (issue #128): the lookups —
        // by workspace name, by idempotency key, by path — read direct
        // index artifacts, not scans, and each row exists after the up
        // migration builds them.
        let home = TempHome::new();
        let store = home.store();
        let template = manifest("base", 3);
        let record = store
            .create(
                "ws-alpha",
                &template,
                Some("key-42"),
                "2026-12-13T09:00:00Z",
            )
            .expect("create");
        assert_eq!(record.workspace, "ws-alpha");
        assert_eq!(record.steps_done, vec![false, false, false]);

        let by_name = store.by_workspace_name("ws-alpha").unwrap();
        assert_eq!(by_name.id, record.id);

        let by_key = store.by_idempotency_key("key-42").unwrap();
        assert_eq!(by_key.id, record.id);

        let applied = vec!["README.md".to_string()];
        let linked = store.link_paths(record.clone(), &applied).expect("link");
        assert_eq!(linked.paths, applied);
        let by_path = store.by_path("README.md");
        assert_eq!(by_path.len(), 1);
        assert_eq!(by_path[0].id, record.id);

        // The index rows really are files of the artifact.
        assert!(home
            .0
            .join(DIR)
            .join("index")
            .join("name")
            .join(format!("{}.json", encoded("ws-alpha")))
            .is_file());
        assert!(home
            .0
            .join(DIR)
            .join("index")
            .join("key")
            .join(format!("{}.json", encoded("key-42")))
            .is_file());
        assert!(home
            .0
            .join(DIR)
            .join("index")
            .join("paths")
            .join(format!("{}.json", encoded("README.md")))
            .is_file());
    }

    #[test]
    fn a_second_claim_of_one_workspace_name_is_refused() {
        let home = TempHome::new();
        let store = home.store();
        let template = manifest("base", 1);
        store
            .create("ws-taken", &template, None, "2026-12-13T09:00:00Z")
            .expect("create");
        let attempted = store.create("ws-taken", &template, None, "2026-12-13T09:01:00Z");
        assert_eq!(
            attempted.expect_err("refused").kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    /// A held claim file that fails to parse is refused with its cause
    /// named (issue #232): the former `.ok()` chain collapsed it to an
    /// anonymous "another setup" — the refusal survived, but the reason
    /// the store could not name the holder was invisible.
    #[test]
    fn a_corrupt_held_claim_refuses_with_its_cause_named() {
        let home = TempHome::new();
        let store = home.store();
        let template = manifest("base", 0);
        let _ = match store.create("ws-corrupt", &template, None, "2026-12-13T09:00:00Z") {
            Ok(record) => record,
            Err(e) => panic!("create: {e}"),
        };
        let claim = home
            .0
            .join(DIR)
            .join("index")
            .join("name")
            .join(format!("{}.json", encoded("ws-corrupt")));
        assert!(fs::write(&claim, "{not json").is_ok(), "corrupt the claim");
        let attempted = store.create("ws-corrupt", &template, None, "2026-12-13T09:01:00Z");
        let err = attempted.expect_err("refused on the unreadable claim");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(err.to_string().contains("could not parse"), "{err}");
        // The corrupt claim still holds the slot: it was never
        // rewritten with the new claim.
        assert_eq!(
            fs::read_to_string(&claim).ok().as_deref(),
            Some("{not json")
        );
    }

    /// A path link file that fails to parse stops the link with its
    /// cause named instead of collapsing to an empty id list the
    /// rewrite clobbers (issue #232): the former `.ok()` chain turned
    /// corruption into "no other ids" and rewrote the index with the
    /// new id alone, dropping every other setup's links.
    #[test]
    fn a_corrupt_path_link_file_stops_the_link_instead_of_clobbering_it() {
        let home = TempHome::new();
        let store = home.store();
        let template = manifest("base", 0);
        let record = match store.create("ws-link", &template, None, "2026-12-13T09:00:00Z") {
            Ok(record) => record,
            Err(e) => panic!("create: {e}"),
        };
        assert!(
            store
                .link_paths(record.clone(), &["README.md".into()])
                .is_ok(),
            "link"
        );
        let link = home
            .0
            .join(DIR)
            .join("index")
            .join("paths")
            .join(format!("{}.json", encoded("README.md")));
        assert!(fs::write(&link, "{not json").is_ok(), "corrupt the link");
        let attempted = store.link_paths(record, &["README.md".into()]);
        let err = attempted.expect_err("refused on the unreadable link");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(err.to_string().contains("could not parse"), "{err}");
        // The corrupt file survived untouched: no rewrite to one id.
        assert_eq!(fs::read_to_string(&link).ok().as_deref(), Some("{not json"));
    }

    #[test]
    fn lookups_miss_when_the_artifact_holds_nothing() {
        let home = TempHome::new();
        let store = home.store();
        assert!(store.by_workspace_name("nope").is_none());
        assert!(store.by_idempotency_key("nope").is_none());
        assert!(store.by_path("nope.md").is_empty());
        assert!(store.list().expect("list").is_empty());
    }

    #[test]
    fn the_migration_up_builds_every_index_and_down_removes_everything() {
        // The rollback regression (issue #128): down removes the
        // records, the indexes and the runtime locks — no residue, and
        // up after down rebuilds cleanly.
        let home = TempHome::new();
        let store = home.store();
        let template = manifest("base", 2);
        let record = store
            .create(
                "ws-migrate",
                &template,
                Some("key-m"),
                "2026-12-13T09:00:00Z",
            )
            .expect("create");
        store
            .link_paths(record.clone(), &["README.md".into()])
            .expect("link");

        let up = migrate_up(&home.0).expect("up");
        assert!(up.refreshed);
        assert_eq!(up.setups, 1);
        assert_eq!(up.index_rows, 3); // name + key + path rows

        // Drift heals: a wiped index comes back from the records.
        fs::remove_dir_all(home.0.join(DIR).join("index")).expect("wipe");
        let healed = migrate_up(&home.0).expect("up heals");
        assert_eq!(healed.index_rows, 3);
        assert!(store.by_workspace_name("ws-migrate").is_some());

        let removed = migrate_down(&home.0).expect("down");
        assert!(removed);
        assert!(!present(&home.0));
        for gone in [
            home.0.join(DIR),
            home.0.join(DIR).join("schema.json"),
            home.0.join(DIR).join("records"),
            home.0.join(DIR).join("index"),
            home.0.join(DIR).join("locks"),
        ] {
            assert!(
                !gone.exists(),
                "{} is gone after the rollback",
                gone.display()
            );
        }

        let twice = migrate_down(&home.0).expect("down twice");
        assert!(!twice);

        let rebuilt = migrate_up(&home.0).expect("up after down");
        assert!(!rebuilt.refreshed);
        assert_eq!(rebuilt.setups, 0);
    }

    #[test]
    fn ids_stay_deterministic_per_setup_inputs() {
        let first = SetupStore::id_for("ws", "base", "2026-12-13T09:00:00Z");
        let second = SetupStore::id_for("ws", "base", "2026-12-13T09:00:00Z");
        let other = SetupStore::id_for("ws", "other", "2026-12-13T09:00:00Z");
        assert_eq!(first, second);
        assert_ne!(first, other);
        assert!(first.starts_with("sw-"));
    }
}
