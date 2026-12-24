//! spiral_store::credit_ledger — the append-only JSONL credit ledger store (issue #1866).
//!
//! The credit ledger holds usage-credit records with scope metadata and per-window
//! views. This is an append-only store following the same pattern as the trace store:
//! one JSONL file per credit, everything append-only, with reader-side tolerance for
//! malformed lines.
//!
//! File layout under the store home (`$SPIRAL_HOME`; on macOS the default
//! is `~/Library/Application Support/spiral`, elsewhere `~/.spiral`):
//!
//! ```text
//! credits/<credit-id>.jsonl   one credit record per line
//! ```
//!
//! Directories are created `0700`, files `0600` (ADR-0001 D12): credit records
//! contain account-identifying information and stay owner-only. Appends write one
//! line per credit; a credit whose id is already in the target file is not written
//! again, so ingest is idempotent (ADR-0001 D4). A full scan of a file is cheap
//! at this volume, which is what dedup and reads do. Concurrent appends of one
//! process are serialized by a per-store mutex (issue #220's log-write race pitfall):
//! the dedup scan and the write happen under the lock, so two threads never interleave
//! partial lines and never both miss the same credit id.

use spiral_core::credits::UsageCredit;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

/// Directory name under the store home for credit records.
pub(crate) const CREDITS: &str = "credits";

/// The store's home (ADR-0001 D4, issue #82): `$SPIRAL_HOME` when set
/// (and non-empty), otherwise the platform's app-support folder.
pub fn spiral_home() -> PathBuf {
    if let Ok(home) = env::var("SPIRAL_HOME") {
        if !home.is_empty() {
            return PathBuf::from(home);
        }
    }
    let leaf = if cfg!(target_os = "macos") {
        "Library/Application Support/spiral"
    } else {
        ".spiral"
    };
    match env::var("HOME") {
        Ok(home) if !home.is_empty() => PathBuf::from(home).join(leaf),
        // No HOME at all: stay relative rather than guess an absolute
        // path. Callers that care always set SPIRAL_HOME.
        _ => PathBuf::from(".spiral"),
    }
}

/// The outcome of an append. A `Duplicate` is a success: the credit was
/// already in the store, nothing was written, and the caller carries on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendStatus {
    /// The credit line was appended.
    Appended,
    /// The target file already holds a credit with this id; not written.
    Duplicate,
}

/// Everything about one credit read back from the store. Malformed lines
/// are skipped and counted in `parse_errors`, and the valid credits stay.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CreditLedgerEntry {
    pub credits: Vec<UsageCredit>,
    pub parse_errors: usize,
}

/// The append-only JSONL credit ledger store rooted at a home directory.
#[derive(Debug, Clone)]
pub struct CreditLedgerStore {
    home: PathBuf,
    /// Serializes dedup-scan + append per store instance (issue #220).
    /// An `Arc` so clones of one store — one home — share the lock.
    append_lock: Arc<Mutex<()>>,
}

impl CreditLedgerStore {
    /// Open (or create) a store under `home`: creates `home` and `credits/`
    /// with mode `0700` as needed (ADR-0001 D4). The home itself is included,
    /// so a fresh `$SPIRAL_HOME` is private from the first byte; an
    /// already-correct directory is left untouched, and an existing lax one
    /// is tightened back to `0700` (ADR-0001 D12).
    pub fn open(home: impl Into<PathBuf>) -> io::Result<CreditLedgerStore> {
        let home = home.into();
        for dir in [&home, &home.join(CREDITS)] {
            if let Err(e) = fs::create_dir(dir) {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("could not create {}: {e}", dir.display()),
                    ));
                }
            }
            enforce_dir_mode(dir, 0o700)?;
        }
        Ok(CreditLedgerStore {
            home,
            append_lock: Arc::new(Mutex::new(())),
        })
    }

    /// The store home, under which `credits/` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The file holding one credit's records: `credits/<credit-id>.jsonl`.
    fn credit_path(&self, credit_id: &str) -> PathBuf {
        self.home.join(CREDITS).join(format!("{credit_id}.jsonl"))
    }

    /// Append one credit to its target file. The credit line is written once;
    /// a credit whose id is already present in the target file is returned
    /// as [`AppendStatus::Duplicate`] and nothing is written. The file is
    /// created with mode `0600` on first append, its directory with `0700`
    /// (ADR-0001 D12).
    ///
    /// The per-store append mutex (issue #220) is held for the dedup scan
    /// and the write — never for validation, path resolution or line
    /// formatting, which all run before it — so two threads appending the
    /// same credit or racing two `Appended` writes cannot interleave partial
    /// lines in the JSONL file.
    pub fn append(&self, credit: &UsageCredit) -> io::Result<AppendStatus> {
        let path = self.credit_path(&credit.id);
        if let Some(parent) = path.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                return Err(io::Error::new(
                    e.kind(),
                    format!("could not create {}: {e}", parent.display()),
                ));
            }
        }

        // Serialize the dedup scan + write (issue #220).
        let _lock = self.append_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Dedup: scan the file for this credit id.
        if path.exists() {
            let content = fs::read_to_string(&path)?;
            for line in content.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(line) {
                    Ok(json) => {
                        if json.get("id").and_then(|v| v.as_str()) == Some(&credit.id) {
                            return Ok(AppendStatus::Duplicate);
                        }
                    }
                    Err(_) => {
                        // Malformed line: skip it during dedup scan.
                    }
                }
            }
        }

        // Append the credit line.
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;

        // Enforce mode 0600 on the file (ADR-0001 D12).
        enforce_file_mode(&path, 0o600)?;

        let json = serde_json::to_string(credit)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        writeln!(file, "{json}")?;
        file.flush()?;

        Ok(AppendStatus::Appended)
    }

    /// Read all credits from the ledger. Returns a [`CreditLedgerEntry`]
    /// containing all valid credits and the count of malformed lines skipped.
    pub fn read_all(&self) -> io::Result<CreditLedgerEntry> {
        let credits_dir = self.home.join(CREDITS);
        if !credits_dir.exists() {
            return Ok(CreditLedgerEntry::default());
        }

        let mut credits = Vec::new();
        let mut parse_errors = 0;

        let entries = fs::read_dir(&credits_dir)?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }

            let content = match fs::read_to_string(&path) {
                Ok(c) => c,
                Err(_) => {
                    parse_errors += 1;
                    continue;
                }
            };

            for line in content.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<UsageCredit>(line) {
                    Ok(credit) => credits.push(credit),
                    Err(_) => parse_errors += 1,
                }
            }
        }

        Ok(CreditLedgerEntry {
            credits,
            parse_errors,
        })
    }

    /// Read all credits for a specific credit ID.
    pub fn read_credit(&self, credit_id: &str) -> io::Result<Vec<UsageCredit>> {
        let path = self.credit_path(credit_id);
        if !path.exists() {
            return Ok(Vec::new());
        }

        let content = fs::read_to_string(&path)?;
        let mut credits = Vec::new();

        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<UsageCredit>(line) {
                Ok(credit) => credits.push(credit),
                Err(_) => {
                    // Skip malformed lines.
                }
            }
        }

        Ok(credits)
    }
}

/// Enforce a directory's mode, tightening a lax one back to the target
/// (ADR-0001 D12).
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = fs::metadata(dir)?;
    let current_mode = metadata.permissions().mode();
    if current_mode & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Enforce a file's mode, tightening a lax one back to the target
/// (ADR-0001 D12).
fn enforce_file_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = fs::metadata(path)?;
    let current_mode = metadata.permissions().mode();
    if current_mode & 0o777 != mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::credits::{CreditScope, CreditState};
    use tempfile::TempDir;

    fn make_test_credit(id: &str) -> UsageCredit {
        UsageCredit {
            id: id.to_string(),
            amount: 10,
            granted_at: "2024-01-01T00:00:00Z".to_string(),
            expires_at: "2026-12-31T23:59:59Z".to_string(),
            source: "test".to_string(),
            state: CreditState::Active,
            redeemed_by: None,
            scope: CreditScope::All,
        }
    }

    #[test]
    fn test_open_creates_directories() {
        let temp_dir = TempDir::new().unwrap();
        let home = temp_dir.path().to_path_buf();

        let store = CreditLedgerStore::open(&home).unwrap();

        assert!(home.join(CREDITS).exists());
        assert_eq!(store.home(), home);
    }

    #[test]
    fn test_append_and_read_all() {
        let temp_dir = TempDir::new().unwrap();
        let store = CreditLedgerStore::open(temp_dir.path()).unwrap();

        let credit1 = make_test_credit("credit-1");
        let credit2 = make_test_credit("credit-2");

        let status1 = store.append(&credit1).unwrap();
        assert_eq!(status1, AppendStatus::Appended);

        let status2 = store.append(&credit2).unwrap();
        assert_eq!(status2, AppendStatus::Appended);

        let entry = store.read_all().unwrap();
        assert_eq!(entry.credits.len(), 2);
        assert_eq!(entry.parse_errors, 0);
    }

    #[test]
    fn test_append_deduplicates() {
        let temp_dir = TempDir::new().unwrap();
        let store = CreditLedgerStore::open(temp_dir.path()).unwrap();

        let credit = make_test_credit("credit-dup");

        let status1 = store.append(&credit).unwrap();
        assert_eq!(status1, AppendStatus::Appended);

        let status2 = store.append(&credit).unwrap();
        assert_eq!(status2, AppendStatus::Duplicate);

        let entry = store.read_all().unwrap();
        assert_eq!(entry.credits.len(), 1);
    }

    #[test]
    fn test_read_credit() {
        let temp_dir = TempDir::new().unwrap();
        let store = CreditLedgerStore::open(temp_dir.path()).unwrap();

        let credit = make_test_credit("credit-read");
        store.append(&credit).unwrap();

        let credits = store.read_credit("credit-read").unwrap();
        assert_eq!(credits.len(), 1);
        assert_eq!(credits[0].id, "credit-read");

        let credits = store.read_credit("nonexistent").unwrap();
        assert_eq!(credits.len(), 0);
    }

    #[test]
    fn test_directory_and_file_modes() {
        let temp_dir = TempDir::new().unwrap();
        let home = temp_dir.path().to_path_buf();
        let store = CreditLedgerStore::open(&home).unwrap();

        use std::os::unix::fs::PermissionsExt;

        let credits_dir = home.join(CREDITS);
        let dir_mode = fs::metadata(&credits_dir).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700);

        let credit = make_test_credit("credit-mode");
        store.append(&credit).unwrap();

        let credit_file = credits_dir.join("credit-mode.jsonl");
        let file_mode = fs::metadata(&credit_file).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600);
    }
}
