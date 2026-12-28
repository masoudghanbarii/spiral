//! spiral-store::run_ownership - the durable ownership epochs of a work
//! item's runs (issue #2030). A record is persisted BEFORE an
//! execution starts (the claim) and is advanced by every takeover
//! (forced recovery / a new run over a live record); the write of the
//! takeover and the read a callback consults are the same file, so the
//! fence's authority is the durable state, never a cached flag.
//!
//! Storage: `ownership/items.json` under the store home - a map of
//! work item → current record plus the bounded takeover history -
//! written by atomic temporary-file + rename with mode 0600 (the
//! run-log conventions). The quarantine of rejected payloads rides
//! `ownership/quarantined.json`, per item, capped by the core policy.
//!
//! Concurrent writers: the atomic rename makes every recorded state a
//! whole record; a racing claim from two processes resolves by the
//! core's claim rule at the next read (a re-claim of a lost race is
//! fenced off, not merged).

use serde::{Deserialize, Serialize};
use spiral_core::lifecycle::iso;
use spiral_core::run_ownership::{quarantine_push, ClaimOutcome, RunOwnership, SupersededPayload};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The directory (under a store home) that holds the ownership ledger.
pub const OWNERSHIP_DIR: &str = "ownership";
/// The ownership map file: every work item's current record + history.
pub const ITEMS_FILE: &str = "items.json";
/// The quarantine ledger file.
pub const QUARANTINE_FILE: &str = "quarantined.json";
/// The takeover-history ceiling per item (bounded evidence).
pub const HISTORY_CAP: usize = 50;

/// One takeover recorded in an item's history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TakeoverEvent {
    /// The epoch after the takeover.
    pub epoch: u64,
    /// The run the takeover superseded.
    pub superseded: String,
    /// The run that took over.
    pub run: String,
    /// The named reason (which recovery forced it), when carried.
    pub reason: Option<String>,
    /// Unix seconds of the takeover.
    pub at: u64,
}

/// The durable per-item ledger entry: the current record and the
/// takeover history (the history proves the epoch's provenance).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ItemLedger {
    pub record: Option<RunOwnership>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<TakeoverEvent>,
}

/// Every item's ledger, as stored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OwnershipMap {
    #[serde(flatten, default)]
    pub items: BTreeMap<String, ItemLedger>,
}

/// The quarantine ledger, as stored: per item, the rejected payloads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuarantineMap {
    #[serde(flatten, default)]
    pub items: BTreeMap<String, Vec<SupersededPayload>>,
}

/// The durable ownership ledger of a store home.
pub struct OwnershipStore {
    home: PathBuf,
}

impl OwnershipStore {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        OwnershipStore { home: home.into() }
    }

    fn dir(&self) -> PathBuf {
        self.home.join(OWNERSHIP_DIR)
    }

    fn items_path(&self) -> PathBuf {
        self.dir().join(ITEMS_FILE)
    }

    fn quarantine_path(&self) -> PathBuf {
        self.dir().join(QUARANTINE_FILE)
    }

    fn lock(&self) -> io::Result<fs::File> {
        fs::create_dir_all(self.dir())?;
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(self.dir().join("items.lock"))?;
        file.lock()?;
        Ok(file)
    }

    /// Can a claim be persisted now? A corrupt ledger can: the claim
    /// sets it aside.
    ///
    /// # Errors
    /// The ledger cannot be locked, read or written.
    pub fn writable(&self) -> io::Result<()> {
        let _lock = self.lock()?;
        match self.load() {
            Ok(map) => self.save(&map),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Load the whole map (an absent file is the empty map).
    pub fn load(&self) -> io::Result<OwnershipMap> {
        read_map(&self.items_path())
    }

    /// Save the whole map (atomic temp + rename, 0600, dir 0700).
    pub fn save(&self, map: &OwnershipMap) -> io::Result<()> {
        write_map(&self.items_path(), map)
    }

    /// The current record of `item` (the fence's read).
    pub fn record(&self, item: &ItemRef) -> io::Result<Option<RunOwnership>> {
        let map = self.load()?;
        Ok(map
            .items
            .get(&item.to_string())
            .and_then(|entry| entry.record.clone()))
    }

    /// Claim the work item's ownership for `run` (the pre-execution
    /// persist). A first claim starts the epoch at 1; the same run's
    /// re-claim is idempotent; a different run over a live claim is the
    /// takeover - the epoch advances and the superseded run is recorded
    /// in the history. Returns the record the execution owns and the
    /// takeover event, when one happened.
    pub fn claim(
        &self,
        item: &ItemRef,
        run: &str,
        holder: Option<&str>,
        reason: Option<&str>,
        now_unix: u64,
    ) -> io::Result<(RunOwnership, ClaimOutcome)> {
        // Held across the load and the save, so a claim of another item
        // cannot be lost and read back as a takeover (issue #4679).
        let _lock = self.lock()?;
        let mut map = match self.load() {
            Ok(map) => map,
            // A corrupt ledger is set aside, or every later run would be
            // interrupted for good. A run it recorded no longer finds
            // itself in it, so that run stops.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                let aside = self.items_path().with_extension("json.unreadable");
                eprintln!("spiral: the ownership ledger is unreadable ({e})");
                fs::rename(self.items_path(), aside)?;
                OwnershipMap::default()
            }
            Err(e) => return Err(e),
        };
        let key = item.to_string();
        let entry = map
            .items
            .get(&key)
            .cloned()
            .unwrap_or_else(ItemLedger::default);
        let (record, outcome) = spiral_core::run_ownership::next_record(
            item,
            entry.record.as_ref(),
            run,
            holder,
            now_unix,
        );
        let mut entry = entry;
        if let ClaimOutcome::TookOver { epoch, superseded } = &outcome {
            let mut history = entry.history.clone();
            history.push(TakeoverEvent {
                epoch: *epoch,
                superseded: superseded.clone(),
                run: run.to_string(),
                reason: reason.map(str::to_string),
                at: now_unix,
            });
            if history.len() > HISTORY_CAP {
                let excess: Vec<TakeoverEvent> =
                    history.drain(0..history.len() - HISTORY_CAP).collect();
                let _ = excess.len();
            }
            entry.history = history;
        }
        entry.record = Some(record.clone());
        map.items.insert(key, entry);
        self.save(&map)?;
        Ok((record, outcome))
    }

    /// Quarantine one rejected payload (issue #2030, pitfalls c/d): the
    /// whole payload is kept for audit, never merged into accounting.
    /// Returns the count of older evidence the cap dropped.
    pub fn quarantine(&self, item: &ItemRef, entry: SupersededPayload) -> io::Result<usize> {
        let mut quarantined: QuarantineMap = read_map(&self.quarantine_path()).unwrap_or_default();
        let dropped = {
            let entries = quarantined.items.entry(item.to_string()).or_default();
            quarantine_push(entries, entry)
        };
        write_map(&self.quarantine_path(), &quarantined)?;
        Ok(dropped)
    }

    /// The quarantine ledger of `item` (the audit read).
    pub fn quarantined_for(&self, item: &ItemRef) -> io::Result<Vec<SupersededPayload>> {
        let map: QuarantineMap = read_map(&self.quarantine_path()).unwrap_or_default();
        Ok(map
            .items
            .get(&item.to_string())
            .cloned()
            .unwrap_or_default())
    }
}

/// The span the store appends when a takeover happens (the fence's
/// event trail - the ledger is the authority; this is the visible
/// trail). The caller appends it best-effort.
pub fn takeover_span(
    item: &ItemRef,
    event: &TakeoverEvent,
    now: Option<f64>,
    source: &str,
) -> io::Result<Span> {
    let ts = iso(now).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());
    let run = event.run.parse::<u64>().unwrap_or(0);
    let key = format!("run_takeover:{}:{}:{}", item, event.epoch, event.at);
    let id = span_id(source, &key);
    Ok(Span::new(
        id,
        ts,
        Some(item.clone()),
        Some(run),
        Stage::Run,
        "run_takeover",
        source,
        source,
        serde_json::json!({
            "epoch": event.epoch,
            "superseded": event.superseded,
            "reason": event.reason.clone().unwrap_or_else(|| "takeover".into()),
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    ))
}

/// Atomic write with the run-log conventions: temporary file in the
/// target directory, rename over the target, mode 0600; the parent
/// directory is created with 0700.
fn write_map<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let body = serde_json::to_string_pretty(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let tmp = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(body.as_bytes())?;
    file.flush()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Read a JSON-map file (absent or empty: the default).
fn read_map<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> io::Result<T> {
    if !path.exists() {
        return Ok(T::default());
    }
    let mut text = String::new();
    fs::File::open(path)?.read_to_string(&mut text)?;
    if text.trim().is_empty() {
        return Ok(T::default());
    }
    serde_json::from_str(&text).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// A best-effort "now" for the store edges (no clock in core).
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

// ------------------------------------------------------------- tests (#2030)

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{AppendStatus, TraceStore};
    use spiral_core::run_ownership::ClaimOutcome;

    fn temp_home(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("spiral-run-ownership-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn store(tag: &str) -> (OwnershipStore, PathBuf) {
        let home = temp_home(tag);
        let store = OwnershipStore::new(&home);
        (store, home)
    }

    fn item() -> ItemRef {
        ItemRef::parse("o/r#7").expect("item")
    }

    /// The durable lifecycle: the first claim starts at epoch 1, the
    /// same run's re-claim is idempotent, a takeover advances the epoch
    /// atomically (one read-modify-write, one history entry), and the
    /// record survives a fresh store instance (durable, not in memory).
    #[test]
    fn claim_takeover_and_durability() {
        let (store, home) = store("lifecycle");
        let (record, outcome) = store
            .claim(&item(), "run-1", Some("runner"), None, 100)
            .expect("claim");
        assert_eq!(outcome, ClaimOutcome::First(1));
        assert_eq!(record.epoch, 1);
        // Idempotent re-claim of the same run.
        let (record, outcome) = store
            .claim(&item(), "run-1", Some("runner"), None, 105)
            .expect("claim");
        assert_eq!(outcome, ClaimOutcome::Held(1));
        assert_eq!(record.epoch, 1);
        // The takeover from a recovered run.
        let (record, outcome) = store
            .claim(&item(), "run-2", Some("runner"), Some("stuck"), 120)
            .expect("takeover");
        assert_eq!(
            outcome,
            ClaimOutcome::TookOver {
                epoch: 2,
                superseded: "run-1".into()
            }
        );
        assert_eq!(record.epoch, 2);
        assert_eq!(record.run, "run-2");
        // Durability: a fresh store instance reads the same record and
        // the takeover history.
        let fresh = OwnershipStore::new(&home);
        let record = fresh.record(&item()).expect("record").expect("recorded");
        assert_eq!(record.epoch, 2);
        let map = fresh.load().expect("map");
        let history = map.items.get("o/r#7").expect("entry");
        assert_eq!(history.history.len(), 1);
        assert_eq!(history.history[0].superseded, "run-1");
        assert_eq!(history.history[0].reason.as_deref(), Some("stuck"));
        // Perms: 0600 ledger, 0700 dir (ADR-0001 D12).
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(home.join(OWNERSHIP_DIR).join(ITEMS_FILE)).expect("meta");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    /// The quarantine keeps whole rejected payloads per item, never
    /// merges them, applies the cap dropping the oldest, and survives a
    /// fresh instance.
    #[test]
    fn quarantine_persists_and_is_capped() {
        let (store, home) = store("quarantine");
        for n in 0..101u64 {
            let dropped = store
                .quarantine(
                    &item(),
                    SupersededPayload {
                        claimed_epoch: n,
                        run: "run-x".into(),
                        reason: "superseded".into(),
                        payload: serde_json::json!({ "n": n }),
                        quarantined_at: n,
                    },
                )
                .expect("quarantine");
            if n < 100 {
                assert_eq!(dropped, 0);
            } else {
                assert_eq!(dropped, 1);
            }
        }
        let entries = store.quarantined_for(&item()).expect("entries");
        assert_eq!(entries.len(), spiral_core::run_ownership::QUARANTINE_CAP);
        assert_eq!(entries[0].claimed_epoch, 1);
        assert_eq!(entries[99].claimed_epoch, 100);
        let fresh = OwnershipStore::new(&home);
        assert_eq!(
            fresh.quarantined_for(&item()).expect("entries").len(),
            spiral_core::run_ownership::QUARANTINE_CAP,
            "the ledger is durable"
        );
    }

    /// The trace store's append fence: an epoch-stamped span is written
    /// while its epoch is current and refused (nothing on disk) after a
    /// takeover; unstamped spans are unaffected.
    #[test]
    fn append_gate_admits_current_epochs_only() {
        let (ownership, home) = store("gate");
        let trace = TraceStore::open(&home).expect("store");
        let item = item();
        ownership
            .claim(&item, "run-1", Some("runner"), None, 100)
            .expect("claim");

        let stamped_current = Span::new(
            spiral_core::span::span_id("runner", "gate:current"),
            "2026-12-20T10:00:00Z".into(),
            Some(item.clone()),
            Some(1),
            Stage::Run,
            "run_finished",
            "runner",
            "runner",
            serde_json::json!({ spiral_core::run_ownership::EPOCH_ATTR: 1 })
                .as_object()
                .cloned()
                .expect("attrs"),
        );
        assert_eq!(
            trace.append(&stamped_current).expect("append"),
            AppendStatus::Appended
        );
        // The takeover: the same span shape, stale epoch, must not land.
        ownership
            .claim(&item, "run-2", Some("runner"), Some("stuck"), 120)
            .expect("takeover");
        let stamped_stale = Span::new(
            spiral_core::span::span_id("runner", "gate:stale"),
            "2026-12-20T10:01:00Z".into(),
            Some(item.clone()),
            Some(1),
            Stage::Run,
            "run_started",
            "runner",
            "runner",
            serde_json::json!({ spiral_core::run_ownership::EPOCH_ATTR: 1 })
                .as_object()
                .cloned()
                .expect("attrs"),
        );
        assert_eq!(
            trace.append(&stamped_stale).expect("append"),
            AppendStatus::Superseded
        );
        // Nothing was written for the stale epoch.
        let trace_read = trace.read_item(&item);
        let ids: Vec<String> = trace_read
            .spans
            .iter()
            .map(|span| span.id.clone())
            .collect();
        let stale = spiral_core::span::span_id("runner", "gate:stale");
        let current = spiral_core::span::span_id("runner", "gate:current");
        assert!(!ids.contains(&stale));
        assert!(ids.contains(&current));
        // An unstamped span (the pre-#2030 dialect or the ingest's
        // GitHub-derived kinds) is unaffected.
        let unstamped = Span::new(
            spiral_core::span::span_id("github", "gate:unstamped"),
            "2026-12-20T10:02:00Z".into(),
            Some(item.clone()),
            None,
            Stage::Intake,
            "event_seen",
            "github",
            "github",
            serde_json::json!({}).as_object().cloned().expect("attrs"),
        );
        assert_eq!(
            trace.append(&unstamped).expect("append"),
            AppendStatus::Appended
        );
    }
}
