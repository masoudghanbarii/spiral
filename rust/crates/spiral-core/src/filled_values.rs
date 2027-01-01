//! Vault-filled secret values: an in-memory per-run registry and a
//! linear-time scrubber applied at the trace, event, and API boundaries
//! (issue #1641, SPR-1407).
//!
//! `redact` (issue #304) catches credential-shaped *patterns*; this module
//! catches concrete *values* the runner or daemon injected into a run
//! environment — values that may have no recognisable provider prefix at
//! all (a password, a database URL, an internal token). The registry is
//! memory-only, keyed by run id, and purged at run teardown; nothing here
//! ever writes a secret value to disk.
//!
//! Scrubbing is one Aho-Corasick pass over a compiled automaton (built once
//! per stream / registry generation, never rescanned per secret), matching
//! whole values plus prefixes, suffixes and interior fragments so a value
//! cut mid-token is still redacted. A position-mapped normalisation pass
//! decodes percent-encoding, HTML entities and JSON string escapes and maps
//! matches back to exact byte ranges in the original text, so mixed or
//! partial encodings are caught without leaving broken JSON behind. Base64
//! of the whole value and of prefixes/suffixes is matched directly.
//!
//! Accepted residual gaps (factory version notes, `docs/factory-version-notes.md`):
//! * a secret split across two separate fields or strings is not rejoined;
//! * doubly (or deeper) encoded values — only one decoding layer is peeled;
//! * secret-derived cache files written inside frozen paths.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

pub use crate::redact::REDACTED;
use crate::span::{span_id, Span, Stage};

/// Default minimum secret length (in characters) accepted by the registry.
/// Shorter values are refused so observable replacement behaviour cannot be
/// used as a brute-force oracle over short strings.
pub const DEFAULT_MIN_SECRET_LEN: usize = 8;
/// Default minimum length of a truncated fragment matched on its own.
pub const DEFAULT_MIN_FRAGMENT_LEN: usize = 6;
/// Span kind of the neutral refusal span emitted instead of a capture.
pub const CAPTURE_REFUSAL_KIND: &str = "capture_refused";
/// Daemon log `kind` of a refused short-secret injection (no value carried).
pub const SECRET_REFUSAL_KIND: &str = "secret_injection_refused";
/// Neutral explanation stored in a capture refusal span.
pub const CAPTURE_REFUSAL_MESSAGE: &str =
    "capture refused while filled values are live or unscreenable";
/// Longest suffix length (in characters) enumerated per secret; prefixes
/// are enumerated in full along one shared trie path.
const MAX_ENUM_SUFFIX_CHARS: usize = 256;
/// Byte prefix length up to which exact base64 encodings are enumerated.
const BASE64_EXACT_PREFIX_BYTES: usize = 64;
/// Byte suffix length up to which exact base64 encodings are enumerated.
const BASE64_EXACT_SUFFIX_BYTES: usize = 48;
const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Why a secret injection was refused. Carries lengths only — never the
/// secret or any substring of it — so logging or printing this error is safe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRefusal {
    pub secret_len: usize,
    pub min_len: usize,
}

impl fmt::Display for SecretRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "secret of {} characters refused: shorter than the minimum {}",
            self.secret_len, self.min_len
        )
    }
}

impl std::error::Error for SecretRefusal {}

/// Metadata-only audit record of a refused injection. Never holds the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusalRecord {
    pub run_id: u64,
    pub secret_len: usize,
    pub min_len: usize,
}

/// Outcome of a capture request that may be refused while secrets are live.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureOutcome {
    /// No filled values are live and the frame was produced; safe to store.
    Frame(Vec<u8>),
    /// No frame was produced or stored; append this neutral refusal span.
    Refused(Box<Span>),
}

/// In-memory filled-values registry, keyed by run id. Never persisted.
/// `Debug` prints run ids and counts only, never secret strings.
pub struct FilledValuesRegistry {
    min_secret_len: usize,
    min_fragment_len: usize,
    runs: BTreeMap<u64, BTreeSet<String>>,
    refusals: Vec<RefusalRecord>,
}

impl Default for FilledValuesRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for FilledValuesRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let runs: Vec<(u64, usize)> = self.runs.iter().map(|(&id, set)| (id, set.len())).collect();
        f.debug_struct("FilledValuesRegistry")
            .field("min_secret_len", &self.min_secret_len)
            .field("min_fragment_len", &self.min_fragment_len)
            .field("runs", &runs)
            .field("refusals", &self.refusals)
            .finish()
    }
}

impl FilledValuesRegistry {
    pub fn new() -> Self {
        Self {
            min_secret_len: DEFAULT_MIN_SECRET_LEN,
            min_fragment_len: DEFAULT_MIN_FRAGMENT_LEN,
            runs: BTreeMap::new(),
            refusals: Vec::new(),
        }
    }

    pub fn with_min_secret_len(min_secret_len: usize) -> Self {
        Self {
            min_secret_len: min_secret_len.max(1),
            ..Self::new()
        }
    }

    pub fn with_min_fragment_len(mut self, min_fragment_len: usize) -> Self {
        self.min_fragment_len = min_fragment_len.max(1);
        self
    }

    pub fn set_min_secret_len(&mut self, min_secret_len: usize) {
        self.min_secret_len = min_secret_len.max(1);
    }

    pub fn min_secret_len(&self) -> usize {
        self.min_secret_len
    }

    pub fn min_fragment_len(&self) -> usize {
        self.min_fragment_len
    }

    /// Record a secret value for `run_id` in memory only. Refuses (and
    /// records a value-free refusal record) anything below `min_secret_len`.
    pub fn inject(&mut self, run_id: u64, value: &str) -> Result<(), SecretRefusal> {
        let len = value.chars().count();
        if value.is_empty() || len < self.min_secret_len {
            let refusal = SecretRefusal {
                secret_len: len,
                min_len: self.min_secret_len,
            };
            self.refusals.push(RefusalRecord {
                run_id,
                secret_len: len,
                min_len: self.min_secret_len,
            });
            return Err(refusal);
        }
        self.runs
            .entry(run_id)
            .or_default()
            .insert(value.to_string());
        Ok(())
    }

    /// Alias for [`Self::inject`].
    pub fn register(&mut self, run_id: u64, value: &str) -> Result<(), SecretRefusal> {
        self.inject(run_id, value)
    }

    /// Enforce the minimum-length policy at environment-injection time: a
    /// too-short value is NOT added to `env`, is recorded in `refusals`, and
    /// (when `daemon_dir` is given) appends a value-free audit line to the
    /// daemon log path `<daemon_dir>/logs/daemon.jsonl`. On success the value
    /// is pushed to `env` and registered in memory under `run_id`.
    pub fn inject_env(
        &mut self,
        run_id: u64,
        env: &mut Vec<(String, String)>,
        key: &str,
        value: &str,
        daemon_dir: Option<&Path>,
        ts: &str,
    ) -> Result<(), SecretRefusal> {
        match self.inject(run_id, value) {
            Ok(()) => {
                env.push((key.to_string(), value.to_string()));
                Ok(())
            }
            Err(refusal) => {
                if let Some(dir) = daemon_dir {
                    let _ = append_refusal_to_daemon_log(dir, ts, run_id, &refusal);
                }
                Err(refusal)
            }
        }
    }

    /// Purge every value held for `run_id`; returns how many were removed.
    pub fn purge_run(&mut self, run_id: u64) -> usize {
        match self.runs.remove(&run_id) {
            Some(set) => {
                let count = set.len();
                drop(set);
                count
            }
            None => 0,
        }
    }

    /// Run-teardown spelling of [`Self::purge_run`].
    pub fn end_run(&mut self, run_id: u64) {
        self.purge_run(run_id);
    }

    pub fn refusals(&self) -> &[RefusalRecord] {
        &self.refusals
    }

    pub fn values_for_run(&self, run_id: u64) -> Vec<String> {
        self.runs
            .get(&run_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn values_for(&self, run_id: u64) -> Vec<String> {
        self.values_for_run(run_id)
    }

    pub fn all_values(&self) -> Vec<String> {
        self.runs
            .values()
            .flat_map(|set| set.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn is_run_live(&self, run_id: u64) -> bool {
        self.runs.get(&run_id).is_some_and(|set| !set.is_empty())
    }

    pub fn is_live(&self, run_id: u64) -> bool {
        self.is_run_live(run_id)
    }

    pub fn is_empty(&self) -> bool {
        self.live_count() == 0
    }

    pub fn has_live(&self) -> bool {
        !self.is_empty()
    }

    /// Total number of (run, value) entries currently held in memory.
    pub fn live_count(&self) -> usize {
        self.runs.values().map(|set| set.len()).sum()
    }

    pub fn run_count(&self) -> usize {
        self.runs.len()
    }

    /// A compiled scrubber over one run's live values (build once per stream).
    pub fn scrubber_for_run(&self, run_id: u64) -> Scrubber {
        Scrubber::new(self.values_for_run(run_id), self.min_fragment_len)
    }

    /// A compiled scrubber over every run's live values.
    pub fn scrubber(&self) -> Scrubber {
        Scrubber::new(self.all_values(), self.min_fragment_len)
    }

    /// Whether a capture (screenshot or screencast frame) may be produced for
    /// `run_id`: never while that run holds filled values, since text
    /// scrubbing cannot clean pixels reliably.
    pub fn capture_allowed(&self, run_id: u64) -> bool {
        !self.is_run_live(run_id)
    }

    /// Gate a capture on `run_id`: while filled values are live the producer
    /// closure is NEVER called and a neutral refusal span is returned; when
    /// clear, a failed screening (`Err`) also refuses storage with a refusal
    /// span rather than persisting an unscreened frame.
    pub fn capture_or_refuse<F>(
        &self,
        run_id: u64,
        ts: &str,
        factory: &str,
        produce: F,
    ) -> CaptureOutcome
    where
        F: FnOnce() -> Result<Vec<u8>, String>,
    {
        if !self.capture_allowed(run_id) {
            return CaptureOutcome::Refused(Box::new(capture_refusal_span(
                Some(run_id),
                ts,
                factory,
                "filled_values_live",
            )));
        }
        match produce() {
            Ok(bytes) => CaptureOutcome::Frame(bytes),
            Err(_) => CaptureOutcome::Refused(Box::new(capture_refusal_span(
                Some(run_id),
                ts,
                factory,
                "screening_unavailable",
            ))),
        }
    }
}

// ------------------------------------------------------------ global live

struct LiveInner {
    registry: FilledValuesRegistry,
    generation: u64,
}

static LIVE: OnceLock<Mutex<LiveInner>> = OnceLock::new();
static LIVE_COUNT: AtomicUsize = AtomicUsize::new(0);
static SCRUBBER_CACHE: OnceLock<Mutex<(u64, Option<Arc<Scrubber>>)>> = OnceLock::new();

fn live_lock() -> &'static Mutex<LiveInner> {
    LIVE.get_or_init(|| {
        Mutex::new(LiveInner {
            registry: FilledValuesRegistry::new(),
            generation: 0,
        })
    })
}

/// Inject into the process-wide in-memory registry shared by boundary
/// scrubbing (`TraceStore::append`, `spiral_core::redact::redact`, `serve`).
pub fn inject_live(run_id: u64, value: &str) -> Result<(), SecretRefusal> {
    inject_live_env_inner(run_id, None, value, None, "")
}

/// Inject into the process-wide registry AND the run's environment list,
/// enforcing the minimum length and auditing refusals to `daemon_dir`.
pub fn inject_live_env(
    run_id: u64,
    env: &mut Vec<(String, String)>,
    key: &str,
    value: &str,
    daemon_dir: Option<&Path>,
    ts: &str,
) -> Result<(), SecretRefusal> {
    inject_live_env_inner(run_id, Some((env, key)), value, daemon_dir, ts)
}

fn inject_live_env_inner(
    run_id: u64,
    mut env_slot: Option<(&mut Vec<(String, String)>, &str)>,
    value: &str,
    daemon_dir: Option<&Path>,
    ts: &str,
) -> Result<(), SecretRefusal> {
    let mut guard = live_lock().lock().unwrap_or_else(|e| e.into_inner());
    match guard.registry.inject(run_id, value) {
        Ok(()) => {
            LIVE_COUNT.store(guard.registry.live_count(), Ordering::SeqCst);
            guard.generation = guard.generation.wrapping_add(1);
            if let Some((env, key)) = env_slot.take() {
                env.push((key.to_string(), value.to_string()));
            }
            Ok(())
        }
        Err(refusal) => {
            if let Some(dir) = daemon_dir {
                let ts_owned;
                let ts_ref = if ts.is_empty() {
                    ts_owned = now_rfc3339();
                    ts_owned.as_str()
                } else {
                    ts
                };
                let _ = append_refusal_to_daemon_log(dir, ts_ref, run_id, &refusal);
            }
            Err(refusal)
        }
    }
}

/// Set the minimum accepted secret length on the shared live registry.
pub fn set_live_min_secret_len(min_secret_len: usize) {
    let mut guard = live_lock().lock().unwrap_or_else(|e| e.into_inner());
    guard.registry.set_min_secret_len(min_secret_len);
    guard.generation = guard.generation.wrapping_add(1);
}

/// Per-run teardown for the shared live registry: purges entries and drops
/// the cached compiled matcher once no values remain.
pub fn purge_live_run(run_id: u64) -> usize {
    let mut guard = live_lock().lock().unwrap_or_else(|e| e.into_inner());
    let removed = guard.registry.purge_run(run_id);
    let remaining = guard.registry.live_count();
    LIVE_COUNT.store(remaining, Ordering::SeqCst);
    guard.generation = guard.generation.wrapping_add(1);
    if remaining == 0 {
        if let Some(mut cache) = SCRUBBER_CACHE.get().and_then(|m| m.lock().ok()) {
            cache.1 = None;
        }
    }
    removed
}

/// Build a per-run stream scrubber once from the run's currently live values.
/// A runner holds this single matcher for the run's whole event stream —
/// including final failure events, error paths and scorecards flushed as the
/// run closes — while the registry entries themselves are purged at run
/// teardown so no later span or stream can read them from the registry.
pub fn live_run_scrubber(run_id: u64) -> Scrubber {
    live_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .registry
        .scrubber_for_run(run_id)
}

/// Alias for [`purge_live_run`].
pub fn end_live_run(run_id: u64) {
    purge_live_run(run_id);
}

/// Whether the shared live registry holds filled values for `run_id`.
pub fn live_run_is_live(run_id: u64) -> bool {
    if LIVE_COUNT.load(Ordering::SeqCst) == 0 {
        return false;
    }
    live_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .registry
        .is_run_live(run_id)
}

/// Whether any filled values are currently live in the shared registry.
pub fn any_live() -> bool {
    LIVE_COUNT.load(Ordering::SeqCst) > 0
}

/// Scrub `text` against all live values in the shared registry. The compiled
/// Aho-Corasick matcher is cached by registry generation and built once per
/// change, never once per secret or per payload. When no values are live this
/// is a single atomic load and an allocation of the unchanged string.
pub fn scrub_live(text: &str) -> String {
    if LIVE_COUNT.load(Ordering::SeqCst) == 0 {
        return text.to_string();
    }
    let (generation, values, fragment_len) = {
        let guard = live_lock().lock().unwrap_or_else(|e| e.into_inner());
        if guard.registry.is_empty() {
            return text.to_string();
        }
        (
            guard.generation,
            guard.registry.all_values(),
            guard.registry.min_fragment_len(),
        )
    };
    let cached = SCRUBBER_CACHE.get_or_init(|| Mutex::new((0, None)));
    let scrubber = {
        let mut slot = cached.lock().unwrap_or_else(|e| e.into_inner());
        if slot.0 == generation {
            if let Some(existing) = &slot.1 {
                existing.clone()
            } else {
                let fresh = Arc::new(Scrubber::new(values, fragment_len));
                slot.1 = Some(fresh.clone());
                fresh
            }
        } else {
            let fresh = Arc::new(Scrubber::new(values, fragment_len));
            *slot = (generation, Some(fresh.clone()));
            fresh
        }
    };
    scrubber.scrub(text)
}

// ------------------------------------------------------------- scrubber

/// Linear-time multi-pattern scrubber. Clone is an `Arc` bump, so one
/// compiled automaton is shared across a stream's events and error paths.
#[derive(Clone)]
pub struct Scrubber {
    inner: Arc<ScrubberInner>,
}

struct ScrubberInner {
    ac: Automaton,
}

impl fmt::Debug for Scrubber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scrubber")
            .field("patterns", &self.inner.ac.patterns)
            .field("nodes", &self.inner.ac.nodes.len())
            .finish()
    }
}

impl Scrubber {
    /// Build one matcher from `values` and `min_fragment_len`. Plain values
    /// shorter than `min_fragment_len` are still matched whole when present;
    /// `FilledValuesRegistry::inject` is where injection length is enforced.
    pub fn new<I, S>(values: I, min_fragment_len: usize) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut ac = Automaton::new();
        let min_frag = min_fragment_len.max(1);
        for item in values {
            let s = item.as_ref();
            if s.is_empty() {
                continue;
            }
            add_secret_needles(&mut ac, s, min_frag);
        }
        ac.finish();
        Self {
            inner: Arc::new(ScrubberInner { ac }),
        }
    }

    /// Number of distinct patterns in the compiled automaton.
    pub fn pattern_count(&self) -> usize {
        self.inner.ac.patterns
    }

    /// Scrub every literal, fragment and encoded occurrence in `text` in a
    /// single linear pass per layer (raw text + one position-mapped decoded
    /// view), merging overlapping matches into one `[REDACTED]` marker so
    /// no tail of a matched prefix is left behind.
    pub fn scrub(&self, text: &str) -> String {
        if self.inner.ac.patterns == 0 || text.is_empty() {
            return text.to_string();
        }
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        self.inner.ac.find_ranges(text.as_bytes(), &mut ranges);
        if text
            .as_bytes()
            .iter()
            .any(|b| matches!(b, b'%' | b'&' | b'\\'))
        {
            if let Some(norm) = Normalized::build(text.as_bytes()) {
                let mut n_ranges = Vec::new();
                self.inner.ac.find_ranges(&norm.buf, &mut n_ranges);
                for (ds, de) in n_ranges {
                    if ds < de && de <= norm.start.len() {
                        let s = norm.start[ds];
                        let e = norm.end[de - 1];
                        if s < e {
                            ranges.push((s, e));
                        }
                    }
                }
            }
        }
        if ranges.is_empty() {
            return text.to_string();
        }
        ranges.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
        for (mut s, mut e) in ranges {
            while s > 0 && !text.is_char_boundary(s) {
                s -= 1;
            }
            while e < text.len() && !text.is_char_boundary(e) {
                e += 1;
            }
            if e <= s {
                continue;
            }
            if let Some(last) = merged.last_mut() {
                if s <= last.1 {
                    if e > last.1 {
                        last.1 = e;
                    }
                    continue;
                }
            }
            merged.push((s, e));
        }
        if merged.is_empty() {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0usize;
        for (s, e) in merged {
            out.push_str(&text[cursor..s]);
            out.push_str(REDACTED);
            cursor = e;
        }
        out.push_str(&text[cursor..]);
        out
    }

    /// Scrub and parse as JSON: redaction is JSON-safe, so this only fails
    /// when `text` was not valid JSON to begin with.
    pub fn scrub_json(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.scrub(text)),
            Value::Array(items) => Value::Array(items.iter().map(|v| self.scrub_json(v)).collect()),
            Value::Object(map) => {
                let mut out = Map::with_capacity(map.len());
                for (k, v) in map {
                    out.insert(self.scrub(k), self.scrub_json(v));
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }

    /// Scrub a span's free-form fields without touching validated identity
    /// fields (`id`, `ts`, `item`, `run`, `stage`, `source`, `factory`).
    pub fn scrub_span(&self, span: &Span) -> Span {
        let mut out = span.clone();
        out.kind = self.scrub(&span.kind);
        out.attrs = match self.scrub_json(&Value::Object(span.attrs.clone())) {
            Value::Object(attrs) => attrs,
            _ => Map::new(),
        };
        out.extensions = match self.scrub_json(&Value::Object(span.extensions.clone())) {
            Value::Object(ext) => ext,
            _ => Map::new(),
        };
        out
    }
}

fn add_secret_needles(ac: &mut Automaton, s: &str, min_frag: usize) {
    let bytes = s.as_bytes();
    let bounds: Vec<usize> = s
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(s.len()))
        .collect();
    let n_chars = bounds.len() - 1;

    // Whole value.
    ac.add(bytes);
    // Every prefix of at least `min_frag` characters lives along one trie
    // path (O(n) nodes total), so any truncated prefix is matched whole.
    for k in min_frag..=n_chars {
        ac.add(&bytes[..bounds[k]]);
    }
    // Suffixes (truncation keeping the tail) and interior windows so a cut
    // in the middle or a prefix+suffix pair still catches substrings.
    for k in min_frag..=n_chars.min(MAX_ENUM_SUFFIX_CHARS) {
        ac.add(&bytes[bounds[n_chars - k]..]);
    }
    let window = min_frag.max(6);
    if n_chars > window {
        let step = (window / 2).max(1);
        let mut start = 1usize;
        while start + window <= n_chars {
            ac.add(&bytes[bounds[start]..bounds[start + window]]);
            start += step;
        }
    }

    // Base64: whole (padded and unpadded), every aligned/unaligned prefix of
    // the encoded form (one shared trie path), and exact base64 of short
    // prefixes and suffixes so a partial base64 of a prefix is caught too.
    let full_b64 = base64_encode(bytes);
    let unpadded = full_b64.trim_end_matches('=');
    ac.add(full_b64.as_bytes());
    if unpadded.len() >= min_frag {
        ac.add(unpadded.as_bytes());
        let min_b64_len = min_frag.max(12).min(unpadded.len());
        for len in min_b64_len..=unpadded.len() {
            ac.add(&unpadded.as_bytes()[..len]);
        }
    }
    let min_b64_bytes = min_frag.max(4).min(bytes.len());
    for k in min_b64_bytes..=bytes.len().min(BASE64_EXACT_PREFIX_BYTES) {
        let b = base64_encode(&bytes[..k]);
        ac.add(b.as_bytes());
        let u = b.trim_end_matches('=');
        if u.len() >= 8 {
            ac.add(u.as_bytes());
        }
    }
    for k in min_b64_bytes..=bytes.len().min(BASE64_EXACT_SUFFIX_BYTES) {
        let b = base64_encode(&bytes[bytes.len() - k..]);
        ac.add(b.as_bytes());
        let u = b.trim_end_matches('=');
        if u.len() >= 8 {
            ac.add(u.as_bytes());
        }
    }
}

struct AcNode {
    next: HashMap<u8, usize>,
    fail: usize,
    out_len: usize,
    next_out: usize,
}

impl AcNode {
    fn new() -> Self {
        Self {
            next: HashMap::new(),
            fail: 0,
            out_len: 0,
            next_out: 0,
        }
    }
}

/// Aho-Corasick automaton over byte strings. `fail` always targets a strictly
/// shallower node and `next_out` chains only nodes with `out_len > 0` in
/// decreasing length order, so search is O(haystack + matches) with zero
/// per-secret rescans and O(total pattern bytes) memory.
struct Automaton {
    nodes: Vec<AcNode>,
    patterns: usize,
}

impl Automaton {
    fn new() -> Self {
        Self {
            nodes: vec![AcNode::new()],
            patterns: 0,
        }
    }

    fn add(&mut self, needle: &[u8]) {
        if needle.is_empty() {
            return;
        }
        let mut cur = 0usize;
        for &b in needle {
            cur = match self.nodes[cur].next.get(&b).copied() {
                Some(next) => next,
                None => {
                    let idx = self.nodes.len();
                    self.nodes.push(AcNode::new());
                    self.nodes[cur].next.insert(b, idx);
                    idx
                }
            };
        }
        if self.nodes[cur].out_len == 0 {
            self.patterns += 1;
            self.nodes[cur].out_len = needle.len();
        }
    }

    fn finish(&mut self) {
        let mut queue = VecDeque::new();
        let root_children: Vec<usize> = self.nodes[0].next.values().copied().collect();
        for child in root_children {
            self.nodes[child].fail = 0;
            self.nodes[child].next_out = 0;
            queue.push_back(child);
        }
        while let Some(u) = queue.pop_front() {
            let edges: Vec<(u8, usize)> =
                self.nodes[u].next.iter().map(|(&b, &v)| (b, v)).collect();
            for (b, v) in edges {
                let mut f = self.nodes[u].fail;
                while f != 0 && !self.nodes[f].next.contains_key(&b) {
                    f = self.nodes[f].fail;
                }
                let mut target = self.nodes[f].next.get(&b).copied().unwrap_or(0);
                if target == v {
                    target = 0;
                }
                self.nodes[v].fail = target;
                self.nodes[v].next_out = if self.nodes[target].out_len > 0 {
                    target
                } else {
                    self.nodes[target].next_out
                };
                queue.push_back(v);
            }
        }
    }

    fn find_ranges(&self, hay: &[u8], out: &mut Vec<(usize, usize)>) {
        let mut state = 0usize;
        for (i, &b) in hay.iter().enumerate() {
            while state != 0 && !self.nodes[state].next.contains_key(&b) {
                state = self.nodes[state].fail;
            }
            state = self.nodes[state].next.get(&b).copied().unwrap_or(0);
            let mut m = if self.nodes[state].out_len > 0 {
                state
            } else {
                self.nodes[state].next_out
            };
            while m != 0 {
                let len = self.nodes[m].out_len;
                if len <= i + 1 {
                    out.push((i + 1 - len, i + 1));
                }
                m = self.nodes[m].next_out;
            }
        }
    }
}

/// Position-mapped decoding of percent-encoding, HTML entities and JSON
/// string escapes into one buffer. Each decoded byte remembers the original
/// byte span `[start, end)` of the token it came from, so a match in the
/// decoded view replaces exactly its original encoded text — never breaking
/// surrounding JSON or leaving half an escape sequence.
struct Normalized {
    buf: Vec<u8>,
    start: Vec<usize>,
    end: Vec<usize>,
}

impl Normalized {
    fn build(raw: &[u8]) -> Option<Self> {
        let mut out = Self {
            buf: Vec::with_capacity(raw.len()),
            start: Vec::with_capacity(raw.len()),
            end: Vec::with_capacity(raw.len()),
        };
        let mut changed = false;
        let mut i = 0usize;
        while i < raw.len() {
            let b = raw[i];
            if b == b'%' && i + 2 < raw.len() {
                if let (Some(hi), Some(lo)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2])) {
                    out.push_token(&[(hi << 4) | lo], i, i + 3);
                    changed = true;
                    i += 3;
                    continue;
                }
            }
            if b == b'&' {
                let search_end = (i + 34).min(raw.len());
                if let Some(rel) = raw[i + 1..search_end].iter().position(|&c| c == b';') {
                    let semi = i + 1 + rel;
                    let body = &raw[i + 1..semi];
                    if let Some(decoded) = decode_entity(body) {
                        out.push_token(&decoded, i, semi + 1);
                        changed = true;
                        i = semi + 1;
                        continue;
                    }
                }
            }
            if b == b'\\' && i + 1 < raw.len() {
                let simple: Option<&[u8]> = match raw[i + 1] {
                    b'"' => Some(b"\""),
                    b'\\' => Some(b"\\"),
                    b'/' => Some(b"/"),
                    b'n' => Some(b"\n"),
                    b'r' => Some(b"\r"),
                    b't' => Some(b"\t"),
                    b'b' => Some(b"\x08"),
                    b'f' => Some(b"\x0c"),
                    _ => None,
                };
                if let Some(one) = simple {
                    out.push_token(one, i, i + 2);
                    changed = true;
                    i += 2;
                    continue;
                }
                if raw[i + 1] == b'u' && i + 6 <= raw.len() {
                    if let Some(first) = hex4(&raw[i + 2..i + 6]) {
                        let mut code = u32::from(first);
                        let mut end = i + 6;
                        if (0xD800..=0xDBFF).contains(&first)
                            && i + 12 <= raw.len()
                            && raw[i + 6] == b'\\'
                            && raw[i + 7] == b'u'
                        {
                            if let Some(low) = hex4(&raw[i + 8..i + 12]) {
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    code = 0x10000
                                        + ((u32::from(first) - 0xD800) << 10)
                                        + (u32::from(low) - 0xDC00);
                                    end = i + 12;
                                }
                            }
                        }
                        if let Some(ch) = char::from_u32(code) {
                            let mut tmp = [0u8; 4];
                            let encoded = ch.encode_utf8(&mut tmp).as_bytes().to_vec();
                            out.push_token(&encoded, i, end);
                            changed = true;
                            i = end;
                            continue;
                        }
                    }
                }
            }
            out.push_token(&[b], i, i + 1);
            i += 1;
        }
        if changed {
            Some(out)
        } else {
            None
        }
    }

    fn push_token(&mut self, bytes: &[u8], start: usize, end: usize) {
        for &b in bytes {
            self.buf.push(b);
            self.start.push(start);
            self.end.push(end);
        }
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() != 4 {
        return None;
    }
    let mut value = 0u16;
    for &b in bytes {
        value = (value << 4) | u16::from(hex_val(b)?);
    }
    Some(value)
}

fn decode_entity(body: &[u8]) -> Option<Vec<u8>> {
    match body {
        b"amp" => return Some(b"&".to_vec()),
        b"lt" => return Some(b"<".to_vec()),
        b"gt" => return Some(b">".to_vec()),
        b"quot" => return Some(b"\"".to_vec()),
        b"apos" => return Some(b"'".to_vec()),
        _ => {}
    }
    let rest = body.strip_prefix(b"#")?;
    let (digits, radix) = match rest.first() {
        Some(b'x') | Some(b'X') => (&rest[1..], 16),
        _ => (rest, 10),
    };
    if digits.is_empty() || digits.len() > 7 {
        return None;
    }
    let text = std::str::from_utf8(digits).ok()?;
    let code = u32::from_str_radix(text, radix).ok()?;
    let ch = char::from_u32(code)?;
    let mut tmp = [0u8; 4];
    Some(ch.encode_utf8(&mut tmp).as_bytes().to_vec())
}

/// Standard RFC 4648 base64 (with `=` padding). Pure Rust so no dependency
/// outside ADR-0001 D13's list is needed.
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(B64_ALPHABET[(b0 >> 2) as usize]);
        out.push(B64_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize]);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize]);
        } else {
            out.push(b'=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(b2 & 0x3f) as usize]);
        } else {
            out.push(b'=');
        }
    }
    String::from_utf8(out).expect("base64 alphabet is ASCII")
}

/// Percent-encode a string for URL query components (everything outside
/// unreserved RFC 3986 characters becomes uppercase `%XX`). Helper for
/// callers and tests constructing query strings.
pub fn percent_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[(b >> 4) as usize]));
            out.push(char::from(HEX[(b & 0x0f) as usize]));
        }
    }
    out
}

/// HTML-escape `value` for attribute/element text (`&`, `<`, `>`, `"`, `'`).
pub fn html_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

// ------------------------------------------------------- audit & spans

/// Append one value-free JSON line to `<daemon_dir>/logs/daemon.jsonl` — the
/// same append-only daemon log ingested by `ingest_daemon` and served by
/// `spiral serve` — recording a refused short-secret injection. Only lengths
/// and the run id are written, never the rejected secret or its prefix.
pub fn append_refusal_to_daemon_log(
    daemon_dir: &Path,
    ts: &str,
    run_id: u64,
    refusal: &SecretRefusal,
) -> io::Result<()> {
    let logs = daemon_dir.join("logs");
    fs::create_dir_all(&logs)?;
    let record = json!({
        "ts": ts,
        "kind": SECRET_REFUSAL_KIND,
        "source": "spiral",
        "run_id": run_id,
        "reason": "below_min_length",
        "secret_len": refusal.secret_len,
        "min_len": refusal.min_len,
    });
    let mut line = serde_json::to_string(&record)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    line.push('\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("daemon.jsonl"))?;
    file.write_all(line.as_bytes())
}

/// Build the neutral refusal span recorded in place of a refused capture.
/// Free of secret material and safe to pass through `TraceStore::append`.
pub fn capture_refusal_span(run_id: Option<u64>, ts: &str, factory: &str, reason: &str) -> Span {
    let factory = if factory.is_empty() {
        "000000000000"
    } else {
        factory
    };
    let mut attrs = Map::new();
    attrs.insert("reason".to_string(), Value::String(reason.to_string()));
    attrs.insert(
        "message".to_string(),
        Value::String(CAPTURE_REFUSAL_MESSAGE.to_string()),
    );
    attrs.insert("refused".to_string(), Value::Bool(true));
    let id = span_id(
        "spiral",
        &format!("{CAPTURE_REFUSAL_KIND}:{run_id:?}:{ts}:{reason}"),
    );
    Span::new(
        id,
        ts.to_string(),
        None,
        run_id,
        Stage::Run,
        CAPTURE_REFUSAL_KIND,
        "spiral",
        factory,
        attrs,
    )
}

/// Format Unix epoch seconds as RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_rfc3339_utc(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// The run id carried by `SPIRAL_RUN_ID` in the process environment, when
/// set by the daemon or runner (`builder_env` sets it for child runs).
pub fn ambient_run_id() -> Option<u64> {
    std::env::var("SPIRAL_RUN_ID")
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
}

/// Current wall-clock time as RFC 3339 UTC.
pub fn now_rfc3339() -> String {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_rfc3339_utc(epoch)
}

// ------------------------------------------------------ disk self-checks

/// Walk every file under `root` and return the paths of files containing any
/// non-empty needle as plaintext. Used by tests and startup self-checks to
/// confirm zero plaintext secret hits across a whole trace directory.
pub fn plaintext_hits_in_tree(root: &Path, needles: &[&str]) -> Vec<PathBuf> {
    fn walk(dir: &Path, needles: &[&str], hits: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                walk(&path, needles, hits);
            } else if file_type.is_file() {
                if let Ok(bytes) = fs::read(&path) {
                    let text = String::from_utf8_lossy(&bytes);
                    if needles.iter().any(|n| !n.is_empty() && text.contains(n)) {
                        hits.push(path);
                    }
                }
            }
        }
    }
    let mut hits = Vec::new();
    walk(root, needles, &mut hits);
    hits.sort();
    hits
}

/// Startup self-check: scan the tail sample (last `tail_bytes` bytes) of every
/// JSONL trace file under `<store_home>/traces` (and logs under `daemon_dir`
/// when given) to confirm nothing from a previous run persisted a filled
/// value. Returns the paths of any offending files (empty = clean).
pub fn previous_trace_tail_leaks(
    store_home: &Path,
    daemon_dir: Option<&Path>,
    needles: &[&str],
    tail_bytes: u64,
) -> Vec<PathBuf> {
    fn check_file(path: &Path, needles: &[&str], tail_bytes: u64, leaks: &mut Vec<PathBuf>) {
        let Ok(mut file) = fs::File::open(path) else {
            return;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return;
        };
        let skip = len.saturating_sub(tail_bytes);
        if file.seek(SeekFrom::Start(skip)).is_err() {
            return;
        }
        let mut buf = Vec::with_capacity(len.min(tail_bytes) as usize);
        if file.read_to_end(&mut buf).is_err() {
            return;
        }
        let text = String::from_utf8_lossy(&buf);
        if needles.iter().any(|n| !n.is_empty() && text.contains(n)) {
            leaks.push(path.to_path_buf());
        }
    }
    fn scan_dir(dir: &Path, needles: &[&str], tail_bytes: u64, leaks: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_dir(&path, needles, tail_bytes, leaks);
            } else if path
                .extension()
                .is_some_and(|ext| ext == "jsonl" || ext == "log")
            {
                check_file(&path, needles, tail_bytes, leaks);
            }
        }
    }
    let mut leaks = Vec::new();
    scan_dir(&store_home.join("traces"), needles, tail_bytes, &mut leaks);
    if let Some(dir) = daemon_dir {
        scan_dir(&dir.join("logs"), needles, tail_bytes, &mut leaks);
    }
    leaks
}
