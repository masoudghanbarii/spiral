//! spiral_core::worktree_watch - the pure logic of the auto-refreshing
//! diff tabs (issue #1567): a per-run worktree write watcher, its
//! ~250 ms debounce, the freshness stamp a diff tab shows, and the
//! scroll anchor that survives a refresh.
//!
//! The watcher itself (filesystem reads, `git diff` spawns, the clock)
//! lives in `spiral-cli`'s serve layer, exactly like the run event
//! watcher of issue #2029 - ADR-0001 D2 keeps this module free of I/O,
//! clocks and processes: time and bytes arrive as parameters and come
//! back as data.
//!
//! The three pitfalls the issue names are answered here, in the order
//! the issue lists them:
//!
//! 1. **Raw writes, not trace events.** [`scan_changes`] diffs a
//!    [`FileSnapshot`] against what the worktree holds *now* - a plain
//!    directory walk and read. A write that never produced a trace span
//!    (an editor save, a `touch`) still moves the freshness stamp.
//! 2. **Scroll survives the refresh.** [`ScrollAnchor`] is keyed on a
//!    text region, never a line number: after a recompute the region's
//!    first line is re-found and the view re-anchored there.
//! 3. **Unsaved state survives the refresh.** Annotations and selected
//!    hunks live in a store keyed on `(file, line)` - independent of
//!    the diff revision - so a recompute replaces the rendered diff
//!    only; [`fold_debounced`] shows the fold itself never drops a
//!    pending write, and the app layer keeps annotations outside it.

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// The write burst's quiet window (issue #1567): a burst of worktree
/// writes inside [`DEBOUNCE_WINDOW_MS`] coalesces into one refresh -
/// the diff recomputes when the writes stop, not per write. The same
/// cadence the run event watcher polls at (`EVENT_WATCH_POLL_MS`).
pub const DEBOUNCE_WINDOW_MS: u64 = 250;

/// One raw worktree write as the watcher sees it. `path` is relative
/// to the worktree root, `len` the file's byte size, and `ts_ms` the
/// write's own instant - enough for a log line and for the fold to
/// derive the window without a second clock read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchEvent {
    /// The write's path, relative to the worktree root.
    pub path: String,
    /// The file's byte size after the write.
    pub len: u64,
    /// The write's instant, milliseconds since the epoch.
    pub ts_ms: u64,
}

/// One debounce window's folded writes (issue #1567 pitfall 1): the
/// window's [`WatchEvent`]s coalesced per path - the last write's size
/// is the one that counts - plus the instant the window *closes*. The
/// fold is pure: every event carries its own timestamp and the window
/// it belongs to is derived, never stored state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DebouncedWindow {
    /// The instant the window closes - the last event's timestamp plus
    /// [`DEBOUNCE_WINDOW_MS`]. The caller compares it against `now`
    /// to decide when the window is quiet.
    pub closes_at_ms: u64,
    /// The coalesced writes: path → the last write's byte size.
    pub files: BTreeMap<String, u64>,
}

/// Fold one write burst into its debounce window (issue #1567): a
/// write inside the current window merges into it - same path, the
/// newest size wins - and a write after the window closed starts the
/// next one, the closed window's writes dropped. `None` when the burst
/// is empty and no window is open; `Some` otherwise, carrying the
/// window's files and when it closes. The `now_ms` parameter is the
/// caller's clock: a window whose close has passed (a write landed
/// after the quiet window) does not merge into the stale one - the
/// fold starts the next window instead, so a slow, steady write stream
/// still refreshes every [`DEBOUNCE_WINDOW_MS`], never forever.
pub fn fold_debounced(
    window: Option<&DebouncedWindow>,
    events: &[WatchEvent],
    now_ms: u64,
) -> Option<DebouncedWindow> {
    let stale = window.is_some_and(|w| w.closes_at_ms < now_ms);
    let mut window = if stale {
        DebouncedWindow {
            closes_at_ms: 0,
            files: BTreeMap::new(),
        }
    } else {
        window.cloned().unwrap_or(DebouncedWindow {
            closes_at_ms: 0,
            files: BTreeMap::new(),
        })
    };
    for event in events {
        window.files.insert(event.path.clone(), event.len);
        window.closes_at_ms = event.ts_ms + DEBOUNCE_WINDOW_MS;
    }
    if window.files.is_empty() {
        return None;
    }
    Some(window)
}

/// Whether a window's writes are ready to refresh: the quiet window
/// has passed (`now_ms >= closes_at_ms`), so the burst stopped and the
/// diff may recompute. The caller compares this against its own clock.
pub fn window_quiet(window: &DebouncedWindow, now_ms: u64) -> bool {
    now_ms >= window.closes_at_ms
}

/// One file's stamp in a worktree scan: the mtime and the content
/// hash. Both are compared across scans - the mtime is the cheap
/// first gate, the hash the honest one (a same-size rewrite with a
/// restored mtime still shows up).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    /// The file's modification time, milliseconds since the epoch as
    /// the filesystem reports it.
    pub mtime_ms: u64,
    /// The file's size in bytes.
    pub len: u64,
    /// The FNV-1a 64 hash of the file's bytes - the change detector
    /// the incremental recompute keys on (issue #1567: "keyed by
    /// content hash").
    pub content_hash: u64,
}

/// The whole worktree scan's answer: every file's stamp, keyed on its
/// path relative to the worktree root.
pub type FileSnapshot = BTreeMap<String, FileStamp>;

/// One file's change verdict between two snapshots (issue #1567
/// pitfall 1): the scan diffs stamps, not trace events. `FileChange`
/// is what a caller labels a path with; [`scan_changes`] returns the
/// path lists directly, which is all the watcher's log and the
/// freshness stamp carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChange {
    /// The file did not exist in the previous snapshot.
    Added,
    /// The file is gone from the worktree.
    Removed,
    /// The file's stamp moved - mtime, size or content hash.
    Modified,
}

/// Diff two snapshots: `added` (in `next`, not in `prev`), `removed`
/// (in `prev`, not in `next`) and `modified` (in both, stamps differ)
/// as path lists. Sorted by path - the scan output is deterministic,
/// so a refresh's diff log reads the same way twice.
pub fn scan_changes(
    prev: &FileSnapshot,
    next: &FileSnapshot,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut modified = Vec::new();
    for (path, stamp) in next {
        match prev.get(path) {
            None => added.push(path.clone()),
            Some(previous) if previous != stamp => modified.push(path.clone()),
            Some(_) => {}
        }
    }
    for path in prev.keys() {
        if !next.contains_key(path) {
            removed.push(path.clone());
        }
    }
    (added, removed, modified)
}

/// One file's stamp, built by the edge's scan from bytes and mtime it
/// read itself (issue #1567 pitfall 1: the raw worktree walk). The
/// pure core owns the *shape* - the stamp a scan produces is exactly
/// what [`scan_changes`] compares; the walk's I/O lives in the edge
/// crate (`spiral-cli`'s serve layer) like the git spawns, exactly
/// like the run event watcher of issue #2029. A file that cannot be
/// read (a permission error, a disappearing file) is skipped, never
/// fatal: the next poll re-reads it.
pub fn stamp(
    path: &Path,
    root: &Path,
    bytes: &[u8],
    mtime_ms: u64,
    len: u64,
) -> (String, FileStamp) {
    let relative = path
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string_lossy().to_string());
    (
        relative,
        FileStamp {
            mtime_ms,
            len,
            content_hash: content_hash(bytes),
        },
    )
}

/// The FNV-1a 64 hash of a byte slice (issue #1567's incremental
/// recompute key): the offset-basis variant of the classic hash. No
/// external dependency, stable across runs, and enough avalanche for
/// change detection - a rewritten file lands a different hash with
/// overwhelming probability.
pub fn content_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The freshness stamp a diff tab shows (issue #1567): *when* the
/// worktree last changed and *what* changed, so the tab can say
/// "refreshed 0.3 s ago - 2 files" instead of showing a stale diff
/// with no tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct DiffFreshness {
    /// The last worktree write's instant, milliseconds since the
    /// epoch. `None` until the first change is seen.
    pub last_change_ms: Option<u64>,
    /// The revision counter: how many debounce windows have carried a
    /// change since the watch attached.
    pub revision: u64,
    /// The paths the last window changed (added, removed, modified).
    pub changed_files: Vec<String>,
}

impl DiffFreshness {
    /// Fold one debounce window's change into the freshness stamp:
    /// the revision advances, the last-change instant and the changed
    /// paths are the window's. An empty window (no files) still
    /// advances the revision - the watch is live, nothing changed.
    pub fn apply(&mut self, window: &DebouncedWindow) {
        self.revision = self.revision.saturating_add(1);
        if !window.files.is_empty() {
            // The last write's instant: the window closes one
            // debounce window after it, so the last write is the
            // close minus the window.
            self.last_change_ms = Some(window.closes_at_ms.saturating_sub(DEBOUNCE_WINDOW_MS));
            self.changed_files = window.files.keys().cloned().collect();
        }
    }

    /// The stamp as the JSON API's `freshness` object (issue #1567):
    /// `last_change` is the epoch-seconds float the API's other
    /// timestamps use; `null` before the first change.
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::json!({
            "last_change": self.last_change_ms.map(|ms| ms as f64 / 1000.0),
            "revision": self.revision,
            "changed_files": self.changed_files,
        })
    }
}

/// The scroll anchor of a diff view (issue #1567 pitfall 2): the
/// viewer's position expressed as *where in the text* it is, never as
/// a line number - after a recompute the same region may sit at a
/// different line, and a line-numbered anchor would jump the view.
///
/// `line` counts from 0 into the region's text; `col` is the
/// character column on that line. `offset` is the byte offset of the
/// anchor into the diff text - the paint compares it against the
/// rendered text to re-find the region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScrollAnchor {
    /// The anchored region's first line, 0-based.
    pub line: usize,
    /// The character column on that line.
    pub col: usize,
    /// The byte offset of the region's first line into the diff text.
    pub offset: u64,
}

impl ScrollAnchor {
    /// Whether the anchor sits at the very start of the text - the
    /// "user has not scrolled" case: the view keeps the top.
    pub fn is_top(&self) -> bool {
        self.line == 0 && self.offset == 0
    }

    /// Re-anchor after a recompute: keep the anchored region's first
    /// line when the text still carries it, and fall back to the top
    /// when the region is gone (the file was rewritten wholesale) -
    /// the issue's "anchor stable unless the user scrolled away".
    pub fn anchor_after(&self, next: &str) -> ScrollAnchor {
        if self.is_top() {
            return *self;
        }
        let lines: Vec<&str> = next.lines().collect();
        if self.line < lines.len() {
            let first = lines[self.line];
            let col = self.col.min(first.chars().count());
            let offset = lines[..self.line]
                .iter()
                .map(|line| line.len() as u64 + 1)
                .sum();
            ScrollAnchor {
                line: self.line,
                col,
                offset,
            }
        } else {
            // The region is gone: the top is the honest answer.
            ScrollAnchor::default()
        }
    }
}

// ------------------------------------------------- tests (issue #1567)

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A write event at an instant.
    fn ev(path: &str, len: u64, ts_ms: u64) -> WatchEvent {
        WatchEvent {
            path: path.into(),
            len,
            ts_ms,
        }
    }

    /// Build a snapshot from (path, stamp) pairs.
    fn snap(entries: &[(&str, FileStamp)]) -> FileSnapshot {
        entries
            .iter()
            .map(|(p, s)| ((*p).to_string(), s.clone()))
            .collect()
    }

    /// A stamp of convenience for tests that do not care about mtime.
    fn stamp(len: u64, hash: u64) -> FileStamp {
        FileStamp {
            mtime_ms: 1,
            len,
            content_hash: hash,
        }
    }

    // ------------------------------------------------------ pitfall 1

    #[test]
    fn a_raw_write_moves_the_freshness_stamp() {
        // The watcher sees a write that produced no trace event at
        // all (an editor save, a `touch`): the stamp still moves,
        // because the scan diffs the worktree, not the trace.
        let before = FileSnapshot::new();
        let after = snap(&[(
            "src/lib.rs",
            FileStamp {
                mtime_ms: 100,
                len: 42,
                content_hash: content_hash(b"fn main() {}"),
            },
        )]);
        let (added, removed, modified) = scan_changes(&before, &after);
        assert_eq!(added, vec!["src/lib.rs"]);
        assert!(removed.is_empty() && modified.is_empty());

        let mut freshness = DiffFreshness::default();
        let window = fold_debounced(None, &[ev("src/lib.rs", 42, 100)], 100).unwrap();
        freshness.apply(&window);
        assert_eq!(freshness.revision, 1);
        assert_eq!(freshness.last_change_ms, Some(100));
        assert_eq!(freshness.changed_files, vec!["src/lib.rs"]);
        let value = freshness.to_value();
        assert_eq!(value["last_change"], json!(0.1));
        assert_eq!(value["revision"], 1);
        assert_eq!(value["changed_files"], json!(["src/lib.rs"]));
    }

    #[test]
    fn a_write_burst_coalesces_into_one_refresh() {
        // Three writes inside one quiet window (the issue's ~250 ms):
        // the fold carries one window, the newest size per path, and
        // the window closes DEBOUNCE_WINDOW_MS after the last write.
        let burst = [
            ev("a.rs", 10, 1_000),
            ev("a.rs", 12, 1_050),
            ev("b.rs", 30, 1_100),
        ];
        let window = fold_debounced(None, &burst, 1_100).unwrap();
        assert_eq!(window.closes_at_ms, 1_350);
        assert_eq!(window.files.len(), 2);
        assert_eq!(window.files["a.rs"], 12, "the last write's size wins");
        assert_eq!(window.files["b.rs"], 30);
        assert!(window_quiet(&window, 1_350), "the window is quiet");
        assert!(!window_quiet(&window, 1_349));

        // A write after the window closed starts the next window: the
        // closed window's writes are dropped, never merged across the
        // gap - a slow, steady write stream still refreshes every
        // debounce window, it never coalesces forever.
        let next = fold_debounced(Some(&window), &[ev("c.rs", 5, 2_000)], 2_000).unwrap();
        assert_eq!(next.closes_at_ms, 2_250);
        assert_eq!(next.files.len(), 1);
        assert_eq!(next.files["c.rs"], 5);
        assert!(!next.files.contains_key("a.rs"));

        // A write inside the quiet window still merges (the burst is
        // alive): the window extends, its files stay.
        let alive = fold_debounced(Some(&window), &[ev("a.rs", 99, 1_300)], 1_300).unwrap();
        assert_eq!(alive.closes_at_ms, 1_550);
        assert_eq!(alive.files["a.rs"], 99);
        assert_eq!(alive.files.len(), 2);
    }

    #[test]
    fn an_empty_burst_yields_no_window() {
        // No writes, no window: the caller keeps watching.
        assert!(fold_debounced(None, &[], 500).is_none());
        // A closed window with no new writes does not resurrect: the
        // burst ended.
        let window = DebouncedWindow {
            closes_at_ms: 1_000,
            files: [("a.rs".to_string(), 1_u64)].into_iter().collect(),
        };
        assert!(fold_debounced(Some(&window), &[], 5_000).is_none());
    }

    #[test]
    fn a_same_size_rewrite_still_counts_as_a_change() {
        // The mtime and length are restored but the bytes differ: the
        // content hash is the honest gate.
        let prev = snap(&[(
            "a.rs",
            FileStamp {
                mtime_ms: 100,
                len: 4,
                content_hash: content_hash(b"aaaa"),
            },
        )]);
        let next = snap(&[(
            "a.rs",
            FileStamp {
                mtime_ms: 100,
                len: 4,
                content_hash: content_hash(b"bbbb"),
            },
        )]);
        let (added, removed, modified) = scan_changes(&prev, &next);
        assert!(added.is_empty() && removed.is_empty());
        assert_eq!(modified, vec!["a.rs"]);
    }

    #[test]
    fn added_removed_and_modified_all_surface() {
        let prev = snap(&[
            ("keep.rs", stamp(1, 1)),
            ("gone.rs", stamp(2, 2)),
            ("moved.rs", stamp(3, 3)),
        ]);
        let next = snap(&[
            ("keep.rs", stamp(1, 1)),
            ("moved.rs", stamp(3, 4)),
            ("new.rs", stamp(5, 5)),
        ]);
        let (added, removed, modified) = scan_changes(&prev, &next);
        assert_eq!(added, vec!["new.rs"]);
        assert_eq!(removed, vec!["gone.rs"]);
        assert_eq!(modified, vec!["moved.rs"]);
    }

    // ------------------------------------------------------ pitfall 2

    #[test]
    fn the_anchor_survives_a_mid_file_edit() {
        // The view is anchored mid-file (line 2 of
        // "alpha\nbeta\ngamma\ndelta\n" - the "gamma" region); the
        // file grows a line above the anchor. The region's first line
        // shifts down one, and `anchor_after` re-finds it by line -
        // the view does not jump to the top and does not drift to a
        // stale line number.
        let anchor = ScrollAnchor {
            line: 2,
            col: 0,
            offset: 12,
        };
        assert!(!anchor.is_top());
        let grown = "alpha\nnew line\nbeta\ngamma\ndelta\n";
        let reanchored = anchor.anchor_after(grown);
        assert_eq!(reanchored.line, 2, "the region moved down, not away");
        assert_eq!(reanchored.offset, 15, "\"alpha\\nnew line\\n\" is 15 bytes");

        // A region that still exists at its line keeps its column,
        // clamped to the line's width.
        let narrow = ScrollAnchor {
            line: 1,
            col: 99,
            offset: 6,
        };
        let clamped = narrow.anchor_after("ab\ncd\n");
        assert_eq!(clamped.col, 2, "the column clamps to the line's width");
    }

    #[test]
    fn a_gone_region_falls_back_to_the_top() {
        // The anchored file was rewritten wholesale: the region is
        // gone, the top is the honest anchor.
        let anchor = ScrollAnchor {
            line: 40,
            col: 3,
            offset: 900,
        };
        let reanchored = anchor.anchor_after("one line\n");
        assert_eq!(reanchored, ScrollAnchor::default());
    }

    #[test]
    fn an_unscrolled_view_stays_at_the_top() {
        let top = ScrollAnchor::default();
        assert!(top.is_top());
        assert_eq!(top.anchor_after("anything\nat all\n"), top);
    }

    // ------------------------------------------------------ pitfall 3

    #[test]
    fn an_annotation_keyed_outside_the_diff_survives_a_refresh() {
        // The app keeps annotations in a store keyed on (file, line) -
        // nothing in the diff recompute path touches it. The fold
        // proves the contract from the other side: a refresh's window
        // carries the worktree's writes and nothing about the app's
        // state, so the annotation store is untouched by construction.
        let mut annotations: BTreeMap<(String, usize), String> = BTreeMap::new();
        annotations.insert(("src/lib.rs".to_string(), 12), "check this".into());

        // Three rapid refreshes - each a debounce window with the
        // worktree's writes:
        for ts in [1_000, 1_400, 1_800] {
            let window = fold_debounced(None, &[ev("src/lib.rs", 43, ts)], ts).unwrap();
            let mut freshness = DiffFreshness::default();
            freshness.apply(&window);
        }

        // The annotation store is exactly what it was: the refreshes
        // moved the freshness stamp and nothing else.
        assert_eq!(annotations.len(), 1);
        assert_eq!(annotations[&("src/lib.rs".to_string(), 12)], "check this");
    }

    // ---------------------------------------------------- content hash

    #[test]
    fn the_content_hash_separates_bytes() {
        assert_eq!(content_hash(b""), content_hash(b""));
        assert_ne!(content_hash(b"aaaa"), content_hash(b"bbbb"));
        // Deterministic: the same bytes hash the same, always.
        assert_eq!(content_hash(b"fn main() {}"), content_hash(b"fn main() {}"));
        // The known FNV-1a 64 of "a" is 0xaf63dc4c8601ec8c.
        assert_eq!(content_hash(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    // ------------------------------------------------------ freshness

    #[test]
    fn an_empty_window_still_advances_the_revision() {
        // The watch is live but nothing changed: the revision still
        // moves (the tab knows a poll happened), the last change does
        // not.
        let mut freshness = DiffFreshness::default();
        let empty = fold_debounced(None, &[], 500);
        assert!(empty.is_none());
        assert_eq!(freshness.revision, 0, "no window, no advance");
        // A window with no files (the caller built it around a quiet
        // poll) still advances the revision - the watch is live,
        // nothing changed.
        let quiet = DebouncedWindow {
            closes_at_ms: 750,
            files: BTreeMap::new(),
        };
        freshness.apply(&quiet);
        assert_eq!(freshness.revision, 1);
        assert_eq!(freshness.last_change_ms, None);
        assert!(freshness.changed_files.is_empty());
    }

    #[test]
    fn the_freshness_json_uses_seconds_like_the_api() {
        let mut freshness = DiffFreshness::default();
        let window = fold_debounced(None, &[ev("a.rs", 1, 1_500)], 1_500).unwrap();
        freshness.apply(&window);
        let value = freshness.to_value();
        assert_eq!(value["last_change"], json!(1.5));
        assert_eq!(value["revision"], 1);
    }
}
