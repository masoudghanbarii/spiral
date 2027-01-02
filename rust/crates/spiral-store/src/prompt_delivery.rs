//! spiral-store::prompt_delivery — durable on-disk prompt holding store
//! (issue #6119).
//!
//! Stores `prompt-holding.json` under the Spiral home with private (`0600`)
//! permissions and atomic temp-file + rename writes. A corrupt file fails
//! `load` with `InvalidData` rather than silently reading as empty and
//! overwriting the operator's only copy of a prompt.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use spiral_core::prompt_delivery::HoldingStore;

/// File name under the Spiral home holding the JSON of [`HoldingStore`].
pub const FILE_NAME: &str = "prompt-holding.json";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Durable holding store for prompts awaiting confirmed delivery.
#[derive(Debug, Clone)]
pub struct PromptHoldingStore {
    dir: PathBuf,
    path: PathBuf,
}

impl PromptHoldingStore {
    /// Path-only constructor (creates nothing on disk).
    pub fn new(home: impl Into<PathBuf>) -> Self {
        let dir = home.into();
        let path = dir.join(FILE_NAME);
        Self { dir, path }
    }

    /// Create the home directory (`0700`) if needed and return the handle.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<Self> {
        let store = Self::new(home);
        fs::create_dir_all(&store.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&store.dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(store)
    }

    /// Full path of the holding store file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the persisted store. A missing file is an empty store; a
    /// corrupt or unreadable file is an error, never an empty overwrite.
    pub fn load(&self) -> io::Result<HoldingStore> {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {e}", self.path.display()),
                )
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(HoldingStore::default()),
            Err(e) => Err(e),
        }
    }

    /// Atomically persist `store` (`fsync` temp file, rename, `0600` mode).
    pub fn save(&self, store: &HoldingStore) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let bytes = serde_json::to_vec_pretty(store)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let tmp = self.dir.join(format!(
            ".{FILE_NAME}.tmp-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let write_result = (|| -> io::Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))?;
            }
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_result
    }
}
