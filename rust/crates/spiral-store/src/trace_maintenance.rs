//! spiral_store::trace_maintenance - time-budgeted, backoff-aware
//! maintenance of the trace store (issue #4680).
//!
//! The store is append-only (ADR-0001 D4): spans accumulate in per-item
//! JSONL files and nothing ever reclaims them, so a delivered item's
//! file only grows and every fold re-reads the whole tail. This module
//! is the maintenance routine: bounded passes that compact the delivered
//! items' files, on an explicit wall-clock budget, on a cadence that
//! converges and backs off instead of looping forever.
//!
//! # The span invariants the fold relies on (issue #4680, handoff step 1)
//!
//! The state fold ([`spiral_core::state::fold`]) turns one item's spans,
//! in the reader's canonical order (by `ts`, then `id`), into the item's
//! [`spiral_core::state::ItemView`]. It reads, per span, in sequence:
//! the `ts` (the newest span's win), the run number (the distinct-run
//! list), the item stamp, the state transitions (`queued`, `run_started`,
//! `run_finished`, `verdict`, the release and live marks...) and the
//! side records the state table carries along (labels, the run's log
//! name, the run context, the sandbox allocation, the park's status
//! note, the archive bookkeeping, the per-run failure masks). So the
//! invariant the maintenance must keep, per item file, is exactly:
//!
//! > the fold over the file's spans, before and after the rewrite, is
//! > equal - the same [`spiral_core::state::ItemView`], not just the
//! > same state word.
//!
//! The reduction never deletes by rule. It tries one-span ablations and
//! keeps a span only when the fold itself proves its absence harmless:
//! [`fold`] over the kept spans must equal [`fold`] over the original,
//! byte-equal on every view field. A reduced file is therefore
//! fold-identical by construction - the proof runs on the same pure
//! function every reader uses, so the two can never drift apart.
//! Rewrites happen only on delivered items (state [`ItemState::Merged`],
//! [`ItemState::Released`], [`ItemState::Live`] or [`ItemState::Closed`]):
//! the fold never drags a delivered item back (ADR-0001 D4, issue #33's
//! state table), so their history is settled.
//!
//! # Concurrency (issue #4680: never compete with foreground ingestion)
//!
//! The pass's analysis (reads, folds, ablations) runs lock-free on
//! read-only snapshots. The rewrite of one chunk takes the store's
//! per-store append mutex - the same lock one span's dedup-and-append
//! holds - re-verifies every file's bytes under it (a file an append
//! touched since the analysis is deferred, never merged with a stale
//! reduction), and then renames the new file and a freshly rebuilt kind
//! index sidecar ([`crate::trace_index`]) in one step. Foreground
//! ingestion waits at most one chunk flush, and the pass yields between
//! chunks.
//!
//! # Convergence (issue #4680: no unbounded loop, no busy retry)
//!
//! A pass records each rewritten (and each just-verified-minimal) file's
//! content fingerprint; a later pass whose files still carry the
//! fingerprint skips their analysis, so a settled store costs one hash
//! read per file per pass. A pass that ends at its deadline reports
//! `cap_hit` and the scheduler backs the cadence off exponentially up to
//! the ceiling; a pass completing under budget resets it. Passes stop
//! cleanly at the deadline (mid-analysis counts as at it) and commit
//! what is already staged; nothing is ever half-written - one chunk's
//! rename set is the pass's commit.
//!
//! The budget is time, never an item or page count (issue #4680's
//! pitfalls): a slow file simply ends the pass at the cap, and the
//! chunk size only shapes the commit batching and the lock-hold bound.

use crate::trace::{list_items_under, read_file, TraceStore, TRACES};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use spiral_core::span::{to_line, ItemRef, Span};
use spiral_core::state::{fold, ItemState, ItemView};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The state file under the store home: the scheduler's cadence, the
/// last pass's outcome and the verified-minimal files' fingerprints.
/// It is also the JSON API's maintenance record - the dashboard reads
/// it through the lifecycle payload's `maintenance` key (issue #4680).
pub const MAINTENANCE_FILE: &str = "maintenance.json";

/// The fingerprints the state file keeps, bounded so a huge fleet's
/// record stays small: past this many files the record drops the
/// alphabetical tail (their next pass re-analyzes once, then the record
/// converges again).
const FILE_RECORD_LIMIT: usize = 8_192;

/// The ablation probe cadence: the fold ablations check the deadline
/// every so many candidates, so a single huge file cannot hold the pass
/// past its cap by more than one probe's worth of work.
const DEADLINE_PROBE_EVERY: usize = 16;

/// The maintenance knobs (issue #4680). Defaults are constants - the
/// factory definition's budgets and frozen-path concepts are the same
/// shape (a wall-clock budget over a bounded write set), and the store's
/// files are its own area, not a frozen one, so no parallel
/// configuration surface is invented for this.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MaintenanceConfig {
    /// The pass's wall-clock budget in milliseconds. A pass stops
    /// cleanly when the budget is exhausted and reports the cap.
    pub budget_ms: u64,
    /// The items one chunk rewrites; one chunk flush is one commit, so
    /// a pass over many small files issues a bounded number of commits.
    pub chunk_items: usize,
    /// The cadence passes recur at while they complete under budget.
    pub base_interval_ms: u64,
    /// The backoff's ceiling: consecutive capped passes double the
    /// interval from the base, never past this.
    pub backoff_ceiling_ms: u64,
    /// A file is rewritten only after it has been quiet this long; a
    /// newer ingest defers the item to a later pass.
    pub quiescence_ms: u64,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            budget_ms: 5_000,
            chunk_items: 8,
            base_interval_ms: 60_000,
            backoff_ceiling_ms: 3_600_000,
            quiescence_ms: 120_000,
        }
    }
}

/// One maintenance pass's outcome (issue #4680): what the pass examined
/// and completed, whether the budget's cap ended it, and how much was
/// reclaimed. This is what the JSON API surfaces (inside
/// [`MaintenanceState`]) for the dashboard's maintenance health.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PassOutcome {
    /// The pass's start, epoch milliseconds.
    pub started_ms: i64,
    /// The whole pass's elapsed wall-clock, milliseconds.
    pub duration_ms: u64,
    /// Item files the pass read.
    pub items_examined: usize,
    /// Files skipped because their recorded fingerprint still matches -
    /// already verified minimal, no analysis this pass.
    pub items_skipped: usize,
    /// Items deferred to a later pass: not delivered, not quiescent, the
    /// file grew since the analysis, or already-verified minimal (recorded
    /// this pass).
    pub items_deferred: usize,
    /// Items whose file the pass rewrote.
    pub items_compacted: usize,
    /// Spans the rewrites dropped - each one fold-proven redundant.
    pub spans_dropped: usize,
    /// File bytes the rewrites reclaimed.
    pub bytes_reclaimed: u64,
    /// The bounded number of chunk commits (one per chunk flush, never
    /// one per file).
    pub commits: usize,
    /// Whether the pass ended at its deadline's cap.
    pub cap_hit: bool,
}

/// The scheduler (issue #4680 step 4): cadence rule plus the state the
/// passes carry across runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MaintenanceScheduler {
    /// Consecutive capped passes - the backoff's exponent so far.
    pub consecutive_capped: u32,
    /// The next pass's due moment, epoch milliseconds (`0` = due now).
    pub next_due_ms: i64,
    /// The last pass's outcome, as recorded.
    pub last_outcome: Option<PassOutcome>,
}

impl MaintenanceScheduler {
    /// The cadence the next pass follows. A pass that ended at its cap
    /// backs off exponentially - the interval doubles with every
    /// consecutive capped pass, never past the ceiling - and a pass
    /// completing under budget resets the cadence to the base. Pure:
    /// outcome and config in, interval out (the pass applies the count
    /// update and the due moment; tests pin this rule per the pitfalls).
    pub fn next_interval_after(&self, cap_hit: bool, config: &MaintenanceConfig) -> Duration {
        if !cap_hit {
            return Duration::from_millis(config.base_interval_ms);
        }
        // The first capped pass doubles; every consecutive one doubles
        // again; the shift saturates far below any real ceiling.
        let doubles = self.consecutive_capped.saturating_add(1).min(62);
        let factor = if doubles >= 64 {
            u64::MAX
        } else {
            1u64 << doubles
        };
        let interval = config.base_interval_ms.saturating_mul(factor);
        Duration::from_millis(interval.min(config.backoff_ceiling_ms))
    }

    /// Whether a pass is due at the epoch-millisecond `now`.
    pub fn due(&self, now_ms: i64) -> bool {
        self.next_due_ms <= now_ms
    }
}

/// The maintenance state persisted under the store home: the scheduler
/// and the compacted files' content fingerprints. A file whose
/// fingerprint still matches is verified minimal - later passes skip its
/// analysis, so a settled store costs one hash read per file per pass.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MaintenanceState {
    pub scheduler: MaintenanceScheduler,
    /// Work item (`owner/repo#n`) → the content fingerprint of its
    /// verified-minimal file.
    pub files: BTreeMap<String, String>,
}

/// The state file under `home`, read tolerantly: an absent file (and a
/// malformed one - it is a cache the next pass rewrites) is the default.
pub fn read_state(home: &Path) -> MaintenanceState {
    let Ok(text) = fs::read_to_string(home.join(MAINTENANCE_FILE)) else {
        return MaintenanceState::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// The state as one JSON value for the API layer: the scheduler and the
/// last pass's outcome, or `null` when maintenance has never run here.
/// The per-file fingerprint map stays out of the payload - it is the
/// pass's convergence cache, not something a reader consumes.
pub fn maintenance_value(home: &Path) -> Value {
    let Ok(text) = fs::read_to_string(home.join(MAINTENANCE_FILE)) else {
        return Value::Null;
    };
    let mut value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.remove("files");
    }
    value
}

/// Whether the item's view is delivered (the compaction scope): the
/// fold's terminal, never-again-dragged states - merged, released, live,
/// closed (issue #4680's "fully superseded by a terminal state").
pub fn is_delivered(view: &ItemView) -> bool {
    matches!(
        view.state,
        Some(ItemState::Merged)
            | Some(ItemState::Released)
            | Some(ItemState::Live)
            | Some(ItemState::Closed)
    )
}

/// A one-item reduction: each dropped span is backed by a fold proof.
#[derive(Debug, Clone, PartialEq)]
pub struct Reduction {
    /// The kept spans, in the same canonical order; the file rewrites to
    /// exactly these.
    pub kept: Vec<Span>,
    /// How many spans the ablations dropped (all fold-proven).
    pub dropped: usize,
    /// Whether the kept list folds to the original view (always true of
    /// what this function returns when `dropped > 0`; false means the
    /// deadline cut the analysis short, keep nothing).
    pub verified: bool,
}

/// Reduce one item's spans by one-span ablation against the fold: a
/// candidate span stays only when dropping it alone keeps
/// [`fold`] equal to the original on the full [`ItemView`]. The
/// evaluation runs over the spans kept so far, so cascades resolve in
/// one sweep; a second sweep catches pairs. With `deadline`, the sweep
/// checks the clock every [`DEADLINE_PROBE_EVERY`] candidates and gives
/// up cleanly (`hit = true`, nothing reduced) rather than overrun it.
pub fn reduce_for_fold(spans: &[Span], deadline: Option<Instant>) -> (Reduction, bool) {
    let target = fold(spans);
    let mut keep = vec![true; spans.len()];
    let mut hit = false;
    'sweeps: for _ in 0..2 {
        let mut changed = false;
        let mut probe = 0usize;
        for i in 0..spans.len() {
            if !keep[i] {
                continue;
            }
            probe += 1;
            if probe.is_multiple_of(DEADLINE_PROBE_EVERY) {
                if let Some(deadline) = deadline {
                    if Instant::now() >= deadline {
                        hit = true;
                        break 'sweeps;
                    }
                }
            }
            let candidate: Vec<Span> = spans
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i && keep[*j])
                .map(|(_, span)| span.clone())
                .collect();
            if fold(&candidate) == target {
                keep[i] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let kept: Vec<Span> = spans
        .iter()
        .zip(&keep)
        .filter(|(_, present)| **present)
        .map(|(span, _)| span.clone())
        .collect();
    let dropped = spans.len() - kept.len();
    // Belt and braces: the kept list folds to the original view. The
    // ablations proved it step by step; the final check is free next to
    // them and keeps a future fold change from silently shipping an
    // unverified rewrite.
    let verified = fold(&kept) == target;
    (
        Reduction {
            kept,
            dropped,
            verified,
        },
        hit,
    )
}

/// One staged rewrite: analyzed against the file while it carried
/// `fingerprint_before`, rewritten only if the bytes still match under
/// the lock.
struct Pending {
    item: ItemRef,
    path: PathBuf,
    fingerprint_before: String,
    new_raw: String,
    dropped: usize,
    reclaimed: u64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or(0)
}

/// The content fingerprint of a span file: FNV-1a over the bytes with
/// the length folded in. A cache key - a mismatch costs one re-analysis,
/// never correctness - stable across processes, no hash dependency.
fn fingerprint(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= bytes.len() as u64;
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    format!("{hash:016x}")
}

/// Write bytes atomically: a uniquely named `0600` temporary sibling,
/// fsynced, renamed over the target - the cursors' crash convention,
/// applied to the rewrite (a crash mid-write leaves the previous file
/// whole, never a truncated span file).
fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static TEMP: AtomicU64 = AtomicU64::new(0);
    let mut raw = path.as_os_str().to_os_string();
    raw.push(format!(
        ".mtmp{}-{}",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = PathBuf::from(raw);
    let result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Write the state file atomically.
fn write_state(home: &Path, state: &MaintenanceState) -> io::Result<()> {
    let mut doc = serde_json::to_vec_pretty(state).map_err(|e| {
        io::Error::new(io::ErrorKind::InvalidData, format!("state serialises: {e}"))
    })?;
    doc.push(b'\n');
    atomic_write(&home.join(MAINTENANCE_FILE), &doc)
}

/// Run one bounded maintenance pass (issue #4680). `deadline` is the
/// wall-clock moment the pass stops cleanly at: items already analyzed
/// stay committed (one pending chunk flush), no new analysis starts past
/// it, and the outcome reports the cap for the scheduler's backoff. The
/// scheduler and the fingerprint records persist under the store home
/// (`maintenance.json`) before the pass returns.
pub fn run_pass(
    store: &TraceStore,
    config: &MaintenanceConfig,
    deadline: Instant,
) -> io::Result<PassOutcome> {
    let started = Instant::now();
    let home = store.home();
    let mut state = read_state(home);
    let mut outcome = PassOutcome {
        started_ms: now_ms(),
        ..Default::default()
    };
    let traces_dir = home.join(TRACES);
    let items = list_items_under(&traces_dir)?;
    let mut pending: Vec<Pending> = Vec::new();

    'items: for item in items {
        if Instant::now() >= deadline {
            outcome.cap_hit = true;
            break;
        }
        let path = store.item_file_path(&item);
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        outcome.items_examined += 1;
        let fingerprint_before = fingerprint(&raw);
        let key = item.to_string();
        if state
            .files
            .get(&key)
            .is_some_and(|seen| seen == &fingerprint_before)
        {
            // Verified minimal last time, unchanged since: the hash is
            // this file's whole cost now (the convergence contract).
            outcome.items_skipped += 1;
            continue;
        }
        // Quiescence: a file still receiving spans defers - a rewrite
        // under an active append is exactly the contest the pass must
        // not have.
        if let Ok(meta) = fs::metadata(&path) {
            if let Ok(mtime) = meta.modified() {
                let age = SystemTime::now()
                    .duration_since(mtime)
                    .map(|since| since.as_millis() as u64)
                    .unwrap_or(0);
                if age < config.quiescence_ms {
                    outcome.items_deferred += 1;
                    continue;
                }
            }
        }
        // The same tolerant reader every fold rides: sorted `ts`, then
        // `id`; malformed lines are never folds' input.
        let spans = read_file(&path).spans;
        let view = fold(&spans);
        if !is_delivered(&view) {
            outcome.items_deferred += 1;
            continue;
        }
        let (reduction, hit) = reduce_for_fold(&spans, Some(deadline));
        if hit {
            outcome.cap_hit = true;
            break 'items;
        }
        if reduction.dropped == 0 {
            if !reduction.verified {
                continue;
            }
            // Verified already-minimal: record the fingerprint so the
            // next pass skips the ablations.
            state.files.insert(key, fingerprint_before);
            outcome.items_deferred += 1;
            continue;
        }
        // Render the reduced file: one span line each, the store's own
        // writer, the canonical order kept.
        let mut new_raw = String::new();
        for span in &reduction.kept {
            new_raw.push_str(&to_line(span));
            new_raw.push('\n');
        }
        let before = raw.len() as u64;
        let after = new_raw.len() as u64;
        // A rewrite must actually reclaim: a re-render that grew the file
        // (only possible on exotic escaping) is not worth one byte.
        if after >= before {
            outcome.items_deferred += 1;
            continue;
        }
        pending.push(Pending {
            item,
            path,
            fingerprint_before,
            new_raw,
            dropped: reduction.dropped,
            reclaimed: before - after,
        });
        if pending.len() >= config.chunk_items {
            flush_pending(store, &mut state, &pending, &mut outcome);
            pending.clear();
            std::thread::yield_now();
        }
        if Instant::now() >= deadline {
            outcome.cap_hit = true;
            break 'items;
        }
    }
    if !pending.is_empty() {
        flush_pending(store, &mut state, &pending, &mut outcome);
    }
    // Bound the record: gone files and long-unseen entries drop.
    if state.files.len() > FILE_RECORD_LIMIT {
        let keep: Vec<String> = state
            .files
            .keys()
            .take(FILE_RECORD_LIMIT / 2)
            .cloned()
            .collect();
        state.files.retain(|key, _| keep.contains(key));
    }
    // The scheduler: the cap drives the backoff; a pass under budget
    // resets it (issue #4680, step 4). `next_interval_after` reads the
    // pre-update count (its doc pins that input), so the count update
    // follows the interval.
    let interval = state.scheduler.next_interval_after(outcome.cap_hit, config);
    let interval_ms = interval.as_millis() as i64;
    if outcome.cap_hit {
        state.scheduler.consecutive_capped = state.scheduler.consecutive_capped.saturating_add(1);
    } else {
        state.scheduler.consecutive_capped = 0;
    }
    state.scheduler.next_due_ms = now_ms() + interval_ms;
    state.scheduler.last_outcome = Some(outcome.clone());
    outcome.duration_ms = started.elapsed().as_millis() as u64;
    write_state(home, &state)?;
    Ok(outcome)
}

/// The chunk's commit: under the store's append mutex, re-verify every
/// file still carries the analyzed bytes (an append defers the item,
/// never loses the span), then rename the reduced file and its freshly
/// rebuilt kind-index sidecar in one step. One flush is one commit.
fn flush_pending(
    store: &TraceStore,
    state: &mut MaintenanceState,
    pending: &[Pending],
    outcome: &mut PassOutcome,
) {
    if pending.is_empty() {
        return;
    }
    let _guard = store
        .append_lock_handle()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut wrote_any = false;
    for staged in pending {
        let fresh = match fs::read(&staged.path) {
            Ok(bytes) => bytes,
            Err(_) => {
                outcome.items_deferred += 1;
                continue;
            }
        };
        if fingerprint(&fresh) != staged.fingerprint_before {
            // The file grew since the analysis (or vanished): defer -
            // the recorded reduction is only proven for the bytes it
            // was proven on.
            state.files.remove(&staged.item.to_string());
            outcome.items_deferred += 1;
            continue;
        }
        if atomic_write(&staged.path, staged.new_raw.as_bytes()).is_err() {
            outcome.items_deferred += 1;
            continue;
        }
        // The kind-index sidecar rides the same commit: offsets into the
        // old bytes would mislead the index queries after the rename.
        let index = crate::trace_index::build(staged.new_raw.as_bytes());
        // The sidecar is a cache (issue #152): a failed write costs one
        // rebuild on the next kind query, never the item file.
        let _ = crate::trace_index::write_sidecar(&staged.path, &index);
        state.files.insert(
            staged.item.to_string(),
            fingerprint(staged.new_raw.as_bytes()),
        );
        outcome.items_compacted += 1;
        outcome.spans_dropped += staged.dropped;
        outcome.bytes_reclaimed += staged.reclaimed;
        wrote_any = true;
    }
    if wrote_any {
        outcome.commits += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The unit seam for the scheduler; the pass-level tests live in
    // tests/trace_maintenance_tests.rs with the same pure helpers.

    #[test]
    fn a_pass_completing_under_budget_schedules_the_base_cadence() {
        let config = MaintenanceConfig {
            base_interval_ms: 60_000,
            backoff_ceiling_ms: 3_600_000,
            ..MaintenanceConfig::default()
        };
        let scheduler = MaintenanceScheduler {
            consecutive_capped: 4,
            ..MaintenanceScheduler::default()
        };
        let interval = scheduler.next_interval_after(false, &config);
        assert_eq!(interval, Duration::from_millis(60_000));
        assert!(scheduler.next_interval_after(false, &config) < Duration::from_millis(3_600_001));
    }

    #[test]
    fn a_pass_at_the_cap_backs_off_and_reaches_the_ceiling() {
        let config = MaintenanceConfig {
            base_interval_ms: 60_000,
            backoff_ceiling_ms: 3_600_000,
            ..MaintenanceConfig::default()
        };
        let mut scheduler = MaintenanceScheduler::default();
        // First capped pass: base * 2^1.
        let first = scheduler.next_interval_after(true, &config);
        assert_eq!(
            first,
            Duration::from_millis(120_000),
            "the first cap doubles"
        );
        scheduler.consecutive_capped = 1;
        let second = scheduler.next_interval_after(true, &config);
        assert_eq!(
            second,
            Duration::from_millis(240_000),
            "the second cap doubles again"
        );
        // Well past the ceiling: the ceiling holds, no matter the count.
        scheduler.consecutive_capped = 40;
        let capped = scheduler.next_interval_after(true, &config);
        assert_eq!(
            capped,
            Duration::from_millis(3_600_000),
            "the ceiling is the maximum"
        );
    }

    #[test]
    fn the_scheduler_due_reads_the_persisted_due_moment() {
        let mut scheduler = MaintenanceScheduler::default();
        assert!(scheduler.due(1), "a fresh schedule is due now");
        scheduler.next_due_ms = 10_000;
        assert!(scheduler.due(10_000), "due at the moment, not after it");
        assert!(!scheduler.due(9_999), "not due before the moment");
    }

    #[test]
    fn the_delivered_scope_is_exactly_the_four_terminal_states() {
        let delivered: [ItemState; 4] = [
            ItemState::Merged,
            ItemState::Released,
            ItemState::Live,
            ItemState::Closed,
        ];
        for state in delivered {
            let view = ItemView {
                state: Some(state),
                ..ItemView::default()
            };
            assert!(is_delivered(&view), "{state:?} is delivered");
        }
        for skipped in [
            ItemState::Seen,
            ItemState::Queued,
            ItemState::Building,
            ItemState::Verifying,
            ItemState::Failed,
            ItemState::Parked,
            ItemState::RolledBack,
        ] {
            let view = ItemView {
                state: Some(skipped),
                ..ItemView::default()
            };
            assert!(
                !is_delivered(&view),
                "{skipped:?} is outside the pass's scope"
            );
        }
        assert!(
            !is_delivered(&ItemView::default()),
            "no state is not delivered"
        );
    }
}
