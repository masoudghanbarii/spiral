//! spiral_store::stage_index — the stage-context schema of the trace
//! store and its migration (issue #103).
//!
//! The stage-context association is a first-class artifact of the store
//! home: the `stage_index/` directory with a `schema.json` declaring the
//! schema (the column set and the index it backs) and one index file per
//! pipeline stage — every run that touched that stage, ordered like the
//! stage query reads it (first touch descending, row-id tiebreaker) and
//! carrying the run's context (`status`, `touches`, predecessor chain).
//!
//! The migration has both paths, and the contract is exactly the known
//! pitfall the issue names — **no orphaned schema on rollback**:
//!
//!   - [`migrate_up`] creates the directory (owner-only, ADR-0001 D12),
//!     writes `schema.json` and builds every per-stage index file from
//!     the store; idempotent — a second call rebuilds in place.
//!   - [`migrate_down`] removes the whole artifact — schema and every
//!     index file — and is idempotent (`Ok(false)` when absent).
//!
//! The live query path (`stage_store::stage_history`) always scans the
//! authoritative traces, so the index exists as a materialized view for
//! inspection and stays correct after `spiral ingest` refreshes it (the
//! pass rebuilds it only when present: a down migration must stay down).

use crate::stage_history::scan_rows;
use crate::trace::TraceStore;
use serde_json::json;
use spiral_core::span::Stage;
use spiral_core::stage_history::{fill_chains, run_chains, stage_rows, CHAIN_DEPTH};
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// The schema of the stage-context artifact; a reader of a future schema
/// refuses (and the down/up cycle rebuilds it).
pub const STAGE_INDEX_SCHEMA: u64 = 1;

/// The artifact directory under the store home.
pub const DIR: &str = "stage_index";

/// The schema declaration inside the artifact.
const SCHEMA_FILE: &str = "schema.json";

/// Every pipeline stage, in board order — one index file per stage.
const STAGES: [Stage; 9] = [
    Stage::Intake,
    Stage::Plan,
    Stage::Build,
    Stage::Verify,
    Stage::Merge,
    Stage::Release,
    Stage::Deploy,
    Stage::Run,
    Stage::Improve,
];

/// The lowercase name of a stage (its serialisation).
fn stage_name(stage: Stage) -> String {
    serde_json::to_value(stage)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Whether the artifact is present (the migration's up ran and the down
/// did not run after it).
pub fn present(store_home: &Path) -> bool {
    store_home.join(DIR).is_dir()
}

/// What one `migrate_up` wrote, in counts for callers to print.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpReport {
    /// The artifact already existed (the call rebuilt in place).
    pub refreshed: bool,
    /// Index files written (one per pipeline stage).
    pub index_files: usize,
    /// Stage rows written across all indexes.
    pub rows: usize,
}

/// The up migration (issue #103): create `stage_index/` with its
/// `schema.json` and one index file per stage, built from the store.
/// Owner-only files and directories (ADR-0001 D12). Idempotent: an
/// existing artifact is rebuilt in place.
pub fn migrate_up(store: &TraceStore) -> io::Result<UpReport> {
    let home = store.home();
    let dir = home.join(DIR);
    create_dir_0700(&dir)?;
    let refreshed = fs::read_to_string(dir.join(SCHEMA_FILE)).is_ok();
    let schema = json!({
        "schema": STAGE_INDEX_SCHEMA,
        "artifact": "stage_index",
        "column": "stage_context",
        "columns": ["item", "run", "stage", "first_ts", "last_ts", "touches",
                    "status", "last_kind", "id", "chain", "chain_truncated"],
        "indexes": ["by_stage"],
        "order": "first_ts desc, id desc",
        "source": "traces",
    });
    write_0600(&dir.join(SCHEMA_FILE), schema.to_string().as_bytes())?;
    let (rows, _) = scan_rows(store)?;
    let chains = run_chains(&rows);
    let mut index_files = 0usize;
    let mut total_rows = 0usize;
    for stage in STAGES {
        let mut entries = stage_rows(&rows, stage, None, None);
        fill_chains(&mut entries, &chains, CHAIN_DEPTH);
        total_rows += entries.len();
        let mut out = String::new();
        for entry in entries {
            out.push_str(
                serde_json::to_string(&entry)
                    .expect("stage row serialisation is infallible")
                    .as_str(),
            );
            out.push('\n');
        }
        let name = stage_name(stage);
        write_0600(&dir.join(format!("{name}.jsonl")), out.as_bytes())?;
        index_files += 1;
    }
    Ok(UpReport {
        refreshed,
        index_files,
        rows: total_rows,
    })
}

/// The down migration (issue #103): remove the stage-context artifact —
/// the schema declaration and every index file that references it, the
/// whole directory. Returns whether the artifact existed; idempotent, so
/// a second call is `Ok(false)` and there are no orphaned artifacts.
pub fn migrate_down(store_home: &Path) -> io::Result<bool> {
    match fs::remove_dir_all(store_home.join(DIR)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Create `dir` (and its parents) as `0700` (ADR-0001 D12), leaving an
/// already-existing one's mode to its owner.
fn create_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Write one artifact file, owner-only (ADR-0001 D12: files 0600).
fn write_0600(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    Ok(())
}
