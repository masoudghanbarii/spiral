//! spiral_store::outbox - the durable half of the owner-notification
//! outbox (issue #1594), under the store home:
//!
//! ```text
//! outbox/
//!   messages.jsonl   the append-only message log (0600)
//!   pairings.json    the pairing records (schema-stamped, 0600)
//! ```
//!
//! The log is append-only JSONL, one [`OutboxMessage`] per line, with
//! reader-side tolerance for malformed lines (the same contract the trace
//! store holds - ADR-0001 D4). Appends dedup on the per-post id: a
//! message whose id is already in the log - in **any** state, pending or
//! sent - is not written again, so a retried dispatch, a replay or a
//! restart never posts twice (issue #1594, pitfall 1). The id is
//! deterministic ([`spiral_core::outbox::post_id`]), never timestamp- or
//! random-derived, so the dedup survives restarts by construction.
//!
//! The pairings are the owner's channel connections (issue #126's
//! channel system): one JSON document, schema-stamped, written
//! atomically through a temp file + rename, read tolerantly (a missing
//! document is an empty pairing set - the first-run state).
//!
//! Directories are created `0700`, files `0600` (ADR-0001 D12): the log
//! carries message bodies and owner emails, and stays owner-only.

use spiral_core::outbox::{OutboxMessage, OutboxStatus, PairingRecord};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Directory name under the store home (issue #1594).
const OUTBOX: &str = "outbox";
/// The message log's file name.
const MESSAGES: &str = "messages.jsonl";
/// The pairing document's file name.
const PAIRINGS: &str = "pairings.json";
/// The pairing document's schema version.
const PAIRINGS_SCHEMA: u64 = 1;

pub use crate::trace::spiral_home;

/// The outcome of an append. A `Duplicate` is a success: the message was
/// already in the log, nothing was written, and the caller carries on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendStatus {
    /// The message line was appended.
    Appended,
    /// The log already holds a message with this per-post id (in any
    /// state); not written.
    Duplicate,
}

/// The pairing document on disk: schema-stamped, serde_json.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PairingsDoc {
    schema: u64,
    records: Vec<PairingRecord>,
}

/// The append-only JSONL outbox store rooted at a home directory.
#[derive(Debug, Clone)]
pub struct OutboxStore {
    home: PathBuf,
}

impl OutboxStore {
    /// Open (or create) a store under `home`: creates `home` and
    /// `outbox/` with mode `0700` as needed (ADR-0001 D12). An existing
    /// lax directory is tightened back to `0700`.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<OutboxStore> {
        let home = home.into();
        for dir in [&home, &home.join(OUTBOX)] {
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
        Ok(OutboxStore { home })
    }

    /// The store home, under which `outbox/` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// An advisory lock under `outbox/`, held until the file drops.
    fn lock(&self, name: &str) -> io::Result<fs::File> {
        let lock = fs::File::create(self.home.join(OUTBOX).join(name))?;
        lock.lock()?;
        Ok(lock)
    }

    /// One delivery pass at a time (issue #4997): two passes would send
    /// the same pending message twice, and the slower one could record a
    /// failure over the other's acknowledgment.
    pub fn delivery_lock(&self) -> io::Result<fs::File> {
        self.lock("delivery.lock")
    }

    /// The message log's path.
    fn messages_path(&self) -> PathBuf {
        self.home.join(OUTBOX).join(MESSAGES)
    }

    /// The pairing document's path.
    fn pairings_path(&self) -> PathBuf {
        self.home.join(OUTBOX).join(PAIRINGS)
    }

    /// Append one message, deduped on its per-post id: a message whose
    /// id is already in the log - **pending or sent** - is not written
    /// again (issue #1594, pitfall 1). Returns [`AppendStatus::Duplicate`]
    /// for the skip, [`AppendStatus::Appended`] for the write. A full
    /// scan is the dedup (the log is small; ADR-0001 D4).
    pub fn append(&self, message: &OutboxMessage) -> io::Result<AppendStatus> {
        let path = self.messages_path();
        let _lock = self.lock("log.lock")?;
        if self.contains_id(&message.id)? {
            return Ok(AppendStatus::Duplicate);
        }
        let line = serde_json::to_string(message)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)?;
        writeln!(file, "{line}")?;
        Ok(AppendStatus::Appended)
    }

    /// Whether the log already holds a message with this per-post id, in
    /// any state. Malformed lines are skipped, never fatal.
    pub fn contains_id(&self, id: &str) -> io::Result<bool> {
        Ok(self.read_all()?.messages.iter().any(|m| m.id == id))
    }

    /// Every message in the log, in file order. A missing log is an empty
    /// list; malformed lines are skipped and counted in
    /// [`OutboxLog::parse_errors`].
    pub fn read_all(&self) -> io::Result<OutboxLog> {
        read_log(&self.messages_path())
    }

    /// Mark one message's state transition (pending → sent / dead-letter,
    /// attempt counters, last error) by **rewriting the log** with the
    /// updated line for that id. The log stays append-only in spirit -
    /// every rewrite preserves every other line byte-for-byte - but the
    /// state of one message is mutable by design: the dispatcher records
    /// what happened to it.
    pub fn update(&self, id: &str, updated: &OutboxMessage) -> io::Result<bool> {
        let path = self.messages_path();
        // An append during the rewrite would be lost with the old file.
        let _lock = self.lock("log.lock")?;
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            // A never-written log: nothing to update.
            Err(_) => return Ok(false),
        };
        let mut replaced = false;
        let mut out = String::with_capacity(content.len() + 64);
        for line in content.lines() {
            if line.is_empty() {
                continue;
            }
            if !replaced {
                if let Ok(existing) = serde_json::from_str::<OutboxMessage>(line) {
                    if existing.id == id {
                        out.push_str(&serde_json::to_string(updated)?);
                        out.push('\n');
                        replaced = true;
                        continue;
                    }
                }
            }
            out.push_str(line);
            out.push('\n');
        }
        if !replaced {
            return Ok(false);
        }
        // Atomic rewrite: temp file + rename, so a crash mid-write never
        // leaves a half log.
        let tmp = path.with_extension("jsonl.tmp");
        {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(out.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        Ok(true)
    }

    /// The pairing records, in document order. A missing document is an
    /// empty set (the first-run state); a malformed one is an empty set
    /// too - the resolver then reports "no pairing records" instead of
    /// crashing the dispatcher.
    pub fn read_pairings(&self) -> Vec<PairingRecord> {
        let content = match fs::read_to_string(self.pairings_path()) {
            Ok(content) => content,
            Err(_) => return Vec::new(),
        };
        match serde_json::from_str::<PairingsDoc>(&content) {
            Ok(doc) if doc.schema == PAIRINGS_SCHEMA => doc.records,
            // An unknown schema: opaque, skipped (issue #1594, pitfall 2
            // at the document level) - the store reads as empty rather
            // than failing.
            _ => Vec::new(),
        }
    }

    /// Replace the pairing records, atomically (temp file + rename),
    /// schema-stamped. Every record must carry a unique `channel_id`.
    pub fn write_pairings(&self, records: &[PairingRecord]) -> io::Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for record in records {
            if !seen.insert(record.channel_id.clone()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("duplicate channel_id {}", record.channel_id),
                ));
            }
        }
        let doc = PairingsDoc {
            schema: PAIRINGS_SCHEMA,
            records: records.to_vec(),
        };
        let json = serde_json::to_string_pretty(&doc)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let path = self.pairings_path();
        let tmp = path.with_extension("json.tmp");
        {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    }
}

/// Everything read back from the message log. Malformed lines are
/// skipped and counted in `parse_errors`; the valid messages stay in
/// file order (the log's own append order).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutboxLog {
    /// The valid messages, in file order.
    pub messages: Vec<OutboxMessage>,
    /// How many lines could not be parsed.
    pub parse_errors: usize,
}

/// Read every line of the message log into an [`OutboxLog`], or an empty
/// log when the file does not exist.
fn read_log(path: &Path) -> io::Result<OutboxLog> {
    let mut log = OutboxLog::default();
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        // A never-written log is empty; any other read failure is treated
        // the same way - the log reader cannot fail on one file without
        // stalling the dispatcher (ADR-0001 D4). Appends surface real
        // I/O errors.
        Err(_) => return Ok(log),
    };
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<OutboxMessage>(line) {
            Ok(message) => log.messages.push(message),
            Err(_) => log.parse_errors += 1,
        }
    }
    Ok(log)
}

/// Keep a directory owner-only (ADR-0001 D12): creation already happens
/// with the right mode; this tightens a directory that exists from
/// before, so a store stays private after the fact too.
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// The state transitions the dispatcher records (issue #1594): the
/// helpers that turn a pending message into sent / dead-letter without
/// the caller hand-rolling the struct.
pub fn mark_sent(message: &OutboxMessage, ts: &str) -> OutboxMessage {
    let mut updated = message.clone();
    updated.status = OutboxStatus::Sent;
    updated.attempts += 1;
    updated.last_attempt_ts = Some(ts.to_string());
    updated.last_error = None;
    updated
}

/// Mark one failed attempt: the counter goes up, the error is recorded,
/// and the message stays pending unless `attempts` has hit `max` - then
/// it is dead-lettered (the dispatcher stops retrying it).
pub fn mark_failed(
    message: &OutboxMessage,
    ts: &str,
    error: &str,
    max_attempts: u64,
) -> OutboxMessage {
    let mut updated = message.clone();
    updated.attempts += 1;
    updated.last_attempt_ts = Some(ts.to_string());
    updated.last_error = Some(error.to_string());
    if updated.attempts >= max_attempts {
        updated.status = OutboxStatus::DeadLetter;
    }
    updated
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::outbox::{build_message, Resolution};

    /// Issue #4997: an append racing a state rewrite loses neither the
    /// appended line nor the acknowledgment.
    #[test]
    fn appends_during_a_rewrite_keep_every_line_and_the_ack(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let store = OutboxStore::open(tmp_home("race"))?;
        let resolution = Resolution {
            owner_id: "a@example.com".into(),
            channel_id: "c".into(),
            last_error: None,
        };
        let message = |n: u32| {
            build_message(
                Some("o/r#1"),
                "failed",
                &resolution,
                "feishu",
                &n.to_string(),
                "t",
            )
        };
        let first = message(0);
        store.append(&first)?;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 1..100 {
                    assert!(store.append(&message(n)).is_ok());
                }
            });
            for _ in 0..100 {
                assert!(store
                    .update(&first.id, &mark_sent(&first, "t"))
                    .is_ok_and(|found| found));
            }
        });
        let log = store.read_all()?;
        assert_eq!(log.messages.len(), 100);
        assert_eq!(log.messages[0].status, OutboxStatus::Sent);
        Ok(())
    }

    /// A temp home for one test.
    fn tmp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spiral-outbox-store-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn resolution() -> Resolution {
        Resolution {
            owner_id: "o@x".into(),
            channel_id: "c1".into(),
            last_error: None,
        }
    }

    fn message(item: &str, event: &str, body: &str, ts: &str) -> OutboxMessage {
        build_message(Some(item), event, &resolution(), "feishu", body, ts)
    }

    #[test]
    fn append_then_read_round_trips() {
        let home = tmp_home("roundtrip");
        let store = OutboxStore::open(&home).unwrap();
        let m = message("126", "parked", "body", "2026-12-23T00:00:00Z");
        assert_eq!(store.append(&m).unwrap(), AppendStatus::Appended);
        let log = store.read_all().unwrap();
        assert_eq!(log.messages.len(), 1);
        assert_eq!(log.messages[0], m);
        assert_eq!(log.parse_errors, 0);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn append_dedups_on_the_post_id_in_any_state() {
        // Pitfall 1: the same per-post id - pending or sent - is never
        // written twice, so a retried dispatch or a restart never posts
        // twice.
        let home = tmp_home("dedup");
        let store = OutboxStore::open(&home).unwrap();
        let m = message("126", "parked", "body", "2026-12-23T00:00:00Z");
        assert_eq!(store.append(&m).unwrap(), AppendStatus::Appended);
        assert_eq!(store.append(&m).unwrap(), AppendStatus::Duplicate);
        // Even after the message is marked sent, the id stays recorded.
        let sent = mark_sent(&m, "2026-12-23T00:00:01Z");
        store.update(&m.id, &sent).unwrap();
        assert_eq!(store.append(&m).unwrap(), AppendStatus::Duplicate);
        assert!(store.contains_id(&m.id).unwrap());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn update_rewrites_one_line_and_preserves_the_rest() {
        let home = tmp_home("update");
        let store = OutboxStore::open(&home).unwrap();
        let a = message("126", "parked", "a", "2026-12-23T00:00:00Z");
        let b = message("127", "failed", "b", "2026-12-23T00:00:01Z");
        store.append(&a).unwrap();
        store.append(&b).unwrap();
        let sent = mark_sent(&a, "2026-12-23T00:00:02Z");
        assert!(store.update(&a.id, &sent).unwrap());
        let log = store.read_all().unwrap();
        assert_eq!(log.messages.len(), 2);
        assert_eq!(log.messages[0].status, OutboxStatus::Sent);
        assert_eq!(log.messages[1].status, OutboxStatus::Pending);
        // Updating an unknown id is a no-op, not an error.
        assert!(!store.update("ffffffffffffffff", &sent).unwrap());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn malformed_lines_are_skipped_not_fatal() {
        let home = tmp_home("malformed");
        let store = OutboxStore::open(&home).unwrap();
        let m = message("126", "parked", "body", "2026-12-23T00:00:00Z");
        store.append(&m).unwrap();
        // Hand-corrupt the log: a malformed line between two valid ones.
        let path = store.messages_path();
        let content = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{content}not json\n")).unwrap();
        let log = store.read_all().unwrap();
        assert_eq!(log.messages.len(), 1);
        assert_eq!(log.parse_errors, 1);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn pairings_round_trip_and_reject_duplicate_ids() {
        let home = tmp_home("pairings");
        let store = OutboxStore::open(&home).unwrap();
        let records = vec![
            PairingRecord {
                channel_id: "c1".into(),
                owner_id: "o@x".into(),
                channel: "feishu".into(),
                destination: "dest-1".into(),
            },
            PairingRecord {
                channel_id: "c2".into(),
                owner_id: "o@y".into(),
                channel: "telegram".into(),
                destination: "dest-2".into(),
            },
        ];
        store.write_pairings(&records).unwrap();
        assert_eq!(store.read_pairings(), records);
        // A duplicate channel_id is refused before anything is written.
        let dup = vec![records[0].clone(), records[0].clone()];
        assert!(store.write_pairings(&dup).is_err());
        // The document is unchanged after the refusal.
        assert_eq!(store.read_pairings(), records);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_missing_or_malformed_pairings_document_reads_empty() {
        let home = tmp_home("pairings-empty");
        let store = OutboxStore::open(&home).unwrap();
        assert!(store.read_pairings().is_empty());
        fs::write(store.pairings_path(), "not json").unwrap();
        assert!(store.read_pairings().is_empty());
        // An unknown schema is opaque, skipped - not a crash (pitfall 2).
        fs::write(store.pairings_path(), r#"{"schema":99,"records":[]}"#).unwrap();
        assert!(store.read_pairings().is_empty());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn mark_failed_dead_letters_at_the_max() {
        let m = message("126", "parked", "body", "2026-12-23T00:00:00Z");
        let once = mark_failed(&m, "2026-12-23T00:00:01Z", "webhook 500", 3);
        assert_eq!(once.status, OutboxStatus::Pending);
        assert_eq!(once.attempts, 1);
        assert_eq!(once.last_error.as_deref(), Some("webhook 500"));
        let twice = mark_failed(&once, "2026-12-23T00:00:02Z", "webhook 500", 3);
        assert_eq!(twice.status, OutboxStatus::Pending);
        let thrice = mark_failed(&twice, "2026-12-23T00:00:03Z", "webhook 500", 3);
        assert_eq!(thrice.status, OutboxStatus::DeadLetter);
        assert_eq!(thrice.attempts, 3);
    }

    #[test]
    fn the_store_creates_private_directories() {
        let home = tmp_home("modes");
        let store = OutboxStore::open(&home).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(store.home().join(OUTBOX))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        let m = message("126", "parked", "body", "2026-12-23T00:00:00Z");
        store.append(&m).unwrap();
        let mode = fs::metadata(store.messages_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = fs::remove_dir_all(&home);
    }
}
