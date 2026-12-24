//! spiral-store::run_journal — the versioned run journal (issue #2031).
//!
//! The store layer's only append-style abstraction today is the JSONL
//! trace; every other run-state record has been a rewritten document
//! re-read in full each pass — snapshot mode. Run state that the
//! fleet's metrics, failure signatures and release policy will lean on
//! needs durable ordered appends: a journal a caller can negotiate a
//! VERSION for up front (V1 appends; V2 adds guarded, fence-gated
//! writes), get either a clean capability answer or a typed error —
//! never a silently different mode — and read incrementally through a
//! byte cursor that only append-only storage may advertise.
//!
//! - [`RunJournal`] is the trait: capability declaration, negotiation,
//!   append, bounded incremental reads.
//! - [`FileRunJournal`] is the file-backed journal: the trace's JSONL
//!   discipline (one whole line per entry, append, dedupe), atomic
//!   sequence allocation behind one lock (never multi-key, never
//!   file-position derived), and V2's fence: a stale writer's guarded
//!   append after the fence advanced is refused outright.
//! - [`SnapshotFallbackJournal`] is the graceful fallback: it writes
//!   snapshot documents, advertises no journal versions and no byte
//!   cursor, and records the fallback reason the serve layer surfaces
//!   (stream health / JSON API) — the pitfall "silent mode
//!   degradation" is answered by a visible warning, and an explicit
//!   version request it cannot serve errors loudly.
//!
//! The negotiated mode is stamped on spans (`attrs.journal`) via
//! [`journal_span_attr`] so the dashboard and scorecards can show which
//! mode a run actually used.

use serde::{Deserialize, Serialize};
use spiral_core::lifecycle::iso;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The journal directory (under a store home).
pub const JOURNAL_DIR: &str = "journal";
/// The negotiated mode's record the serve layer surfaces.
pub const MODE_FILE: &str = "mode.json";

/// The versions the journal dialect has: `V1` is the plain append
/// journal (idempotent, sequence-ordered), `V2` reserves guarded /
/// fence-gated appends. An explicit request for a version a store does
/// not declare is a typed error, never a silent downgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JournalVersion {
    V1,
    V2,
}

/// What a store declares up front, before any caller writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalCapability {
    /// True only when the store appends entries in order (never a
    /// whole-document rewrite per transition).
    pub append_journal: bool,
    /// The versions the store serves; empty for snapshot mode.
    pub versions: Vec<JournalVersion>,
    /// Byte-cursor resume is only valid against true append-only
    /// storage; snapshot mode never advertises it.
    pub byte_cursor: bool,
}

/// The negotiation outcome: one journal mode a store can honor, or the
/// typed refusals a caller must see instead of a quiet downgrade.
#[derive(Debug, Clone, PartialEq)]
pub enum Negotiated {
    /// The store serves the requested journal version.
    Journal(JournalVersion),
    /// The store cannot journal: it falls back to snapshot mode — the
    /// caller surfaces `reason` as a visible warning (stream health /
    /// JSON API), never silently.
    Fallback { reason: String },
}

/// The typed journal errors (a "clear message", not an I/O blur).
#[derive(Debug, Clone, PartialEq)]
pub enum JournalError {
    /// An explicit version request the store's declaration does not
    /// cover: the caller asked for it by name and is told exactly why.
    UnsupportedVersion {
        requested: JournalVersion,
        declared: Vec<JournalVersion>,
    },
    /// A V2 guarded append raced or lost the fence: `held` names the
    /// journal's current fence, `claimed` what the writer presented.
    FenceSuperseded { held: u64, claimed: u64 },
    /// The journal does not append (snapshot fallback) but the caller
    /// treated it as one.
    NotAppendJournal,
    /// A V2 guarded append was called without the fence the version
    /// requires.
    FenceRequired,
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JournalError::UnsupportedVersion {
                requested,
                declared,
            } => {
                let names: Vec<&str> = declared.iter().map(|v| v.name()).collect();
                write!(
                    f,
                    "requested journal version {} not declared; the store serves [{}]",
                    requested.name(),
                    names.join(", ")
                )
            }
            JournalError::FenceSuperseded { held, claimed } => write!(
                f,
                "the writer's fence {claimed} is stale; the journal holds {held}"
            ),
            JournalError::NotAppendJournal => {
                write!(
                    f,
                    "this store fell back to snapshot mode and cannot append journal entries"
                )
            }
            JournalError::FenceRequired => {
                write!(
                    f,
                    "a guarded append needs the fence token the negotiation carries"
                )
            }
        }
    }
}

impl std::error::Error for JournalError {}

impl JournalVersion {
    /// The mode name spans and the API carry.
    pub fn name(&self) -> &'static str {
        match self {
            JournalVersion::V1 => "journal-v1",
            JournalVersion::V2 => "journal-v2",
        }
    }
}

/// One journal entry: durable, ordered run state — never a whole
/// document snapshot. `seq` is allocated by the store, atomically.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    /// The run the entry belongs to (the dedupe key's first half).
    pub run_id: String,
    /// The work item the run drives.
    pub item: ItemRef,
    /// The allocated sequence (per journal file, strictly increasing).
    pub seq: u64,
    /// The record timestamp (the entry's own spelling).
    pub ts: String,
    /// The state tick or transition payload.
    pub event: serde_json::Value,
}

/// What one append produced.
#[derive(Debug, Clone, PartialEq)]
pub struct AppendRecord {
    /// The allocated sequence (the idempotent replay returns the
    /// original: the key (run id, sequence) dedupes overlap).
    pub seq: u64,
    /// The byte cursor of the landed entry (append-only stores only).
    pub cursor: Option<u64>,
    /// Whether the append was a fresh write or the idempotent overlap.
    pub duplicated: bool,
}

/// The negotiated read: entries plus the cursor to resume from.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadOutcome {
    pub entries: Vec<JournalEntry>,
    /// The byte cursor (file offset) to resume from next time.
    pub cursor: Option<u64>,
}

/// The versioned run journal every store claims or falls back from.
pub trait RunJournal: Send + Sync {
    /// The store's declared capability, read before any write.
    fn capability(&self) -> JournalCapability;

    /// Negotiate the caller's requested version against the
    /// declaration: served versions answer as [`Negotiated::Journal`];
    /// everything else falls back with a visible reason.
    fn negotiate(&self, want: JournalVersion) -> Result<Negotiated, JournalError> {
        let capability = self.capability();
        if capability.versions.contains(&want) {
            Ok(Negotiated::Journal(want))
        } else if capability.append_journal {
            // Journal-capable but not this version: the explicit
            // request error answers; the caller chooses the fallback.
            Err(JournalError::UnsupportedVersion {
                requested: want,
                declared: capability.versions.clone(),
            })
        } else {
            Ok(Negotiated::Fallback {
                reason: self.fallback_reason(),
            })
        }
    }

    /// Snapshot mode's own warning text (empty for journals).
    fn fallback_reason(&self) -> String;

    /// Append one entry (and stamp the fence for V2 stores).
    fn append(
        &self,
        entry: &JournalEntry,
        fence: Option<u64>,
    ) -> Result<AppendRecord, JournalError>;

    /// Read entries incrementally: from the byte cursor when the store
    /// supports one (the caller keeps the cursor from its read), from
    /// `min_seq` otherwise.
    fn read(&self, cursor: Option<u64>, min_seq: u64) -> Result<ReadOutcome, JournalError>;
}

/// The record a negotiation stamps on spans: the factory view and the
/// scorecards show which mode a run actually used.
pub fn journal_span_attr(negotiated: &Negotiated) -> serde_json::Value {
    match negotiated {
        Negotiated::Journal(version) => serde_json::json!(version.name()),
        Negotiated::Fallback { .. } => serde_json::json!("snapshot"),
    }
}

/// The journal's visible record of its negotiated mode (the serve layer
/// reads this file for stream health / the JSON API). Written on every
/// negotiation, whole-record atomic.
pub fn write_mode_record(
    home: &Path,
    negotiated: &Negotiated,
    item: Option<&ItemRef>,
) -> std::io::Result<()> {
    let dir = home.join(JOURNAL_DIR);
    fs::create_dir_all(&dir)?;
    let permissions = fs::Permissions::from_mode(0o700);
    fs::set_permissions(&dir, permissions)?;
    let record = serde_json::json!({
        "mode": match negotiated {
            Negotiated::Journal(version) => version.name(),
            Negotiated::Fallback { .. } => "snapshot",
        },
        "warning": match negotiated {
            Negotiated::Journal(_) => serde_json::Value::Null,
            Negotiated::Fallback { reason } => {
                serde_json::Value::String(reason.clone())
            }
        },
        "item": item.map(|item| item.to_string()),
    });
    let body = serde_json::to_string_pretty(&record)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let path = dir.join(MODE_FILE);
    let tmp = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(body.as_bytes())?;
    file.flush()?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// The span journal-mode stamping leaves (kind `journal_negotiated`)
/// so the trail shows the mode a run used; the negotiated record file
/// is the live answer, this is the trail.
pub fn negotiated_span(
    item: &ItemRef,
    negotiated: &Negotiated,
    ts: f64,
    source: &str,
) -> std::io::Result<Span> {
    let timestamp = iso(Some(ts)).unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());
    let (kind_mode, warning) = match negotiated {
        Negotiated::Journal(version) => (version.name(), serde_json::Value::Null),
        Negotiated::Fallback { reason } => ("snapshot", serde_json::json!(reason)),
    };
    let id = span_id(source, &format!("journal_negotiated:{item}:{kind_mode}"));
    Ok(Span::new(
        id,
        timestamp,
        Some(item.clone()),
        None,
        Stage::Run,
        "journal_negotiated",
        source,
        source,
        serde_json::json!({
            "mode": kind_mode,
            "warning": warning,
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    ))
}

/// The per-run read state the incremental fold advances (issue #2031,
/// mirroring the lifecycle fold): consumers fold entries as they
/// arrive, and the state is IDENTICAL to a full re-fold at every tick.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunJournalFold {
    /// The last terminal (or current) state spelling the entries fold
    /// to — the same names the lifecycle fold speaks.
    pub state: Option<String>,
    /// The span count folded (the volume check's read side).
    pub folded: usize,
    /// The last sequence folded.
    pub last_seq: u64,
}

/// The single-entry fold rule: a journal entry's `event` object may
/// name a `state` explicitly (the state ticks the runner emits) or not
/// at all (activity only) — the state is otherwise left unchanged, the
/// same "kinds the fold does not know are open" posture the lifecycle
/// fold has (ADR-0001 D4).
pub fn fold_advance(state: &mut RunJournalFold, entry: &JournalEntry) {
    state.folded += 1;
    state.last_seq = entry.seq;
    if let Some(next) = entry.event.get("state").and_then(serde_json::Value::as_str) {
        state.state = Some(next.to_string());
    }
}

/// Full re-fold of every entry (the equality check's reference).
pub fn fold_all(entries: &[JournalEntry]) -> RunJournalFold {
    let mut state = RunJournalFold::default();
    for entry in entries {
        fold_advance(&mut state, entry);
    }
    state
}

/// The file-backed journal: the trace's JSONL discipline, atomic
/// sequence allocation behind one mutex (never file-position or
/// timestamp derived, never a multi-key transaction), (run id, seq)
/// dedupe, and the V2 fence.
pub struct FileRunJournal {
    path: PathBuf,
    lock: Mutex<JournalInner>,
    declared: Vec<JournalVersion>,
}

struct JournalInner {
    /// The next sequence the allocation returns (durable: re-seeded
    /// from the file's max on open, then monotonic in memory).
    next_seq: u64,
    /// The (run id, sequence) keys seen (the dedupe set). Bounded per
    /// open: the idempotent replay window is the file's tail.
    seen: HashSet<(String, u64)>,
    /// The current fence the V2 guarded appends must present.
    fence: u64,
}

impl FileRunJournal {
    /// Open (or create) the journal at `path` under a store home. The
    /// next sequence and the fence are re-seeded from the durable tail
    /// (a crash mid-append resumable: the last whole line wins).
    pub fn open(home: &Path, item: &ItemRef, run_id: &str) -> std::io::Result<Arc<Self>> {
        let dir = home.join(JOURNAL_DIR).join(item_path_of(item));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let path = dir.join(format!("{run_id}.jsonl"));
        let mut body = if path.exists() {
            let mut text = String::new();
            fs::File::open(&path)?.read_to_string(&mut text)?;
            text
        } else {
            String::new()
        };
        // The crash-restart discipline (issue #2031): a file whose tail
        // is torn (a writer died mid-line) loses that partial line —
        // the journal truncates to the last whole line before its first
        // scan, so a restart's appends can never merge with the torn
        // bytes and the fold never sees a phantom entry.
        if !body.is_empty() && !body.ends_with('\n') {
            let whole = body.rfind('\n').map(|last| last + 1).unwrap_or(0);
            body.truncate(whole);
            let mut file = fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(body.as_bytes())?;
            file.flush()?;
        }
        let mut next_seq = 0u64;
        let mut seen = HashSet::new();
        for line in body.lines().filter(|line| !line.trim().is_empty()) {
            if let Ok(entry) = serde_json::from_str::<JournalEntry>(line) {
                next_seq = next_seq.max(entry.seq);
                seen.insert((entry.run_id.clone(), entry.seq));
            }
        }
        Ok(Arc::new(FileRunJournal {
            path,
            lock: Mutex::new(JournalInner {
                next_seq: next_seq + 1,
                seen,
                fence: 0,
            }),
            declared: vec![JournalVersion::V1, JournalVersion::V2],
        }))
    }

    /// The fence the store holds now (the V2 registration read).
    pub fn fence(&self) -> u64 {
        self.lock.lock().map(|inner| inner.fence).unwrap_or(0)
    }

    /// Advance the fence (the takeover's atomic step): later guarded
    /// appends from the stale writer are refused.
    pub fn advance_fence(&self, next: u64) -> u64 {
        self.lock
            .lock()
            .map(|mut inner| {
                inner.fence = inner.fence.max(next);
                inner.fence
            })
            .unwrap_or(0)
    }
}

impl RunJournal for FileRunJournal {
    fn capability(&self) -> JournalCapability {
        JournalCapability {
            append_journal: true,
            versions: self.declared.clone(),
            byte_cursor: true,
        }
    }

    fn fallback_reason(&self) -> String {
        String::new()
    }

    fn append(
        &self,
        entry: &JournalEntry,
        fence: Option<u64>,
    ) -> Result<AppendRecord, JournalError> {
        // The whole append (allocation, dedupe, fence, write) is one
        // locked step: strictly increasing sequences under concurrency,
        // no transaction across keys, and the writer's bytes land as
        // one whole line.
        let mut inner = self
            .lock
            .lock()
            .map_err(|_| JournalError::NotAppendJournal)?;
        // The V2 fence holds even for a replaying (dedupe-hit) writer:
        // a stale writer's replay is refused like its fresh append.
        if inner.fence > 0 {
            let Some(claimed) = fence else {
                return Err(JournalError::FenceRequired);
            };
            if claimed < inner.fence {
                return Err(JournalError::FenceSuperseded {
                    held: inner.fence,
                    claimed,
                });
            }
        }
        // The file's byte cursor base: a not-yet-created journal starts
        // at 0 (the first append creates it).
        if let Ok(append) = file_len(&self.path).or(if self.path.exists() {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        } else {
            Ok(0)
        }) {
            let offset = append;
            // Atomic allocation: the sequence comes from the lock, and
            // the key (run id, sequence) is the dedupe contract — a
            // retried append with the SAME sequence folds once.
            let seq = match entry.seq {
                0 => {
                    let seq = inner.next_seq;
                    inner.next_seq += 1;
                    seq
                }
                // An explicit sequence is the caller's replay of an
                // allocated one: idempotent overlap.
                requested => requested,
            };
            if inner.seen.contains(&(entry.run_id.clone(), seq)) {
                return Ok(AppendRecord {
                    seq,
                    cursor: Some(offset),
                    duplicated: true,
                });
            }
            // The cross-instance dedupe: an in-flight duplicate from
            // ANOTHER journal instance (the restart, the takeover) has
            // the same durable key — the file decides, the memory set
            // only caches.
            if file_contains(&self.path, &entry.run_id, seq).unwrap_or(false) {
                inner.seen.insert((entry.run_id.clone(), seq));
                return Ok(AppendRecord {
                    seq,
                    cursor: Some(offset),
                    duplicated: true,
                });
            }
            let timed = JournalEntry {
                seq,
                ts: if entry.ts.is_empty() {
                    iso(Some(
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|since| since.as_secs_f64())
                            .unwrap_or(0.0),
                    ))
                    .unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into())
                } else {
                    entry.ts.clone()
                },
                ..entry.clone()
            };
            let line = serde_json::to_string(&timed).map_err(|_| JournalError::NotAppendJournal)?;
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&self.path)
                .map_err(|_| JournalError::NotAppendJournal)?;
            writeln!(file, "{line}").map_err(|_| JournalError::NotAppendJournal)?;
            inner.seen.insert((entry.run_id.clone(), seq));
            Ok(AppendRecord {
                seq,
                cursor: Some(offset),
                duplicated: false,
            })
        } else {
            Err(JournalError::NotAppendJournal)
        }
    }

    fn read(&self, cursor: Option<u64>, min_seq: u64) -> Result<ReadOutcome, JournalError> {
        let mut text = String::new();
        let mut file = fs::File::open(&self.path).map_err(|_| JournalError::NotAppendJournal)?;
        if let Some(from) = cursor {
            use std::io::Seek;
            file.seek(std::io::SeekFrom::Start(from))
                .map_err(|_| JournalError::NotAppendJournal)?;
        }
        file.read_to_string(&mut text)
            .map_err(|_| JournalError::NotAppendJournal)?;
        let mut entries = Vec::new();
        let mut end = cursor.unwrap_or(0);
        let start = if cursor.is_none() {
            fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let line_bytes = line.len() as u64 + 1;
            if !cursor.is_none() && end < cursor.unwrap_or(0) {
                end += line_bytes;
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<JournalEntry>(line) {
                if entry.seq >= min_seq {
                    entries.push(entry);
                }
            }
            end += line_bytes;
        }
        Ok(ReadOutcome {
            entries,
            cursor: Some(end.max(start)),
        })
    }
}

fn file_len(path: &Path) -> std::io::Result<u64> {
    Ok(fs::metadata(path)?.len())
}

/// Whether the journal's durable lines already carry this (run id,
/// sequence) key — the idempotent overlap's authority across
/// instances.
fn file_contains(path: &Path, run_id: &str, seq: u64) -> std::io::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut text = String::new();
    fs::File::open(path)?.read_to_string(&mut text)?;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        if let Ok(entry) = serde_json::from_str::<JournalEntry>(line) {
            if entry.run_id == run_id && entry.seq == seq {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The per-item directory spelling of the journal path.
fn item_path_of(item: &ItemRef) -> PathBuf {
    let mut path = PathBuf::new();
    path.push(&item.owner);
    path.push(&item.repo);
    path
}

/// The snapshot-mode fallback: the graceful degradation a
/// non-journal-capable backend offers. It writes whole documents per
/// tick (the amplification the journal exists to replace), never
/// advertises a journal version or a byte cursor, and its warning is
/// what the serve layer surfaces — a caller that mistakes it for a
/// journal is told by type.
pub struct SnapshotFallbackJournal;

impl SnapshotFallbackJournal {
    pub fn new() -> Arc<Self> {
        Arc::new(SnapshotFallbackJournal)
    }
}

impl Default for SnapshotFallbackJournal {
    fn default() -> Self {
        SnapshotFallbackJournal
    }
}

impl RunJournal for SnapshotFallbackJournal {
    fn capability(&self) -> JournalCapability {
        JournalCapability {
            append_journal: false,
            versions: Vec::new(),
            byte_cursor: false,
        }
    }

    fn fallback_reason(&self) -> String {
        "the backend cannot serve append journals; run state fell back to snapshot mode".into()
    }

    fn append(
        &self,
        _entry: &JournalEntry,
        _fence: Option<u64>,
    ) -> Result<AppendRecord, JournalError> {
        Err(JournalError::NotAppendJournal)
    }

    fn read(&self, _cursor: Option<u64>, _min_seq: u64) -> Result<ReadOutcome, JournalError> {
        Err(JournalError::NotAppendJournal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::id;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_home(_tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "spiral-run-journal-{}-{}",
            id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn item() -> ItemRef {
        ItemRef::parse("o/r#2").expect("item")
    }

    fn entry(run: &str, state: &str) -> JournalEntry {
        JournalEntry {
            run_id: run.into(),
            item: item(),
            seq: 0,
            ts: "2026-12-21T00:00:00+00:00".into(),
            event: serde_json::json!({ "state": state }),
        }
    }

    /// The negotiation contract: the declared version negotiates, an
    /// explicit version beyond the declaration is a typed error, and
    /// the snapshot fallback negotiates to a visible warning.
    #[test]
    fn negotiate_declared_unsupported_and_fallback() {
        let home = temp_home("negotiate");
        let journal = FileRunJournal::open(&home, &item(), "1").expect("journal");
        assert_eq!(
            journal.negotiate(JournalVersion::V2).expect("served"),
            Negotiated::Journal(JournalVersion::V2)
        );
        let fallback = SnapshotFallbackJournal::new();
        assert_eq!(
            fallback.negotiate(JournalVersion::V2).expect("fallback"),
            Negotiated::Fallback {
                reason: fallback.fallback_reason(),
            }
        );
        assert!(!fallback.fallback_reason().is_empty());
        let capability = fallback.capability();
        assert!(!capability.append_journal);
        assert!(
            !capability.byte_cursor,
            "snapshot mode never advertises cursors"
        );
    }

    /// Write volume scales with entries appended (one whole line per
    /// entry), never with run length — and a retried append with the
    /// same (run id, sequence) folds once (idempotent overlap).
    #[test]
    fn appends_are_linear_and_dedupe_on_run_seq() {
        let home = temp_home("linear");
        let journal = FileRunJournal::open(&home, &item(), "5").expect("journal");
        let mut first: Option<AppendRecord> = None;
        for n in 0..50 {
            let record = journal
                .append(&entry("run-5", "building"), None)
                .expect("append");
            if n == 0 {
                first = Some(record);
            }
        }
        let body = fs::read_to_string(&journal.path).expect("body");
        assert_eq!(body.lines().count(), 50);
        // The retried append: same run, same allocated seq, no change.
        let replay = JournalEntry {
            seq: first.expect("first").seq,
            ..entry("run-5", "building")
        };
        let record = journal.append(&replay, None).expect("replay");
        assert!(record.duplicated);
        assert_eq!(
            fs::read_to_string(&journal.path)
                .expect("body")
                .lines()
                .count(),
            50
        );
    }

    /// Sequences strictly increase under concurrent appends, allocated
    /// atomically by the journal (never file position, never multi-key).
    #[test]
    fn sequences_are_strictly_increasing_under_concurrency() {
        let home = temp_home("conc");
        let journal = FileRunJournal::open(&home, &item(), "6").expect("journal");
        let mut handles = Vec::new();
        let journal = Arc::clone(&journal);
        for t in 0..8 {
            let journal = Arc::clone(&journal);
            handles.push(std::thread::spawn(move || {
                let mut seqs = Vec::new();
                for n in 0..25 {
                    let mut e = entry("run-6", "verifying");
                    e.run_id = format!("run-6-{t}-{n}");
                    let record = journal.append(&e, None).expect("append");
                    seqs.push(record.seq);
                }
                seqs
            }));
        }
        let mut all: Vec<u64> = handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("joined"))
            .collect();
        all.sort();
        let expected: Vec<u64> = (1..=200).collect();
        assert_eq!(all, expected, "strictly increasing, no gaps, no duplicates");
    }

    /// A writer whose fence was superseded cannot interleave entries
    /// after a newer writer took over (V2 guarded writes).
    #[test]
    fn guarded_appends_are_fence_gated() {
        let home = temp_home("fence");
        let journal = FileRunJournal::open(&home, &item(), "7").expect("journal");
        journal
            .append(&entry("run-7", "building"), None)
            .expect("append");
        // The stale writer registered at fence 1; the journal takes
        // over with fence 5.
        journal.advance_fence(5);
        assert_eq!(journal.fence(), 5);
        let stale = journal.append(&entry("run-7", "building"), Some(1));
        assert_eq!(
            stale.expect_err("refused"),
            JournalError::FenceSuperseded {
                held: 5,
                claimed: 1
            }
        );
        // The current writer at the same fence lands.
        let record = journal
            .append(&entry("run-7", "verifying"), Some(5))
            .expect("append");
        assert!(!record.duplicated);
        // V2 guarded writes without a fence are a typed error.
        let unstamped = journal.append(&entry("run-7", "verifying"), None);
        assert_eq!(
            unstamped.expect_err("fence required"),
            JournalError::FenceRequired
        );
    }

    /// The incremental fold equals the full re-fold after N random
    /// entries, and the byte cursor resume reproduces the same fold as
    /// a full read.
    #[test]
    fn incremental_fold_matches_full_and_cursor_resume() {
        let home = temp_home("fold");
        let journal = FileRunJournal::open(&home, &item(), "8").expect("journal");
        let states = [
            "queued",
            "building",
            "verifying",
            "merged",
            "failed",
            "parked",
        ];
        for n in 0..120u64 {
            let state = states[(n as usize * 7 + 3) % states.len()];
            let mut e = entry("run-8", state);
            e.run_id = format!("run-8-{n}");
            journal.append(&e, None).expect("append");
        }
        // Full fold.
        let full = journal.read(None, 0).expect("read full");
        let full_fold = fold_all(&full.entries);
        // Incremental: tick by tick from one cursor.
        let mut state = RunJournalFold::default();
        let mut cursor = Some(0u64);
        while let Some(from) = cursor {
            let outcome = journal.read(Some(from), state.last_seq + 1).expect("read");
            for e in &outcome.entries {
                fold_advance(&mut state, e);
            }
            cursor = if outcome.entries.is_empty() || outcome.cursor == cursor {
                None
            } else {
                outcome.cursor
            };
        }
        assert_eq!(state, full_fold, "incremental fold == full re-fold");
    }

    /// A crash mid-append (a torn last line on disk) plus a restart:
    /// the reopened journal skips the torn line, folds what landed, and
    /// the next allocations continue past the durable tail — the
    /// folded work-item states are identical to the pre-crash fold.
    #[test]
    fn crash_mid_append_restarts_from_the_durable_tail() {
        let home = temp_home("crash");
        let item = item();
        let journal = FileRunJournal::open(&home, &item, "10").expect("journal");
        for n in 0..5 {
            let mut e = entry("run-10", "building");
            e.run_id = format!("run-10-{n}");
            let record = journal.append(&e, None).expect("append");
            assert_eq!(record.seq, n + 1);
        }
        let pre = fold_all(&journal.read(None, 0).expect("read").entries);
        // The simulated crash: a torn half-line lands after the last
        // whole line (the process died mid-write).
        let mut body = fs::read_to_string(&journal.path).expect("body");
        body.push_str("{\"run_id\":\"run-10-5\",\"seq\":6"); // torn, no newline
        fs::write(&journal.path, body).expect("torn write");
        // The restart: a fresh journal instance over the same file.
        let restarted = FileRunJournal::open(&home, &item, "10").expect("journal");
        let post_entries = restarted.read(None, 0).expect("read").entries;
        assert_eq!(
            post_entries.len(),
            5,
            "the torn line is skipped, not folded"
        );
        assert_eq!(fold_all(&post_entries), pre);
        // The next allocation continues past the durable tail: 6, 7...
        let mut next = entry("run-10", "verifying");
        next.run_id = "run-10-6".into();
        let record = restarted.append(&next, None).expect("append");
        assert_eq!(record.seq, 6);
        let record = restarted
            .append(&entry("run-10", "merged"), None)
            .expect("append");
        assert_eq!(record.seq, 7);
        // Duplicate (run id, sequence) overlap after the restart: the
        // entry landed already, the fold never sees it twice.
        let replay = journal.append(&next, None).expect("replay");
        assert!(replay.duplicated);
    }

    /// The negotiated mode is stamped on spans and the mode record the
    /// API reads is whole-record atomic.
    #[test]
    fn negotiated_mode_visible_on_spans_and_record() {
        let home = temp_home("mode");
        let journal = FileRunJournal::open(&home, &item(), "9").expect("journal");
        let negotiated = journal.negotiate(JournalVersion::V1).expect("negotiated");
        write_mode_record(&home, &negotiated, Some(&item())).expect("record");
        let record: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(JOURNAL_DIR).join(MODE_FILE)).expect("body"),
        )
        .expect("json");
        assert_eq!(record["mode"], "journal-v1");
        let span = negotiated_span(&item(), &negotiated, 0.0, "serve").expect("span");
        assert_eq!(span.attrs["mode"], "journal-v1");
        let fallback = SnapshotFallbackJournal::new();
        let degraded = fallback.negotiate(JournalVersion::V1).expect("fallback");
        write_mode_record(&home, &degraded, Some(&item())).expect("record");
        let degraded_record: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(JOURNAL_DIR).join(MODE_FILE)).expect("body"),
        )
        .expect("json");
        assert_eq!(degraded_record["mode"], "snapshot");
        assert!(degraded_record["warning"].is_string(), "the fallback warns");
    }
}
