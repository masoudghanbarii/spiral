//! `spiral batch` — the batch job orchestration surface (issue #264):
//! submit a batch of work items, poll its status, and export every
//! task's final state as JSONL. The orchestrator (`spiral_core::batch`)
//! owns all task state — this edge only serializes it into the spiral
//! home's `batch/` directory and answers the verbs; the executor that
//! consumes the orchestrator's dispatch/kill actions calls
//! [`spiral_core::batch::BatchOrchestrator::complete_task`] /
//! [`fail_task`]/[`record_pr`] back through the same store.
//!
//! Exits 0 on success, 1 on I/O, 2 on usage or validation failures
//! (an unknown batch id is the validation class).

use serde_json::{json, Value};
use spiral_core::batch::{submit_batch, BatchConfig, BatchOrchestrator, WorkItem};
use spiral_store::trace::spiral_home;
use std::path::{Path, PathBuf};

/// The `spiral batch` usage, printed on a bare or mistyped verb.
const BATCH_USAGE: &str = "usage: spiral batch submit (--items <ref1,ref2,...> | --file <items.json>)\n           [--concurrency <n>] [--timeout-secs <s>] [--retry-limit <n>]\n           [--max-prs-per-repo <n>] [--window-secs <s>] [--batch-id <id>]\n           [--worktree-root <dir>] [--home <dir>]\n       spiral batch status <batch-id> [--now <unix-seconds>] [--home <dir>]\n       spiral batch export <batch-id> [--now <unix-seconds>] [--home <dir>]\n\nthe batch job orchestrator (issue #264): submit submits a list of work\nitems (owner/repo#n references, or a JSON file of reference strings\nand/or {\"id\",\"repo\"} descriptors) as one batch and queues every task;\nstatus prints the batch's counts and per-task states as one JSON line;\nexport prints the bulk result export as one JSON object per line\n(status, duration, retry count, failure reason). The orchestrator is\nthe single source of truth for batch task state: the concurrency limit\ngates dispatch, every attempt provisions a fresh worktree, timeouts\nkill the agent process, and a repository that reached its PR cap is\ndispatched around. The state lives in the spiral home's batch/\ndirectory (--home redirects it). Exits 0 on success, 1 on I/O, 2 on\nusage or validation failures\n";

/// The failure classes every verb maps to an exit code.
pub enum BatchFailure {
    /// The caller spelled something wrong: usage/validation (exit 2).
    Usage(String),
    /// The environment failed (files, permissions): I/O (exit 1).
    Io(String),
}

impl BatchFailure {
    /// The exit code the class answers with.
    pub fn exit(&self) -> i32 {
        match self {
            BatchFailure::Usage(_) => 2,
            BatchFailure::Io(_) => 1,
        }
    }
}

/// The dispatch: `spiral batch <verb> ...`.
pub fn run(argv: &[String]) -> i32 {
    match argv.first().map(String::as_str) {
        Some("submit") => submit_cmd(&argv[1..]),
        Some("status") => status_cmd(&argv[1..]),
        Some("export") => export_cmd(&argv[1..]),
        _ => {
            eprint!("{BATCH_USAGE}");
            2
        }
    }
}

/// Pull `--flag <value>` out of argv.
fn take_flag(argv: &[String], flag: &str) -> Option<String> {
    argv.iter()
        .position(|a| a == flag)
        .and_then(|i| argv.get(i + 1).cloned())
}

/// The positional (non-flag) arguments. Every batch flag consumes one
/// value, so a `--x v` pair skips cleanly.
fn positional(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        if argv[i].starts_with("--") && i + 1 < argv.len() {
            i += 2;
        } else {
            out.push(argv[i].clone());
            i += 1;
        }
    }
    out
}

fn parse_u64(argv: &[String], flag: &str) -> Result<Option<u64>, String> {
    match take_flag(argv, flag) {
        None => Ok(None),
        Some(text) => text
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("{flag} must be a non-negative integer, not {text:?}")),
    }
}

fn parse_usize(argv: &[String], flag: &str) -> Result<Option<usize>, String> {
    match take_flag(argv, flag) {
        None => Ok(None),
        Some(text) => text
            .parse::<usize>()
            .map(Some)
            .map_err(|_| format!("{flag} must be a non-negative integer, not {text:?}")),
    }
}

/// The home from `--home` or the standard spiral home.
pub fn home_of(argv: &[String]) -> PathBuf {
    match take_flag(argv, "--home") {
        Some(dir) => PathBuf::from(dir),
        None => spiral_home(),
    }
}

/// The clock, in unix seconds. Tests (and a replayed schedule) pin it
/// with `--now`.
fn now_of(argv: &[String]) -> Result<u64, String> {
    match parse_u64(argv, "--now")? {
        Some(secs) => Ok(secs),
        None => Ok(unix_now()),
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// The batch directory of the spiral home.
pub fn store_dir(home: &Path) -> PathBuf {
    home.join("batch")
}

/// The state file of one batch id (path-safe: [`check_batch_id`]).
fn batch_path(home: &Path, batch_id: &str) -> PathBuf {
    store_dir(home).join(format!("{batch_id}.json"))
}

/// A batch id the file system can hold without escaping the store.
pub fn check_batch_id(batch_id: &str) -> Result<(), String> {
    if batch_id.trim().is_empty() {
        return Err("batch_id must not be empty".into());
    }
    if !batch_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "batch_id {batch_id:?} may only hold letters, digits, '.', '_' and '-'"
        ));
    }
    Ok(())
}

/// Persist the orchestrator's state (atomic: write the temp, rename).
pub fn save(home: &Path, orchestrator: &BatchOrchestrator) -> Result<(), String> {
    let dir = store_dir(home);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let final_path = batch_path(home, &orchestrator.batch_id);
    let temp_path = final_path.with_extension("tmp");
    let body = serde_json::to_string_pretty(orchestrator)
        .map_err(|e| format!("cannot serialize the batch: {e}"))?;
    std::fs::write(&temp_path, body)
        .map_err(|e| format!("cannot write {}: {e}", temp_path.display()))?;
    std::fs::rename(&temp_path, &final_path)
        .map_err(|e| format!("cannot rename {}: {e}", final_path.display()))
}

/// Load one batch's state; `Ok(None)` when the id is unknown.
pub fn load(home: &Path, batch_id: &str) -> Result<Option<BatchOrchestrator>, String> {
    check_batch_id(batch_id)?;
    let path = batch_path(home, batch_id);
    let body = match std::fs::read_to_string(&path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    serde_json::from_str(&body)
        .map(Some)
        .map_err(|e| format!("cannot parse {}: {e}", path.display()))
}

/// A new batch id from the wall clock: `batch-<unix>`.
fn fresh_batch_id() -> String {
    format!("batch-{}", unix_now())
}

/// The default worktree root, co-located with the batch state so
/// cleanup is one directory.
fn default_worktree_root(home: &Path) -> String {
    store_dir(home)
        .join("worktrees")
        .to_string_lossy()
        .into_owned()
}

/// Submit against a free id: the shared uniqueness check.
fn submit_fresh(
    batch_id: String,
    items: Vec<WorkItem>,
    config: BatchConfig,
    worktree_root: String,
    home: &Path,
) -> Result<BatchOrchestrator, BatchFailure> {
    check_batch_id(&batch_id).map_err(BatchFailure::Usage)?;
    if load(home, &batch_id).map_err(BatchFailure::Io)?.is_some() {
        return Err(BatchFailure::Usage(format!(
            "batch id {batch_id:?} is already held — pick another"
        )));
    }
    submit_batch(&batch_id, items, config, &worktree_root).map_err(BatchFailure::Usage)
}

/// The work items `--items` (a comma-separated reference list) or
/// `--file` (a JSON array of reference strings and/or
/// `{"id","repo"}` descriptors) name.
fn items_of(argv: &[String]) -> Result<Vec<WorkItem>, String> {
    if let Some(file) = take_flag(argv, "--file") {
        return items_of_json(
            &std::fs::read_to_string(&file)
                .map_err(|e| format!("cannot read the items file {file:?}: {e}"))?,
        );
    }
    let Some(csv) = take_flag(argv, "--items") else {
        return Err(
            "name the work items with --items <ref1,ref2,...> or --file <items.json>".into(),
        );
    };
    items_of_csv(&csv)
}

fn items_of_csv(csv: &str) -> Result<Vec<WorkItem>, String> {
    csv.split(',')
        .map(|reference| {
            WorkItem::from_reference(reference)
                .ok_or_else(|| format!("{reference:?} is not an owner/repo#n reference"))
        })
        .collect()
}

fn items_of_json(text: &str) -> Result<Vec<WorkItem>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("the items list is not JSON: {e}"))?;
    let Some(list) = value.as_array() else {
        return Err("the items list must be one JSON array".into());
    };
    list.iter()
        .map(|entry| match entry {
            Value::String(reference) => WorkItem::from_reference(reference)
                .ok_or_else(|| format!("{reference:?} is not an owner/repo#n reference")),
            Value::Object(fields) => {
                let id = fields
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or("an item object carries an \"id\"")?;
                let repo = fields
                    .get("repo")
                    .and_then(Value::as_str)
                    .ok_or("an item object carries a \"repo\"")?;
                Ok(WorkItem::descriptor(id, repo))
            }
            other => Err(format!("an item is a string or object, not {other:?}")),
        })
        .collect()
}

/// The config the flags carve out of [`BatchConfig::defaults`].
fn config_of(argv: &[String]) -> Result<BatchConfig, String> {
    let mut config = BatchConfig::defaults();
    if let Some(v) = parse_usize(argv, "--concurrency")? {
        config.concurrency = v;
    }
    if let Some(v) = parse_u64(argv, "--timeout-secs")? {
        config.timeout_secs = v;
    }
    if let Some(v) = parse_u64(argv, "--retry-limit")? {
        u32::try_from(v)
            .map(|v| config.retry_limit = v)
            .map_err(|_| "--retry-limit must fit a u32")?;
    }
    if let Some(v) = parse_usize(argv, "--max-prs-per-repo")? {
        config.max_prs_per_repo = v;
    }
    if let Some(v) = parse_u64(argv, "--window-secs")? {
        config.rate_window_secs = v;
    }
    Ok(config)
}

fn submit_cmd(argv: &[String]) -> i32 {
    let home = home_of(argv);
    let outcome = (|| -> Result<BatchOrchestrator, BatchFailure> {
        let items = items_of(argv).map_err(BatchFailure::Usage)?;
        let config = config_of(argv).map_err(BatchFailure::Usage)?;
        let batch_id = take_flag(argv, "--batch-id").unwrap_or_else(fresh_batch_id);
        let worktree_root =
            take_flag(argv, "--worktree-root").unwrap_or_else(|| default_worktree_root(&home));
        submit_fresh(batch_id, items, config, worktree_root, &home)
    })();
    match outcome {
        Ok(orchestrator) => {
            if let Err(e) = save(&home, &orchestrator) {
                eprintln!("spiral batch: {e}");
                return 1;
            }
            let counts = orchestrator.counts();
            println!(
                "{}",
                json!({
                    "ok": true,
                    "batch_id": orchestrator.batch_id,
                    "tasks": counts.total,
                    "queued": counts.queued,
                })
            );
            0
        }
        Err(failure) => {
            let exit = failure.exit();
            eprintln!(
                "spiral batch: {}",
                match &failure {
                    BatchFailure::Usage(message) | BatchFailure::Io(message) => message,
                }
            );
            exit
        }
    }
}

/// The shared read path of status/export: load, refuse an unknown id,
/// run the printer.
fn answer_read<F>(home: &Path, batch_id: &str, print: F) -> i32
where
    F: FnOnce(&BatchOrchestrator) -> i32,
{
    match load(home, batch_id) {
        Ok(Some(orchestrator)) => print(&orchestrator),
        Ok(None) => {
            eprintln!(
                "spiral batch: no batch of id {batch_id:?} under {}",
                home.display()
            );
            2
        }
        Err(e) => {
            eprintln!("spiral batch: {e}");
            1
        }
    }
}

fn status_cmd(argv: &[String]) -> i32 {
    let args = positional(argv);
    if args.len() != 1 {
        eprint!("{BATCH_USAGE}");
        return 2;
    }
    let now = match now_of(argv) {
        Ok(now) => now,
        Err(e) => {
            eprintln!("spiral batch: {e}");
            return 2;
        }
    };
    answer_read(&home_of(argv), &args[0], |orchestrator| {
        println!("{}", orchestrator.status(now));
        0
    })
}

fn export_cmd(argv: &[String]) -> i32 {
    let args = positional(argv);
    if args.len() != 1 {
        eprint!("{BATCH_USAGE}");
        return 2;
    }
    let now = match now_of(argv) {
        Ok(now) => now,
        Err(e) => {
            eprintln!("spiral batch: {e}");
            return 2;
        }
    };
    answer_read(&home_of(argv), &args[0], |orchestrator| {
        println!("{}", orchestrator.export_jsonl(now));
        0
    })
}

/// The batch a `POST /api/batch` body names: the same validation the
/// CLI's submit walks, from JSON fields instead of flags.
pub fn orchestrator_of_fields(
    fields: &serde_json::Map<String, Value>,
    home: &Path,
) -> Result<BatchOrchestrator, BatchFailure> {
    let string_field = |name: &str| -> Result<Option<String>, BatchFailure> {
        match fields.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(other) => Err(BatchFailure::Usage(format!(
                "{name} must be a string, not {other:?}"
            ))),
        }
    };

    let items: Vec<WorkItem> = match fields.get("items") {
        Some(Value::String(csv)) => items_of_csv(csv).map_err(BatchFailure::Usage)?,
        Some(Value::Array(entries)) => items_of_json(&Value::Array(entries.clone()).to_string())
            .map_err(BatchFailure::Usage)?,
        Some(other) => {
            return Err(BatchFailure::Usage(format!(
                "items must be a comma-separated string or an array, not {other:?}"
            )))
        }
        None => {
            return Err(BatchFailure::Usage(
                "the body names the work items with \"items\"".into(),
            ))
        }
    };
    let config = config_of_fields(fields)?;
    let batch_id = string_field("batch_id")?.unwrap_or_else(fresh_batch_id);
    let worktree_root =
        string_field("worktree_root")?.unwrap_or_else(|| default_worktree_root(home));
    submit_fresh(batch_id, items, config, worktree_root, home)
}

/// The config the POST body's numeric fields carve out.
fn config_of_fields(fields: &serde_json::Map<String, Value>) -> Result<BatchConfig, BatchFailure> {
    let number = |name: &str| -> Result<Option<u64>, BatchFailure> {
        match fields.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => Ok(Some(n.as_u64().ok_or_else(|| {
                BatchFailure::Usage(format!("{name} must be a non-negative integer"))
            })?)),
            Some(other) => Err(BatchFailure::Usage(format!(
                "{name} is a number, not {other:?}"
            ))),
        }
    };
    let mut config = BatchConfig::defaults();
    if let Some(v) = number("concurrency")? {
        config.concurrency = usize::try_from(v)
            .map_err(|_| BatchFailure::Usage("concurrency overflows the platform".into()))?;
    }
    if let Some(v) = number("timeout_secs")? {
        config.timeout_secs = v;
    }
    if let Some(v) = number("retry_limit")? {
        config.retry_limit = u32::try_from(v)
            .map_err(|_| BatchFailure::Usage("retry_limit must fit a u32".into()))?;
    }
    if let Some(v) = number("max_prs_per_repo")? {
        config.max_prs_per_repo = usize::try_from(v)
            .map_err(|_| BatchFailure::Usage("max_prs_per_repo overflows the platform".into()))?;
    }
    if let Some(v) = number("window_secs")? {
        config.rate_window_secs = v;
    }
    Ok(config)
}
