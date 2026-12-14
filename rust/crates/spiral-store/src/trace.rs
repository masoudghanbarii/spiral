//! spiral_store::trace — the append-only JSONL trace store (ADR-0001 D4,
//! issue #12, F2). The factory's memory: one file per work item plus a
//! daily file for spans that belong to no item, everything append-only,
//! with reader-side tolerance for malformed lines.
//!
//! File layout under the store home (`$SPIRAL_HOME`; on macOS the default
//! is `~/Library/Application Support/spiral`, elsewhere `~/.spiral`):
//!
//! ```text
//! traces/<owner>__<repo>/<issue>.jsonl   every span for one work item
//! traces/_fleet/<yyyy-mm-dd>.jsonl       spans belonging to no item
//! cursors/<source>.json                  per-source ingest positions
//! ```
//!
//! Directories are created `0700`, files `0600` (ADR-0001 D12): traces
//! contain repository content and stay owner-only. Appends write one line
//! per span; a span whose id is already in the target file is not written
//! again, so ingest is idempotent (ADR-0001 D4). A full scan of a file is
//! cheap at this volume (ADR-0001 D4), which is what dedup and reads do.

use spiral_core::span::{parse_line, to_line, ItemRef, Span};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// Directory names under the store home (ADR-0001 D4).
const TRACES: &str = "traces";
/// Directory name for per-source ingest positions (ADR-0001 D4).
const CURSORS: &str = "cursors";
/// The subdirectory of `traces/` holding spans that belong to no work item.
const FLEET: &str = "_fleet";

/// The store's home (ADR-0001 D4, issue #82): `$SPIRAL_HOME` when set
/// (and non-empty), otherwise the platform's app-support folder — on macOS
/// `~/Library/Application Support/spiral`, a folder a plain app reads and
/// writes without tripping a privacy prompt (TCC guards the home folder's
/// ordinary subfolders, not its app-support one) — and anywhere else
/// `~/.spiral`.
pub fn spiral_home() -> PathBuf {
    if let Ok(home) = env::var("SPIRAL_HOME") {
        if !home.is_empty() {
            return PathBuf::from(home);
        }
    }
    let leaf = if cfg!(target_os = "macos") {
        "Library/Application Support/spiral"
    } else {
        ".spiral"
    };
    match env::var("HOME") {
        Ok(home) if !home.is_empty() => PathBuf::from(home).join(leaf),
        // No HOME at all: stay relative rather than guess an absolute
        // path. Callers that care always set SPIRAL_HOME.
        _ => PathBuf::from(".spiral"),
    }
}

/// The outcome of an append. A `Duplicate` is a success: the span was
/// already in the store, nothing was written, and the caller carries on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendStatus {
    /// The span line was appended.
    Appended,
    /// The target file already holds a span with this id; not written.
    Duplicate,
}

/// Everything about one work item (or one fleet day) read back from the
/// store. Malformed lines are skipped and counted in `parse_errors`, and
/// the valid spans stay, sorted by `ts`, then `id` (ADR-0001 D4).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ItemTrace {
    pub spans: Vec<Span>,
    pub parse_errors: usize,
}

/// The append-only JSONL trace store rooted at a home directory.
#[derive(Debug)]
pub struct TraceStore {
    home: PathBuf,
    /// The read-pass counter (issue #179): every listing's read operations
    /// are measurable, so the N+1 pitfall has a number to fail on — a
    /// single-item read costs one pass, a bulk read one pass per chunk.
    read_passes: AtomicUsize,
}

impl Clone for TraceStore {
    fn clone(&self) -> TraceStore {
        TraceStore {
            home: self.home.clone(),
            read_passes: AtomicUsize::new(self.read_passes.load(Ordering::Relaxed)),
        }
    }
}

impl TraceStore {
    /// The bulk read's default chunk (issue #179): 200 identifiers per
    /// read pass, safely under the ~250-parameter limit the pitfall
    /// names, merged transparently across chunks.
    pub const DEFAULT_CHUNK: usize = 200;
    /// The most reader threads one read pass fans out to (issue #179),
    /// also capped by the machine's own parallelism (capped at 16 so a
    /// 100-core box never spawns 100 listeners a second). The results
    /// assemble after the joins, so the map stays deterministic no matter
    /// how the work split.
    const MAX_READ_WORKERS: usize = 16;

    /// Open (or create) a store under `home`: creates `home`, `traces/`
    /// and `cursors/` with mode `0700` as needed (ADR-0001 D4). The home
    /// itself is included, so a fresh `$SPIRAL_HOME` is private from the
    /// first byte; an already-correct directory is left untouched, and an
    /// existing lax one is tightened back to `0700` (ADR-0001 D12).
    pub fn open(home: impl Into<PathBuf>) -> io::Result<TraceStore> {
        let home = home.into();
        for dir in [&home, &home.join(TRACES), &home.join(CURSORS)] {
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
        Ok(TraceStore {
            home,
            read_passes: AtomicUsize::new(0),
        })
    }

    /// The store home, under which `traces/` and `cursors/` live.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The file holding one item's spans:
    /// `traces/<owner>__<repo>/<issue>.jsonl`.
    fn item_path(&self, item: &ItemRef) -> PathBuf {
        self.home
            .join(TRACES)
            .join(format!("{}__{}", item.owner, item.repo))
            .join(format!("{}.jsonl", item.issue))
    }

    /// The one item's trace file, made public for the API's
    /// trace-download route (issue #124) — same file [`Self::read_item`]
    /// reads, exposed as a path so a route can stream the bytes as
    /// they sit, without re-serializing the spans.
    pub fn item_file_path(&self, item: &ItemRef) -> PathBuf {
        self.item_path(item)
    }

    /// The file holding one fleet day's spans:
    /// `traces/_fleet/<yyyy-mm-dd>.jsonl`.
    fn fleet_path(&self, date: &str) -> PathBuf {
        self.home
            .join(TRACES)
            .join(FLEET)
            .join(format!("{date}.jsonl"))
    }

    /// Which file a span belongs to: per item for spans with an item, per
    /// `ts` date for spans without one (ADR-0001 D4).
    fn target_of(&self, span: &Span) -> io::Result<PathBuf> {
        match &span.item {
            Some(item) => Ok(self.item_path(item)),
            None => Ok(self.fleet_path(date_of(&span.ts)?)),
        }
    }

    /// Append one span to its target file. The span line is written once;
    /// a span whose id is already present in the target file is returned
    /// as [`AppendStatus::Duplicate`] and nothing is written. The file is
    /// created with mode `0600` on first append, its directory with
    /// `0700` (ADR-0001 D12).
    pub fn append(&self, span: &Span) -> io::Result<AppendStatus> {
        // Nothing malformed may reach a file: a later read would count the
        // line as an error, so reject it here instead.
        span.validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let path = self.target_of(span)?;
        if let Some(parent) = path.parent() {
            if let Err(e) = fs::create_dir(parent) {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("could not create {}: {e}", parent.display()),
                    ));
                }
            }
            enforce_dir_mode(parent, 0o700)?;
        }
        if self.has_id(&path, &span.id)? {
            return Ok(AppendStatus::Duplicate);
        }
        // `mode` applies only when the file is created here (ADR-0001 D12).
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| {
                io::Error::new(e.kind(), format!("could not open {}: {e}", path.display()))
            })?;
        file.write_all(to_line(span).as_bytes())?;
        file.write_all(b"\n")?;
        Ok(AppendStatus::Appended)
    }

    /// Whether a parsed span in the file already carries this id. Lines
    /// that do not parse cannot match: they are malformed, and their id —
    /// if any — is not schema-valid enough to read.
    fn has_id(&self, path: &Path, id: &str) -> io::Result<bool> {
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(io::Error::new(e.kind(), e.to_string())),
        };
        for line in content.lines() {
            if line.is_empty() {
                continue;
            }
            if let Ok(other) = parse_line(line) {
                if other.id == id {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Everything about one work item. An item never seen returns an empty
    /// trace, so readers never fail on absence (ADR-0001 D4); malformed
    /// lines are skipped and counted. One read pass (issue #179).
    pub fn read_item(&self, item: &ItemRef) -> ItemTrace {
        self.read_passes.fetch_add(1, Ordering::Relaxed);
        read_file(&self.item_path(item))
    }

    /// Everything for one fleet day, in `read_item`'s shape. A day never
    /// seen (or a `date` that is not `yyyy-mm-dd`) returns an empty trace.
    /// One read pass (issue #179).
    pub fn read_fleet(&self, date: &str) -> ItemTrace {
        self.read_passes.fetch_add(1, Ordering::Relaxed);
        match date_of(date) {
            Ok(date) => read_file(&self.fleet_path(date)),
            Err(_) => ItemTrace::default(),
        }
    }

    /// How many read passes the store has issued (issue #179): one per
    /// [`Self::read_item`] / [`Self::read_fleet`] call, one per chunk of a
    /// bulk read. The N+1 regression test's evidence — a listing's store
    /// reads must stay a small constant regardless of the item count.
    pub fn read_passes(&self) -> usize {
        self.read_passes.load(Ordering::Relaxed)
    }

    /// One bulk read of any number of work items (issue #179): a
    /// `Vec<ItemRef>` in, a map of every requested item's trace out, read
    /// in `Self::DEFAULT_CHUNK`-sized passes. Identifiers repeat nothing:
    /// the map's keys deduplicate the input. Items never seen carry the
    /// ordinary empty trace, and the map holds every requested item.
    pub fn read_items(&self, items: &[ItemRef]) -> BTreeMap<ItemRef, ItemTrace> {
        self.read_items_chunked(items, Self::DEFAULT_CHUNK)
    }

    /// The chunked bulk read (issue #179): identifiers are read in passes
    /// of `chunk_size` (one read pass per chunk, `0` treated as 1 so a
    /// misconfigured size cannot loop forever), and the passes' results
    /// merge transparently into one map in the store's own order. Chunks
    /// fan out over at most [`MAX_READ_WORKERS`] bounded reader threads —
    /// the open + parse of one chunk's files overlaps, which is where the
    /// listing latency drops — while the returned map is assembled from
    /// the merged results on the calling thread, so it is deterministic
    /// order- and content-wise; parity with single-item reads is exact.
    pub fn read_items_chunked(
        &self,
        items: &[ItemRef],
        chunk_size: usize,
    ) -> BTreeMap<ItemRef, ItemTrace> {
        // Deduplicated in the map's own order: a repeated identifier is
        // read once, exactly once carried in the result.
        let mut wanted: Vec<&ItemRef> = items.iter().collect();
        wanted.sort_unstable();
        wanted.dedup();
        let chunk = chunk_size.max(1);
        let mut out = BTreeMap::new();
        for group in wanted.chunks(chunk) {
            self.read_passes.fetch_add(1, Ordering::Relaxed);
            out.extend(self.read_group(group));
        }
        out
    }

    /// One read pass over one chunk's files (issue #179): every file in
    /// the chunk read once through the ordinary reader, split into
    /// disjoint slices across bounded reader threads when the chunk has
    /// the volume for the fan-out to be worth spawning. Each worker owns
    /// its slice's map, the joins merge them on the calling thread, and
    /// whatever a failed spawn left unread the calling thread reads
    /// sequentially — the pass's result is identical either way.
    fn read_group(&self, group: &[&ItemRef]) -> BTreeMap<ItemRef, ItemTrace> {
        let parallelism = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let workers = group.len().min(Self::MAX_READ_WORKERS).min(parallelism);
        if workers <= 1 {
            return group
                .iter()
                .map(|item| ((*item).clone(), read_file(&self.item_path(item))))
                .collect();
        }
        let slice_len = group.len().div_ceil(workers);
        let mut out = BTreeMap::new();
        let mut unread: Vec<(usize, usize)> = Vec::new();
        thread::scope(|scope| {
            let mut handles = Vec::new();
            for w in 0..workers {
                let lo = w * slice_len;
                let hi = (lo + slice_len).min(group.len());
                if lo >= hi {
                    break;
                }
                let (group, slice) = (group, (lo, hi));
                let spawned = thread::Builder::new()
                    .name("spiral-read".into())
                    .spawn_scoped(scope, move || {
                        let mut local = BTreeMap::new();
                        for item in &group[slice.0..slice.1] {
                            local.insert((*item).clone(), read_file(&self.item_path(item)));
                        }
                        local
                    });
                match spawned {
                    Ok(handle) => handles.push(handle),
                    Err(_) => unread.push((lo, hi)), // read below, never skipped
                }
            }
            for handle in handles {
                if let Ok(local) = handle.join() {
                    out.extend(local);
                }
            }
        });
        for (lo, hi) in unread {
            for item in &group[lo..hi] {
                out.insert((*item).clone(), read_file(&self.item_path(item)));
            }
        }
        out
    }

    /// Every fleet span the store holds — the item-less spans (issue
    /// #34's watch: probes, deploy runs, the item-less action spans),
    /// day by day, each day's spans in the usual order (`ts`, then
    /// `id`). A `_fleet` directory that cannot be listed is an empty
    /// list: item-less evidence the pass decides from, never a store
    /// contract the reader fails on (ADR-0001 D4). The file names are
    /// dates, so the sort orders the days.
    pub fn fleet_spans(&self) -> Vec<Span> {
        let mut files: Vec<PathBuf> = match fs::read_dir(self.home.join(TRACES).join(FLEET)) {
            Ok(entries) => entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
                .collect(),
            Err(_) => return Vec::new(),
        };
        files.sort();
        let mut spans = Vec::new();
        for file in files {
            spans.extend(read_file(&file).spans);
        }
        spans
    }

    /// Every fleet day the store holds, as the `yyyy-mm-dd` stem of its
    /// `traces/_fleet/` file, sorted. Odd entries are skipped, never
    /// fatal; readers use it to walk the item-less spans day by day
    /// with [`Self::read_fleet`].
    pub fn fleet_dates(&self) -> Vec<String> {
        let mut dates = Vec::new();
        let Ok(entries) = fs::read_dir(self.home.join(TRACES).join(FLEET)) else {
            return dates;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(date) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if date_of(date).is_ok() {
                dates.push(date.to_string());
            }
        }
        dates.sort();
        dates
    }

    /// Every work item that has a trace file, sorted owner, repo, issue.
    /// Unreadable or odd entries are skipped, never fatal.
    pub fn list_items(&self) -> io::Result<Vec<ItemRef>> {
        let mut items = Vec::new();
        for entry in fs::read_dir(self.home.join(TRACES))?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == FLEET || !entry.path().is_dir() {
                continue;
            }
            // `owner__repo`: GitHub owners (users and orgs) never contain
            // underscores, so the first separator is the boundary; repos
            // may contain `__` and stay intact.
            let Some((owner, repo)) = name.split_once("__") else {
                continue;
            };
            for file in fs::read_dir(entry.path())?.flatten() {
                let file_name = file.file_name();
                let file_name = file_name.to_string_lossy();
                let Some(issue) = file_name.strip_suffix(".jsonl") else {
                    continue;
                };
                if let Ok(issue) = issue.parse::<u64>() {
                    items.push(ItemRef {
                        owner: owner.into(),
                        repo: repo.into(),
                        issue,
                    });
                }
            }
        }
        items.sort();
        Ok(items)
    }
}

/// The `yyyy-mm-dd` date prefix of a timestamp, which is where fleet files
/// take their name from (the date in `ts`).
fn date_of(ts: &str) -> Result<&str, io::Error> {
    let bytes = ts.as_bytes();
    let valid = bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && [&bytes[..4], &bytes[5..7], &bytes[8..10]]
            .into_iter()
            .all(|part| part.iter().all(|b| b.is_ascii_digit()));
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("ts {ts:?} has no yyyy-mm-dd date"),
        ));
    }
    Ok(&ts[..10])
}

/// Read every line of one trace file into spans, or an empty trace when
/// the file does not exist.
fn read_file(path: &Path) -> ItemTrace {
    let mut trace = ItemTrace::default();
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        // A never-written file is an empty item; any other read failure is
        // treated the same way because this reader cannot fail on one file
        // without stalling the fold (ADR-0001 D4). Appends and listing do
        // surface real I/O errors.
        Err(_) => return trace,
    };
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        match parse_line(line) {
            Ok(span) => trace.spans.push(span),
            Err(_) => trace.parse_errors += 1,
        }
    }
    // By `ts`, then `id` (F2). `ts_key` is chronological rather than
    // lexicographic, so fractional seconds order correctly. The key is
    // computed once per span (`sort_by_cached_key`), not once per
    // comparison — a 100-span file's sort cost is in the keys, and every
    // reader pays it.
    trace
        .spans
        .sort_by_cached_key(|span| (span.ts_key(), Some(span.id.clone())));
    trace
}

/// Keep a directory owner-only (ADR-0001 D12). Creation already happens
/// with the right mode; this tightens a directory that exists from before,
/// so a store stays private after the fact too.
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}
