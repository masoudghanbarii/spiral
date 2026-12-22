//! spiral_store::intake_admissions — the event-admission ledger's file
//! side (issue #249): the append-only JSONL admission log under the
//! store home, the single source of truth for which EVENTS the intake
//! has already consumed, independent of the job lifecycle. The claim
//! registry (`intake_claims`, issue #127) decides which pipeline
//! definition runs an event across definitions; this ledger decides
//! whether the event itself has run at all — across restarts, relays
//! and deleted job history.

//! File layout under the store home (`$SPIRAL_HOME`):
//!
//! ```text
//! intake/admissions.jsonl   one admission record per line, append order
//! ```
//!
//! One line is one `spiral_core::admission::AdmissionRecord` — a lead
//! record (the admission: key, delivery, item, `disposition:
//! "admitted"`, the per-attempt `tag`) or a note (a run id or a
//! disposition update for a key the log already leads with). Records
//! are appended and never rewritten and never removed while they
//! matter: removing an admission would re-open the event, spawning the
//! duplicate run the ledger exists to prevent. A disposition update
//! appends a record; the first record for a key stays the identity and
//! the authority, and the later ones fold over it
//! ([`spiral_core::admission::fold_records`]).
//!
//! Compaction is the one rewrite: records whose key's recency falls
//! behind the retention window (`spiral_core::admission::admission_retention`
//! — at least fourteen days and twice the cooldown, so every admission
//! outlives the 7-day delivery-dedupe prune and every cooldown window)
//! are folded away into one line per retained key, atomically via a
//! temp file and a rename. Recent records are never dropped (pitfall
//! 3), and the intake compacts only at startup, single-writer.
//!
//! The insert-or-check is atomic like the claim registry's: consult,
//! append when the key is unheld, re-read and answer by who leads the
//! file for the key — the lead record's writer `tag` decides, so of
//! any number of racing writers (new relays, a burst) exactly one
//! admission wins and the rest see [`AdmissionOutcome::Held`] carrying
//! the already-consumed truth (pitfall 5). Reader-side tolerance
//! applies like every JSONL store here: malformed lines are skipped,
//! never fatal.

use spiral_core::admission::{fold_records, AdmissionRecord, LedgerEntry};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The directory name under the store home (the admission ledger lives
/// beside the claim registry's file, issue #249).
const INTAKE: &str = "intake";
/// The admission log's file name.
const ADMISSIONS: &str = "admissions.jsonl";

/// What [`IntakeAdmissionStore::admit`] answered for one attempt: the
/// attempt's own record leads the key (`Won`) or an earlier admission
/// does (`Held`, carrying the already-consumed entry — its run id and
/// disposition folded current, the evidence the skip span names).
#[derive(Debug, Clone, PartialEq)]
pub enum AdmissionOutcome {
    /// The ledger took this attempt's record; the event is admitted
    /// once.
    Won,
    /// The event was already admitted: the key's first record is
    /// another attempt's, whatever its disposition.
    Held { entry: LedgerEntry },
}

/// The append-only event-admission ledger rooted at a store home.
#[derive(Debug, Clone)]
pub struct IntakeAdmissionStore {
    home: PathBuf,
}

impl IntakeAdmissionStore {
    /// Open (or create) the admission log under `home`: creates `home`
    /// and `home/intake/` with mode `0700` as needed, the log itself
    /// only when the first record is appended (`0600`). An existing lax
    /// directory is tightened back (ADR-0001 D12).
    pub fn open(home: impl Into<PathBuf>) -> io::Result<IntakeAdmissionStore> {
        let home = home.into();
        for dir in [&home, &home.join(INTAKE)] {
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
        Ok(IntakeAdmissionStore { home })
    }

    /// The store home, under which `intake/admissions.jsonl` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The admission log's path.
    fn path(&self) -> PathBuf {
        self.home.join(INTAKE).join(ADMISSIONS)
    }

    /// Every record of the log, in append order — the order the fold
    /// reads identities and dispositions from. Malformed lines are
    /// skipped (reader-side tolerance); a log that does not exist yet
    /// is zero records.
    pub fn records(&self) -> io::Result<Vec<AdmissionRecord>> {
        let content = match fs::read_to_string(self.path()) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io::Error::new(e.kind(), e.to_string())),
        };
        Ok(content
            .lines()
            .filter(|line| !line.is_empty())
            .filter_map(|line| spiral_core::serde_json::from_str::<AdmissionRecord>(line).ok())
            .collect())
    }

    /// The log folded into current entries: one per key, the first
    /// record the identity, the later ones the run id and disposition.
    /// This is the startup seed the intake gates read and the reconcile
    /// warns from.
    pub fn entries(&self) -> io::Result<Vec<LedgerEntry>> {
        Ok(fold_records(&self.records()?))
    }

    /// The entry for one admission key, or `None` when the event has
    /// never been admitted.
    pub fn consult(&self, key: &str) -> io::Result<Option<LedgerEntry>> {
        Ok(self.entries()?.into_iter().find(|entry| entry.key == key))
    }

    /// The ledger's insert-or-check for one admitted event (issue
    /// #249, pitfall 5): consult, append the lead record when the key
    /// is unheld, re-read and answer by who leads — an atomic,
    /// first-record-wins admission, the same shape as
    /// [`spiral_store::intake_claims::IntakeClaimStore::claim`]. The
    /// attempt's `tag` (unique per writer) decides the re-read, so
    /// racing deliveries see exactly one `Won` and the truth of the
    /// already-consumed entry in every `Held`.
    pub fn admit(&self, record: &AdmissionRecord) -> io::Result<AdmissionOutcome> {
        // The consult first: an entry already holding the key decides —
        // no write, no verdict from memory alone.
        if let Some(entry) = self.consult(&record.event_key)? {
            return Ok(AdmissionOutcome::Held { entry });
        }
        // Nothing holds the key: append the lead record, then re-read
        // and answer by whoever's record leads for the key. A racing
        // writer's record between the consult and the append sits
        // before ours in the append order — theirs is the identity,
        // ours is a `[`Held`]`. No racing writer, and our own tag
        // leads — the admission is ours.
        self.append_record(record)?;
        let records = self.records()?;
        let entry = fold_records(&records)
            .into_iter()
            .find(|entry| entry.key == record.event_key);
        let lead_tag = records
            .into_iter()
            .find(|line| line.event_key == record.event_key)
            .map(|line| line.tag);
        Ok(match (lead_tag, entry) {
            (Some(tag), Some(_)) if tag == record.tag => AdmissionOutcome::Won,
            (_, Some(entry)) => AdmissionOutcome::Held { entry },
            // A decoded lead record always folds into an entry; the
            // belt for what the reader tolerance cannot produce.
            (Some(_), None) => AdmissionOutcome::Won,
            // A line-buffered append cannot lose its own line: our own
            // record answering for itself.
            (None, _) => AdmissionOutcome::Won,
        })
    }

    /// Append a note — a run id or a disposition update — after the
    /// admission. The key's lead record stays the authority; the note
    /// folds over it at the next read. A note never removes an entry
    /// (pitfall 2: a failed acknowledgement keeps the event consumed).
    pub fn note(&self, record: &AdmissionRecord) -> io::Result<()> {
        self.append_record(record)
    }

    /// Fold the ledger down to the retention window: entries whose
    /// recency has fallen behind `now - retention_s` are dropped, the
    /// rest rewritten one line per key (the current truth, the lead
    /// record's timestamp and tag preserved) via a temp file and a
    /// rename. Returns the number of records removed; zero returns
    /// touch nothing. The intake compacts at startup — single writer,
    /// so the rename cannot drop a concurrent append.
    pub fn compact(&self, retention_s: f64, now: f64) -> io::Result<usize> {
        let records = self.records()?;
        if records.is_empty() {
            return Ok(0);
        }
        let entries = fold_records(&records);
        let retained: Vec<&LedgerEntry> = entries
            .iter()
            .filter(|entry| entry.recency >= now - retention_s)
            .collect();
        if retained.len() == entries.len() {
            // Nothing is old enough to drop: no rewrite, no churn.
            return Ok(0);
        }
        let removed = records.len().saturating_sub(retained.len());
        let temp = self.home.join(INTAKE).join(format!(".{ADMISSIONS}.tmp"));
        {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)
                .map_err(|e| {
                    io::Error::new(e.kind(), format!("could not open {}: {e}", temp.display()))
                })?;
            for entry in &retained {
                let line = spiral_core::serde_json::json!({
                    "event_key": entry.key,
                    "at": entry.admitted_at,
                    "delivery": entry.delivery,
                    "item": entry.item,
                    "run": entry.run,
                    "disposition": entry.disposition,
                    "ts": entry.admitted_ts,
                    "tag": entry.tag,
                })
                .to_string();
                file.write_all(line.as_bytes())?;
                file.write_all(b"\n")?;
            }
            file.flush()?;
        }
        fs::rename(&temp, self.path()).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "could not replace {} with {}: {e}",
                    self.path().display(),
                    temp.display()
                ),
            )
        })?;
        Ok(removed)
    }

    /// Append one admission record as one line. The file is created
    /// with mode `0600` (ADR-0001 D12); the record line goes out
    /// compact.
    fn append_record(&self, record: &AdmissionRecord) -> io::Result<()> {
        let line = spiral_core::serde_json::to_string(record).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not serialize the admission record: {e}"),
            )
        })?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.path())
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("could not open {}: {e}", self.path().display()),
                )
            })?;
        // The record is one write: line and newline together. Two
        // separate writes let a racing appender's position land between
        // them — the interleaved halves merge into one unparseable
        // line, both records vanish from the re-read and the ledger
        // answers two `Won`s for one key.
        let mut bytes = line.into_bytes();
        bytes.push(b'\n');
        file.write_all(&bytes)?;
        Ok(())
    }
}

/// Tighten a directory to `mode` when it reads looser (ADR-0001 D12).
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}
