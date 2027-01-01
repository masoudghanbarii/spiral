//! spiral_store::paged_history — oversized-response pagination recovery
//! for trace-history backfills (issue #1590, ADR-0001 D4/D5).
//!
//! A backfill or catch-up read pulls historical spans in pages from a
//! paged [`HistoryPageSource`] (a remote history endpoint, or a keyset
//! scan over exported daemon log / ledger spans via [`KeysetPageSource`])
//! and commits them to a [`TraceStore`]. Fixed-size page reads break when
//! one page — or one monster span — exceeds the server's response byte
//! limit. This module wraps that read with:
//!
//!   - **Budgeted pages**: [`PageBudget`] bounds item count
//!     (`max_page_items`) and estimated JSONL byte size (`max_page_bytes`).
//!   - **Halving on typed size errors only**: only
//!     [`PageFetchError::SizeLimit`] (or a received page over our byte
//!     budget) halves the page budget and retries from the *same* cursor.
//!     Arbitrary fetch errors never split — they abort with an explicit
//!     error and no partial commit of that page.
//!   - **Fail-fast single items & depth cap**: `max_split_depth` caps
//!     halving; a page of one item that still fails with `SizeLimit`
//!     rejects that one item explicitly (recording its id and an error
//!     record) and resumes at the error's `resume_cursor`, never looping.
//!     When a single-item size error carries no safe resume position, the
//!     backfill aborts explicitly rather than skipping unseen spans.
//!   - **Validate before commit**: span schema/ids, uniqueness within the
//!     page, non-decreasing `(ts_key, id)` order consistent with the span
//!     timestamps and factory version stamp, requested-cursor echo, and
//!     `next_cursor` keyset continuity must all pass before any span of
//!     the page touches the store. A validation mismatch never splits and
//!     never commits part of the page.
//!   - **Commit-once idempotency**: each validated page gets a
//!     deterministic idempotency key persisted under `cursors/`, and
//!     `TraceStore::append` dedupes by span id — re-running a backfill
//!     never duplicates spans in the fold.

use crate::trace::{AppendStatus, TraceStore};
use serde::{Deserialize, Serialize};
use serde_json::json;
use spiral_core::span::{span_id, to_line, Span};
use spiral_core::stage_history::Cursor;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Per-source idempotency ledger file under `cursors/`.
pub const IDEMPOTENCY_FILE: &str = "paged_history.json";

/// One page request to a history source. `cursor` is a keyset cursor
/// (`stage_history::Cursor` encoding, strictly after that `(ts, id)`
/// position); `None` means the start of history. `max_items` and
/// `max_bytes` are the requested page budgets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRequest {
    pub cursor: Option<String>,
    pub max_items: usize,
    pub max_bytes: usize,
}

/// One page returned by a [`HistoryPageSource`].
///
/// `cursor` echoes the request cursor that produced this page;
/// `next_cursor` is the keyset cursor immediately after the page's last
/// span (required whenever `done` is false); `done` marks the end of
/// history.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryPage {
    pub cursor: Option<String>,
    pub next_cursor: Option<String>,
    pub spans: Vec<Span>,
    pub done: bool,
}

/// Details of a typed response size-limit failure.
///
/// When a single item alone is oversized and the server can identify the
/// resume point after it, `item_id` and `resume_cursor` let the reader
/// reject exactly that item and continue with the rest of the batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeLimitError {
    pub message: String,
    pub item_id: Option<String>,
    pub resume_cursor: Option<String>,
}

impl SizeLimitError {
    /// A size-limit error without item-specific resume information (the
    /// whole page was too large; halve and retry).
    pub fn page(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            item_id: None,
            resume_cursor: None,
        }
    }
}

/// Why a page fetch failed. Splitting happens **only** on `SizeLimit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageFetchError {
    /// Typed size-limit error from the transport/server.
    SizeLimit(SizeLimitError),
    /// Any other failure (transport, auth, server 5xx, timeout, …).
    /// Never triggers splitting.
    Other(String),
}

/// A paged history source. Implemented for closures for easy composition.
pub trait HistoryPageSource {
    fn fetch_page(&self, request: &PageRequest) -> Result<HistoryPage, PageFetchError>;
}

impl<F> HistoryPageSource for F
where
    F: Fn(&PageRequest) -> Result<HistoryPage, PageFetchError>,
{
    fn fetch_page(&self, request: &PageRequest) -> Result<HistoryPage, PageFetchError> {
        self(request)
    }
}

/// Configurable page budgets and validation expectations for a backfill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageBudget {
    /// Maximum item count per requested page (halved on split).
    pub max_page_items: usize,
    /// Maximum estimated JSONL byte size per page.
    pub max_page_bytes: usize,
    /// Maximum number of halving splits for one logical page read.
    /// Single-item requests are rejected rather than split further.
    pub max_split_depth: usize,
    /// When set, every committed span's factory version stamp must equal
    /// this value (factory-versioned continuity).
    pub expected_factory: Option<String>,
    /// Optional inclusive upper keyset bound (`stage_history::Cursor`
    /// token); spans above it are out of the expected range.
    pub until: Option<String>,
}

impl Default for PageBudget {
    fn default() -> Self {
        Self {
            max_page_items: 100,
            max_page_bytes: 256 * 1024,
            max_split_depth: 12,
            expected_factory: None,
            until: None,
        }
    }
}

/// Metrics recorded by one backfill run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillMetrics {
    pub pages_requested: usize,
    pub committed_pages: usize,
    /// Pages skipped on commit because their idempotency key was already
    /// committed by an earlier run.
    pub deduped_pages: usize,
    pub aborted_pages: usize,
    /// Retries caused by oversized pages (typed size-limit errors or a
    /// received page over our byte budget).
    pub oversized_retries: usize,
    /// Deepest halving depth reached (root page is depth 0).
    pub max_split_depth: usize,
    /// Number of splits that produced each depth.
    pub splits_by_depth: BTreeMap<usize, usize>,
    /// Items explicitly rejected (never silently dropped).
    pub rejected_items: usize,
    /// Explicitly skipped items (`== rejected_items`; named for scorecard
    /// readers that track skipped vs. ingested items).
    pub skipped_items: usize,
    pub appended_spans: usize,
    pub duplicate_spans: usize,
    /// Spans refused by the store because a newer ownership epoch
    /// superseded them (issue #2030) — never written, never fatal.
    pub superseded_spans: usize,
    pub validation_failures: usize,
}

/// Explicit record of an item rejected during recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedItem {
    pub span_id: Option<String>,
    pub cursor: Option<String>,
    pub resume_cursor: Option<String>,
    pub split_depth: usize,
    pub reason: String,
}

/// Explicit error record for a rejected item or an aborted page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageErrorRecord {
    pub cursor: Option<String>,
    pub span_id: Option<String>,
    pub kind: String,
    pub message: String,
}

/// Outcome report of a backfill (returned on success and carried inside
/// [`BackfillFailure`] on abort so metrics are never lost).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BackfillReport {
    pub metrics: BackfillMetrics,
    pub rejected: Vec<RejectedItem>,
    pub errors: Vec<PageErrorRecord>,
    pub final_cursor: Option<String>,
    pub finished: bool,
}

/// Pre-commit validation failure for one page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageValidationError {
    CursorMismatch {
        expected: Option<String>,
        got: Option<String>,
    },
    InvalidRequestCursor(String),
    BadSpan {
        span_id: String,
        reason: String,
    },
    DuplicateSpanId(String),
    OutOfOrder {
        span_id: String,
    },
    OutOfRange {
        span_id: String,
        reason: String,
    },
    FactoryMismatch {
        span_id: String,
        expected: String,
        got: String,
    },
    CursorContinuity {
        reason: String,
    },
    StalledPage,
}

impl fmt::Display for PageValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CursorMismatch { expected, got } => write!(
                f,
                "server cursor mismatch: requested {expected:?}, page echoes {got:?}"
            ),
            Self::InvalidRequestCursor(c) => write!(f, "invalid request cursor {c:?}"),
            Self::BadSpan { span_id, reason } => {
                write!(f, "span {span_id} failed validation: {reason}")
            }
            Self::DuplicateSpanId(id) => write!(f, "duplicate span id {id} within page"),
            Self::OutOfOrder { span_id } => {
                write!(f, "span {span_id} is out of non-decreasing (ts, id) order")
            }
            Self::OutOfRange { span_id, reason } => {
                write!(f, "span {span_id} outside expected range: {reason}")
            }
            Self::FactoryMismatch {
                span_id,
                expected,
                got,
            } => write!(
                f,
                "span {span_id} factory stamp {got} != expected {expected}"
            ),
            Self::CursorContinuity { reason } => write!(f, "cursor continuity broken: {reason}"),
            Self::StalledPage => write!(f, "non-final page made no cursor progress"),
        }
    }
}

/// Category of a fatal backfill abort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackfillErrorKind {
    Validation,
    Fetch,
    MaxSplitDepth,
    UnrecoverableOversize,
    CursorLoop,
    StoreIo,
}

/// A fatal backfill failure. Pages already committed were fully validated;
/// the failing page committed nothing. `report` holds metrics and explicit
/// error records up to the abort (boxed to keep `Err` small).
#[derive(Debug, Clone, PartialEq)]
pub struct BackfillFailure {
    pub kind: BackfillErrorKind,
    pub message: String,
    pub report: Box<BackfillReport>,
}

impl fmt::Display for BackfillFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for BackfillFailure {}

impl From<BackfillFailure> for io::Error {
    fn from(f: BackfillFailure) -> Self {
        io::Error::other(f.to_string())
    }
}

/// Encode the keyset cursor immediately after `span` (strictly after
/// `(ts_key(span), span.id)` in history order).
pub fn cursor_after(span: &Span) -> String {
    Cursor {
        ts: span.ts_key().unwrap_or((0, 0, 0, 0, 0, 0, 0)),
        row: span.id.clone(),
    }
    .encode()
}

/// Estimated JSONL byte size of a page (one `to_line` plus `\n` per span).
pub fn estimate_page_bytes(spans: &[Span]) -> usize {
    spans
        .iter()
        .map(|s| to_line(s).len().saturating_add(1))
        .fold(0, usize::saturating_add)
}

type TsKey = (u64, u64, u64, u64, u64, u64, u64);

fn span_pos(span: &Span) -> Option<(TsKey, &str)> {
    span.ts_key().map(|k| (k, span.id.as_str()))
}

fn cursor_pos(token: &str) -> Option<Cursor> {
    Cursor::decode(token)
}

fn is_strictly_after(prev: &Option<String>, next: &str) -> bool {
    let Some(next_c) = cursor_pos(next) else {
        return false;
    };
    match prev {
        None => true,
        Some(p) => match cursor_pos(p) {
            Some(pc) => (next_c.ts, next_c.row.as_str()) > (pc.ts, pc.row.as_str()),
            None => false,
        },
    }
}

/// Pre-commit validation of one page against its request and budget.
///
/// Checks cursor echo, span schema/timestamps/factory stamp, id uniqueness
/// within the page, expected keyset range (strictly after the requested
/// cursor and at/below `until` when set), non-decreasing `(ts_key, id)`
/// order, and exact keyset `next_cursor` continuity (no gaps, no overlap).
pub fn validate_page(
    page: &HistoryPage,
    request: &PageRequest,
    budget: &PageBudget,
) -> Result<(), PageValidationError> {
    if page.cursor != request.cursor {
        return Err(PageValidationError::CursorMismatch {
            expected: request.cursor.clone(),
            got: page.cursor.clone(),
        });
    }
    let start_pos = match &request.cursor {
        Some(token) => {
            let c = cursor_pos(token)
                .ok_or_else(|| PageValidationError::InvalidRequestCursor(token.clone()))?;
            Some((c.ts, c.row))
        }
        None => None,
    };
    let until_pos = match &budget.until {
        Some(token) => {
            let c = cursor_pos(token)
                .ok_or_else(|| PageValidationError::InvalidRequestCursor(token.clone()))?;
            Some((c.ts, c.row))
        }
        None => None,
    };

    let mut seen_ids: HashSet<&str> = HashSet::with_capacity(page.spans.len());
    let mut prev_pos: Option<(TsKey, String)> = None;

    for span in &page.spans {
        if !seen_ids.insert(span.id.as_str()) {
            return Err(PageValidationError::DuplicateSpanId(span.id.clone()));
        }
        span.validate().map_err(|e| PageValidationError::BadSpan {
            span_id: span.id.clone(),
            reason: e.to_string(),
        })?;
        if span.factory.trim().is_empty() {
            return Err(PageValidationError::BadSpan {
                span_id: span.id.clone(),
                reason: "empty factory version stamp".into(),
            });
        }
        if let Some(expected) = &budget.expected_factory {
            if &span.factory != expected {
                return Err(PageValidationError::FactoryMismatch {
                    span_id: span.id.clone(),
                    expected: expected.clone(),
                    got: span.factory.clone(),
                });
            }
        }
        let pos = span_pos(span).ok_or_else(|| PageValidationError::BadSpan {
            span_id: span.id.clone(),
            reason: format!("unparseable ts {:?}", span.ts),
        })?;

        if let Some((st, sr)) = &start_pos {
            if pos <= (*st, sr.as_str()) {
                return Err(PageValidationError::OutOfRange {
                    span_id: span.id.clone(),
                    reason: "not strictly after the requested cursor".into(),
                });
            }
        }
        if let Some((ut, ur)) = &until_pos {
            if pos > (*ut, ur.as_str()) {
                return Err(PageValidationError::OutOfRange {
                    span_id: span.id.clone(),
                    reason: "above the configured `until` upper bound".into(),
                });
            }
        }
        if let Some((pk, pid)) = &prev_pos {
            if pos < (*pk, pid.as_str()) {
                return Err(PageValidationError::OutOfOrder {
                    span_id: span.id.clone(),
                });
            }
        }
        prev_pos = Some((pos.0, span.id.clone()));
    }

    if !page.done {
        if page.spans.is_empty() {
            return Err(PageValidationError::StalledPage);
        }
        let Some(last) = page.spans.last() else {
            return Err(PageValidationError::StalledPage);
        };
        let expected_next = cursor_after(last);
        match &page.next_cursor {
            Some(nc) if *nc == expected_next => {}
            Some(nc) => {
                return Err(PageValidationError::CursorContinuity {
                    reason: format!(
                        "next_cursor {nc} does not match last span cursor {expected_next}"
                    ),
                })
            }
            None => {
                return Err(PageValidationError::CursorContinuity {
                    reason: "non-final page has no next_cursor".into(),
                })
            }
        }
    } else if let (Some(nc), Some(last)) = (&page.next_cursor, page.spans.last()) {
        if *nc != cursor_after(last) {
            return Err(PageValidationError::CursorContinuity {
                reason: format!("final next_cursor {nc} does not match last span"),
            });
        }
    }

    Ok(())
}

/// A keyset paged source over a fixed slice of spans, sorted by
/// `(ts_key, id)` like the trace store. Enforces `server_max_bytes` as the
/// server's response byte limit: pages over it fail with a typed
/// [`PageFetchError::SizeLimit`], and when a single span exceeds it the
/// error carries that span's id and its resume cursor. Useful for local
/// catch-up backfills and for exercising recovery deterministically.
#[derive(Debug, Clone)]
pub struct KeysetPageSource {
    spans: Vec<Span>,
    server_max_bytes: usize,
}

impl KeysetPageSource {
    pub fn new(mut spans: Vec<Span>, server_max_bytes: usize) -> Self {
        spans.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
        Self {
            spans,
            server_max_bytes,
        }
    }

    fn start_index(&self, cursor: &Option<String>) -> Result<usize, PageFetchError> {
        match cursor {
            None => Ok(0),
            Some(token) => {
                let c = cursor_pos(token)
                    .ok_or_else(|| PageFetchError::Other(format!("bad cursor {token:?}")))?;
                let pos = (c.ts, c.row.as_str());
                Ok(self
                    .spans
                    .partition_point(|s| s.ts_key().is_some_and(|k| (k, s.id.as_str()) <= pos)))
            }
        }
    }
}

impl HistoryPageSource for KeysetPageSource {
    fn fetch_page(&self, request: &PageRequest) -> Result<HistoryPage, PageFetchError> {
        let start = self.start_index(&request.cursor)?;
        let end = start
            .saturating_add(request.max_items.max(1))
            .min(self.spans.len());
        let slice = &self.spans[start..end];
        let bytes = estimate_page_bytes(slice);
        if !slice.is_empty() && bytes > self.server_max_bytes {
            let message = format!(
                "page of {} spans is {bytes} bytes, over limit {}",
                slice.len(),
                self.server_max_bytes
            );
            if slice.len() == 1 {
                return Err(PageFetchError::SizeLimit(SizeLimitError {
                    message,
                    item_id: Some(slice[0].id.clone()),
                    resume_cursor: Some(cursor_after(&slice[0])),
                }));
            }
            return Err(PageFetchError::SizeLimit(SizeLimitError::page(message)));
        }
        let last = slice.last();
        let next_cursor = last.map(cursor_after);
        Ok(HistoryPage {
            cursor: request.cursor.clone(),
            next_cursor,
            spans: slice.to_vec(),
            done: end >= self.spans.len(),
        })
    }
}

fn page_idempotency_key(cursor: &Option<String>, page: &HistoryPage) -> String {
    let mut raw = String::new();
    raw.push_str(cursor.as_deref().unwrap_or("<start>"));
    raw.push('\n');
    raw.push_str(if page.done { "done" } else { "more" });
    for span in &page.spans {
        raw.push('\n');
        raw.push_str(&span.id);
    }
    format!("ph1-{}", span_id("paged-history-page", &raw))
}

fn idempotency_path(store: &TraceStore) -> PathBuf {
    store.home().join("cursors").join(IDEMPOTENCY_FILE)
}

fn load_idempotency_keys(store: &TraceStore) -> io::Result<BTreeSet<String>> {
    let path = idempotency_path(store);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e),
    };
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(value
        .get("committed")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

/// Atomic 0600 write (temp sibling, fsync, rename) — same discipline as
/// `ingest.rs` cursors (ADR-0001 D12, issue #220).
fn write_atomic_0600(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TEMP: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut raw = path.as_os_str().to_os_string();
    raw.push(format!(
        ".tmp{}-{}",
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
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn save_idempotency_keys(store: &TraceStore, keys: &BTreeSet<String>) -> io::Result<()> {
    let doc = json!({ "version": 1, "committed": keys.iter().collect::<Vec<_>>() });
    let text = serde_json::to_string(&doc)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_atomic_0600(&idempotency_path(store), text.as_bytes())
}

enum Step {
    Advance(String),
    Done(Option<String>),
}

/// Run a paged history backfill with oversized-response recovery.
///
/// Commits only fully validated pages, dedupes re-runs via persisted
/// per-page idempotency keys plus `TraceStore` span-id dedup, splits only
/// on typed size-limit errors (or a received page over `max_page_bytes`),
/// and caps halving at `budget.max_split_depth`. Single-item oversized
/// responses fail fast with an explicit `RejectedItem` record and never
/// loop. On validation, fetch or cursor failure the failing page commits
/// nothing and the returned [`BackfillFailure`] carries an explicit error
/// and the run's metrics.
pub fn backfill_history<S: HistoryPageSource + ?Sized>(
    store: &TraceStore,
    source: &S,
    budget: &PageBudget,
    start_cursor: Option<String>,
) -> Result<BackfillReport, BackfillFailure> {
    let mut report = BackfillReport::default();
    let mut committed_keys = load_idempotency_keys(store).map_err(|e| BackfillFailure {
        kind: BackfillErrorKind::StoreIo,
        message: format!("could not read page idempotency ledger: {e}"),
        report: Box::new(report.clone()),
    })?;
    if let Some(token) = &start_cursor {
        if cursor_pos(token).is_none() {
            report.errors.push(PageErrorRecord {
                cursor: Some(token.clone()),
                span_id: None,
                kind: "validation".into(),
                message: format!("invalid start cursor {token:?}"),
            });
            return Err(BackfillFailure {
                kind: BackfillErrorKind::Validation,
                message: format!("invalid start cursor {token:?}"),
                report: Box::new(report),
            });
        }
    }

    let mut cursor = start_cursor;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    if let Some(c) = &cursor {
        seen_cursors.insert(c.clone());
    }

    loop {
        let mut limit = budget.max_page_items.max(1);
        let mut depth = 0usize;

        let step: Step = loop {
            let request = PageRequest {
                cursor: cursor.clone(),
                max_items: limit,
                max_bytes: budget.max_page_bytes,
            };
            report.metrics.pages_requested += 1;

            let page = match source.fetch_page(&request) {
                Ok(page) => page,
                Err(PageFetchError::SizeLimit(sl)) => {
                    report.metrics.oversized_retries += 1;
                    if limit <= 1 {
                        // Single-item oversized response: fail fast, reject
                        // explicitly, resume strictly after it (or abort
                        // explicitly when no safe resume point exists).
                        if let Some(rc) = sl
                            .resume_cursor
                            .clone()
                            .filter(|rc| cursor_pos(rc).is_some() && is_strictly_after(&cursor, rc))
                        {
                            record_rejection_explicit(
                                &mut report,
                                cursor.clone(),
                                sl.item_id.clone(),
                                Some(rc.clone()),
                                depth,
                                sl.message.clone(),
                            );
                            break Step::Advance(rc);
                        }
                        let msg = format!(
                            "single item at cursor {cursor:?} is oversized ({}) and gave no safe resume cursor; refusing to skip blindly",
                            sl.message
                        );
                        report.metrics.aborted_pages += 1;
                        report.errors.push(PageErrorRecord {
                            cursor: cursor.clone(),
                            span_id: sl.item_id.clone(),
                            kind: "unrecoverable_oversize".into(),
                            message: msg.clone(),
                        });
                        return Err(BackfillFailure {
                            kind: BackfillErrorKind::UnrecoverableOversize,
                            message: msg,
                            report: Box::new(report),
                        });
                    }
                    if depth >= budget.max_split_depth {
                        let msg = format!(
                            "page at cursor {cursor:?} still over size limit after {depth} splits (max_split_depth={}); refusing to drop {limit} items silently",
                            sl.message
                        );
                        report.metrics.aborted_pages += 1;
                        report.errors.push(PageErrorRecord {
                            cursor: cursor.clone(),
                            span_id: None,
                            kind: "max_split_depth".into(),
                            message: msg.clone(),
                        });
                        return Err(BackfillFailure {
                            kind: BackfillErrorKind::MaxSplitDepth,
                            message: msg,
                            report: Box::new(report),
                        });
                    }
                    limit = (limit / 2).max(1);
                    depth += 1;
                    report.metrics.max_split_depth = report.metrics.max_split_depth.max(depth);
                    *report.metrics.splits_by_depth.entry(depth).or_insert(0) += 1;
                    continue;
                }
                Err(PageFetchError::Other(message)) => {
                    // Only typed size-limit errors split — never arbitrary ones.
                    report.metrics.aborted_pages += 1;
                    let msg = format!("history page fetch failed at cursor {cursor:?}: {message}");
                    report.errors.push(PageErrorRecord {
                        cursor: cursor.clone(),
                        span_id: None,
                        kind: "fetch_error".into(),
                        message: msg.clone(),
                    });
                    return Err(BackfillFailure {
                        kind: BackfillErrorKind::Fetch,
                        message: msg,
                        report: Box::new(report),
                    });
                }
            };

            let est_bytes = estimate_page_bytes(&page.spans);
            if page.spans.len() > 1 && est_bytes > budget.max_page_bytes {
                // Client-side byte budget exceeded by a returned page: refine
                // (halve) before committing anything, under the depth cap.
                if depth >= budget.max_split_depth {
                    let msg = format!(
                        "returned page at cursor {cursor:?} is {est_bytes} bytes (budget {}) after {depth} splits",
                        budget.max_page_bytes
                    );
                    report.metrics.aborted_pages += 1;
                    report.errors.push(PageErrorRecord {
                        cursor: cursor.clone(),
                        span_id: None,
                        kind: "max_split_depth".into(),
                        message: msg.clone(),
                    });
                    return Err(BackfillFailure {
                        kind: BackfillErrorKind::MaxSplitDepth,
                        message: msg,
                        report: Box::new(report),
                    });
                }
                report.metrics.oversized_retries += 1;
                limit = (page.spans.len() / 2).max(1).min((limit / 2).max(1));
                depth += 1;
                report.metrics.max_split_depth = report.metrics.max_split_depth.max(depth);
                *report.metrics.splits_by_depth.entry(depth).or_insert(0) += 1;
                continue;
            }

            if let Err(ve) = validate_page(&page, &request, budget) {
                report.metrics.validation_failures += 1;
                report.metrics.aborted_pages += 1;
                let msg = format!("page validation failed at cursor {cursor:?}: {ve}");
                report.errors.push(PageErrorRecord {
                    cursor: cursor.clone(),
                    span_id: None,
                    kind: "validation".into(),
                    message: msg.clone(),
                });
                return Err(BackfillFailure {
                    kind: BackfillErrorKind::Validation,
                    message: msg,
                    report: Box::new(report),
                });
            }

            if page.spans.len() == 1 && est_bytes > budget.max_page_bytes {
                // Server returned one monster span without a size error:
                // reject that single item explicitly, never the rest.
                let span = &page.spans[0];
                let after = cursor_after(span);
                let resume = page.next_cursor.clone().unwrap_or_else(|| after.clone());
                record_rejection_explicit(
                    &mut report,
                    cursor.clone(),
                    Some(span.id.clone()),
                    Some(resume.clone()),
                    depth,
                    format!(
                        "single span is {est_bytes} bytes, over byte budget {}",
                        budget.max_page_bytes
                    ),
                );
                break if page.done {
                    Step::Done(Some(resume))
                } else {
                    Step::Advance(resume)
                };
            }

            let key = page_idempotency_key(&cursor, &page);
            if committed_keys.contains(&key) {
                report.metrics.deduped_pages += 1;
            } else {
                for span in &page.spans {
                    match store.append(span) {
                        Ok(AppendStatus::Appended) => report.metrics.appended_spans += 1,
                        Ok(AppendStatus::Duplicate) => report.metrics.duplicate_spans += 1,
                        Ok(AppendStatus::Superseded) => report.metrics.superseded_spans += 1,
                        Err(e) => {
                            report.metrics.aborted_pages += 1;
                            return Err(BackfillFailure {
                                kind: BackfillErrorKind::StoreIo,
                                message: format!("trace store append failed: {e}"),
                                report: Box::new(report),
                            });
                        }
                    }
                }
                committed_keys.insert(key);
                if let Err(e) = save_idempotency_keys(store, &committed_keys) {
                    report.metrics.aborted_pages += 1;
                    return Err(BackfillFailure {
                        kind: BackfillErrorKind::StoreIo,
                        message: format!("could not persist page idempotency ledger: {e}"),
                        report: Box::new(report),
                    });
                }
                report.metrics.committed_pages += 1;
            }

            break if page.done {
                Step::Done(page.next_cursor.clone())
            } else {
                match page.next_cursor.clone() {
                    Some(nc) => Step::Advance(nc),
                    None => {
                        // validate_page rejected missing next_cursor on !done;
                        // unreachable, but fail closed rather than loop.
                        return Err(BackfillFailure {
                            kind: BackfillErrorKind::CursorLoop,
                            message: "missing next_cursor on non-final page".into(),
                            report: Box::new(report),
                        });
                    }
                }
            };
        };

        match step {
            Step::Done(end) => {
                report.final_cursor = end;
                report.finished = true;
                return Ok(report);
            }
            Step::Advance(next) => {
                if !is_strictly_after(&cursor, &next) || !seen_cursors.insert(next.clone()) {
                    report.metrics.aborted_pages += 1;
                    let msg = format!("cursor did not advance ({cursor:?} -> {next:?})");
                    report.errors.push(PageErrorRecord {
                        cursor: cursor.clone(),
                        span_id: None,
                        kind: "cursor_loop".into(),
                        message: msg.clone(),
                    });
                    return Err(BackfillFailure {
                        kind: BackfillErrorKind::CursorLoop,
                        message: msg,
                        report: Box::new(report),
                    });
                }
                cursor = Some(next);
            }
        }
    }
}

fn record_rejection_explicit(
    report: &mut BackfillReport,
    cursor: Option<String>,
    span_id: Option<String>,
    resume_cursor: Option<String>,
    depth: usize,
    reason: String,
) {
    report.metrics.rejected_items += 1;
    report.metrics.skipped_items += 1;
    report.errors.push(PageErrorRecord {
        cursor: cursor.clone(),
        span_id: span_id.clone(),
        kind: "oversized_item_rejected".into(),
        message: reason.clone(),
    });
    report.rejected.push(RejectedItem {
        span_id,
        cursor,
        resume_cursor,
        split_depth: depth,
        reason,
    });
}
