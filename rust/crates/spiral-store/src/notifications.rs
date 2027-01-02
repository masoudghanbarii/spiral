//! spiral_store::notifications - the attention-event log (issue #298):
//! `<home>/notifications/events.jsonl`, one JSON line per event, the
//! fallback channel and the observable record every attention event
//! rides. The watcher appends what it detects (whether or not the
//! native popup went out - the log is the durable answer, the popup is
//! the loud one); `GET /api/notifications` reads the tail. A line the
//! reader cannot parse is skipped, the way every other tail read here
//! keeps reading: a torn write never poisons the channel.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use spiral_core::notifications::AttentionEvent;

/// The log's directory under the spiral home.
const EVENTS_DIR: &str = "notifications";
/// The log's file under the directory.
const EVENTS_FILE: &str = "events.jsonl";

/// The log's path under a spiral home.
#[must_use]
pub fn events_path(home: &Path) -> PathBuf {
    home.join(EVENTS_DIR).join(EVENTS_FILE)
}

/// Append the events, creating the directory and file on the first
/// write. Returns the count appended; an empty ask touches nothing.
pub fn append_events(home: &Path, events: &[AttentionEvent]) -> io::Result<usize> {
    if events.is_empty() {
        return Ok(0);
    }
    let path = events_path(home);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let mut writer = io::BufWriter::new(file);
    for event in events {
        // One JSON line per event, the trace store's own spelling.
        writeln!(
            writer,
            "{}",
            serde_json::to_string(event)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
        )?;
    }
    writer.flush()?;
    Ok(events.len())
}

/// Read the tail: the newest `limit` events, newest first (the channel
/// faces the reader, and the reader asks what happened most recently).
/// Lines the reader cannot parse are skipped; a missing log is empty.
#[must_use]
pub fn read_events(home: &Path, limit: usize) -> Vec<AttentionEvent> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(text) = fs::read_to_string(events_path(home)) else {
        return Vec::new();
    };
    // A JSONL line's serialization is a JSON value; AttentionEvent is
    // also serde Deserialize, so the round trip is a line read.
    let mut events: Vec<AttentionEvent> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    events.reverse();
    events.truncate(limit);
    events
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use spiral_core::notifications::SCHEMA_VERSION;
    use spiral_core::serde_json::json;

    use super::*;

    /// A unique throwaway home, `std` only (ADR-0001 D13 leaves no
    /// tempfile crate on the list).
    fn temp_home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!(
            "spiral-notifications-{name}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&home);
        home
    }

    /// One event of the test item, each with its own detail so the
    /// round trip can tell them apart.
    fn event(detail: &str) -> AttentionEvent {
        AttentionEvent {
            v: SCHEMA_VERSION,
            kind: if detail == "boom" {
                spiral_core::notifications::RUN_FAILED.into()
            } else {
                spiral_core::notifications::ITEM_PARKED.into()
            },
            item: "owner/repo#298".into(),
            run: Some(11),
            ts: "2026-12-18T09:30:00Z".into(),
            span_id: format!("abc{detail}"),
            detail: detail.into(),
            factory: "3fa9c1e2b7d0".into(),
            source: "daemon".into(),
            origin: None,
            tool_output: None,
        }
    }

    #[test]
    fn an_empty_append_touches_nothing() {
        let home = temp_home("empty");
        assert_eq!(append_events(&home, &[]).unwrap_or(0), 0);
        assert!(!events_path(&home).exists(), "no file for no events");
    }

    #[test]
    fn a_roundtrip_reads_the_tail_newest_first() {
        let home = temp_home("roundtrip");
        append_events(&home, &[event("one"), event("two"), event("three")])
            .expect("the append lands");
        let events = read_events(&home, 2);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].detail, "three", "newest first");
        assert_eq!(events[1].detail, "two");
    }

    #[test]
    fn a_torn_line_is_skipped_not_fatal() {
        let home = temp_home("torn");
        std::fs::create_dir_all(events_path(&home).parent().unwrap()).expect("the directory lands");
        // One whole event ahead of the torn write: the reader keeps
        // the good tail, the way every other tail read here keeps
        // reading.
        let good = serde_json::to_string(&event("good")).expect("the event serialises");
        std::fs::write(events_path(&home), format!("{good}\n{{not json\n"))
            .expect("the write lands");
        let read = read_events(&home, 10);
        assert_eq!(read.len(), 1, "the good line survives");
        assert_eq!(read[0].detail, "good");
    }

    #[test]
    fn a_missing_log_reads_empty() {
        assert!(read_events(&temp_home("missing"), 10).is_empty());
        assert!(read_events(&temp_home("zero"), 0).is_empty(), "a zero ask");
    }

    #[test]
    fn the_log_is_jsonl_the_watcher_speaks() {
        let home = temp_home("jsonl");
        let events = vec![event("boom"), event("park")];
        append_events(&home, &events).expect("the append lands");
        let text = std::fs::read_to_string(events_path(&home)).expect("the read lands");
        for line in text.lines() {
            assert!(json!({"ok": true}).is_object(), "each line parses");
            assert!(
                serde_json::from_str::<AttentionEvent>(line).is_ok(),
                "{line}"
            );
        }
        assert_eq!(text.lines().count(), 2, "one line per event");
    }
}
