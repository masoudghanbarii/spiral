//! Archive and restore from the desktop app (issue #5180): the same `archived`
//! and `restored` spans `spiral serve` appends (issue #189). Nothing else
//! changes: the checkout, the branch and the history stay as they are.

use spiral_core::archive::{archive_span, plan_archive, plan_restore, restore_span, ts_after};
use spiral_core::span::ItemRef;
use spiral_core::state::{fold, ItemView};
use spiral_store::trace::TraceStore;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Archive the item, or restore it. Answers the view its trace now folds to;
/// an item that already stands that way is refused and nothing is written.
pub fn set_archived(home: &Path, item: &ItemRef, archived: bool) -> Result<ItemView, String> {
    let not_saved = |why: &dyn std::fmt::Display| format!("{item} was not changed: {why}");
    let store = TraceStore::open(home).map_err(|why| not_saved(&why))?;
    let mut spans = store.read_item(item).spans;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64());
    let ts = ts_after(&spans, now);
    let span = if archived {
        plan_archive(&spans).map_err(|why| not_saved(&why.message()))?;
        archive_span(item, ts, None)
    } else {
        plan_restore(&spans).map_err(|why| not_saved(&why.message()))?;
        restore_span(item, ts, None)
    };
    store.append(&span).map_err(|why| not_saved(&why))?;
    spans.push(span);
    Ok(fold(&spans))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_item_is_archived_and_restored_once_each() -> Result<(), String> {
        let home = std::env::temp_dir().join(format!("spiral-shelve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let item = ItemRef {
            owner: "o".into(),
            repo: "r".into(),
            issue: 7,
        };
        assert!(set_archived(&home, &item, false).is_err());
        assert!(set_archived(&home, &item, true)?.archived);
        assert!(set_archived(&home, &item, true).is_err());
        // In the same second as the archive, and still after it.
        assert!(!set_archived(&home, &item, false)?.archived);
        let spans = TraceStore::open(&home)
            .map_err(|why| why.to_string())?
            .read_item(&item)
            .spans;
        assert_eq!(spans.len(), 2, "a refusal writes nothing");
        assert!(!fold(&spans).archived);
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }
}
