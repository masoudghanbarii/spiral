//! spiral_store::corrupted — registry of malformed trace records (issue #334).
//!
//! When the trace store encounters a JSONL line or record that fails to
//! parse or validate, this module records a diagnostic entry with the span
//! ID, work-item ID, reason for corruption, and timestamp. Operators can
//! list corrupted items through the JSON API and delete them without
//! affecting healthy records.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

/// A single corrupted item diagnostic record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorruptedItem {
    /// Unique identifier for this corrupted item (span ID or hash).
    pub id: String,
    /// The work-item ID this record was attempting to add.
    pub work_item_id: String,
    /// Human-readable reason for corruption (parse error, validation failure).
    pub reason: String,
    /// ISO timestamp when this corruption was detected.
    pub detected_at: DateTime<Utc>,
    /// Optional: the raw line content (truncated to 500 chars) for debugging.
    pub raw_line_preview: Option<String>,
}

/// The corrupted-items registry file path (relative to daemon dir).
pub const CORRUPTED_REGISTRY_FILE: &str = "state/corrupted_items.json";

/// Load the corrupted-items registry from disk.
pub fn load_registry(daemon_dir: &Path) -> io::Result<Vec<CorruptedItem>> {
    let registry_path = daemon_dir.join(CORRUPTED_REGISTRY_FILE);
    if !registry_path.exists() {
        return Ok(Vec::new());
    }

    let content = fs::read_to_string(&registry_path)?;
    if content.trim().is_empty() {
        return Ok(Vec::new());
    }

    let items: Vec<CorruptedItem> = serde_json::from_str(&content).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupted registry: {e}"),
        )
    })?;

    Ok(items)
}

/// Save the corrupted-items registry to disk.
pub fn save_registry(daemon_dir: &Path, items: &[CorruptedItem]) -> io::Result<()> {
    let registry_path = daemon_dir.join(CORRUPTED_REGISTRY_FILE);

    // Ensure parent directory exists
    if let Some(parent) = registry_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let content = serde_json::to_string_pretty(items).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("serialize corrupted items: {e}"),
        )
    })?;

    fs::write(&registry_path, content)?;
    Ok(())
}

/// Record a corrupted item in the registry.
pub fn record_corrupted_item(
    daemon_dir: &Path,
    id: String,
    work_item_id: String,
    reason: String,
    raw_line_preview: Option<String>,
) -> io::Result<()> {
    let mut items = load_registry(daemon_dir)?;

    let item = CorruptedItem {
        id,
        work_item_id,
        reason,
        detected_at: Utc::now(),
        raw_line_preview,
    };

    items.push(item);
    save_registry(daemon_dir, &items)?;

    Ok(())
}

/// List all corrupted items.
pub fn list_corrupted_items(daemon_dir: &Path) -> io::Result<Vec<CorruptedItem>> {
    load_registry(daemon_dir)
}

/// Delete a corrupted item by ID.
pub fn delete_corrupted_item(daemon_dir: &Path, item_id: &str) -> io::Result<bool> {
    let mut items = load_registry(daemon_dir)?;
    let initial_len = items.len();

    items.retain(|item| item.id != item_id);

    if items.len() == initial_len {
        return Ok(false); // Item not found
    }

    save_registry(daemon_dir, &items)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_empty_registry() {
        let temp_dir = TempDir::new().unwrap();
        let items = load_registry(temp_dir.path()).unwrap();
        assert!(items.is_empty());
    }

    #[test]
    fn test_record_and_list() {
        let temp_dir = TempDir::new().unwrap();

        record_corrupted_item(
            temp_dir.path(),
            "test-id-1".to_string(),
            "item-123".to_string(),
            "parse error: invalid JSON".to_string(),
            Some("raw line content".to_string()),
        )
        .unwrap();

        let items = list_corrupted_items(temp_dir.path()).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "test-id-1");
        assert_eq!(items[0].work_item_id, "item-123");
    }

    #[test]
    fn test_delete_item() {
        let temp_dir = TempDir::new().unwrap();

        record_corrupted_item(
            temp_dir.path(),
            "delete-me".to_string(),
            "item-456".to_string(),
            "validation failed".to_string(),
            None,
        )
        .unwrap();

        let deleted = delete_corrupted_item(temp_dir.path(), "delete-me").unwrap();
        assert!(deleted);

        let items = list_corrupted_items(temp_dir.path()).unwrap();
        assert!(items.is_empty());
    }
}
