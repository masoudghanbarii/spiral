//! `spiral classify` - set or remove one work item's work type (issue
//! #4972). The one write path of a classification.
//!
//! `spiral classify <owner/repo#n> <type|none>` writes into the local
//! trace store, so only someone who can write that store can classify.

use crate::ingest::UNVERSIONED;
use spiral_core::span::{ItemRef, Span};
use spiral_core::work_type::{classification_span, WorkType, NONE};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::Path;

const USAGE: &str = "usage: spiral classify <owner/repo#n> <type|none>";

/// Validate and record one decision for an item the store already holds.
pub fn classify(home: &Path, item: &str, work_type: &str) -> Result<Span, String> {
    let item = ItemRef::parse(item).map_err(|e| e.to_string())?;
    let kind = match WorkType::parse(work_type) {
        Some(kind) => Some(kind),
        None if work_type == NONE => None,
        None => {
            let known = WorkType::ALL.map(WorkType::as_str).join(", ");
            return Err(format!(
                "unknown work type {work_type:?}: one of {known}, {NONE}"
            ));
        }
    };
    let store = TraceStore::open(home).map_err(|e| format!("trace store: {e}"))?;
    let spans = store.read_item(&item).spans;
    if spans.is_empty() {
        return Err(format!("no work item {item} in the trace store"));
    }
    let version = load_factory(Path::new("."))
        .map_or_else(|_| UNVERSIONED.to_string(), |(_, _, version)| version);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|since| since.as_secs_f64());
    let ts = spiral_core::lifecycle::iso(now).ok_or("the clock is unreadable")?;
    let span = classification_span(&item, &spans, kind, "human", &ts, &version);
    store
        .append(&span)
        .map_err(|e| format!("trace store: {e}"))?;
    Ok(span)
}

/// Run the command; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    let [item, work_type] = args else {
        eprintln!("{USAGE}");
        return 2;
    };
    match classify(&spiral_home(), item, work_type) {
        Ok(_) => {
            println!("{item}: {work_type}");
            0
        }
        Err(e) => {
            eprintln!("spiral classify: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_known_type_of_a_known_item_is_written() {
        let home = std::env::temp_dir().join(format!("spiral-classify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert!(classify(&home, "o/r#1", "fix").is_err(), "no such item");
        assert!(classify(&home, "o/r#1", "urgent").is_err());
        assert!(classify(&home, "nonsense", "fix").is_err());
        assert!(TraceStore::open(&home)
            .is_ok_and(|store| store.list_items().is_ok_and(|items| items.is_empty())));
        let _ = std::fs::remove_dir_all(&home);
    }
}
