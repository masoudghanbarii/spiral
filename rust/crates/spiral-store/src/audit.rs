//! Audit records for destructive actions (issue #5092): one
//! `destructive_action` span on the fleet trail for every removal that
//! reaches durable storage.
//!
//! The order is the contract: remove, then record. A removal that fails
//! or removes nothing writes no span, and a span that cannot be written
//! fails the operation (the removal itself has already happened by then,
//! and the error says so).

use std::io;
use std::path::Path;

use spiral_core::span::{span_id, Span, Stage};

use crate::trace::TraceStore;

/// The span kind of an audit record.
pub const DESTRUCTIVE_KIND: &str = "destructive_action";

/// Which entry point asked for the removal. No default: every caller
/// names its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    ApiRequest,
}

impl Caller {
    pub fn name(self) -> &'static str {
        match self {
            Caller::ApiRequest => "api_request",
        }
    }
}

/// What one removal was.
#[derive(Debug, Clone)]
pub struct Removal<'a> {
    pub action: &'a str,
    pub target: &'a str,
    pub caller: Caller,
    /// The credential or account behind the caller, when it has one.
    pub caller_id: Option<&'a str>,
    pub reason: &'a str,
    pub correlation: &'a str,
    pub ts: &'a str,
    pub factory: &'a str,
}

/// Why an audited removal did not succeed.
#[derive(Debug)]
pub enum RemovalError<E> {
    /// The removal itself failed; nothing is recorded.
    Remove(E),
    /// The removal happened and its record did not.
    Audit(io::Error),
}

/// Run `remove` and record it. `remove` answers `None` when there was
/// nothing to remove, or the number of entries left after it saved.
pub fn audited_removal<E>(
    home: &Path,
    removal: &Removal<'_>,
    remove: impl FnOnce() -> Result<Option<io::Result<usize>>, E>,
) -> Result<bool, RemovalError<E>> {
    let Some(remaining) = remove().map_err(RemovalError::Remove)? else {
        return Ok(false);
    };
    // The removal is saved: an uncountable remainder is left null, never a
    // reason to drop the record.
    record(home, removal, remaining.ok()).map_err(RemovalError::Audit)?;
    Ok(true)
}

fn record(home: &Path, removal: &Removal<'_>, remaining: Option<usize>) -> io::Result<()> {
    let mut attrs = serde_json::Map::new();
    attrs.insert("action".into(), removal.action.into());
    attrs.insert("target".into(), removal.target.into());
    attrs.insert("caller".into(), removal.caller.name().into());
    if let Some(id) = removal.caller_id {
        attrs.insert("caller_id".into(), id.into());
    }
    attrs.insert("reason".into(), removal.reason.into());
    attrs.insert("remaining".into(), remaining.into());
    attrs.insert("correlation_id".into(), removal.correlation.into());
    let id = span_id(
        "spiral",
        &format!(
            "{DESTRUCTIVE_KIND}:{}:{}:{}",
            removal.action, removal.target, removal.correlation
        ),
    );
    let span = Span::new(
        id,
        removal.ts.to_string(),
        None,
        None,
        Stage::Run,
        DESTRUCTIVE_KIND,
        "spiral",
        removal.factory,
        attrs,
    );
    TraceStore::open(home)?
        .append(&span)
        .map(drop)
        .map_err(std::io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn removal<'a>() -> Removal<'a> {
        Removal {
            action: "trigger_delete",
            target: "nightly",
            caller: Caller::ApiRequest,
            caller_id: Some("ops"),
            reason: "retired",
            correlation: "c1",
            ts: "2026-12-31T10:00:00Z",
            factory: "unknown",
        }
    }

    fn records(home: &Path) -> io::Result<Vec<Span>> {
        Ok(TraceStore::open(home)?.read_fleet("2026-12-31").spans)
    }

    #[test]
    fn a_saved_removal_is_recorded_with_who_why_and_what_is_left() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let done = audited_removal(home.path(), &removal(), || Ok::<_, io::Error>(Some(Ok(2))));
        assert!(matches!(done, Ok(true)));
        let spans = records(home.path())?;
        assert_eq!(spans.len(), 1);
        for (key, want) in [
            ("action", "trigger_delete"),
            ("target", "nightly"),
            ("caller", "api_request"),
            ("caller_id", "ops"),
            ("reason", "retired"),
            ("correlation_id", "c1"),
        ] {
            assert_eq!(spans[0].attrs[key], want);
        }
        assert_eq!(spans[0].attrs["remaining"], 2);
        Ok(())
    }

    #[test]
    fn a_failed_or_empty_removal_leaves_no_record() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let failed = audited_removal(home.path(), &removal(), || {
            Err::<Option<io::Result<usize>>, _>("interrupted")
        });
        assert!(matches!(failed, Err(RemovalError::Remove("interrupted"))));
        let missing = audited_removal(home.path(), &removal(), || Ok::<_, io::Error>(None));
        assert!(matches!(missing, Ok(false)));
        assert!(records(home.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn an_uncountable_remainder_still_leaves_a_record() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let done = audited_removal(home.path(), &removal(), || {
            Ok::<_, io::Error>(Some(Err(io::Error::other("unreadable"))))
        });
        assert!(matches!(done, Ok(true)));
        let spans = records(home.path())?;
        assert_eq!(spans.len(), 1);
        assert!(spans[0].attrs["remaining"].is_null());
        Ok(())
    }

    #[test]
    fn a_record_that_cannot_be_written_fails_the_operation() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        // A file where the store home should be: no trace can be written.
        let home = dir.path().join("home");
        std::fs::write(&home, "")?;
        let done = audited_removal(&home, &removal(), || Ok::<_, io::Error>(Some(Ok(0))));
        assert!(matches!(done, Err(RemovalError::Audit(_))));
        Ok(())
    }
}
