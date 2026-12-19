//! spiral_store::trigger_state — the durable half of the trigger engine
//! (issue #131): the `triggers/` artifact of the store home, holding the
//! user-defined trigger rules, the merge handoff pointers, the stage
//! tables, the dispatch tables with their per-stage-key indexes, and the
//! event pass that folds ingested spans into them.
//!
//! File layout under the store home (`$SPIRAL_HOME`):
//!
//! ```text
//! triggers/
//!   schema.json                 the artifact's schema declaration
//!   rules.jsonl                 one TriggerRule per line (the rules table)
//!   cursors.json                the event pass's per-item positions
//!   handoff/<owner>__<repo>/<issue>.json    the current handoff pointer
//!                               per item — written atomically (temp +
//!                               rename), so a pointer update is
//!                               all-or-nothing (issue #131's pitfall 1)
//!   stages/<owner>__<repo>/<issue>.json     the current stage per item,
//!   stages/_by_stage/<stage>.jsonl          and which items sit on a stage
//!   stage_transitions/<owner>__<repo>/<issue>.jsonl   the append-only
//!                               transition history per item,
//!   stage_transitions/_by_stage/<stage>.jsonl         its stage-key index
//!   dispatches/<owner>__<repo>/<issue>.jsonl  the trigger dispatches per
//!                               item, dispatches.jsonl the whole-fleet
//!                               audit line, and
//!   dispatches/_by_stage/<stage>.jsonl        the per-stage-key index
//! ```
//!
//! Both table lookups are indexed (issue #131's pitfall 3): by
//! work-item identifier is one file open, by stage key is one index
//! file's linear read — never a scan of all dispatches (the regression
//! test proves it on a 10,000-record dataset).
//!
//! The migration has both paths, and the contract is exactly the known
//! pitfall the issue names — **the down path leaves nothing behind**:
//!
//!   - [`migrate_up`] creates the artifact (owner-only, ADR-0001 D12),
//!     writes `schema.json`, and — only when no cursor file exists —
//!     seeds the event pass cursors from the store's history: the
//!     bootstrap that makes the pass non-retroactive (only events
//!     ingested after the migration ever fire). Idempotent: an existing
//!     artifact is refreshed in place, its rules and cursors preserved.
//!   - [`migrate_down`] removes the whole artifact and is idempotent
//!     (`Ok(false)` when absent). Nothing outside `triggers/`
//!     references into it and the ingestion pipeline never reads it,
//!     so the revert leaves no orphans and `spiral ingest` keeps its
//!     behaviour (the regression test proves it).
//!
//! The event pass ([`evaluate_pass`], called by `spiral ingest`) folds
//! ingested spans through the pure engine
//! (`spiral_core::trigger_engine`): merges advance the handoff trackers,
//! enabled rules fire, `move_stage` actions land in the stage tables,
//! and every outcome lands in the dispatch tables with their indexes.
//! A store without the artifact returns [`PassOutcome::Absent`] and
//! touches nothing — the feature is strictly opt-in.

use crate::trace::TraceStore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use spiral_core::span::{ts_key, ItemRef, Stage};
use spiral_core::trigger_engine::{
    evaluate_event, DispatchStatus, EventKind, HandoffPointer, MergeHandoffTracker, StageMovement,
    TriggerAction, TriggerDispatch, TriggerEvent, TriggerRule, TRIGGER_SCHEMA,
};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The artifact directory under the store home.
pub const DIR: &str = "triggers";
/// The rules table file, one [`TriggerRule`] per line.
const RULES: &str = "rules.jsonl";
/// The schema declaration inside the artifact.
const SCHEMA_FILE: &str = "schema.json";
/// The event pass's per-item cursor file.
const CURSORS: &str = "cursors.json";
/// The subdirectories, by table.
const HANDOFF: &str = "handoff";
const STAGES: &str = "stages";
const TRANSITIONS: &str = "stage_transitions";
const DISPATCHES: &str = "dispatches";
/// The audit mirror of every dispatch, item by item.
const DISPATCH_AUDIT: &str = "dispatches.jsonl";
/// The per-stage-key index subdirectory, for stages, transitions and
/// dispatches alike.
const BY_STAGE: &str = "_by_stage";
/// The tables that carry a stage-key index.
const INDEXED_TABLES: [&str; 3] = [STAGES, TRANSITIONS, DISPATCHES];
/// Every subdirectory of the artifact.
const SUBDIRS: [&str; 4] = [HANDOFF, STAGES, TRANSITIONS, DISPATCHES];

/// The lowercase name of a stage (its serialisation).
fn stage_name(stage: Stage) -> String {
    serde_json::to_value(stage)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Whether the artifact is present (up ran, and no down ran after it).
pub fn present(store_home: &Path) -> bool {
    store_home.join(DIR).is_dir()
}

// ------------------------------------------------------------------- files

/// The file of one table for one item, indexed by work-item identifier:
/// a lookup is one path build and one open (issue #131's indexed-access
/// contract), never a scan.
fn item_file(store_home: &Path, table: &str, item: &ItemRef, ext: &str) -> PathBuf {
    store_home
        .join(DIR)
        .join(table)
        .join(format!("{}__{}", item.owner, item.repo))
        .join(format!("{issue}.{ext}", issue = item.issue))
}

/// The reverse of [`item_file`]: an item file's path parses back to the
/// item it indexes.
fn item_of_path(store_home: &Path, table: &str, path: &Path) -> Option<ItemRef> {
    let rest = path.strip_prefix(store_home.join(DIR).join(table)).ok()?;
    let mut parts = rest.components();
    let owner_repo = parts.next()?.as_os_str().to_str()?;
    let issue_file = parts.next()?.as_os_str().to_str()?;
    if parts.next().is_some() {
        return None;
    }
    let (owner, repo) = owner_repo.split_once("__")?;
    let issue = issue_file.split_once('.')?.0.parse::<u64>().ok()?;
    Some(ItemRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
        issue,
    })
}

/// Every item file of a table, depth-first in sorted order, so a walk
/// is reproducible. Stage-key index files (`_by_stage/`) are not item
/// files — they never come back in a table walk.
fn item_files(store_home: &Path, table: &str) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect(store_home.join(DIR).join(table), &mut files)?;
    files.retain(|path| {
        path.components()
            .all(|component| component.as_os_str() != BY_STAGE)
    });
    files.sort();
    Ok(files)
}

fn collect(dir: PathBuf, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            collect(path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// Create `dir` (and its parents) as `0700` (ADR-0001 D12).
fn create_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Write one file atomically: the bytes land in a `0600` temporary
/// sibling, then rename over the target. A reader never sees a half
/// file; a crash leaves the previous contents untouched.
fn write_0600_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_0700(parent)?;
    }
    let mut temp = path.as_os_str().to_os_string();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all().ok();
    }
    fs::rename(&temp, path)
}

/// Append one JSONL line to a `0600` file, creating it (and its
/// directory) as needed.
fn append_line_0600(path: &Path, line: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_0700(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    writeln!(file, "{line}")?;
    Ok(())
}

/// Every line of one JSONL file; a missing file is an empty read.
fn read_lines(path: &Path) -> io::Result<Vec<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(content
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

// ------------------------------------------------------------------- rules

/// The rules table's read: the rules in file order, plus the count of
/// malformed lines skipped (never fatal — the store reads with
/// tolerance everywhere).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RulesRead {
    pub rules: Vec<TriggerRule>,
    pub parse_errors: usize,
}

impl RulesRead {
    /// The enabled rules only.
    pub fn enabled(&self) -> Vec<TriggerRule> {
        self.rules.iter().filter(|r| r.enabled).cloned().collect()
    }
}

/// Read the rules table. A missing artifact is an empty read (no rules,
/// nothing to fire).
pub fn list_rules(store_home: &Path) -> io::Result<RulesRead> {
    let mut read = RulesRead::default();
    for line in read_lines(&store_home.join(DIR).join(RULES))? {
        match serde_json::from_str::<TriggerRule>(&line) {
            Ok(rule) => read.rules.push(rule),
            Err(_) => read.parse_errors += 1,
        }
    }
    Ok(read)
}

/// Add one rule (issue #131). The id decides uniqueness: an id already
/// in the table is `Ok(None)`; a new rule is appended.
pub fn add_rule(store_home: &Path, rule: &TriggerRule) -> io::Result<Option<TriggerRule>> {
    let read = list_rules(store_home)?;
    if read.rules.iter().any(|r| r.id == rule.id) {
        return Ok(None);
    }
    let line = serde_json::to_string(rule).expect("trigger rule serialisation is infallible");
    append_line_0600(&store_home.join(DIR).join(RULES), &line)?;
    Ok(Some(rule.clone()))
}

/// Delete one rule by id. `Ok(false)` for an id the table does not
/// hold.
pub fn delete_rule(store_home: &Path, id: &str) -> io::Result<bool> {
    let read = list_rules(store_home)?;
    if !read.rules.iter().any(|r| r.id == id) {
        return Ok(false);
    }
    let kept: Vec<&TriggerRule> = read.rules.iter().filter(|r| r.id != id).collect();
    rewrite_rules(store_home, &kept)?;
    Ok(true)
}

/// The fields an update may move. `Option<Option<T>>`: `None` keeps the
/// field, `Some(None)` clears an optional one, `Some(Some(t))` sets it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RulePatch {
    pub enabled: Option<bool>,
    pub event: Option<EventKind>,
    pub repo: Option<Option<String>>,
    pub item: Option<Option<String>>,
    pub label: Option<Option<String>>,
    pub target_stage: Option<Option<Stage>>,
    pub action: Option<TriggerAction>,
    /// The patch's body extensions (issue #292): `None` keeps the
    /// rule's current extensions, `Some` replaces them with the
    /// body's verbatim map — the POST is the write's whole statement.
    pub extensions: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Update one rule by id: the patched rule comes back, or `Ok(None)`
/// when the id is unknown. Every update passes through
/// [`TriggerRule::validated`], so a rule moved onto a pull-request
/// event re-ships with an automatically configured PR scope filter —
/// the same contract creation has (issue #131's pitfall 2).
pub fn update_rule(
    store_home: &Path,
    id: &str,
    patch: &RulePatch,
) -> io::Result<Option<TriggerRule>> {
    let read = list_rules(store_home)?;
    let Some(rule) = read.rules.iter().find(|r| r.id == id) else {
        return Ok(None);
    };
    let mut updated = TriggerRule::validated(
        rule.id.clone(),
        patch.event.unwrap_or(rule.event),
        patch.repo.clone().unwrap_or_else(|| rule.repo.clone()),
        patch.item.clone().unwrap_or_else(|| rule.item.clone()),
        patch.label.clone().unwrap_or_else(|| rule.label.clone()),
        patch.target_stage.unwrap_or(rule.target_stage),
        patch.action.unwrap_or(rule.action),
        patch.enabled.unwrap_or(rule.enabled),
    )
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    // The body's opaque extensions replace the rule's when the patch
    // carries any; an extension-free patch keeps the rule's (issue
    // #292) — the write is additive over the fields it names.
    updated.extensions = patch
        .extensions
        .clone()
        .unwrap_or_else(|| rule.extensions.clone());
    let kept: Vec<TriggerRule> = read
        .rules
        .iter()
        .map(|r| {
            if r.id == id {
                updated.clone()
            } else {
                r.clone()
            }
        })
        .collect();
    let refs: Vec<&TriggerRule> = kept.iter().collect();
    rewrite_rules(store_home, &refs)?;
    Ok(Some(updated))
}

/// Replace the rules table's contents atomically (document order kept).
fn rewrite_rules(store_home: &Path, kept: &[&TriggerRule]) -> io::Result<()> {
    let mut out = String::new();
    for rule in kept {
        out.push_str(&serde_json::to_string(rule).expect("rule serialisation is infallible"));
        out.push('\n');
    }
    write_0600_atomic(&store_home.join(DIR).join(RULES), out.as_bytes())
}

/// The table sizes of the artifact, for the API and the reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TriggerCounts {
    pub rules: usize,
    pub handoffs: usize,
    pub stages: usize,
    pub transitions: usize,
    pub dispatches: usize,
}

/// Count every table of the artifact.
pub fn counts(store_home: &Path) -> io::Result<TriggerCounts> {
    let mut handoffs = 0usize;
    for file in item_files(store_home, HANDOFF)? {
        if fs::read_to_string(&file).is_ok() {
            handoffs += 1;
        }
    }
    let stages = item_files(store_home, STAGES)?.len();
    let transitions = item_files(store_home, TRANSITIONS)?.len();
    let mut dispatches = 0usize;
    for file in item_files(store_home, DISPATCHES)? {
        dispatches += read_lines(&file)?.len();
    }
    Ok(TriggerCounts {
        rules: list_rules(store_home)?.rules.len(),
        handoffs,
        stages,
        transitions,
        dispatches,
    })
}

// ---------------------------------------------------------------- handoffs

/// Record one merge's current handoff pointer for an item (issue #131,
/// pitfall 1): the pointer file is written atomically (temp + rename),
/// so the pointer update is all-or-nothing — a concurrent reader sees
/// either the previous pointer or the new one whole, never a mixture.
/// The item's second merge replaces the first in place.
pub fn record_merge(
    store_home: &Path,
    item: &ItemRef,
    pr: i64,
    ts: &str,
) -> io::Result<HandoffPointer> {
    let pointer = HandoffPointer {
        item: item.to_string(),
        pr,
        ts: ts.to_string(),
    };
    let bytes = serde_json::to_vec(&pointer).expect("handoff serialisation is infallible");
    write_0600_atomic(&item_file(store_home, HANDOFF, item, "json"), &bytes)?;
    Ok(pointer)
}

/// Read one item's current handoff pointer; `None` when no merge was
/// tracked for it.
pub fn handoff_of(store_home: &Path, item: &ItemRef) -> io::Result<Option<HandoffPointer>> {
    let path = item_file(store_home, HANDOFF, item, "json");
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    serde_json::from_str::<HandoffPointer>(&content)
        .map(Some)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        })
}

/// Every current handoff pointer in the artifact, in canonical item
/// order — the handoff table's whole read, one file open per item.
pub fn all_handoffs(store_home: &Path) -> io::Result<Vec<HandoffPointer>> {
    let mut pointers = Vec::new();
    for file in item_files(store_home, HANDOFF)? {
        if let Some(item) = item_of_path(store_home, HANDOFF, &file) {
            if let Some(pointer) = handoff_of(store_home, &item)? {
                pointers.push(pointer);
            }
        }
    }
    Ok(pointers)
}

// ------------------------------------------------------------------ stages

/// The current stage file of an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageFile {
    /// The work item, canonical.
    pub item: String,
    /// The current stage.
    pub stage: Stage,
    /// The rule that moved it here last.
    pub rule: String,
    /// When.
    pub ts: String,
}

/// One stage transition of the `stage_transitions` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageTransition {
    /// The work item, canonical.
    pub item: String,
    /// The stage the item was on, when the table knew one.
    pub from: Option<Stage>,
    /// The target stage.
    pub to: Stage,
    /// The rule that fired.
    pub rule: String,
    /// When.
    pub ts: String,
}

/// The item's current stage, one file open (the work-item index).
pub fn stage_of(store_home: &Path, item: &ItemRef) -> io::Result<Option<Stage>> {
    let path = item_file(store_home, STAGES, item, "json");
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    serde_json::from_str::<StageFile>(&content)
        .map(|file| Some(file.stage))
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        })
}

/// Move an item onto a stage (issue #131's stage movement): the stage
/// file is rewritten atomically, the append-only transition line lands
/// in the item's transition table, and both stage-key indexes are
/// repaired (the item's row moves off `from`, onto `to`).
pub fn advance_stage(
    store_home: &Path,
    item: &ItemRef,
    to: Stage,
    rule: &str,
    ts: &str,
) -> io::Result<StageTransition> {
    let from = stage_of(store_home, item)?;
    if from == Some(to) {
        // No movement: the stage file stays, nothing is appended.
        return Ok(StageTransition {
            item: item.to_string(),
            from,
            to,
            rule: rule.to_string(),
            ts: ts.to_string(),
        });
    }
    let transition = StageTransition {
        item: item.to_string(),
        from,
        to,
        rule: rule.to_string(),
        ts: ts.to_string(),
    };
    let file = StageFile {
        item: item.to_string(),
        stage: to,
        rule: rule.to_string(),
        ts: ts.to_string(),
    };
    let bytes = serde_json::to_vec(&file).expect("stage file serialisation is infallible");
    write_0600_atomic(&item_file(store_home, STAGES, item, "json"), &bytes)?;
    let line = serde_json::to_string(&transition).expect("transition serialisation is infallible");
    append_line_0600(&item_file(store_home, TRANSITIONS, item, "jsonl"), &line)?;
    // The stage-key indexes: which items sit on a stage now, and which
    // transitions ever happened there.
    if let Some(from) = from {
        remove_from_stage_index(store_home, item, from)?;
    }
    let row = serde_json::to_string(&json!({"item": item.to_string(), "ts": ts, "rule": rule}))
        .expect("stage index row is infallible");
    append_line_0600(&stage_index_path(store_home, STAGES, to), &row)?;
    append_line_0600(&stage_index_path(store_home, TRANSITIONS, to), &line)?;
    Ok(transition)
}

/// Every stage transition one stage ever saw, from the stage-key index
/// alone (issue #131's indexed stage lookup): at most one linear read
/// of one small file, never a scan of all transition records. The
/// answer carries `rows_read`, so the indexed access is observable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageTransitionPage {
    pub transitions: Vec<StageTransition>,
    pub rows_read: usize,
}

/// The indexed stage-key lookup over the transitions table.
pub fn transitions_by_stage(store_home: &Path, stage: Stage) -> io::Result<StageTransitionPage> {
    let mut page = StageTransitionPage::default();
    for line in read_lines(&stage_index_path(store_home, TRANSITIONS, stage))? {
        page.rows_read += 1;
        if let Ok(transition) = serde_json::from_str::<StageTransition>(&line) {
            page.transitions.push(transition);
        }
    }
    Ok(page)
}

/// One row of a stage-key index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageIndexRow {
    /// The item the row points at, canonical.
    pub item: String,
    /// The timestamp the row was written at.
    pub ts: String,
    /// The rule that produced the row.
    pub rule: String,
}

/// `stages/_by_stage/<stage>.jsonl`: which items currently sit on a
/// stage. One file open, never a scan.
pub fn items_on_stage(store_home: &Path, stage: Stage) -> io::Result<Vec<StageIndexRow>> {
    index_rows(store_home, STAGES, stage)
}

fn index_rows(store_home: &Path, table: &str, stage: Stage) -> io::Result<Vec<StageIndexRow>> {
    let mut rows = Vec::new();
    for line in read_lines(&stage_index_path(store_home, table, stage))? {
        if let Ok(row) = serde_json::from_str::<StageIndexRow>(&line) {
            rows.push(row);
        }
    }
    Ok(rows)
}

/// Drop an item's row from the stages table's current-state index: the
/// item moved off that stage. The index file is rewritten without the
/// item's rows, atomically.
fn remove_from_stage_index(store_home: &Path, item: &ItemRef, stage: Stage) -> io::Result<()> {
    let rows = index_rows(store_home, STAGES, stage)?;
    let kept: Vec<&StageIndexRow> = rows
        .iter()
        .filter(|row| row.item != item.to_string())
        .collect();
    if kept.len() == rows.len() {
        return Ok(());
    }
    let mut out = String::new();
    for row in kept {
        out.push_str(&serde_json::to_string(&row).expect("stage index row is infallible"));
        out.push('\n');
    }
    write_0600_atomic(&stage_index_path(store_home, STAGES, stage), out.as_bytes())
}

fn stage_index_path(store_home: &Path, table: &str, stage: Stage) -> PathBuf {
    store_home
        .join(DIR)
        .join(table)
        .join(BY_STAGE)
        .join(format!("{}.jsonl", stage_name(stage)))
}

// -------------------------------------------------------------- dispatches

/// Whether one dispatch append landed or deduped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendStatus {
    /// The dispatch was appended.
    Appended,
    /// The item's dispatch file already holds this id: the same span
    /// dispatched the same rule before, nothing was written.
    Duplicate,
}

/// The per-item batched writer of the dispatch tables (issue #131):
/// the item's existing dispatch ids load once, new records buffer, and
/// one flush appends them — so a pass with thousands of dispatches
/// never re-reads the file per record, and the same span never
/// dispatches the same rule twice.
struct DispatchSink {
    item_path: PathBuf,
    known: HashSet<String>,
    pending: Vec<TriggerDispatch>,
}

impl DispatchSink {
    /// Open (and read, once) one item's dispatch state.
    fn for_item(store_home: &Path, item: &ItemRef) -> io::Result<DispatchSink> {
        let item_path = item_file(store_home, DISPATCHES, item, "jsonl");
        let mut known = HashSet::new();
        for line in read_lines(&item_path)? {
            if let Ok(record) = serde_json::from_str::<TriggerDispatch>(&line) {
                known.insert(record.id);
            }
        }
        Ok(DispatchSink {
            item_path,
            known,
            pending: Vec::new(),
        })
    }

    /// Buffer one dispatch, or drop the duplicate.
    fn push(&mut self, dispatch: TriggerDispatch) -> AppendStatus {
        if self.known.contains(&dispatch.id) {
            return AppendStatus::Duplicate;
        }
        self.known.insert(dispatch.id.clone());
        self.pending.push(dispatch);
        AppendStatus::Appended
    }

    /// Append everything buffered: the item's dispatch file, the
    /// whole-fleet audit line, and the stage-key index rows of every
    /// dispatch that carried a stage.
    fn flush(self, store_home: &Path) -> io::Result<usize> {
        let count = self.pending.len();
        for dispatch in &self.pending {
            let line =
                serde_json::to_string(dispatch).expect("dispatch serialisation is infallible");
            append_line_0600(&self.item_path, &line)?;
            append_line_0600(&store_home.join(DIR).join(DISPATCH_AUDIT), &line)?;
            if let Some(stage) = dispatch.to_stage {
                let row = serde_json::to_string(&json!({
                    "item": dispatch.item,
                    "ts": dispatch.ts,
                    "rule": dispatch.rule_id,
                }))
                .expect("dispatch index row is infallible");
                append_line_0600(&stage_index_path(store_home, DISPATCHES, stage), &row)?;
            }
        }
        Ok(count)
    }
}

/// Every dispatch one stage saw, from the stage-key index alone
/// (issue #131's indexed stage lookup): at most one linear read of one
/// small file, never a scan of all dispatches. The answer carries the
/// rows read against the dataset's full size, so the indexed access is
/// observable (the regression test's bound).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageDispatchPage {
    /// The stage's index rows, in append order.
    pub rows: Vec<StageIndexRow>,
    /// The lines the read actually consumed — a tiny subset of the
    /// whole dispatch tables.
    pub rows_read: usize,
}

/// The indexed stage-key lookup over the dispatch tables.
pub fn dispatches_by_stage(store_home: &Path, stage: Stage) -> io::Result<StageDispatchPage> {
    let mut page = StageDispatchPage::default();
    for line in read_lines(&stage_index_path(store_home, DISPATCHES, stage))? {
        page.rows_read += 1;
        if let Ok(row) = serde_json::from_str::<StageIndexRow>(&line) {
            page.rows.push(row);
        }
    }
    Ok(page)
}

// ------------------------------------------------------------------ cursors

/// The event pass's cursors: one position per work item — the newest
/// span timestamp the pass processed (`{"schema", "items": {…}}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PassCursors {
    /// The cursor schema; a bump re-reads (duplicate-safe by dispatch
    /// ids).
    schema: u64,
    /// Item text → the newest span timestamp processed.
    items: BTreeMap<String, String>,
}

fn read_cursors(store_home: &Path) -> io::Result<PassCursors> {
    let path = store_home.join(DIR).join(CURSORS);
    match fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(PassCursors {
            schema: TRIGGER_SCHEMA,
            items: BTreeMap::new(),
        }),
        Err(e) => Err(e),
    }
}

fn write_cursors(store_home: &Path, cursors: &PassCursors) -> io::Result<()> {
    let bytes = serde_json::to_vec(&cursors).expect("cursors serialisation is infallible");
    write_0600_atomic(&store_home.join(DIR).join(CURSORS), &bytes)
}

// ---------------------------------------------------------------- migration

/// What one [`migrate_up`] did, in counts for callers to print.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct UpReport {
    /// The artifact already existed (the call refreshed in place).
    pub refreshed: bool,
    /// The items whose pass cursors were seeded from the store's
    /// history (the bootstrap; only when the cursors were absent).
    pub bootstrapped: usize,
    /// The counts after the migration.
    pub counts: TriggerCounts,
}

/// The up migration (issue #131): create the `triggers/` artifact with
/// its schema and tables and, when there is no cursor file yet, the
/// non-retroactivity bootstrap — one cursor per store item at its
/// newest span, so history predating the migration never fires.
/// Owner-only files and directories (ADR-0001 D12). Idempotent: an
/// existing artifact is refreshed in place, its rules and cursors
/// preserved.
pub fn migrate_up(store: &TraceStore) -> io::Result<UpReport> {
    let home = store.home().to_path_buf();
    let dir = home.join(DIR);
    create_dir_0700(&dir)?;
    for sub in SUBDIRS {
        create_dir_0700(&dir.join(sub))?;
        if INDEXED_TABLES.contains(&sub) {
            create_dir_0700(&dir.join(sub).join(BY_STAGE))?;
        }
    }
    let refreshed = dir.join(SCHEMA_FILE).exists();
    let schema = json!({
        "schema": TRIGGER_SCHEMA,
        "artifact": DIR,
        "tables": ["rules", "handoff", "stages", "stage_transitions", "dispatches"],
        "indexes": ["by_item", "by_stage_key"],
        "down": "removes the artifact whole; nothing outside it references it",
    });
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(dir.join(SCHEMA_FILE))?;
        file.write_all(schema.to_string().as_bytes())?;
    }
    let rules_path = dir.join(RULES);
    if !rules_path.exists() {
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&rules_path)?;
    }
    // The bootstrap: only when no cursor file exists yet (a second up
    // is a refresh, never a rewind).
    let mut bootstrapped = 0usize;
    let cursors = read_cursors(&home)?;
    if cursors.items.is_empty() {
        let mut seeded = PassCursors {
            schema: TRIGGER_SCHEMA,
            items: BTreeMap::new(),
        };
        for item in items_of_store(&home)? {
            if let Some(ts) = newest_span_ts(store, &item) {
                seeded.items.insert(item.to_string(), ts);
                bootstrapped += 1;
            }
        }
        write_cursors(&home, &seeded)?;
    }
    Ok(UpReport {
        refreshed,
        bootstrapped,
        counts: counts(&home)?,
    })
}

/// The down migration (issue #131): remove the whole `triggers/`
/// artifact — every table and index. Idempotent: a second call is
/// `Ok(false)`. Nothing outside the artifact ever referenced into it,
/// so the revert leaves no orphans anywhere in the store.
pub fn migrate_down(store_home: &Path) -> io::Result<bool> {
    match fs::remove_dir_all(store_home.join(DIR)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Every item the store has a trace for, from the trace layout
/// `traces/<owner>__<repo>/<issue>.jsonl`, sorted.
fn items_of_store(store_home: &Path) -> io::Result<Vec<ItemRef>> {
    let mut items = Vec::new();
    let mut files = Vec::new();
    collect(store_home.join("traces"), &mut files)?;
    for path in files {
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(owner_repo) = path
            .parent()
            .and_then(|dir| dir.file_name())
            .and_then(|n| n.to_str())
        else {
            continue;
        };
        let Some((owner, repo)) = owner_repo.split_once("__") else {
            continue;
        };
        if let Ok(issue) = name.parse::<u64>() {
            items.push(ItemRef {
                owner: owner.to_string(),
                repo: repo.to_string(),
                issue,
            });
        }
    }
    items.sort();
    Ok(items)
}

/// The item's newest span timestamp of any kind (the bootstrap cursor —
/// every event is at or before it), by [`ts_key`] order.
fn newest_span_ts(store: &TraceStore, item: &ItemRef) -> Option<String> {
    store
        .read_item(item)
        .spans
        .iter()
        .map(|span| (ts_key(&span.ts), span.ts.clone()))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, ts)| ts)
}

// --------------------------------------------------------------- event pass

/// What one event pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct PassReport {
    /// Item trace files walked.
    pub items_scanned: usize,
    /// Trigger events processed (vocabulary spans newer than the item's
    /// cursor).
    pub events: usize,
    /// New dispatches recorded (fired and skipped alike).
    pub dispatches: usize,
    /// Dispatches whose action fired.
    pub fired: usize,
    /// Dispatches the stale-handoff gate held.
    pub skipped_stale: usize,
    /// Handoff pointers written (this pass's merges).
    pub handoffs: usize,
    /// Stage movements performed.
    pub stage_moves: usize,
    /// Dispatches deduped (the same span already dispatched the same
    /// rule — re-reads stay exact).
    pub duplicates: usize,
}

/// The event pass's outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PassOutcome {
    /// The store never migrated triggers: the pass is off.
    #[default]
    Absent,
    /// The pass ran; the report says what it changed.
    Done(PassReport),
}

/// The event pass (issue #131), called after ingest has appended spans.
/// Over every item's trace, the spans of the trigger vocabulary newer
/// than the item's cursor are the integration events; the pure engine
/// ([`evaluate_event`]) decides which rules fire and what moves, the
/// store applies the movements and appends the dispatches, and the
/// cursors advance to the newest processed timestamps.
///
/// The item's persisted handoff pointer seeds the tracker before its
/// events are decided, so gating holds across passes: a merge from an
/// earlier pass still gates this pass's closures.
///
/// A store without the `triggers/` artifact returns
/// [`PassOutcome::Absent`] and touches nothing.
pub fn evaluate_pass(store: &TraceStore) -> io::Result<PassOutcome> {
    let home = store.home().to_path_buf();
    if !present(&home) {
        return Ok(PassOutcome::Absent);
    }
    let rules_read = list_rules(&home)?;
    let rules = rules_read.enabled();
    let mut report = PassReport::default();
    if rules.is_empty() {
        // Nothing can fire: walk nothing, touch nothing.
        return Ok(PassOutcome::Done(report));
    }
    let mut cursors = read_cursors(&home)?;
    let mut cursor_delta: BTreeMap<String, String> = BTreeMap::new();
    for item in items_of_store(&home)? {
        report.items_scanned += 1;
        let item_text = item.to_string();
        let trace = store.read_item(&item);
        // The item's persisted handoff pointer seeds the tracker, so
        // gating holds across passes: a merge from an earlier pass
        // still gates this pass's closures.
        let mut tracker = MergeHandoffTracker::default();
        if let Some(pointer) = handoff_of(&home, &item)? {
            tracker.record_merge(&item, pointer.pr, &pointer.ts);
        }
        let mut events: Vec<TriggerEvent> = Vec::new();
        for span in &trace.spans {
            if let Some(event) = TriggerEvent::from_span(span) {
                events.push(event);
            }
        }
        events.sort_by_key(|event| {
            (
                ts_key(&event.ts),
                event.ts.clone(),
                event.span_id.clone().unwrap_or_default(),
            )
        });
        // Only the events of or after the cursor: the newest processed
        // timestamp repeats only through span ids the dispatch ids
        // already dedupe, while equal timestamps carry their distinct
        // spans. The bootstrap made the pass non-retroactive; every
        // later pass is incremental.
        let since = cursors.items.get(&item_text).and_then(|ts| ts_key(ts));
        events.retain(|event| match since {
            Some(prior) => ts_key(&event.ts).is_some_and(|key| key >= prior),
            None => true,
        });
        if events.is_empty() {
            continue;
        }
        report.events += events.len();
        let mut sink = DispatchSink::for_item(&home, &item)?;
        for event in &events {
            // The merge bookkeeping comes first (issue #131, pitfall
            // 1): the pointer replaces atomically, and the events after
            // it gate on the new pointer.
            if event.kind == EventKind::PrMerged {
                if let Some(item_ref) = &event.item {
                    tracker.record_merge(item_ref, event.pr.unwrap_or(-1), &event.ts);
                    record_merge(&home, item_ref, event.pr.unwrap_or(-1), &event.ts)?;
                    report.handoffs += 1;
                }
            }
            let (dispatches, movements) = evaluate_event(event, &rules, &tracker);
            // The movement of a firing move_stage rule applies only
            // when its dispatch is new on this pass (a re-read
            // dispatches nothing, so it moves nothing) and the stage
            // actually differs (a repeated result re-moves nothing).
            let by_rule: BTreeMap<String, &StageMovement> = std::collections::BTreeMap::from_iter(
                movements.iter().map(|m| (m.rule_id.clone(), m)),
            );
            for dispatch in dispatches {
                match sink.push(dispatch.clone()) {
                    AppendStatus::Appended => {
                        report.dispatches += 1;
                        match dispatch.status {
                            DispatchStatus::Fired => report.fired += 1,
                            DispatchStatus::SkippedStaleHandoff => report.skipped_stale += 1,
                        }
                        if let Some(movement) = by_rule.get(&dispatch.rule_id).copied() {
                            if let Ok(item_ref) = ItemRef::parse(&movement.item) {
                                let current = stage_of(&home, &item_ref)?;
                                if current.is_none() || current != Some(movement.to) {
                                    advance_stage(
                                        &home,
                                        &item_ref,
                                        movement.to,
                                        &movement.rule_id,
                                        &movement.ts,
                                    )?;
                                    report.stage_moves += 1;
                                }
                            }
                        }
                    }
                    AppendStatus::Duplicate => report.duplicates += 1,
                }
            }
        }
        sink.flush(&home)?;
        if let Some(last) = events.last() {
            cursor_delta.insert(item_text.clone(), last.ts.clone());
        }
    }
    if !cursor_delta.is_empty() {
        for (item, ts) in cursor_delta {
            cursors.items.insert(item, ts);
        }
        cursors.schema = cursors.schema.max(TRIGGER_SCHEMA);
        write_cursors(&home, &cursors)?;
    }
    Ok(PassOutcome::Done(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::AppendStatus as TraceAppendStatus;
    use spiral_core::span::{span_id, Span};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A temporary store home, unique per construction (process id +
    /// counter), removed on drop — even when the test body panics.
    struct TempHome {
        path: PathBuf,
    }

    impl TempHome {
        fn new(label: &str) -> TempHome {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "spiral-trigger-test-{}-{}-{label}",
                std::process::id(),
                id
            ));
            TempHome { path }
        }

        fn store(&self) -> TraceStore {
            TraceStore::open(&self.path).expect("fresh store opens")
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            if self.path.exists() {
                fs::remove_dir_all(&self.path).ok();
            }
        }
    }

    fn ref_of(text: &str) -> ItemRef {
        ItemRef::parse(text).unwrap()
    }

    /// One GitHub-fact span, the way ingest emits it.
    fn fact(id_text: &str, ts: &str, item: &ItemRef, kind: &str, pr: Option<i64>) -> Span {
        let mut attrs = serde_json::Map::new();
        if let Some(pr) = pr {
            attrs.insert("pr".into(), serde_json::json!(pr));
        }
        Span::new(
            span_id("github", id_text),
            ts.to_string(),
            Some(item.clone()),
            None,
            Stage::Merge,
            kind,
            "github",
            "test",
            attrs,
        )
    }

    fn merge_rule(id: &str, repo: &str, stage: Stage) -> TriggerRule {
        TriggerRule::validated(
            id,
            EventKind::PrMerged,
            Some(repo.to_string()),
            None,
            None,
            Some(stage),
            TriggerAction::MoveStage,
            true,
        )
        .unwrap()
    }

    fn closed_rule(id: &str, repo: &str, stage: Stage) -> TriggerRule {
        TriggerRule::validated(
            id,
            EventKind::PrClosed,
            Some(repo.to_string()),
            None,
            None,
            Some(stage),
            TriggerAction::MoveStage,
            true,
        )
        .unwrap()
    }

    fn done(outcome: PassOutcome) -> PassReport {
        match outcome {
            PassOutcome::Done(report) => report,
            PassOutcome::Absent => panic!("the artifact exists"),
        }
    }

    /// The migration's contract (issue #131): up creates the artifact
    /// with its schema and every table, bootstraps the pass cursors
    /// from the store's history (non-retroactivity), and down removes
    /// it whole — a second down is `Ok(false)` and the store keeps
    /// ingesting exactly as before.
    #[test]
    fn migration_up_and_down_round_trip_cleanly_and_ingest_keeps_working() {
        let temp = TempHome::new("migration");
        let store = temp.store();
        let item = ref_of("masoudghanbarii/spiral#131");
        // Pre-existing history: the bootstrap cursor sits after it.
        store
            .append(&fact(
                "a",
                "2026-12-13T10:00:00Z",
                &item,
                "pr_merged",
                Some(3),
            ))
            .unwrap();

        assert!(!present(&temp.path), "no artifact before the migration");
        let report = migrate_up(&store).unwrap();
        assert!(!report.refreshed, "a fresh migration is not a refresh");
        assert_eq!(report.bootstrapped, 1, "the history item gets a cursor");
        assert!(present(&temp.path));
        assert!(temp.path.join(DIR).join(SCHEMA_FILE).exists());
        assert!(temp.path.join(DIR).join(RULES).exists());
        // The cursors file exists with the item at its newest span.
        let cursors = read_cursors(&temp.path).unwrap();
        assert_eq!(
            cursors
                .items
                .get("masoudghanbarii/spiral#131")
                .map(String::as_str),
            Some("2026-12-13T10:00:00Z")
        );

        // A second up is a refresh: no re-bootstrap, rules preserved.
        add_rule(
            &temp.path,
            &merge_rule("r", "masoudghanbarii/spiral", Stage::Release),
        )
        .unwrap();
        let again = migrate_up(&store).unwrap();
        assert!(again.refreshed, "an existing artifact is refreshed");
        assert_eq!(again.bootstrapped, 0, "a refresh never rewinds cursors");
        assert_eq!(list_rules(&temp.path).unwrap().rules.len(), 1);

        // Ingest keeps working across the artifact.
        let item2 = ref_of("masoudghanbarii/spiral#9");
        store
            .append(&fact(
                "b",
                "2026-12-13T11:00:00Z",
                &item2,
                "pr_opened",
                Some(4),
            ))
            .unwrap();
        assert_eq!(store.read_item(&item2).spans.len(), 1);

        // The down migration: the whole artifact goes, nothing behind.
        assert!(
            migrate_down(&temp.path).unwrap(),
            "the first down removes it"
        );
        assert!(!present(&temp.path));
        for table in [HANDOFF, STAGES, TRANSITIONS, DISPATCHES] {
            assert!(!temp.path.join(DIR).join(table).exists(), "{table} is gone");
        }
        assert!(!temp.path.join(DIR).exists(), "no orphan directory");
        // Ingest keeps its behaviour exactly: append and read as before.
        store
            .append(&fact(
                "c",
                "2026-12-13T12:00:00Z",
                &item2,
                "pr_merged",
                Some(5),
            ))
            .unwrap();
        assert_eq!(store.read_item(&item2).spans.len(), 2);
        // A second down is idempotent.
        assert!(!migrate_down(&temp.path).unwrap(), "nothing left to remove");
    }

    /// The partial-update semantics (issue #207): a `RulePatch`'s
    /// present fields are the update; its omitted fields are the rule's.
    /// The empty patch is a noop, and a one-field patch never resets the
    /// fields it omitted — the `enabled` flag included, in both
    /// directions (an omitted `enabled` neither clears nor re-enables).
    #[test]
    fn a_rule_patch_omitted_fields_are_left_untouched() {
        let temp = TempHome::new("rule-patch");
        let store = temp.store();
        migrate_up(&store).unwrap();

        let rule = merge_rule("on-merge", "masoudghanbarii/spiral", Stage::Release);
        add_rule(&temp.path, &rule).unwrap();

        // The empty patch: the rule reads back whole — the flag rides.
        let untouched = update_rule(&temp.path, "on-merge", &RulePatch::default())
            .unwrap()
            .unwrap();
        assert_eq!(untouched, rule);
        assert!(
            untouched.enabled,
            "an omitted enabled never clears the flag"
        );

        // The one-field patch: only the named field moves.
        let patch = RulePatch {
            event: Some(EventKind::PrClosed),
            ..RulePatch::default()
        };
        let moved = update_rule(&temp.path, "on-merge", &patch)
            .unwrap()
            .unwrap();
        assert_eq!(moved.event, EventKind::PrClosed);
        assert!(moved.enabled, "the omitted enabled rides on");
        assert!(moved.pr_filter.enabled, "the omitted filter rides on too");
        assert_eq!(moved.repo, rule.repo);

        // The explicit direction still works: a named `enabled` moves
        // it, and a following empty patch leaves it — off.
        let off = RulePatch {
            enabled: Some(false),
            ..RulePatch::default()
        };
        let disabled = update_rule(&temp.path, "on-merge", &off).unwrap().unwrap();
        assert!(!disabled.enabled);
        let still = update_rule(&temp.path, "on-merge", &RulePatch::default())
            .unwrap()
            .unwrap();
        assert!(
            !still.enabled,
            "the omitted enabled never re-enables either"
        );
    }

    /// The rules table's CRUD: an add, a duplicate id refused, an
    /// update re-validated (the PR filter re-ships automatically), a
    /// delete, and a delete-all that reverts the behaviour.
    #[test]
    fn rules_crud_round_trips_and_delete_all_reverts() {
        let temp = TempHome::new("rules");
        let store = temp.store();
        migrate_up(&store).unwrap();

        let first = merge_rule("on-merge", "masoudghanbarii/spiral", Stage::Release);
        assert_eq!(add_rule(&temp.path, &first).unwrap().as_ref(), Some(&first));
        assert!(
            add_rule(&temp.path, &first).unwrap().is_none(),
            "the id decides uniqueness"
        );
        let second = closed_rule("on-close", "masoudghanbarii/spiral", Stage::Improve);
        add_rule(&temp.path, &second).unwrap();
        let read = list_rules(&temp.path).unwrap();
        assert_eq!(read.rules, vec![first.clone(), second.clone()]);

        // The update re-validates through the one path: moving the rule
        // onto a PR event re-ships with the filter configured.
        let patch = RulePatch {
            event: Some(EventKind::PrClosed),
            ..RulePatch::default()
        };
        let updated = update_rule(&temp.path, "on-merge", &patch)
            .unwrap()
            .unwrap();
        assert_eq!(updated.event, EventKind::PrClosed);
        assert!(
            updated.pr_filter.enabled,
            "the update re-configured the filter"
        );
        assert_eq!(
            updated.pr_filter.repo.as_deref(),
            Some("masoudghanbarii/spiral")
        );

        // An unknown id updates to None.
        assert!(update_rule(&temp.path, "no-such", &patch)
            .unwrap()
            .is_none());

        // A single delete removes just its rule.
        assert!(delete_rule(&temp.path, "on-merge").unwrap());
        assert!(
            !delete_rule(&temp.path, "on-merge").unwrap(),
            "gone is gone"
        );
        assert_eq!(list_rules(&temp.path).unwrap().rules, vec![second]);

        // The delete-all: the table empties, and the pass has nothing
        // to fire — the pre-trigger behaviour.
        assert!(delete_rule(&temp.path, "on-close").unwrap());
        let empty = list_rules(&temp.path).unwrap();
        assert!(empty.rules.is_empty());
        assert_eq!(
            evaluate_pass(&store).unwrap(),
            PassOutcome::Done(PassReport::default()),
            "no rules, no dispatches, nothing touched"
        );
    }

    /// The handoff pointer's persistence (issue #131, pitfall 1): the
    /// second merge replaces the first in place — one file, one
    /// pointer — and the read-back is whole.
    #[test]
    fn the_handoff_pointer_replaces_in_place_across_passes() {
        let temp = TempHome::new("handoff");
        let store = temp.store();
        migrate_up(&store).unwrap();
        add_rule(
            &temp.path,
            &merge_rule("on-merge", "masoudghanbarii/spiral", Stage::Release),
        )
        .unwrap();
        let item = ref_of("masoudghanbarii/spiral#7");
        store
            .append(&fact(
                "m1",
                "2026-12-13T10:00:00Z",
                &item,
                "pr_merged",
                Some(1),
            ))
            .unwrap();

        // The first pass: the pointer lands on PR 1.
        let report = done(evaluate_pass(&store).unwrap());
        assert_eq!(report.handoffs, 1);
        assert_eq!(handoff_of(&temp.path, &item).unwrap().unwrap().pr, 1);

        // The second merge replaces the pointer whole.
        store
            .append(&fact(
                "m2",
                "2026-12-13T11:00:00Z",
                &item,
                "pr_merged",
                Some(2),
            ))
            .unwrap();
        evaluate_pass(&store).unwrap();
        let pointer = handoff_of(&temp.path, &item).unwrap().unwrap();
        assert_eq!(pointer.pr, 2, "the current handoff is PR 2");
        assert_eq!(
            all_handoffs(&temp.path).unwrap(),
            vec![pointer],
            "one item, one pointer, atomically replaced"
        );
    }

    /// The stage tables and their stage-key indexes (issue #131's
    /// indexed lookups): movements land per item, the stage-key lookup
    /// reads only that stage's index rows, and the items-on-stage list
    /// follows the current state.
    #[test]
    fn stage_tables_index_by_work_item_and_by_stage_key() {
        let temp = TempHome::new("stages");
        let store = temp.store();
        migrate_up(&store).unwrap();
        add_rule(
            &temp.path,
            &merge_rule("to-release", "masoudghanbarii/spiral", Stage::Release),
        )
        .unwrap();
        let a = ref_of("masoudghanbarii/spiral#1");
        let b = ref_of("masoudghanbarii/spiral#2");
        store
            .append(&fact(
                "ma",
                "2026-12-13T10:00:00Z",
                &a,
                "pr_merged",
                Some(11),
            ))
            .unwrap();
        store
            .append(&fact(
                "mb",
                "2026-12-13T10:01:00Z",
                &b,
                "pr_merged",
                Some(12),
            ))
            .unwrap();
        evaluate_pass(&store).unwrap();

        // Both items sit on Release; the transitions carry their rows.
        assert_eq!(stage_of(&temp.path, &a).unwrap(), Some(Stage::Release));
        assert_eq!(stage_of(&temp.path, &b).unwrap(), Some(Stage::Release));
        assert_eq!(items_on_stage(&temp.path, Stage::Release).unwrap().len(), 2);

        // One item moves to Deploy: the Release index loses its row.
        advance_stage(
            &temp.path,
            &a,
            Stage::Deploy,
            "manual",
            "2026-12-13T12:00:00Z",
        )
        .unwrap();
        assert_eq!(stage_of(&temp.path, &a).unwrap(), Some(Stage::Deploy));
        assert_eq!(items_on_stage(&temp.path, Stage::Release).unwrap().len(), 1);
        assert_eq!(items_on_stage(&temp.path, Stage::Deploy).unwrap().len(), 1);

        // The stage-key lookup over transitions: only that stage's
        // rows, and `rows_read` names how few lines it consumed — the
        // indexed access, observable.
        let deploy_page = transitions_by_stage(&temp.path, Stage::Deploy).unwrap();
        assert_eq!(deploy_page.rows_read, deploy_page.transitions.len());
        assert!(deploy_page
            .transitions
            .iter()
            .all(|t| t.to == Stage::Deploy));
        let release_page = transitions_by_stage(&temp.path, Stage::Release).unwrap();
        assert!(release_page
            .transitions
            .iter()
            .any(|t| t.from.is_none() && t.to == Stage::Release));
        // The per-item transition history is the item's own file.
        let text = a.to_string();
        let history = read_lines(&item_file(&temp.path, TRANSITIONS, &a, "jsonl")).unwrap();
        assert_eq!(history.len(), 2, "Release in, Deploy out: two transitions");
        assert!(history.iter().all(|line| line.contains(&text)));
        // A no-op movement appends nothing.
        advance_stage(
            &temp.path,
            &a,
            Stage::Deploy,
            "again",
            "2026-12-13T13:00:00Z",
        )
        .unwrap();
        assert_eq!(
            read_lines(&item_file(&temp.path, TRANSITIONS, &a, "jsonl"))
                .unwrap()
                .len(),
            2,
            "the same stage moved nothing twice"
        );
    }

    /// Dispatch idempotency and the indexed stage lookup (issue #131,
    /// pitfall 3, small scale): a re-run of the same pass dispatches
    /// nothing new, and the stage-key lookup reads its own index —
    /// never every dispatch record.
    #[test]
    fn dispatches_dedupe_by_id_and_the_stage_key_reads_its_own_index() {
        let temp = TempHome::new("dispatches");
        let store = temp.store();
        migrate_up(&store).unwrap();
        add_rule(
            &temp.path,
            &merge_rule("to-release", "masoudghanbarii/spiral", Stage::Release),
        )
        .unwrap();
        let item = ref_of("masoudghanbarii/spiral#5");
        store
            .append(&fact(
                "m",
                "2026-12-13T10:00:00Z",
                &item,
                "pr_merged",
                Some(21),
            ))
            .unwrap();

        let first = done(evaluate_pass(&store).unwrap());
        assert_eq!(first.dispatches, 1);
        assert_eq!(first.fired, 1);

        // The same pass again: the ids are already there, nothing new.
        let again = done(evaluate_pass(&store).unwrap());
        assert_eq!(again.dispatches, 0);
        assert_eq!(again.stage_moves, 0, "the stage did not move twice");
        assert_eq!(counts(&temp.path).unwrap().dispatches, 1);

        // The stage-key lookup: one index file's rows, and the read is
        // only those lines.
        let page = dispatches_by_stage(&temp.path, Stage::Release).unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows_read, 1, "one index row, one line read");
        assert_eq!(page.rows[0].rule, "to-release");
    }

    /// The full pass (issue #131, regressions 6 and 8, store-level):
    /// two sequential merges — the second handoff replaces the first —
    /// the stale PR's closure is skipped, the fresh PR's closure fires,
    /// and the dispatch records show both.
    #[test]
    fn the_pass_gates_closures_through_the_current_handoff() {
        let temp = TempHome::new("gate");
        let store = temp.store();
        migrate_up(&store).unwrap();
        add_rule(
            &temp.path,
            &merge_rule("on-merge", "masoudghanbarii/spiral", Stage::Release),
        )
        .unwrap();
        add_rule(
            &temp.path,
            &closed_rule("on-close", "masoudghanbarii/spiral", Stage::Improve),
        )
        .unwrap();
        let item = ref_of("masoudghanbarii/spiral#7");
        // The two merges land together, in timestamp order.
        store
            .append(&fact(
                "m1",
                "2026-12-13T10:00:00Z",
                &item,
                "pr_merged",
                Some(1),
            ))
            .unwrap();
        store
            .append(&fact(
                "m2",
                "2026-12-13T10:30:00Z",
                &item,
                "pr_merged",
                Some(2),
            ))
            .unwrap();
        // The stale closure (PR 1) and the fresh one (PR 2).
        store
            .append(&fact(
                "c1",
                "2026-12-13T11:00:00Z",
                &item,
                "pr_closed",
                Some(1),
            ))
            .unwrap();
        store
            .append(&fact(
                "c2",
                "2026-12-13T11:30:00Z",
                &item,
                "pr_closed",
                Some(2),
            ))
            .unwrap();

        let report = done(evaluate_pass(&store).unwrap());
        assert_eq!(report.handoffs, 2, "both merges were tracked");
        assert_eq!(
            report.stage_moves, 2,
            "Release on the first merge (the second merge's Release is a no-op), Improve on the fresh closure"
        );
        // The stale closure is on record as held; the fresh one fired.
        let lines = read_lines(&store.home().join(DIR).join(DISPATCH_AUDIT)).unwrap();
        let records: Vec<TriggerDispatch> = lines
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let closes: Vec<&TriggerDispatch> = records
            .iter()
            .filter(|d| d.event == EventKind::PrClosed)
            .collect();
        assert_eq!(closes.len(), 2, "both closures were decided");
        assert!(
            closes
                .iter()
                .any(|d| d.pr == Some(1) && d.status == DispatchStatus::SkippedStaleHandoff),
            "the stale PR's closure was skipped"
        );
        assert!(
            closes
                .iter()
                .any(|d| d.pr == Some(2) && d.status == DispatchStatus::Fired),
            "the fresh PR's closure fired"
        );
        // The stage table: the merge moved to Release, the fresh close
        // to Improve. The item's own transitions tell the story.
        let history: Vec<StageTransition> =
            read_lines(&item_file(&temp.path, TRANSITIONS, &item, "jsonl"))
                .unwrap()
                .iter()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        assert_eq!(
            history
                .iter()
                .map(|t| (t.from, t.to))
                .collect::<Vec<_>>(),
            vec![
                (None, Stage::Release),
                (Some(Stage::Release), Stage::Improve)
            ],
            "the merge moved to Release (the second merge stayed put), the fresh closure to Improve; the stale closure moved nothing"
        );
        assert_eq!(stage_of(&temp.path, &item).unwrap(), Some(Stage::Improve));

        // The second PR's closure did not get blocked by the first
        // merge's pointer — the regression the issue calls out.
        assert_eq!(
            handoff_of(&temp.path, &item).unwrap().unwrap().pr,
            2,
            "the current handoff is the second PR"
        );
    }

    /// A store without the trigger artifact is a no-op pass
    /// (`Absent`): the feature is strictly opt-in.
    #[test]
    fn a_store_without_the_artifact_never_runs_the_pass() {
        let temp = TempHome::new("absent");
        let store = temp.store();
        let item = ref_of("masoudghanbarii/spiral#1");
        store
            .append(&fact(
                "a",
                "2026-12-13T10:00:00Z",
                &item,
                "pr_merged",
                Some(1),
            ))
            .unwrap();
        assert_eq!(evaluate_pass(&store).unwrap(), PassOutcome::Absent);
        assert!(!store.home().join(DIR).exists(), "the pass created nothing");
    }

    /// Only vocabulary spans are events (issue #131): a span kind out
    /// of the vocabulary fires nothing, an in-vocabulary one does.
    #[test]
    fn the_pass_decides_only_on_vocabulary_spans() {
        let temp = TempHome::new("vocab");
        let store = temp.store();
        migrate_up(&store).unwrap();
        add_rule(
            &temp.path,
            &merge_rule("on-merge", "masoudghanbarii/spiral", Stage::Release),
        )
        .unwrap();
        let item = ref_of("masoudghanbarii/spiral#3");
        // A span kind out of the vocabulary: no event, nothing fires.
        store
            .append(&fact(
                "x",
                "2026-12-13T10:00:00Z",
                &item,
                "smee_stream_open",
                Some(0),
            ))
            .unwrap();
        let report = done(evaluate_pass(&store).unwrap());
        assert_eq!(report.events, 0, "the unknown span was no event");
        assert_eq!(report.dispatches, 0);
        assert!(
            stage_of(&temp.path, &item).unwrap().is_none(),
            "no stage moved"
        );

        store
            .append(&fact(
                "m",
                "2026-12-13T11:00:00Z",
                &item,
                "pr_merged",
                Some(9),
            ))
            .unwrap();
        let report = done(evaluate_pass(&store).unwrap());
        assert_eq!(report.events, 1);
        assert_eq!(report.dispatches, 1);
        assert_eq!(stage_of(&temp.path, &item).unwrap(), Some(Stage::Release));
    }

    /// The trace store's own idempotence is untouched by the trigger
    /// pass: the same span appended twice still dedupes at the trace
    /// layer.
    #[test]
    fn the_trace_store_keeps_its_own_idempotence() {
        let temp = TempHome::new("trace");
        let store = temp.store();
        migrate_up(&store).unwrap();
        let span = fact(
            "dup",
            "2026-12-13T10:00:00Z",
            &ref_of("masoudghanbarii/spiral#2"),
            "pr_merged",
            Some(1),
        );
        assert_eq!(store.append(&span).unwrap(), TraceAppendStatus::Appended);
        assert_eq!(store.append(&span).unwrap(), TraceAppendStatus::Duplicate);
        assert_eq!(
            store
                .read_item(&ref_of("masoudghanbarii/spiral#2"))
                .spans
                .len(),
            1
        );
    }

    /// A cursors file that fails to parse is an error, never a silent
    /// rewind (issue #232): the former `unwrap_or_default` collapsed a
    /// corrupt read to empty cursors — schema `0`, no items — which
    /// rewound every item's newest-processed timestamp to the store's
    /// dawn and re-read its whole history, silently. The same contract
    /// the single-document artifacts already keep (`handoff_of`,
    /// `stage_of`): corruption is `InvalidData` with the path named,
    /// absence is the default.
    #[test]
    fn a_corrupt_cursors_file_errors_instead_of_silently_rewinding() {
        let temp = TempHome::new("corrupt-cursors");
        let store = temp.store();
        assert!(migrate_up(&store).is_ok(), "migrate up");
        assert!(
            add_rule(
                &temp.path,
                &merge_rule("r1", "masoudghanbarii/spiral", Stage::Build)
            )
            .is_ok(),
            "add rule"
        );
        // Corrupt the cursors file the bootstrap wrote.
        let path = temp.path.join(DIR).join(CURSORS);
        assert!(fs::write(&path, "{not json").is_ok(), "corrupt the cursors");
        // The pass refuses to fold state on a cursors read it cannot
        // trust, and names the file.
        let err = evaluate_pass(&store).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(err.to_string().contains("cursors.json"), "{err}");
        // A refresh fails the same way: it never reseeds silently
        // through a read that collapsed to a zero value.
        assert!(migrate_up(&store).is_err());
        // No silent write-back of a default: the corruption is still
        // the file's content.
        assert_eq!(fs::read_to_string(&path).ok().as_deref(), Some("{not json"));
    }
}
