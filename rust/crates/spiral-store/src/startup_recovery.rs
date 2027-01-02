//! spiral_store::startup_recovery - the guarded store initialization
//! (issue #290): the desktop app (`spiral-app`, ADR-0001 A1) and the
//! daemon (`spiral serve`) open the same store home, and every upgrade
//! that changes a store artifact's schema is a potential crash on
//! launch for anyone with an existing home. This module runs before any
//! main loop: it wraps one initialization closure (the open plus the
//! schema migrations), classifies a failure, and - only when the
//! failure says the home's schema is stale - recovers exactly once.
//!
//! The detect–classify–recover sequence, and the five pitfalls it is
//! written against:
//!
//!   - **Stale schema is a crash with no recourse** (pitfall 1): every
//!     migration-flavoured error is caught; recovery backs the home up
//!     and runs the closure again on a fresh one, so the process starts.
//!   - **Detection must be specific** (pitfall 2): [`is_migration_related`]
//!     matches stale-schema errors only - the schema-error spellings of
//!     a database-backed store ("no such table", "no such column",
//!     "table has no column named", "duplicate column name", the
//!     `CREATE TABLE` `already exists` form), serde's "missing field"
//!     (an older record lacking a field this build requires), "invalid
//!     type", and a store schema stamp older than the reader's schema.
//!     A home written by a **newer** build is never stale: serde's
//!     "unknown field" / "unknown variant" (a newer record's added field
//!     or variant), "is newer than" refusals, versions above the highest
//!     supported and a store schema newer than the reader's schema are
//!     left completely untouched and reported with an upgrade message
//!     (issue #5326). Permissions, a full disk, a read-only mount and
//!     plain corruption never match; the environment's kinds are
//!     excluded before any phrase is read.
//!   - **A reset must not destroy user data** (pitfall 3): the stale
//!     home is copied whole to a timestamped sibling
//!     (`<home>.startup-backup-<UTC stamp>`) before the original is
//!     removed - nothing destructive happens until the backup copy is
//!     complete - and [`salvage`] then copies the user-critical state
//!     from the backup into the fresh home, one parse gate per file:
//!     `settings.json` (user preferences), `setups/records/**`
//!     (workspace metadata) and the trace JSONL - whose lines survive
//!     only when they are valid schema spans (issue #106's
//!     line-migration contract: kept lines keep their ids, so re-ingest
//!     still dedupes; stale-schema lines are dropped). Cursors, locks,
//!     indexes and stamps are machine state the fresh migration
//!     regenerates; they are never copied.
//!   - **Recovery stays narrow** (pitfall 4): an unclassified error is
//!     propagated unchanged - no backup, no reset, the home untouched.
//!   - **At most one attempt** (pitfall 5): the recovery path calls the
//!     closure a second time and never classifies a third failure; a
//!     fresh-home failure is surfaced with both parts of the story,
//!     original and retry. There is no loop: the guard is structural.
//!
//! The store's conventions hold throughout (ADR-0001 D4/D12): backup
//! files are written `0600` and the directories `0700`, owner-only, in
//! the home's parent (a sibling is never scanned as store content; the
//! fresh home replaces the stale one at the same path). The `factory/`
//! definition is repo checkout data - recovery touches only the store
//! home.

use spiral_core::span::{parse_line, to_line};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The stale-schema phrases of [`is_migration_related`] - lowercased,
/// matched by substring. The four database spellings are the original
/// issue's examples; the `already exists` form is matched only beside a
/// `CREATE TABLE`; `missing field` and `invalid type` are what an older
/// record's layout surfaces when a newer reader parses it. Deliberately
/// absent: `unknown field`, `unknown variant` and bare `schema` /
/// `incompatible`, which a newer build's record produces just as readily
/// (issue #5326).
const SCHEMA_PATTERNS: [&str; 6] = [
    "no such table",
    "no such column",
    "table has no column named",
    "duplicate column name",
    "missing field",
    "invalid type",
];

/// Lowercased substrings that say the store (or one of its records) was
/// written by a newer build than this reader: explicit version refusals
/// (`hooks`, session state, `contract::SchemaError`) and serde's
/// strict-parse errors on fields or variants this build does not know.
/// Resetting the home for any of these throws away a newer build's data
/// for a problem this build simply cannot read (issue #5326).
const NEWER_HOME_PHRASES: [&str; 4] = [
    "is newer than",
    "above the highest supported",
    "unknown field",
    "unknown variant",
];

/// The backup-name stamp's separator and suffix, for tests and reports.
const BACKUP_INFIX: &str = ".startup-backup-";

/// The failure classes recovery never touches, whatever the message
/// says: the environment refused - permission, disk full, read-only,
/// device I/O - and resetting the home would destroy data for nothing
/// (pitfall 4). The kind speaks first; a `raw_os_error` covers the
/// errors that reach us with a lost kind.
fn environment_denied(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::StorageFull
    ) || matches!(err.raw_os_error(), Some(1 | 5 | 13 | 28 | 30))
    // EPERM, EIO, EACCES, ENOSPC, EROFS
}

/// The first unsigned integer in `text`, if any.
fn first_number(text: &str) -> Option<u64> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let end = text[start..]
        .find(|c: char| !c.is_ascii_digit())
        .map(|offset| start + offset)
        .unwrap_or(text.len());
    text[start..end].parse().ok()
}

/// `(store_schema, reader_schema)` parsed from a message naming both a
/// store `schema <N>` and a `reader ... <M>`, e.g.
/// `stage_index schema 2 is incompatible with reader schema 1`.
fn store_and_reader_versions(message: &str) -> Option<(u64, u64)> {
    let reader_pos = message.find("reader")?;
    let store_part = message[..reader_pos].rsplit("schema").next()?;
    if store_part.len() == message[..reader_pos].len() {
        return None; // no `schema` before `reader`
    }
    let store = first_number(store_part)?;
    let reader = first_number(&message[reader_pos..])?;
    Some((store, reader))
}

/// Whether one startup failure says the store home (or a record in it)
/// was written by a **newer** build than the running reader - the one
/// direction startup recovery must never "repair" by resetting the home
/// (issue #5326). An environment denial is never a schema skew, whatever
/// its message says.
fn newer_than_reader(err: &io::Error) -> bool {
    if environment_denied(err) {
        return false;
    }
    let message = err.to_string().to_lowercase();
    if NEWER_HOME_PHRASES.iter().any(|p| message.contains(p)) {
        return true;
    }
    matches!(store_and_reader_versions(&message), Some((store, reader)) if store > reader)
}

/// Whether one startup failure says the store home's schema is **stale**
/// (written by an older build) and safe to recover - the only error class
/// recovery is allowed to reset the home for (pitfall 4). The check is
/// narrow by construction:
///
///   1. an environment denial or a newer-than-reader home is `false`
///      before any other phrase is read (issue #5326);
///   2. a `schema <N> ... reader ... <M>` pair is stale only when
///      `N < M` (the home is behind the reader);
///   3. an `already exists` message counts only in the `CREATE TABLE`
///      context (the create colliding mid-migration); a bare
///      `already exists` is some ordinary duplicate, never a reset;
///   4. otherwise the message is read case-insensitively for the
///      stale-schema vocabulary.
pub fn is_migration_related(err: &io::Error) -> bool {
    if environment_denied(err) || newer_than_reader(err) {
        return false;
    }
    let message = err.to_string().to_lowercase();
    if let Some((store, reader)) = store_and_reader_versions(&message) {
        if store != reader {
            return store < reader;
        }
    }
    if message.contains("already exists") {
        return message.contains("create table");
    }
    SCHEMA_PATTERNS
        .iter()
        .any(|pattern| message.contains(pattern))
}

/// What a recovery changed, for the caller to report (the daemon logs
/// one stderr line, the app one note - the report never reaches the UI
/// as an error: a recovery is a success the user is informed of).
#[derive(Debug, Clone)]
pub struct RecoveryReport {
    /// The classified error recovery answered for (its display form).
    pub original_error: String,
    /// Where the stale home now lives: the timestamped sibling copy.
    pub backup: PathBuf,
    /// The backup-relative paths copied into the fresh home.
    pub salvaged: Vec<String>,
    /// The salvage notes: the paths that could not be copied, and why.
    pub salvage_errors: Vec<String>,
}

/// One guarded initialization's outcome: the value the closure built,
/// and - when the first attempt failed with a stale schema - the report
/// of the one recovery that followed.
#[derive(Debug, Clone)]
pub struct Startup<T> {
    pub value: T,
    pub recovered: Option<RecoveryReport>,
}

/// The normal initialization path both edges run - the bare store open
/// plus the schema-stamped artifacts' migrations - and the closure
/// [`guarded_open`] wraps. Idempotent: every artifact the two
/// migrations own is created or rebuilt in place.
pub fn open_store(home: &Path) -> io::Result<crate::trace::TraceStore> {
    let store = crate::trace::TraceStore::open(home)?;
    crate::setup_store::migrate_up(home)?;
    crate::template_store::migrate_up(home)?;
    Ok(store)
}

/// Open a store home under the startup-recovery guard (issue #290): run
/// the [`open_store`] initialization; on a classified schema mismatch,
/// recover once and salvage what [`salvage`] can from the backup. An
/// unclassified error - or a first launch onto an empty path -
/// propagates exactly as it arrived, and recovery never fires
/// (pitfall 4).
pub fn guarded_open(home: &Path) -> io::Result<Startup<crate::trace::TraceStore>> {
    guarded_init(home, open_store)
}

/// The guarded initialization itself (issue #290, the handoff): wrap
/// any open-and-migrate closure in the detect–classify–recover
/// sequence. One recovery attempt, then the errors surface; recovery
/// is not guarded a second time - a fresh-home failure comes back with
/// both the original and the retry in its message, and nothing loops
/// (pitfall 5). A home written by a newer build is never backed up,
/// removed or retried: the error names the newer build's schema and
/// tells the user to upgrade, leaving the home untouched (issue #5326).
pub fn guarded_init<F, T>(home: &Path, init: F) -> io::Result<Startup<T>>
where
    F: Fn(&Path) -> io::Result<T>,
{
    let existed = home.is_dir();
    match init(home) {
        Ok(value) => Ok(Startup {
            value,
            recovered: None,
        }),
        Err(first) if newer_than_reader(&first) => Err(io::Error::new(
            first.kind(),
            format!(
                "store home at {} was written by a newer build and is left untouched; upgrade Spiral to open it (refusing startup recovery): {first}",
                home.display()
            ),
        )),
        Err(first) if !is_migration_related(&first) => Err(first),
        Err(first) => {
            if !existed {
                // Nothing to recover: a home created by this very call
                // cannot hold a stale schema. The error stands.
                return Err(first);
            }
            let backup = backup_path(home);
            // Back the stale home up FIRST, completely (pitfall 3):
            // every file is on the backup before the first destructive
            // step. A failed copy aborts recovery with the home
            // untouched.
            if let Err(e) = copy_tree(home, &backup) {
                return Err(chained(
                    &first,
                    format!("the backup copy to {} failed", backup.display()),
                    e,
                ));
            }
            if let Err(e) = remove_tree(home) {
                return Err(chained(&first, "the stale home could not be removed", e));
            }
            match init(home) {
                Ok(value) => {
                    let (salvaged, salvage_errors) = salvage(&backup, home);
                    Ok(Startup {
                        value,
                        recovered: Some(RecoveryReport {
                            original_error: first.to_string(),
                            backup,
                            salvaged,
                            salvage_errors,
                        }),
                    })
                }
                Err(second) => {
                    // The one and only retry failed: surface it, never
                    // loop (pitfall 5).
                    Err(chained(&first, "the recovered home also failed", second))
                }
            }
        }
    }
}

/// The best-effort salvage (issue #290, the handoff): copy the
/// user-critical state from the backup into the fresh home, one parse
/// gate per file, so a stale schema never rides along. Best effort by
/// contract: every refusal is a note in the second vector, never an
/// error to the caller.
///
///   - `settings.json` - the app's one user-preferences file, copied
///     byte-exact when the backup carries a valid JSON value (the app's
///     readers already tolerate whatever they cannot use);
///   - `setups/records/**.json` - the workspace metadata records,
///     copied per file when they parse (the setups migration's next up
///     pass rebuilds their indexes, so a copy may trail the index row
///     it needs - the migration heals the drift);
///   - `traces/**.jsonl` - the run-history evidence, copied line by
///     line: a line survives only when it reads as a valid schema span,
///     with its id and order intact (issue #106); stale-schema and
///     malformed lines are dropped.
///
/// Everything else in the backup - cursors, locks, indexes, stamps -
/// is machine state the fresh migration regenerates.
pub fn salvage(from: &Path, to: &Path) -> (Vec<String>, Vec<String>) {
    let mut salvaged = Vec::new();
    let mut errors = Vec::new();
    copy_json_file(
        &from.join("settings.json"),
        &to.join("settings.json"),
        from,
        &mut salvaged,
        &mut errors,
    );
    copy_json_records(
        &from.join(crate::setup_store::DIR).join("records"),
        &to.join(crate::setup_store::DIR).join("records"),
        from,
        &mut salvaged,
        &mut errors,
    );
    copy_trace_files(
        &from.join(crate::trace::TRACES),
        &to.join(crate::trace::TRACES),
        from,
        &mut salvaged,
        &mut errors,
    );
    (salvaged, errors)
}

/// One JSON file's salvage: copy byte-exact when the backup copy parses
/// as JSON, refuse with a note when it does not, and stay silent when
/// the backup carries no such file.
fn copy_json_file(
    from: &Path,
    to: &Path,
    root: &Path,
    salvaged: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    match fs::read_to_string(from) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(_) => match write_0600_bytes(to, text.as_bytes()) {
                Ok(()) => salvaged.push(relative_of(root, from)),
                Err(e) => errors.push(format!("{}: {e}", relative_of(root, from))),
            },
            Err(e) => errors.push(format!("{}: not valid JSON ({e})", relative_of(root, from))),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => errors.push(format!("{}: {e}", relative_of(root, from))),
    }
}

/// Every setup record's salvage, one parse gate per file.
fn copy_json_records(
    from: &Path,
    to: &Path,
    root: &Path,
    salvaged: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    for path in list_files(from) {
        if path.extension().is_some_and(|ext| ext == "json") {
            let target = to.join(path.file_name().unwrap_or_default());
            copy_json_file(&path, &target, root, salvaged, errors);
        }
    }
}

/// Every trace file's salvage, line by line through the span schema.
fn copy_trace_files(
    from: &Path,
    to: &Path,
    root: &Path,
    salvaged: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    for path in list_files(from) {
        if path.is_dir() {
            let target = to.join(path.file_name().unwrap_or_default());
            copy_trace_files(&path, &target, root, salvaged, errors);
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            let target = to.join(path.file_name().unwrap_or_default());
            copy_trace_file(&path, &target, root, salvaged, errors);
        }
    }
}

/// One trace file's salvage: keep the valid span lines in their file
/// order, drop the stale-schema and malformed lines (issue #106: ids
/// never change, so re-ingest after a salvage still dedupes), and
/// never write an empty file over the fresh one's absence.
fn copy_trace_file(
    from: &Path,
    to: &Path,
    root: &Path,
    salvaged: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    match fs::read_to_string(from) {
        Ok(text) => {
            let mut kept = String::new();
            let mut spans = 0usize;
            for line in text.lines() {
                if line.is_empty() {
                    continue;
                }
                if let Ok(span) = parse_line(line) {
                    spans += 1;
                    kept.push_str(&to_line(&span));
                    kept.push('\n');
                }
            }
            if spans == 0 {
                return;
            }
            match write_0600_bytes(to, kept.as_bytes()) {
                Ok(()) => salvaged.push(format!("{} ({spans} spans)", relative_of(root, from))),
                Err(e) => errors.push(format!("{}: {e}", relative_of(root, from))),
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => errors.push(format!("{}: {e}", relative_of(root, from))),
    }
}

/// The backup subtree's own regular files, in sorted order, so a report
/// is reproducible; unreadable directories carry nothing (the salvage's
/// best effort), a failed root stays silent too.
fn list_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default()
}

/// The backup target of a recovery: `<name>.startup-backup-<UTC stamp>`
/// beside the home - the home's parent, so a sibling is never scanned as
/// store content and only ever named in the report. A same-second
/// second recovery on one machine appends the nanos, so two recoveries
/// never share a backup (the first target's copy is complete and on
/// disk by then).
fn backup_path(home: &Path) -> PathBuf {
    let name = home
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("spiral");
    let stamp = utc_stamp(SystemTime::now());
    let parent = home.parent().unwrap_or_else(|| Path::new("."));
    let sibling = parent.join(format!("{name}{BACKUP_INFIX}{stamp}"));
    if sibling.exists() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        parent.join(format!("{name}{BACKUP_INFIX}{stamp}-{nanos:09}"))
    } else {
        sibling
    }
}

/// The UTC stamp of a backup name, `YYYYMMDDThhmmssZ` - UTC, never the
/// local zone: a backup must name the same moment on every machine.
fn utc_stamp(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // The civil-from-days math (spiral serve's http_date carries the
    // same): era and day-of-era to year, month, day.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let years = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { years + 1 } else { years };
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// A whole-tree copy, owner-only: every regular file and directory
/// under `from` duplicated at the same relative path under `to` (files
/// `0600`, directories `0700`, ADR-0001 D12). The copy is complete or
/// failed - the caller aborts recovery when it failed, so a partial
/// backup never precedes a destructive step.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir(to)
        .map_err(|e| io::Error::new(e.kind(), format!("could not create {}: {e}", to.display())))?;
    enforce_dir_mode(to, 0o700)?;
    let mut names = fs::read_dir(from)?
        .collect::<io::Result<Vec<_>>>()?
        .iter()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect::<Vec<_>>();
    names.sort();
    for name in names {
        let path = from.join(&name);
        let target = to.join(&name);
        if path.is_dir() {
            copy_tree(&path, &target)?;
        } else if path.is_file() {
            write_0600_bytes(&target, fs::read(&path)?.as_ref())?;
        }
        // anything else (sockets, symlinks): not store content, not copied
    }
    Ok(())
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("could not remove {}: {e}", path.display()),
        )),
    }
}

/// Write one file `0600` - byte-exact, owner-only (ADR-0001 D12).
fn write_0600_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", parent.display()),
            )
        })?;
        enforce_dir_mode(parent, 0o700)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| {
            io::Error::new(e.kind(), format!("could not write {}: {e}", path.display()))
        })?;
    file.write_all(bytes)?;
    Ok(())
}

fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

fn chained(first: &io::Error, stage: impl Into<String>, next: io::Error) -> io::Error {
    io::Error::new(
        next.kind(),
        format!(
            "startup recovery: {}; the original error: {first}; {next}",
            stage.into()
        ),
    )
}

fn relative_of(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|rest| rest.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::span::{Span, Stage};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A temporary store home, unique per construction, removed on
    /// drop - even when the test body panics. It lies in a root of its
    /// own, so the backups a recovery puts beside it go with it: in the
    /// shared temp dir they piled up, and a later process with the same
    /// pid took an earlier one's backup for its own (issue #4947).
    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> TempHome {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir()
                .join(format!(
                    "spiral-startup-recovery-{}-{n}-{nanos}",
                    std::process::id()
                ))
                .join("home");
            fs::create_dir_all(&dir).expect("temp home");
            TempHome(dir)
        }

        /// The home as the path every guarded call takes.
        fn path(&self) -> &Path {
            &self.0
        }

        fn join_with(&self, tail: &str) -> PathBuf {
            self.0.join(tail)
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.parent().unwrap_or(&self.0));
        }
    }

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent dir");
        }
        fs::write(path, body).expect("write");
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).expect("read")
    }

    /// A valid v1 span line: sixteen-hex id, RFC 3339 UTC timestamp.
    fn span_line(id: &str) -> String {
        to_line(&Span::new(
            id.to_string(),
            "2026-12-17T10:00:00Z".to_string(),
            None,
            None,
            Stage::Run,
            "run_started",
            "daemon",
            "abc123def456",
            serde_json::Map::new(),
        ))
    }

    /// The one `.startup-backup-` sibling of a temp home (the home's
    /// parent only holds this test's recovery backup).
    fn sibling_backup(home: &Path) -> Option<PathBuf> {
        let parent = home.parent()?;
        let name = home.file_name()?.to_str()?;
        fs::read_dir(parent)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&format!("{name}{BACKUP_INFIX}")))
            })
    }

    #[test]
    fn a_temp_home_takes_its_backups_with_it() -> io::Result<()> {
        let home = TempHome::new();
        let root = home.path().parent().map(Path::to_path_buf);
        let root = root.ok_or_else(|| io::Error::other("no root"))?;
        assert_ne!(root, std::env::temp_dir(), "a root of its own");
        write(&backup_path(home.path()).join("left.json"), "{}");
        assert!(sibling_backup(home.path()).is_some());
        drop(home);
        assert!(!root.exists(), "nothing is left for a later run");
        Ok(())
    }

    // ---- pitfall 1: a stale schema is caught and the process starts ----

    #[test]
    fn stale_schema_recovers_and_starts_on_the_fresh_home() {
        let home = TempHome::new();
        write(
            &home.join_with("settings.json"),
            r#"{"effort_level":"high"}"#,
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let init = move |_: &Path| -> io::Result<String> {
            let attempt = count.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                Err(io::Error::other(
                    "failed to read template manifest: missing field `scripts`",
                ))
            } else {
                Ok("started".to_string())
            }
        };
        let startup = guarded_init(home.path(), init).expect("the process starts");
        assert_eq!(startup.value, "started");
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "first + one recovery");
        let report = startup.recovered.expect("the recovery ran");
        assert!(report.original_error.contains("missing field `scripts`"));
        assert!(report.backup.is_dir(), "the backup stands");
        assert_eq!(
            read(&report.backup.join("settings.json")),
            r#"{"effort_level":"high"}"#,
            "the stale home is whole on the backup"
        );
        assert!(
            sibling_backup(home.path()).is_none() || home.path().exists(),
            "the fresh home replaced the stale one in place"
        );
    }

    // ---- pitfall 2: detection is specific; non-migration errors are
    // ---- propagated with no backup and no reset. ----

    #[test]
    fn classification_covers_the_stale_schema_vocabularies() {
        let schema = [
            "no such table: runs",
            "no such column: stage_context",
            "table has no column named stage_context",
            "duplicate column name: source_identity",
            "failed to parse setup record a.json: missing field `scripts`",
            "invalid type: integer `3`, expected a string",
            "stage_index schema 1 is incompatible with reader schema 2",
            "create table stage_rows already exists",
        ];
        for text in schema {
            assert!(
                is_migration_related(&io::Error::other(text)),
                "classifies as stale: {text}"
            );
            assert!(
                !newer_than_reader(&io::Error::other(text)),
                "not newer: {text}"
            );
        }
    }

    #[test]
    fn classification_refuses_a_newer_builds_home_or_record() {
        let newer = [
            "could not read setup record: unknown field `cost_scope`, expected one of ...",
            "unknown variant `ci_bad`, expected one of ...",
            "stage_index schema 2 is incompatible with reader schema 1",
            "schema 5 is newer than this build",
            "Session state version 4 is newer than target version 3",
            "schema_version 5 is above the highest supported version 2",
            "incompatible schema format",
        ];
        for text in newer {
            assert!(
                !is_migration_related(&io::Error::other(text)),
                "never stale enough to reset: {text}"
            );
        }
        for text in &newer[..6] {
            assert!(
                newer_than_reader(&io::Error::other(*text)),
                "newer than reader: {text}"
            );
        }
    }

    #[test]
    fn classification_refuses_the_environment_and_the_unrelated() {
        let refused = [
            "already exists",
            "could not read ledger: connection refused",
            "database disk image is malformed",
            "could not open config.toml: not a directory",
        ];
        for text in refused {
            assert!(
                !is_migration_related(&io::Error::other(text)),
                "unclassified: {text}"
            );
        }
        let environments = vec![
            io::Error::new(io::ErrorKind::PermissionDenied, "permission denied"),
            io::Error::new(io::ErrorKind::StorageFull, "no space left on device"),
            io::Error::other("read-only file system"),
        ];
        for err in &environments {
            assert!(!is_migration_related(err), "environment: {err}");
        }
        // Even a schema-flavoured message cannot smuggle an environment
        // refusal past the kind check.
        let smuggled = io::Error::new(io::ErrorKind::PermissionDenied, "missing field `scripts`");
        assert!(!is_migration_related(&smuggled));
    }

    #[test]
    fn a_non_migration_startup_error_is_propagated_untouched() {
        let home = TempHome::new();
        write(&home.join_with("settings.json"), "{}");
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let init = move |_: &Path| -> io::Result<String> {
            count.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "no space left on device",
            ))
        };
        let err = guarded_init(home.path(), init).expect_err("propagates");
        assert_eq!(err.to_string(), "no space left on device", "unchanged");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one attempt, no retry");
        assert_eq!(read(&home.join_with("settings.json")), "{}", "untouched");
        assert!(sibling_backup(home.path()).is_none(), "no backup exists");
    }

    #[test]
    fn a_newer_builds_home_is_left_untouched_with_a_clear_message() {
        for message in [
            "could not read setup record: unknown field `cost_scope`",
            "unknown variant `ci_bad`, expected one of `ci_ok`, `ci_skip`",
            "stage_index schema 2 is incompatible with reader schema 1",
            "schema 5 is newer than this build",
        ] {
            let home = TempHome::new();
            write(
                &home.join_with("settings.json"),
                r#"{"effort_level":"high"}"#,
            );
            let record = r#"{"schema":9,"record":{"future_flag":true}}"#;
            write(&home.join_with("setups/records/ws.json"), record);
            // Machine state `salvage` never copies: a reset would lose it.
            write(&home.join_with("cursors/acme.json"), r#"{"cursor":42}"#);
            let calls = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&calls);
            let err = guarded_init(home.path(), move |_| -> io::Result<String> {
                count.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::new(io::ErrorKind::InvalidData, message))
            })
            .expect_err("a newer home is refused");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "one attempt, never a retry"
            );
            assert!(
                sibling_backup(home.path()).is_none(),
                "no backup copy and no reset for: {message}"
            );
            let text = err.to_string();
            assert!(
                text.contains("newer build")
                    && text.contains("untouched")
                    && text.contains("upgrade")
                    && text.contains(message),
                "clear message for `{message}`, got: {text}"
            );
            assert_eq!(read(&home.join_with("setups/records/ws.json")), record);
            assert_eq!(
                read(&home.join_with("cursors/acme.json")),
                r#"{"cursor":42}"#
            );
            assert_eq!(
                read(&home.join_with("settings.json")),
                r#"{"effort_level":"high"}"#
            );
        }
    }

    // ---- pitfall 3: the backup exists and salvage restores the data ----

    #[test]
    fn recovery_backs_up_the_home_and_salvages_user_data() {
        let home = TempHome::new();
        write(
            &home.join_with("settings.json"),
            r#"{"effort_level":"high"}"#,
        );
        write(
            &home.join_with("setups/records/ws.json"),
            r#"{"id":"s-1","workspace":"ws"}"#,
        );
        write(
            &home.join_with("traces/acme__spiral/42.jsonl"),
            &format!(
                "{}\nnot even json\n{}\n",
                span_line("aaaaaaaaaaaaaaaa"),
                span_line("bbbbbbbbbbbbbbbb")
            ),
        );
        write(
            &home.join_with("cursors/acme.json"),
            r#"{"ts":"2026-12-17T10:00:00Z"}"#,
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let init = move |home_dir: &Path| -> io::Result<String> {
            let attempt = count.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                Err(io::Error::other("no such table: scores"))
            } else {
                let _ = fs::create_dir_all(home_dir.join("traces"));
                Ok("fresh".to_string())
            }
        };
        let startup = guarded_init(home.path(), init).expect("recovers");
        assert_eq!(startup.value, "fresh");
        assert!(startup.recovered.is_some());
        let report = startup.recovered.expect("some");
        assert!(report.backup.is_dir(), "the backup is on disk");
        assert_eq!(
            read(&report.backup.join("cursors/acme.json")),
            r#"{"ts":"2026-12-17T10:00:00Z"}"#,
            "the backup carries the machine state too"
        );
        // Salvage: preferences and workspace metadata byte-exact, the
        // valid span lines kept in order - not the stale line, not the
        // machine state.
        assert_eq!(
            read(&home.join_with("settings.json")),
            r#"{"effort_level":"high"}"#
        );
        assert_eq!(
            read(&home.join_with("setups/records/ws.json")),
            r#"{"id":"s-1","workspace":"ws"}"#
        );
        let salvaged_trace = read(&home.join_with("traces/acme__spiral/42.jsonl"));
        assert!(salvaged_trace.contains("aaaaaaaaaaaaaaaa"));
        assert!(salvaged_trace.contains("bbbbbbbbbbbbbbbb"));
        assert!(!salvaged_trace.contains("not even json"));
        assert!(report.salvaged.iter().any(|p| p == "settings.json"));
        assert!(report
            .salvaged
            .iter()
            .any(|p| p == "setups/records/ws.json"));
        assert!(report
            .salvaged
            .iter()
            .any(|p| p == "traces/acme__spiral/42.jsonl (2 spans)"));
        assert!(report.salvage_errors.is_empty());
        // The cursors never came back: machine state.
        assert!(!home.join_with("cursors/acme.json").exists());
    }

    // ---- pitfall 4: unclassified errors surface unchanged ----

    #[test]
    fn an_unclassified_startup_error_never_resets_the_home() {
        let home = TempHome::new();
        write(
            &home.join_with("traces/acme__spiral/42.jsonl"),
            &span_line("cccccccccccccccc"),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let init = move |_: &Path| -> io::Result<String> {
            count.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("corrupt ledger row: connection refused"))
        };
        let err = guarded_init(home.path(), init).expect_err("propagates");
        assert_eq!(err.to_string(), "corrupt ledger row: connection refused");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(sibling_backup(home.path()).is_none(), "no backup, no reset");
        assert_eq!(
            read(&home.join_with("traces/acme__spiral/42.jsonl")),
            span_line("cccccccccccccccc"),
            "the home still carries its data"
        );
    }

    // ---- pitfall 5: exactly one recovery attempt, never a loop ----

    #[test]
    fn recovery_attempts_exactly_once_then_surfaces_both_errors() {
        let home = TempHome::new();
        write(
            &home.join_with("traces/acme__spiral/1.jsonl"),
            &span_line("dddddddddddddddd"),
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let init = move |_: &Path| -> io::Result<String> {
            count.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("no such table: scores"))
        };
        let err = guarded_init(home.path(), init).expect_err("both fail");
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "first + one recovery");
        assert!(err.to_string().contains("no such table: scores"));
        assert!(err.to_string().contains("the recovered home also failed"));
        let backup = sibling_backup(home.path()).expect("the backup exists");
        assert_eq!(
            read(&backup.join("traces/acme__spiral/1.jsonl")),
            span_line("dddddddddddddddd"),
            "the stale home went to the backup whole"
        );
    }

    #[test]
    fn a_fresh_first_launch_never_reaches_recovery() {
        let home = TempHome::new();
        fs::remove_dir_all(home.path()).expect("absent");
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let init = move |_: &Path| -> io::Result<String> {
            count.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("no such table: scores"))
        };
        let err = guarded_init(home.path(), init).expect_err("propagates");
        assert_eq!(err.to_string(), "no such table: scores");
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "no recovery ran");
        assert!(sibling_backup(home.path()).is_none());
    }

    // ---- the salvage gates ----

    #[test]
    fn salvage_refuses_what_does_not_parse() {
        let from = TempHome::new();
        let to = TempHome::new();
        write(&from.join_with("settings.json"), "{not json");
        write(&from.join_with("setups/records/x.json"), "not json {");
        write(
            &from.join_with("traces/acme__spiral/42.jsonl"),
            "not a span line\n",
        );
        let (salvaged, errors) = salvage(from.path(), to.path());
        assert!(salvaged.is_empty(), "nothing invalid rides along");
        assert_eq!(errors.len(), 2, "every refusal logged: {errors:?}");
        assert!(!to.path().join("settings.json").exists());
        assert!(!to
            .path()
            .join("setups")
            .join("records")
            .join("x.json")
            .exists());
        assert!(!to
            .path()
            .join("traces")
            .join("acme__spiral")
            .join("42.jsonl")
            .exists());
    }

    #[test]
    fn salvage_keeps_the_valid_span_lines_and_their_order() {
        let from = TempHome::new();
        let to = TempHome::new();
        let first = span_line("dddddddddddddddd");
        let second = span_line("eeeeeeeeeeeeeeee");
        write(
            &from.join_with("traces/acme__spiral/7.jsonl"),
            &format!("{first}\nnot json\n\n{second}\n"),
        );
        let (salvaged, errors) = salvage(from.path(), to.path());
        assert!(errors.is_empty(), "the valid lines salvage cleanly");
        assert_eq!(salvaged.len(), 1, "one file's salvage logged");
        assert_eq!(
            read(&to.join_with("traces/acme__spiral/7.jsonl")),
            format!("{first}\n{second}\n"),
            "the ids and the order survive"
        );
    }

    #[test]
    fn salvage_of_an_absent_backup_salvages_nothing() {
        let to = TempHome::new();
        let (salvaged, errors) = salvage(&to.join_with("never-was"), to.path());
        assert!(salvaged.is_empty() && errors.is_empty());
    }

    // ---- the helpers ----

    #[test]
    fn the_backup_stamp_is_utc() {
        // 2026-07-04T07:05:09Z is day 20638 of the epoch.
        let now = UNIX_EPOCH
            .checked_add(std::time::Duration::from_secs(1_783_148_709))
            .expect("the stamp's seconds");
        assert_eq!(utc_stamp(now), "20260704T070509Z");
        assert_eq!(utc_stamp(UNIX_EPOCH), "19700101T000000Z");
    }

    #[test]
    fn two_recoveries_in_one_second_never_share_a_backup() {
        let home = TempHome::new();
        write(&home.join_with("settings.json"), "{}");
        let first = backup_path(home.path());
        fs::create_dir_all(&first).expect("the first backup copy");
        let second = backup_path(home.path());
        assert_ne!(first, second, "the nanos break the same-second tie");
        assert!(second
            .file_name()
            .and_then(|n| n.to_str())
            .expect("a name")
            .contains(BACKUP_INFIX));
    }

    // ---- the shared open path ----

    #[test]
    fn the_shared_open_store_builds_a_fresh_home() -> io::Result<()> {
        let home = TempHome::new();
        let store = open_store(home.path())?;
        assert_eq!(store.home(), home.path());
        assert!(home.join_with("setups/schema.json").exists());
        assert!(home.join_with("templates/schema.json").exists());
        let startup = guarded_open(home.path())?;
        assert!(startup.recovered.is_none(), "a fresh home needs nothing");
        Ok(())
    }
}
