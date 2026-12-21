//! The activity model — running items map with tool-call tracking (issue #1857).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// The type of activity item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemType {
    Text,
    Thinking,
    ToolCall,
}

/// A running item in the activity model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningItem {
    pub id: String,
    pub item_type: ItemType,
    pub start_ts: u64,
    pub content: String,
    pub finalized: bool,
    pub complete: bool,
}

impl RunningItem {
    pub fn new(id: String, item_type: ItemType) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            id,
            item_type,
            start_ts: now,
            content: String::new(),
            finalized: false,
            complete: false,
        }
    }
}

/// The per-run activity model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityModel {
    items: HashMap<String, RunningItem>,
}

impl ActivityModel {
    pub fn new() -> Self {
        Self {
            items: HashMap::new(),
        }
    }

    pub fn start_item(&mut self, id: String, item_type: ItemType) {
        let item = RunningItem::new(id.clone(), item_type);
        self.items.insert(id, item);
    }

    pub fn append_to_item(&mut self, id: &str, text: &str) {
        if let Some(item) = self.items.get_mut(id) {
            item.content.push_str(text);
        }
    }

    pub fn finalize_item(&mut self, id: &str, complete: bool) {
        if let Some(item) = self.items.get_mut(id) {
            item.finalized = true;
            item.complete = complete;
        }
    }

    pub fn get_item(&self, id: &str) -> Option<&RunningItem> {
        self.items.get(id)
    }

    pub fn list_items(&self) -> Vec<&RunningItem> {
        let mut items: Vec<_> = self.items.values().collect();
        items.sort_by_key(|item| item.start_ts);
        items
    }

    pub fn finalize_all(&mut self, complete: bool) {
        for item in self.items.values_mut() {
            item.finalized = true;
            item.complete = complete;
        }
    }

    pub fn has_dangling(&self) -> bool {
        self.items.values().any(|item| !item.finalized)
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

impl Default for ActivityModel {
    fn default() -> Self {
        Self::new()
    }
}
