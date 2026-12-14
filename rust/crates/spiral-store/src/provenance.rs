//! spiral_store::provenance — the task-to-run provenance index (issue
//! #113). A lightweight in-memory map from work item to creating run,
//! populated the moment a stamp observably lands — the intake's
//! task-creation path calls [`ProvenanceIndex::observe`] with the
//! stamped first span — and read per task in constant time.
//!
//! The spans stay the source of truth; the index is a cache. A lookup
//! miss reads the task's own span file once through the store and
//! caches only what a first-carried stamp actually says (issue
//! #113's `first_run`), so a cold index warms on the tasks it is asked
//! about rather than scanning all spans, and a miss is never cached —
//! a stamp that lands after a lookup (in this process or in another,
//! through the store's files) is still seen on the next.
//!
//! Keep-first everywhere: a task's creation is a fact of its first
//! stamped span, so a later observation — a re-queued job, a stray
//! stamp on a span that is not the first — never overwrites the
//! recorded link, and one run's stamp never erases another's (the
//! many-tasks-one-run pitfall of issue #113). Threads share one index
//! through its cheap clone, the same way the intake and runner threads
//! share the queue; a poisoned inner lock is tolerated (the entries are
//! visibility, the spans are the truth).

use crate::trace::TraceStore;
use spiral_core::provenance::{first_run, RunProvenance};
use spiral_core::span::{ItemRef, Span};
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The task → creating-run index (issue #113): `owner/repo#issue` → the
/// first-carried provenance the store's spans (or a fresh stamp) named.
#[derive(Debug, Clone, Default)]
pub struct ProvenanceIndex {
    entries: Arc<Mutex<HashMap<String, RunProvenance>>>,
}

impl ProvenanceIndex {
    /// An empty index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe one span — the stamp's landing. The first-carried
    /// provenance of the span's item becomes the index entry, filled
    /// per field, and a later observation never overwrites what the
    /// first-carrying span recorded (issue #113). Spans that carry no
    /// provenance at all change nothing.
    pub fn observe(&self, span: &Span) {
        let Some(item) = &span.item else {
            return;
        };
        self.record(
            item,
            span.created_by_run,
            span.created_by_automation.clone(),
        );
    }

    /// One task's creating run: a cache hit answers in constant time
    /// with no file reads; a miss reads the task's own span file once
    /// through the store and caches what it carries. A task with no
    /// provenance answers `None` and stays uncached, so a later stamp
    /// is seen on the next lookup.
    pub fn lookup(&self, store: &TraceStore, item: &ItemRef) -> Option<RunProvenance> {
        if let Some(found) = self.lock().get(item.to_string().as_str()) {
            return Some(found.clone());
        }
        let found = first_run(&store.read_item(item).spans);
        if found.is_empty() {
            return None;
        }
        self.record(
            item,
            found.created_by_run,
            found.created_by_automation.clone(),
        );
        Some(found)
    }

    /// How many tasks the index currently has an entry for (the tests'
    /// evidence; not a task count of the store).
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// True when the index has no entries.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// The tasks a run created (the reverse mapping, issue #113): every
    /// item whose recorded provenance names `run`. The index answers
    /// only what it holds — warm it over the store first when this
    /// process has not observed the stamps itself.
    pub fn tasks_of(&self, run: u64) -> Vec<ItemRef> {
        self.lock()
            .iter()
            .filter(|(_, found)| found.created_by_run == Some(run))
            .filter_map(|(key, _)| ItemRef::parse(key).ok())
            .collect()
    }

    /// One scan of the store (the deliberate warm, issue #113): every
    /// item's first-carried provenance becomes an entry, the single
    /// pass the later lookups and [`ProvenanceIndex::tasks_of`] then
    /// answer from. The store listing's failures surface; per-item read
    /// failures are the trace reader's tolerated empties.
    pub fn warm(&self, store: &TraceStore) -> io::Result<usize> {
        // One bulk pass over the store's item files (issue #179).
        let items = store.list_items()?;
        for (item, trace) in store.read_items(&items) {
            let found = first_run(&trace.spans);
            if !found.is_empty() {
                self.record(&item, found.created_by_run, found.created_by_automation);
            }
        }
        Ok(self.len())
    }

    /// The keep-first record (issue #113): the first stamp an item's
    /// first-carrying span wrote stays, filled per field independently.
    fn record(&self, item: &ItemRef, run: Option<u64>, automation: Option<String>) {
        if run.is_none() && automation.is_none() {
            return;
        }
        let mut entries = self.lock();
        let entry = entries.entry(item.to_string()).or_default();
        if entry.created_by_run.is_none() {
            entry.created_by_run = run;
        }
        if entry.created_by_automation.is_none() {
            entry.created_by_automation = automation;
        }
    }

    /// The inner lock, poison-tolerant: the entries are visibility, the
    /// spans are the truth, so a panicked writer loses only its own
    /// update, never the readers'.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, RunProvenance>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
