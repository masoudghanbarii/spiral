//! Renaming in place (issue #5316). A work item's new name is its display
//! alias, the table `spiral serve` and the palette of the egui app write
//! (issue #1673); a factory step's id is changed in its line's file by
//! [`spiral_core::factory_line::draft::Draft::rename`].

use spiral_core::rename::{alias_cleared_span, alias_span, clean_title, MAX_TITLE_CHARS};
use spiral_core::span::ItemRef;
use spiral_store::alias_store::{AliasSetOutcome, AliasStore};
use spiral_store::trace::TraceStore;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// What a rename is of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Item(ItemRef),
    /// A step of a project's line: the project, the step's id.
    Step(String, String),
}

/// The open editor.
#[derive(Debug, Clone)]
pub struct Renaming {
    pub target: Target,
    pub text: String,
    /// The name it opened with; saving it again changes nothing.
    pub was: String,
    pub error: Option<String>,
}

impl Renaming {
    pub fn new(target: Target, name: String) -> Self {
        Self {
            target,
            text: name.clone(),
            was: name,
            error: None,
        }
    }
}

/// The saved names. `None` when the table is there and does not read, so
/// that the names in hand stay; reading creates nothing.
pub fn read_aliases(home: &Path) -> Option<BTreeMap<String, String>> {
    if !home.join("aliases").is_dir() {
        return Some(BTreeMap::new());
    }
    AliasStore::open(home).ok()?.list().ok()
}

/// Keep `name` as the item's alias, or with an empty one drop the alias so
/// that the issue's title shows again. Answers the alias now kept.
pub fn save_alias(home: &Path, item: &ItemRef, name: &str) -> Result<Option<String>, String> {
    let alias = match name.trim() {
        "" => None,
        name => Some(
            clean_title(name)
                .ok_or_else(|| format!("A name is at most {MAX_TITLE_CHARS} characters."))?,
        ),
    };
    let not_saved = |why: &dyn std::fmt::Display| format!("The name was not saved: {why}");
    let store = AliasStore::open(home).map_err(|why| not_saved(&why))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64());
    let span = match &alias {
        Some(alias) => match store.set(item, alias).map_err(|why| not_saved(&why))? {
            AliasSetOutcome::Written { previous } => {
                Some(alias_span(item, alias, previous.as_deref(), now))
            }
            AliasSetOutcome::Unchanged => None,
        },
        None => store
            .clear(item)
            .map_err(|why| not_saved(&why))?
            .map(|previous| alias_cleared_span(item, &previous, now)),
    };
    // The table is the name; the span is only its history, as in
    // `spiral serve`. A history that cannot be written loses no name.
    if let Some(span) = span {
        if let Err(why) = TraceStore::open(home)
            .and_then(|traces| traces.append(&span).map_err(std::io::Error::from))
        {
            eprintln!("spiral-gpui: the rename of {item} is not in its history: {why}");
        }
    }
    Ok(alias)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("spiral-rename-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn item() -> ItemRef {
        ItemRef {
            owner: "o".into(),
            repo: "r".into(),
            issue: 7,
        }
    }

    #[test]
    fn a_name_is_kept_read_back_and_dropped() -> Result<(), String> {
        let home = home("kept");
        assert_eq!(read_aliases(&home), Some(BTreeMap::new()));
        assert!(!home.exists(), "reading creates nothing");
        assert_eq!(
            save_alias(&home, &item(), "  Gate fix ")?.as_deref(),
            Some("Gate fix")
        );
        let read = read_aliases(&home).unwrap_or_default();
        assert_eq!(read.get("o/r#7").map(String::as_str), Some("Gate fix"));
        assert_eq!(save_alias(&home, &item(), " ")?, None);
        assert_eq!(read_aliases(&home), Some(BTreeMap::new()));
        let spans = TraceStore::open(&home)
            .map_err(|why| why.to_string())?
            .read_item(&item())
            .spans;
        // Both can fall in one second, which the store does not order.
        let mut kinds: Vec<_> = spans.iter().map(|span| span.kind.as_str()).collect();
        kinds.sort_unstable();
        assert_eq!(kinds, ["alias_cleared", "alias_set"]);
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }

    #[test]
    fn a_long_name_and_a_broken_table_are_refused() {
        let home = home("refused");
        let long = "x".repeat(MAX_TITLE_CHARS + 1);
        assert!(save_alias(&home, &item(), &long).is_err());
        assert!(std::fs::create_dir_all(home.join("aliases")).is_ok());
        assert!(std::fs::write(home.join("aliases/aliases.json"), "nope").is_ok());
        assert_eq!(read_aliases(&home), None, "the names in hand stay");
        assert!(save_alias(&home, &item(), "name").is_err());
        let _ = std::fs::remove_dir_all(&home);
    }
}
