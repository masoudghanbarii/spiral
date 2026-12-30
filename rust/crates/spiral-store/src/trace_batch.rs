//! spiral_store::trace_batch - the batch query layer of the trace store
//! (issue #179).
//!
//! The fleet listing endpoints used to resolve the store one work item at
//! a time - `list_items()` (a directory walk) followed by one
//! [`TraceStore::read_item`] call per item - an N+1 query pattern: a
//! 100-item listing issued 101 store queries and 100 separate file
//! open/read sequences. This layer replaces that loop with bulk fetches:
//!
//!   - [`TraceStore::read_all_items`] reads every item's trace in **one**
//!     directory pass - one store query, one read per trace file, spans
//!     grouped into the reader-ordered map everything downstream already
//!     expects (keys owner, repo, issue; spans `ts` then `id` per file).
//!     Above a small serial boundary the trace files read through a
//!     bounded-parallel fetcher (the machine's parallelism, capped), so
//!     the one pass is also the fast pass.
//!   - [`TraceStore::read_items`] reads a named identifier set, deduplicated
//!     first-occurrence-wins and **chunked** at a configurable boundary
//!     ([`DEFAULT_CHUNK`] = 200 - each chunk's fetch reads at most that many
//!     files, the safe bound the issue's parameter-limit pitfall demands),
//!     every chunk merged transparently into one map.
//!
//! Both never fail per item: an absent item reads as an empty trace,
//! exactly like [`TraceStore::read_item`] (ADR-0001 D4), so bulk results
//! stay in parity with the single-item reads they replace. The one
//! fallible seam is the directory listing of the all-items fetch, which
//! propagates I/O errors just like `list_items` did - endpoints keep
//! their existing error payload path.
//!
//! [`BatchStats`] is the regression seam: `store_ops` counts the **store
//! read operations issued** - the bulk pattern stays constant (one per
//! chunk) while the per-item pattern grew with the fleet - and
//! `files_read` counts the trace files opened.

use crate::trace::{read_file, ItemTrace, FLEET, TRACES};
use spiral_core::span::ItemRef;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

/// The default chunk boundary of the explicit-identifier fetch
/// ([`TraceStore::read_items`]): identifiers are served in groups of at
/// most this many, one fetch per group - under every practical
/// parameter/file-handle limit, large sets merged transparently.
pub const DEFAULT_CHUNK: usize = 200;

/// The read-operation counts one bulk fetch issued.
///
/// `store_ops` counts store read operations (one per chunk fetch; zero
/// for an empty identifier set - no query is issued at all),
/// `files_read` counts the trace file bytes actually read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchStats {
    /// The store read operations issued: 1 per chunk fetch of the
    /// explicit-identifier fetch, 1 for the all-items pass, 0 for an
    /// empty input. The N+1 regression seam - the per-item pattern
    /// counted one more per item.
    pub store_ops: usize,
    /// The trace files opened across the fetches.
    pub files_read: usize,
}

/// One bulk fetch's results: every fetched item's trace in the reader's
/// canonical order, plus the fetch's [`BatchStats`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BatchTraces {
    /// Per-item traces, keyed in the store's canonical order (owner,
    /// repo, issue - the order `list_items` returned). Identifiers
    /// requested but absent from the store carry an empty trace, like a
    /// single-item read of them would.
    pub traces: BTreeMap<ItemRef, ItemTrace>,
    /// The fetch's operation counts.
    pub stats: BatchStats,
}

impl BatchTraces {
    /// Every trace's parse-error count, summed the way the endpoints
    /// summed per-item `ItemTrace::parse_errors`. Read this **before**
    /// [`BatchTraces::into_spans`] consumes the map.
    pub fn parse_errors(&self) -> usize {
        self.traces.values().map(|trace| trace.parse_errors).sum()
    }

    /// The items whose trace file exists and could not be read (issue
    /// #5002), in item order, each with its [`ItemTrace::fault`]. Read
    /// this before [`BatchTraces::into_spans`].
    pub fn unreadable(&self) -> Vec<(ItemRef, String)> {
        self.traces
            .iter()
            .filter_map(|(item, trace)| Some((item.clone(), trace.fault.clone()?)))
            .collect()
    }

    /// The fetch consumed into per-item span lists (the shape the pure
    /// folds read), with the summed parse-error count.
    pub fn into_spans(self) -> (BTreeMap<ItemRef, Vec<spiral_core::span::Span>>, usize) {
        let parse_errors = self.parse_errors();
        let spans = self
            .traces
            .into_iter()
            .map(|(item, trace)| (item, trace.spans))
            .collect();
        (spans, parse_errors)
    }
}

/// The all-items bulk fetch: every item's trace, one store query, one
/// read per trace file. The listing errors propagate exactly like
/// `list_items`' did (an unreadable `traces/` is the endpoint's existing
/// error path); file-level reads keep the tolerant reader semantics.
pub(crate) fn read_all(home: &Path) -> io::Result<BatchTraces> {
    // The walk stays serial (directories are cheap); the reads below it
    // go through the bounded-parallel fetcher.
    let mut wanted: Vec<(ItemRef, std::path::PathBuf)> = Vec::new();
    for repo_dir in fs::read_dir(home.join(TRACES))?.flatten() {
        let name = repo_dir.file_name();
        let name = name.to_string_lossy();
        if name == FLEET || !repo_dir.path().is_dir() {
            continue;
        }
        // `owner__repo`: GitHub owners (users and orgs) never contain
        // underscores, so the first separator is the boundary; repos may
        // contain `__` and stay intact (list_items' rule).
        let Some((owner, repo)) = name.split_once("__") else {
            continue;
        };
        for file in fs::read_dir(repo_dir.path())?.flatten() {
            let file_name = file.file_name();
            let file_name = file_name.to_string_lossy();
            let Some(issue) = file_name.strip_suffix(".jsonl") else {
                continue;
            };
            let Ok(issue) = issue.parse::<u64>() else {
                continue;
            };
            let item = ItemRef {
                owner: owner.into(),
                repo: repo.into(),
                issue,
            };
            wanted.push((item, file.path()));
        }
    }
    let files_read = wanted.len();
    let traces = fetch_files(&wanted);
    Ok(BatchTraces {
        traces,
        stats: BatchStats {
            store_ops: 1, // one bulk query - the all-items pass
            files_read,
        },
    })
}

/// The fetcher's serial boundary: fewer trace files than this read one
/// after another - spawning threads would cost more than it saves.
const PARALLEL_THRESHOLD: usize = 16;

/// The fetcher's shard count: the machine's parallelism, capped - a
/// listing is I/O-shaped, and unbounded threads never help it.
fn shard_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8)
}

/// The bounded-parallel read of a resolved (item, path) set: below the
/// threshold one file after another, above it the set shuffled across
/// capped worker threads, each doing the same tolerant [`read_file`].
/// Every file read exactly once; the map merge is deterministic because
/// the keys are unique, whatever order the shards land in.
fn fetch_files(wanted: &[(ItemRef, std::path::PathBuf)]) -> BTreeMap<ItemRef, ItemTrace> {
    let serial = || {
        wanted
            .iter()
            .map(|(item, path)| (item.clone(), read_file(path)))
            .collect()
    };
    let shards = shard_count();
    if wanted.len() <= PARALLEL_THRESHOLD || shards <= 1 {
        return serial();
    }
    // Equal-size shards (file counts are similar, so the balance is
    // close enough); each shard owns its file set, no sharing.
    let per = wanted.len().div_ceil(shards);
    let mut traces = BTreeMap::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for group in wanted.chunks(per) {
            handles.push(scope.spawn(|| {
                group
                    .iter()
                    .map(|(item, path)| (item.clone(), read_file(path)))
                    .collect::<Vec<(ItemRef, ItemTrace)>>()
            }));
        }
        for handle in handles {
            for (item, trace) in handle.join().expect("a read shard cannot panic") {
                traces.insert(item, trace);
            }
        }
    });
    traces
}

/// The explicit-identifier bulk fetch: the deduplicated identifier set,
/// chunked at `chunk` (a zero or one chunk size still terminates - one
/// item per fetch), each chunk one fetch over the repos it names.
/// Directory-listing failures degrade to that repo's items reading empty
/// (the parity of a single-item read of an absent item - never a crash,
/// never a partial silent success that differs from per-item reads).
pub(crate) fn read_named(home: &Path, items: &[ItemRef], chunk: usize) -> BatchTraces {
    let mut traces: BTreeMap<ItemRef, ItemTrace> = BTreeMap::new();
    let mut stats = BatchStats::default();
    if items.is_empty() {
        return BatchTraces { traces, stats }; // zero queries: nothing to fetch
    }
    // Deduplicate first-occurrence-wins: a repeated identifier is one
    // fetch, not one per mention (parity - the map it returns is keyed,
    // so a duplicate never doubled anything).
    let mut seen: HashSet<ItemRef> = HashSet::new();
    let unique: Vec<ItemRef> = items
        .iter()
        .filter(|item| seen.insert((*item).clone()))
        .cloned()
        .collect();
    let chunk = chunk.max(1);
    for group in unique.chunks(chunk) {
        stats.store_ops += 1; // one fetch per chunk
        stats.files_read += read_chunk(home, group, &mut traces);
    }
    BatchTraces { traces, stats }
}

/// One chunk's fetch: the chunk's items grouped by repo directory, each
/// repository listed once, its requested trace files read once each.
/// Every requested item ends in the map (absent files as empty traces);
/// identifiers of a directory that cannot be listed degrade to empty the
/// same way a single-item read does. Returns the files read.
fn read_chunk(home: &Path, items: &[ItemRef], traces: &mut BTreeMap<ItemRef, ItemTrace>) -> usize {
    // The chunk grouped by repository - one listing per repo, never one
    // probe per file (the per-item pattern this layer retires).
    let mut groups: BTreeMap<(String, String), Vec<u64>> = BTreeMap::new();
    for item in items {
        groups
            .entry((item.owner.clone(), item.repo.clone()))
            .or_default()
            .push(item.issue);
    }
    let mut files_read = 0usize;
    for ((owner, repo), issues) in groups {
        let dir = home.join(TRACES).join(format!("{}__{}", owner, repo));
        let wanted: HashSet<u64> = issues.into_iter().collect();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            // No such repository (or an unreadable directory): every one
            // of the chunk's items in it reads empty - the parity of
            // read_item on absence.
            Err(_) => {
                for item in items.iter().filter(|i| i.owner == owner && i.repo == repo) {
                    traces.insert(item.clone(), ItemTrace::default());
                }
                continue;
            }
        };
        let mut present: BTreeMap<u64, std::path::PathBuf> = BTreeMap::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(stem) = name.strip_suffix(".jsonl") else {
                continue;
            };
            let Ok(issue) = stem.parse::<u64>() else {
                continue;
            };
            if wanted.contains(&issue) {
                present.insert(issue, entry.path());
            }
        }
        // The present files go through the shared bounded-parallel
        // fetcher; every requested item ends in the map afterwards -
        // present files with their spans, absent ones empty (never-fail
        // reads).
        let fetch: Vec<(ItemRef, std::path::PathBuf)> = present
            .iter()
            .map(|(issue, path)| {
                (
                    ItemRef {
                        owner: owner.clone(),
                        repo: repo.clone(),
                        issue: *issue,
                    },
                    path.clone(),
                )
            })
            .collect();
        let fetched = fetch_files(&fetch);
        files_read += fetched.len();
        for (item, trace) in fetched {
            traces.insert(item, trace);
        }
        for issue in wanted {
            traces
                .entry(ItemRef {
                    owner: owner.clone(),
                    repo: repo.clone(),
                    issue,
                })
                .or_default();
        }
    }
    files_read
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{AppendStatus, TraceStore};
    use spiral_core::span::{span_id, Stage};
    use std::fs;
    use std::path::PathBuf;

    fn span(ts: &str, item: &str, entry: &str) -> spiral_core::span::Span {
        let source = "daemon";
        let raw = format!("{ts}-{item}");
        spiral_core::span::Span::new(
            span_id(source, &raw),
            ts.into(),
            Some(item.parse().unwrap()),
            Some(11),
            Stage::Build,
            "run_started",
            source,
            "3fa9c1e2b7d0",
            serde_json::json!({ "entry": entry })
                .as_object()
                .unwrap()
                .clone(),
        )
    }

    fn item(n: u64) -> ItemRef {
        ItemRef {
            owner: "owner".into(),
            repo: "repo".into(),
            issue: n,
        }
    }

    /// A unique temp home, removed on drop (the trace_tests pattern).
    struct TempHome(PathBuf);

    impl TempHome {
        fn store(&self) -> TraceStore {
            TraceStore::open(&self.0).expect("fresh store opens")
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            if self.0.exists() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }

    fn seeded(count: u64, per_file: usize) -> (TempHome, TraceStore) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let uid = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let home = TempHome(std::env::temp_dir().join(format!(
            "spiral-trace-batch-unit-{}-{uid}",
            std::process::id()
        )));
        let _ = fs::remove_dir_all(&home.0);
        let store = home.store();
        for n in 1..=count {
            for s in 0..per_file {
                let ts = format!("2026-12-10T21:{:02}:{:02}Z", s % 60, n % 60);
                assert_eq!(
                    store
                        .append(&span(&ts, &format!("owner/repo#{n}"), "x"))
                        .unwrap(),
                    AppendStatus::Appended
                );
            }
        }
        (home, store)
    }

    /// A chunk smaller than the set splits per chunk and still returns
    /// everything; a zero chunk is clamped to one-item fetches - the
    /// parameter-limit bound can be tightened without losing items.
    #[test]
    fn tiny_chunk_still_terminates_and_splits_per_chunk() {
        let (_home, store) = seeded(5, 1);
        let items: Vec<ItemRef> = (1..=5).map(item).collect();
        let batch = read_named(store.home(), &items, 1);
        assert_eq!(batch.stats.store_ops, 5);
        assert_eq!(batch.traces.len(), 5);
        assert_eq!(batch.stats.files_read, 5);
        let batch0 = read_named(store.home(), &items, 0);
        assert_eq!(batch0.traces.len(), 5);
        assert_eq!(batch0.stats.store_ops, 5);
    }

    /// Empty input issues zero queries at the layer level too.
    #[test]
    fn empty_named_fetch_costs_nothing() {
        let (_home, store) = seeded(1, 1);
        let batch = read_named(store.home(), &[], 200);
        assert!(batch.traces.is_empty());
        assert_eq!(batch.stats, BatchStats::default());
    }

    /// The chunk fetch groups by repository: one listing per repo in a
    /// chunk, never one probe per file.
    #[test]
    fn chunk_groups_by_repository() {
        let (_home, store) = seeded(2, 1);
        // Two repositories named in one chunk: 1 store op, 2 listings, and
        // only the present repo's file read.
        let ghost = ItemRef {
            owner: "other".into(),
            repo: "repo".into(),
            issue: 1,
        };
        let batch = read_named(store.home(), &[item(1), ghost.clone()], 200);
        assert_eq!(batch.stats.store_ops, 1);
        assert_eq!(batch.stats.files_read, 1, "the ghost repo has no files");
        assert!(batch.traces[&ghost].spans.is_empty());
        assert_eq!(batch.traces[&item(1)].spans.len(), 1);
    }
}
