//! spiral_store::migrate — applying issue #106's migrations to a trace
//! store. The pure line passes live in `spiral_core::migrate`; this
//! module walks the store's JSONL files, rewrites the ones the pass
//! changed, and reports what happened, so a rollback can be a fact
//! about data, not just code (issue #106's data-repair pitfall).
//!
//! Rules (the store's own, ADR-0001 D4/D12): every file is rewritten
//! atomically (temporary file, then rename), the temporary file is
//! created `0600` and no existing mode is loosened; lines that are not
//! schema spans are never rewritten (the readers already count them);
//! blank lines are preserved verbatim; span ids never change — a
//! migrated line keeps its identity, so re-ingest after a migration
//! still dedupes to exactly one span. A pass is idempotent: a second
//! run over migrated data reports `changed: 0`.
//!
//! The walk covers `traces/**` — the per-item files and the `_fleet`
//! days; cursors and every other subtree are not spans and are left
//! alone.

use spiral_core::migrate::{backfill_line, strip_line, LineMigration, MigrationReport};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The forward migration over the whole store (issue #106): every span
/// without a `source_identity` is backfilled with `"unknown"`. Idempotent.
pub fn forward(home: &Path) -> io::Result<MigrationReport> {
    apply(home, "forward", backfill_line)
}

/// The reverse migration over the whole store (issue #106, the
/// data-repair rollback): the five issue-#106 fields are stripped
/// wherever present, and every rewritten line is proven to still be a
/// schema span (the rewrite goes through the parse → strip →
/// serialise path, and the original parse already failed closed).
/// Idempotent.
pub fn reverse(home: &Path) -> io::Result<MigrationReport> {
    apply(home, "reverse", strip_line)
}

fn apply(home: &Path, mode: &str, pass: fn(&str) -> LineMigration) -> io::Result<MigrationReport> {
    let mut report = MigrationReport {
        mode: mode.to_string(),
        ..MigrationReport::default()
    };
    for path in span_files(home) {
        report.files += 1;
        match rewrite_file(&path, pass) {
            Ok((spans, changed, parse_errors)) => {
                report.spans += spans;
                report.changed += changed;
                report.parse_errors += parse_errors;
            }
            Err(e) => report.errors.push(format!("{}: {e}", path.display())),
        }
    }
    Ok(report)
}

/// Every JSONL span file under `traces/`, depth-first in sorted order,
/// so a report is reproducible. Nothing else (cursors, the home itself)
/// is a span file.
fn span_files(home: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect(&home.join("traces"), &mut files);
    files.sort();
    files
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return, // no traces yet: nothing to migrate
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            out.push(path);
        }
    }
}

/// One file through a migration pass: returns `(spans, changed,
/// parse_errors)` and rewrites the file only when the pass changed a
/// line. The rewrite is the store's contract: `0600` file, write the
/// full new content to `<path>.migrate-<stamp>` beside it, rename over
/// the original (a crash never truncates a store file mid-write),
/// directory mode untouched (already `0700` from the store).
fn rewrite_file(path: &Path, pass: fn(&str) -> LineMigration) -> io::Result<(usize, usize, usize)> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((0, 0, 0)),
        Err(e) => return Err(e),
    };
    let mut spans = 0usize;
    let mut changed = 0usize;
    let mut parse_errors = 0usize;
    let mut rewritten = String::new();
    let mut any_change = false;
    for line in content.lines() {
        if line.is_empty() {
            continue; // the store never wrote one; a stray blank is a no-op
        }
        match pass(line) {
            LineMigration::Unchanged => {
                spans += 1;
                rewritten.push_str(line);
                rewritten.push('\n');
            }
            LineMigration::Rewritten(new_line) => {
                spans += 1;
                changed += 1;
                any_change = true;
                rewritten.push_str(&new_line);
                rewritten.push('\n');
            }
            LineMigration::Skipped => {
                parse_errors += 1;
                rewritten.push_str(line);
                rewritten.push('\n');
            }
        }
    }
    if !any_change {
        return Ok((spans, changed, parse_errors));
    }
    // The migration stamp keeps two concurrent passes of the same mode
    // from sharing a temporary name; the rename is the commit point.
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(
        "{}.migrate-{stamp}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("trace")
    ));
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
        file.write_all(rewritten.as_bytes())?;
        file.flush()?;
    }
    fs::rename(&temp, path)?;
    Ok((spans, changed, parse_errors))
}
