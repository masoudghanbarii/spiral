//! spiral_store::template_store — the registered workspace templates
//! (issue #128), under the store home:
//!
//! ```text
//! templates/
//!   schema.json        the artifact's schema stamp
//!   <name>.json        one registered template (schema-stamped)
//! ```
//!
//! The manifests themselves are pure data (`spiral_core::workspace`):
//! this module is the I/O half — the registry read and write, and the
//! migration pair. The migration contract follows the store's other
//! artifacts (the stage context of issue #103, the catalog cache of
//! issue #105):
//!
//!   - [`migrate_up`] creates the `templates/` directory (owner-only,
//!     ADR-0001 D12) and stamps `schema.json`; idempotent — a second
//!     call rebuilds the stamp in place and keeps the registry.
//!   - [`migrate_down`] removes the artifact whole — every registered
//!     manifest and the schema stamp too (issue #128's rollback
//!     pitfall: a down migration that leaves residue needs manual
//!     cleanup). Idempotent: `Ok(false)` when absent.
//!
//! A reader of a future schema refuses a manifest instead of trusting
//! a shape this build does not know — the next `up` re-stamps nothing
//! the registry itself did not write.

use spiral_core::workspace::TemplateManifest;
use std::fs;
use std::io;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The registry's directory under the store home.
pub const DIR: &str = "templates";
/// The schema stamp written with the artifact. A manifest file with a
/// different stamp is never read.
pub const SCHEMA: u64 = 1;

/// The on-disk envelope of one template: the schema stamp plus the
/// manifest.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Envelope {
    schema: u64,
    template: TemplateManifest,
}

/// The registered workspace templates, rooted at a store home.
#[derive(Debug, Clone)]
pub struct TemplateStore {
    home: PathBuf,
}

impl TemplateStore {
    /// Open (or create) the registry under `home`: creates
    /// `<home>/templates` with mode `0700` as needed (ADR-0001 D12);
    /// an existing lax directory is tightened back.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<TemplateStore> {
        let home = home.into();
        let dir = home.join(DIR);
        if let Err(e) = fs::create_dir_all(&dir) {
            return Err(io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", dir.display()),
            ));
        }
        enforce_dir_mode(&dir, 0o700)?;
        let store = TemplateStore { home };
        if !stamp_path(&store.home).exists() {
            store.stamp()?;
        }
        Ok(store)
    }

    /// The store home, under which `templates/` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    fn dir(&self) -> PathBuf {
        self.home.join(DIR)
    }

    fn stamp(&self) -> io::Result<()> {
        let body = serde_json::to_string_pretty(&serde_json::json!({ "schema": SCHEMA }))
            .expect("the schema stamp is json");
        write_private_atomic(&stamp_path(&self.home), &body)
    }

    /// Register (or replace) one template: the manifest is validated
    /// first — a manifest that leaves the workspace root or carries a
    /// duplicate script name is refused, never stored — then stamped
    /// with its content hash and written atomically.
    pub fn register(&self, mut manifest: TemplateManifest) -> io::Result<TemplateManifest> {
        manifest.content_sha256 = manifest.content_hash();
        if let Err(problem) = manifest.validate() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("template {} is invalid: {problem}", manifest.name),
            ));
        }
        let envelope = Envelope {
            schema: SCHEMA,
            template: manifest.clone(),
        };
        let body = serde_json::to_string_pretty(&envelope).expect("the template is json");
        write_private_atomic(&self.path(&manifest.name), &body)?;
        Ok(manifest)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir().join(format!("{name}.json"))
    }

    /// One registered template by name; `None` when not registered. A
    /// file with an unknown schema stamp reads as absent — the next
    /// registration rebuilds it.
    pub fn load(&self, name: &str) -> io::Result<Option<TemplateManifest>> {
        let text = match fs::read_to_string(self.path(name)) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let envelope: Envelope = serde_json::from_str(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not parse {}: {e}", self.path(name).display()),
            )
        })?;
        if envelope.schema != SCHEMA {
            return Ok(None);
        }
        Ok(Some(envelope.template))
    }

    /// Every registered template, name order.
    pub fn list(&self) -> io::Result<Vec<TemplateManifest>> {
        let dir = self.dir();
        let mut names: Vec<String> = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry.map_err(|e| {
                io::Error::new(e.kind(), format!("could not read {}: {e}", dir.display()))
            })?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json") && !is_stamp(&path) {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
        names.sort();
        let mut templates = Vec::new();
        for name in names {
            if let Some(manifest) = self.load(&name)? {
                templates.push(manifest);
            }
        }
        Ok(templates)
    }

    /// Remove one template; `true` when it was registered.
    pub fn remove(&self, name: &str) -> io::Result<bool> {
        match fs::remove_file(self.path(name)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

fn is_stamp(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "schema.json")
}

fn stamp_path(home: &Path) -> PathBuf {
    home.join(DIR).join("schema.json")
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
    /// Registered templates the artifact holds.
    pub templates: usize,
}

/// The up migration: create (or refresh) the template artifact — the
/// directory, its owner-only mode and the schema stamp. Idempotent.
pub fn migrate_up(store_home: &Path) -> io::Result<UpReport> {
    let refreshed = present(store_home);
    let store = TemplateStore::open(store_home)?;
    Ok(UpReport {
        refreshed,
        templates: store.list()?.len(),
    })
}

/// The down migration: remove the artifact whole — the directory (with
/// every registered manifest and the schema stamp inside) — so a build
/// that predates the templates finds no residue and no rollback needs
/// manual cleanup (issue #128). Idempotent: `Ok(false)` when absent.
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
                "spiral-template-{}-{}-{}",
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

        fn store(&self) -> TemplateStore {
            TemplateStore::open(&self.0).expect("template store")
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn manifest(name: &str) -> TemplateManifest {
        TemplateManifest {
            name: name.into(),
            description: "the base blueprint".into(),
            files: vec![TemplateFile {
                path: "docs/README.md".into(),
                contents: "  padded contents stay verbatim  \n".into(),
            }],
            scripts: vec![SetupScript {
                name: "setup".into(),
                contents: "\n   echo '  untouched  '  \n".into(),
            }],
            ..TemplateManifest::default()
        }
    }

    #[test]
    fn register_load_and_list_roundtrip_manifests_verbatim() {
        let home = TempHome::new();
        let store = home.store();
        let registered = store.register(manifest("base")).expect("register");
        assert_eq!(registered.name, "base");

        let loaded = store.load("base").expect("load").expect("present");
        assert_eq!(loaded, registered);
        // The whitespace pitfall (issue #128): the stored script carries
        // its leading and trailing whitespace exactly.
        assert_eq!(
            loaded.scripts[0].contents,
            "\n   echo '  untouched  '  \n".to_string()
        );
        assert_eq!(
            loaded.files[0].contents,
            "  padded contents stay verbatim  \n".to_string()
        );
        // The content hash is stamped at registration.
        assert_eq!(loaded.content_sha256, manifest("base").content_hash());

        let mut other = manifest("alpha");
        other.description = String::new();
        store.register(other).expect("register");
        let listed = store.list().expect("list");
        assert_eq!(
            listed.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "base"]
        );
        // Both files are owner-only.
        for path in [store.path("base"), store.path("alpha")] {
            let mode = fs::metadata(path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "template files are 0600");
        }
    }

    #[test]
    fn an_invalid_manifest_is_refused_at_registration() {
        let home = TempHome::new();
        let store = home.store();
        let mut bad = manifest("base");
        bad.files[0].path = "../escape.md".into();
        assert!(store.register(bad).is_err());
        assert_eq!(store.load("base").expect("load"), None);
    }

    #[test]
    fn the_migration_up_creates_the_stamp_and_down_removes_everything() {
        // The rollback regression (issue #128): down leaves no residue —
        // no schema file, no manifests, no directory.
        let home = TempHome::new();
        let up = migrate_up(&home.0).expect("up");
        assert!(!up.refreshed);
        assert_eq!(up.templates, 0);

        home.store().register(manifest("base")).expect("register");
        let stamp = home.0.join(DIR).join("schema.json");
        assert!(stamp.is_file());

        let again = migrate_up(&home.0).expect("up again");
        assert!(again.refreshed, "a second up refreshes the artifact");
        assert_eq!(again.templates, 1);

        let removed = migrate_down(&home.0).expect("down");
        assert!(removed);
        assert!(!present(&home.0));
        assert!(!stamp.exists());
        assert!(!home.0.join(DIR).join("base.json").exists());

        let twice = migrate_down(&home.0).expect("down twice");
        assert!(!twice, "an absent artifact downs to false");
        // Up after a down rebuilds cleanly.
        let rebuilt = migrate_up(&home.0).expect("up again");
        assert!(!rebuilt.refreshed);
        assert_eq!(rebuilt.templates, 0);
    }

    #[test]
    fn an_unknown_schema_stamp_reads_as_absent() {
        let home = TempHome::new();
        let store = home.store();
        let path = home.0.join(DIR).join("future.json");
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "schema": 999,
                "template": { "name": "future" }
            }))
            .expect("future manifest"),
        )
        .expect("write");
        assert_eq!(store.load("future").expect("load"), None);
        assert_eq!(store.list().expect("list"), Vec::new());
    }
}
