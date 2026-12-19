//! spiral_store::memory_store — the persistent memory store for agent
//! long-term memory (issue #342). Stores memory entries in a local
//! append-only JSONL file, one entry per line, keyed by repository.
//!
//! File layout under the store home (`$SPIRAL_HOME`; on macOS the default
//! is `~/Library/Application Support/spiral`, elsewhere `~/.spiral`):
//!
//! ```text
//! memory/<owner>__<repo>.jsonl   memory entries for one repository
//! ```
//!
//! Directories are created `0700`, files `0600` (ADR-0001 D12): memory
//! entries contain repository knowledge and stay owner-only. Appends write
//! one line per entry; a full scan of a file is cheap at this volume, which
//! is what queries do.

use spiral_core::memory::{MemoryEntry, MemoryQuery};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Directory name under the store home for memory entries (issue #342).
const MEMORY_DIR: &str = "memory";

/// The memory store: reads and writes memory entries from/to the local
/// filesystem (issue #342).
pub struct MemoryStore {
    home: PathBuf,
}

impl MemoryStore {
    /// Open the memory store at the given home directory (issue #342).
    /// Creates the `memory/` directory if it does not exist.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<MemoryStore> {
        let home = home.into();
        let memory_dir = home.join(MEMORY_DIR);
        fs::create_dir_all(&memory_dir)?;
        
        // Set permissions to 0700 (owner-only).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&memory_dir, fs::Permissions::from_mode(0o700))?;
        }
        
        Ok(MemoryStore { home })
    }

    /// The store's home directory.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The path to the memory file for a repository (issue #342).
    fn repo_file_path(&self, repo: &str) -> PathBuf {
        // Convert "owner/repo" to "owner__repo" for the filename.
        let filename = repo.replace('/', "__");
        self.home.join(MEMORY_DIR).join(format!("{}.jsonl", filename))
    }

    /// Append a memory entry to the store (issue #342).
    /// Returns `Ok(true)` if the entry was written, `Ok(false)` if it was
    /// a duplicate (same id).
    pub fn append(&self, entry: &MemoryEntry) -> io::Result<bool> {
        let path = self.repo_file_path(&entry.repo);
        
        // Check for duplicates (same id).
        if self.entry_exists(&entry.id, &entry.repo)? {
            return Ok(false);
        }
        
        let line = serde_json::to_string(entry)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        
        // Set permissions to 0600 (owner-only).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        
        writeln!(file, "{}", line)?;
        Ok(true)
    }

    /// Check if an entry with the given id exists (issue #342).
    fn entry_exists(&self, id: &str, repo: &str) -> io::Result<bool> {
        let entries = self.read_repo(repo)?;
        Ok(entries.iter().any(|e| e.id == id))
    }

    /// Read all memory entries for a repository (issue #342).
    /// Returns an empty vector if the file does not exist or is malformed.
    pub fn read_repo(&self, repo: &str) -> io::Result<Vec<MemoryEntry>> {
        let path = self.repo_file_path(repo);
        if !path.exists() {
            return Ok(Vec::new());
        }
        
        let file = fs::File::open(&path)?;
        let reader = BufReader::new(file);
        let mut entries = Vec::new();
        
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<MemoryEntry>(&line) {
                Ok(entry) => entries.push(entry),
                Err(_) => {
                    // Malformed line; skip it (reader-side tolerance).
                    continue;
                }
            }
        }
        
        Ok(entries)
    }

    /// Query memory entries (issue #342). Applies the query filter and
    /// returns matching entries.
    pub fn query(&self, query: &MemoryQuery) -> io::Result<Vec<MemoryEntry>> {
        // If no repo filter, we'd need to scan all repos. For now, require
        // a repo filter.
        let repo = query.repo.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "memory query requires a repo filter",
            )
        })?;
        
        let entries = self.read_repo(repo)?;
        
        let filtered: Vec<MemoryEntry> = entries
            .into_iter()
            .filter(|e| {
                // Path prefix filter.
                if let Some(ref prefix) = query.path_prefix {
                    if !e.path_scope.starts_with(prefix) {
                        return false;
                    }
                }
                
                // Category filter.
                if let Some(ref category) = query.category {
                    if e.category != *category {
                        return false;
                    }
                }
                
                true
            })
            .collect();
        
        Ok(filtered)
    }

    /// List all repositories that have memory entries (issue #342).
    pub fn list_repos(&self) -> io::Result<Vec<String>> {
        let memory_dir = self.home.join(MEMORY_DIR);
        if !memory_dir.exists() {
            return Ok(Vec::new());
        }
        
        let mut repos = Vec::new();
        for entry in fs::read_dir(&memory_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() {
                if let Some(filename) = path.file_stem().and_then(|s| s.to_str()) {
                    // Convert "owner__repo" back to "owner/repo".
                    if let Some(repo) = filename.replace("__", "/").split_once("__") {
                        repos.push(format!("{}/{}", repo.0, repo.1));
                    }
                }
            }
        }
        
        Ok(repos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::memory::{MemoryCategory, RedactionStatus};
    use tempfile::TempDir;

    #[test]
    fn test_memory_store_open() {
        let temp_dir = TempDir::new().unwrap();
        let store = MemoryStore::open(temp_dir.path()).unwrap();
        assert!(store.home().exists());
    }

    #[test]
    fn test_memory_store_append_and_read() {
        let temp_dir = TempDir::new().unwrap();
        let store = MemoryStore::open(temp_dir.path()).unwrap();
        
        let entry = MemoryEntry {
            id: "test-1".to_string(),
            repo: "owner/repo".to_string(),
            path_scope: "src/".to_string(),
            category: MemoryCategory::Convention,
            content: "Use snake_case.".to_string(),
            provenance_run_id: "run-1".to_string(),
            provenance_work_item_id: Some("owner/repo#123".to_string()),
            created_at: 1234567890.0,
            redaction_status: RedactionStatus::Clean,
        };
        
        store.append(&entry).unwrap();
        let entries = store.read_repo("owner/repo").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "test-1");
    }

    #[test]
    fn test_memory_store_query() {
        let temp_dir = TempDir::new().unwrap();
        let store = MemoryStore::open(temp_dir.path()).unwrap();
        
        let entry = MemoryEntry {
            id: "test-1".to_string(),
            repo: "owner/repo".to_string(),
            path_scope: "src/".to_string(),
            category: MemoryCategory::Convention,
            content: "Use snake_case.".to_string(),
            provenance_run_id: "run-1".to_string(),
            provenance_work_item_id: None,
            created_at: 1234567890.0,
            redaction_status: RedactionStatus::Clean,
        };
        
        store.append(&entry).unwrap();
        
        let query = MemoryQuery {
            repo: Some("owner/repo".to_string()),
            path_prefix: Some("src/".to_string()),
            category: Some(MemoryCategory::Convention),
        };
        
        let results = store.query(&query).unwrap();
        assert_eq!(results.len(), 1);
    }
}
