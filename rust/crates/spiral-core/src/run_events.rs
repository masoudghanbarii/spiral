//! spiral_core::run_events - the run event stream pipeline (issue #2029).
//!
//! The live run view needs a continuous per-run event feed: span appends,
//! state-fold transitions, and health ticks pushed to connected clients.
//! Serializing each publish behind an awaited transport write turns a fast
//! append-only span fold into a latency-bound trickle, and an unbounded
//! queue turns backpressure into unbounded memory. This module is the
//! pipeline both directions need:
//!
//! - [`RunEventHub`] keeps one [`RunEventPipeline`] per streamed work item
//!   (created on first subscription, bounded total), so the serve layer and
//!   the desktop app share one registry.
//! - [`RunEventPipeline::publish`] is non-blocking: the event source (the
//!   span-ingest watcher / state fold) never writes the transport directly
//!   and never blocks the trace store. The pipeline is a bounded ring -
//!   an event leaves the ring once the ring grows past `capacity`, and a
//!   consumer the ring outpaced reads an explicit gap marker, never a
//!   silent skip, while the producer's memory stays inside the bound.
//! - [`RunStreamWriter::drain`] pops everything the consumer has not seen
//!   into ONE transport write, flushing the transport only at boundary
//!   events (state-fold transitions, gap markers, stream close) - per-chunk
//!   awaited writes never bound the hot path.
//! - Fencing: reconnecting with the same `session` fences the stale writer
//!   for that session - its next drain returns [`DrainOutcome::Fenced`] and
//!   it never publishes again. Replay then hands the new writer everything
//!   from the acknowledged sequence, in order, or a sync request when the
//!   requested floor fell out of the bounded ring.
//! - Cancellation (issue #3915): a consumer detaches through
//!   [`RunEventPipeline::cancel`] or the writer-side
//!   [`RunStreamWriter::cancel`]. The operation is explicit, idempotent,
//!   safe before the first event, between events, after the stream ended,
//!   and while a producer is mid-emit; the optional reason is opaque
//!   diagnostic text only, never a handle or a controller. A
//!   resource-free or fallback writer (the orphaned shape) carries no
//!   cancel handler at all - cancelling it is a quiet success that
//!   installs nothing. Cancelling is a stream-contract fact only: the
//!   span store, the state fold and the scorecards never see it, and the
//!   cancelled session's subscription is released at once.
//!
//! Pure plumbing: no I/O of its own - the transport arrives as two
//! callbacks (`write`, `flush`), sequences are assigned by the pipeline, and
//! ordering is first-in. The JSONL span store stays append-only and
//! unblocked: nothing here reads or writes it.

use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// An appended span (non-boundary - batched, never flushed alone).
pub const KIND_SPAN: &str = "span";
/// A state-fold transition (boundary: the batch is flushed).
pub const KIND_STATE: &str = "state";
/// A stream health tick (non-boundary).
pub const KIND_HEALTH: &str = "health";
/// A worktree write batch (issue #1567): the debounced writes a diff
/// tab's watcher folded into one window (non-boundary - the tab's next
/// read picks the batch up, and a boundary flush per write burst would
/// defeat the debounce).
pub const KIND_WORKTREE: &str = "worktree";
/// The gap marker: the consumer's floor is gone from the bounded ring or
/// the consumer was outpaced - the client takes a snapshot instead of
/// trusting a silent skip.
pub const KIND_RESYNC: &str = "resync";

/// The default bounded-ring capacity (events buffered per run stream).
pub const DEFAULT_CAPACITY: usize = 1024;
/// The maximum number of pipelines a hub keeps (one per streamed item).
pub const MAX_PIPELINES: usize = 1024;

/// The trace-store watcher cadence (issue #2029): how often the serve
/// layer folds the tracked items and publishes their events.
pub const EVENT_WATCH_POLL_MS: u64 = 250;
/// A health tick rides the stream one in `EVENT_HEALTH_TICKS` polls
/// (5 s at the default cadence).
pub const EVENT_HEALTH_TICKS: u64 = 20;

/// One event in a run stream: a span append, a state-fold transition, a
/// health tick, or the gap marker. `boundary: true` events force a
/// transport flush after the batch that carries them.
#[derive(Debug, Clone, PartialEq)]
pub struct RunEvent {
    /// The per-run sequence number. `None` only on a gap marker, whose
    /// dropped range rides [`RunEvent::gap`].
    pub seq: Option<u64>,
    /// The event class: [`KIND_SPAN`], [`KIND_STATE`], [`KIND_HEALTH`],
    /// [`KIND_RESYNC`], or a future kind - `kind` is open like the span
    /// dialect (ADR-0001 D4).
    pub kind: String,
    /// The event body (a state pair, a span summary, health fields).
    pub payload: Value,
    /// Flush the transport after the batch carrying this event.
    pub boundary: bool,
    /// The dropped range `[from, upto]` a gap marker names.
    pub gap: Option<(u64, u64)>,
    /// When the event's content was produced (issue #5323), RFC 3339
    /// UTC: set once by the producer and replayed unchanged, so a
    /// consumer never substitutes its own clock. `None` when the
    /// producer has no reliable instant (and on gap markers).
    pub ts: Option<String>,
}

impl RunEvent {
    /// The wire form: one JSON object (one WebSocket text frame's body).
    pub fn to_wire(&self, item: &str) -> String {
        let mut wire = serde_json::json!({
            "item": item,
            "kind": self.kind,
            "boundary": self.boundary,
        });
        if let Some(seq) = self.seq {
            wire["seq"] = serde_json::json!(seq);
        }
        if let Some((from, upto)) = self.gap {
            wire["gap"] = serde_json::json!({ "from": from, "upto": upto });
        }
        if let Some(ts) = &self.ts {
            wire["ts"] = serde_json::json!(ts);
        }
        wire["payload"] = self.payload.clone();
        wire.to_string()
    }
}

/// The outcome of one publish (issue #2029's backpressure semantics).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PublishOutcome {
    /// Buffered - the stream carries every ordering/backpressure truth
    /// (an outpaced consumer reads the gap marker, never a silent skip).
    Buffered,
    /// The pipeline closed; the event went nowhere.
    Closed,
}

/// What [`RunEventPipeline::acquire`] returned.
#[derive(Debug)]
pub enum Acquired {
    /// A live writer; `replay` carries the ordered backfill after the
    /// negotiated floor (empty on a fresh subscription).
    Active {
        writer: RunStreamWriter,
        replay: Vec<RunEvent>,
    },
    /// The requested floor fell out of the bounded ring (or none was
    /// given on a reconnect expecting replay): the writer is live and
    /// positioned at the ring's newest event, and the client must take a
    /// snapshot first. `missed` names the lost range.
    Sync {
        writer: RunStreamWriter,
        missed: (u64, u64),
    },
}

/// How a drain ended; the serve writer loop acts on it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrainOutcome {
    /// Events went to the transport; `flushed` says a boundary flush ran.
    Sent { events: usize, flushed: bool },
    /// The stream closed and every buffered event was delivered.
    Ended,
    /// The consumer's connection is gone (a transport write failed).
    Disconnected,
    /// A newer writer took the session over; this writer stops.
    Fenced,
}

/// The transport of a drain: every `write` lands one batch of complete
/// frame bodies (`\n` separated) on the wire, `flush` is the boundary
/// sync. The split exists so tests can count writes (issue #2029
/// regression a) without a socket, and the serve layer can route both
/// through one shared socket lock.
pub trait Transport {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()>;
    fn flush(&mut self) -> io::Result<()>;
}

/// The bounded, ordered event pipeline of one work item's stream.
///
/// The ring is both the publish queue and the replay history: producers
/// append (never block), the ring evicts the oldest entry once more than
/// `capacity` events are buffered, and every consumer drain reconciles its
/// cursor against the ring - a consumer the ring outpaced reads an
/// explicit gap marker, so a stalled client sees a resync signal instead
/// of a silent skip while the producer's memory stays inside the bound.
///
/// Concurrency shape: the pipeline lock covers the ring and the fences;
/// the transport write happens OUTSIDE the lock (a slow consumer's
/// transport can never stall the producer through it).
#[derive(Debug)]
pub struct RunEventPipeline {
    item: String,
    capacity: usize,
    inner: Mutex<Inner>,
    available: Condvar,
}

#[derive(Debug)]
struct Inner {
    ring: VecDeque<RunEvent>,
    /// The next sequence to grant; 1-based, so `seq: 0` never exists.
    next_seq: u64,
    closed: bool,
    /// Per-session epochs: a writer is live when its epoch equals its
    /// session's stored one.
    epochs: HashMap<String, u64>,
    /// The cancelled sessions (issue #3915): a cancelled writer's next
    /// drain ends quietly and its subscription is released.
    cancelled: HashSet<String>,
}

impl RunEventPipeline {
    /// Create the pipeline (shared; one per streamed work item).
    pub fn create(item: &str, capacity: usize) -> Arc<Self> {
        Arc::new(RunEventPipeline {
            item: item.to_string(),
            capacity: capacity.max(1),
            inner: Mutex::new(Inner {
                ring: VecDeque::new(),
                next_seq: 1,
                closed: false,
                epochs: HashMap::new(),
                cancelled: HashSet::new(),
            }),
            available: Condvar::new(),
        })
    }

    /// The work item this pipeline streams.
    pub fn item(&self) -> &str {
        &self.item
    }

    /// Events currently buffered (the ring's footprint).
    pub fn buffered(&self) -> usize {
        self.inner.lock().map(|inner| inner.ring.len()).unwrap_or(0)
    }

    pub fn closed(&self) -> bool {
        self.inner.lock().map(|inner| inner.closed).unwrap_or(true)
    }

    /// The newest sequence granted (0 on a fresh pipeline).
    pub fn head(&self) -> u64 {
        self.inner
            .lock()
            .map(|inner| inner.next_seq - 1)
            .unwrap_or(0)
    }

    /// Publish one event (non-blocking). Assigns the next per-run
    /// sequence; when the ring is full the oldest entry is evicted and
    /// its lagging consumer reads a gap marker. A closed pipeline drops
    /// the event with [`PublishOutcome::Closed`].
    pub fn publish(&self, kind: &str, payload: Value, boundary: bool) -> PublishOutcome {
        self.publish_at(kind, payload, boundary, None)
    }

    /// [`RunEventPipeline::publish`] with the event's production instant
    /// ([`RunEvent::ts`]). The pipeline has no clock: the producer says
    /// when.
    pub fn publish_at(
        &self,
        kind: &str,
        payload: Value,
        boundary: bool,
        ts: Option<String>,
    ) -> PublishOutcome {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return PublishOutcome::Closed,
        };
        if inner.closed {
            return PublishOutcome::Closed;
        }
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.ring.push_back(RunEvent {
            seq: Some(seq),
            kind: kind.to_string(),
            payload,
            boundary,
            gap: None,
            ts,
        });
        if inner.ring.len() > self.capacity {
            inner.ring.pop_front();
        }
        drop(inner);
        self.available.notify_all();
        PublishOutcome::Buffered
    }

    /// Take a writer for `session`. A fresh session starts where the ring
    /// starts (the initial snapshot covers the past); a reconnect with
    /// `from_seq` (the client's last delivered sequence) replays
    /// everything after it in order, or yields [`Acquired::Sync`] with the
    /// missed range when that floor fell out of the ring. Re-acquiring a
    /// live session fences its previous writer: its next drain returns
    /// [`DrainOutcome::Fenced`] and it never publishes again. A different
    /// session's writer is never fenced - concurrent subscribers each
    /// carry their own cursor.
    pub fn acquire(self: &Arc<Self>, session: &str, from_seq: Option<u64>) -> Acquired {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(_) => {
                return Acquired::Sync {
                    writer: RunStreamWriter::orphaned(&self.item),
                    missed: (0, 0),
                }
            }
        };
        // Fence the session's previous writer by advancing its epoch; a
        // fresh session enters at 1. A cancelled session re-arms here
        // (issue #3915): the cancellation detached the old writer and
        // released its subscription, and this acquire is a new live
        // subscription from its own epoch on. A closed pipeline still
        // answers (its remaining events drain, then the stream ends).
        inner.cancelled.remove(session);
        let epoch = inner.epochs.get(session).copied().unwrap_or(0) + 1;
        inner.epochs.insert(session.to_string(), epoch);
        // The replay decision reads the locked ring, then the lock is
        // released before the transport ever sees anything.
        let (replay, missed) = Self::replay_from(&inner, from_seq.unwrap_or(0));
        // Read with the replay: an event published after the unlock
        // must still be ahead of the cursor.
        let head = inner.next_seq - 1;
        drop(inner);

        // The writer's opening cursor: `None` is a fresh subscription -
        // it streams from NOW (the serve layer's initial snapshot covers
        // the past); `Some(floor)` replays after the floor, and the
        // writer sits past the replay batch (the acquisition answer
        // carries it - a drain must never send it twice); a sync answer
        // sits at the head.
        let cursor = match replay.last().and_then(|event| event.seq) {
            Some(last) if from_seq.is_some() => last,
            _ => head,
        };
        let writer = RunStreamWriter::new(self, session.to_string(), epoch, cursor);
        match missed {
            Some(missed) => {
                let _ = replay;
                Acquired::Sync { writer, missed }
            }
            None => Acquired::Active { writer, replay },
        }
    }

    /// The backfill after `from_seq`, or the missed range when the ring
    /// cannot serve it. `from_seq == 0` is a fresh subscription: no
    /// replay (the initial snapshot covers the past), no missed range.
    fn replay_from(inner: &Inner, from_seq: u64) -> (Vec<RunEvent>, Option<(u64, u64)>) {
        if from_seq == 0 {
            return (Vec::new(), None);
        }
        // A floor past the head was never granted here: it comes from a
        // pipeline lost to a server restart or a hub eviction. Keeping
        // it as the cursor would skip every new event up to it.
        let head = inner.next_seq - 1;
        if from_seq > head {
            return (Vec::new(), Some((from_seq, head)));
        }
        let wanted = from_seq + 1;
        match inner.ring.front().and_then(|event| event.seq) {
            Some(front) if front > wanted => (Vec::new(), Some((from_seq, head))),
            // The whole (or the requested tail of the) ring replays in order.
            Some(_) => (
                inner
                    .ring
                    .iter()
                    .filter(|event| event.seq >= Some(wanted))
                    .cloned()
                    .collect(),
                None,
            ),
            None => (Vec::new(), Some((from_seq, head))),
        }
    }

    /// Close the stream: remaining events stay deliverable, drains end
    /// with [`DrainOutcome::Ended`], and later publishes are refused.
    pub fn close(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.closed = true;
        }
        self.available.notify_all();
    }

    /// Cancel one consumer's subscription on this run's stream (issue
    /// #3915): the named session's writer ends quietly at its next drain
    /// ([`DrainOutcome::Ended`] - detached, never Fenced; the session
    /// was released, not taken over) and its subscription is released at
    /// once. The pipeline itself stays open: its other writers keep
    /// streaming, and a fresh acquire of the session re-arms it.
    ///
    /// The contract, per issue #3915:
    ///
    ///   * idempotent - a second cancel, a concurrent one from another
    ///     caller, or a cancel after the stream ended are all quiet
    ///     successes; nothing is double-closed;
    ///   * safe at any point of the stream's life - before the first
    ///     event, between events, and while a producer is mid-emit (the
    ///     one lock is taken briefly and never held across a transport
    ///     write, so cancelling never blocks or corrupts the producer;
    ///     the ring's state after a cancel is whatever the producer had
    ///     put in it);
    ///   * the optional `reason` is opaque diagnostic text only - callers
    ///     may cancel with no reason at all, and a reason is never
    ///     interpreted as a handle or a controller; it rides no state;
    ///   * cancelling is a stream-contract fact only: the span store,
    ///     the state fold and the scorecards never read it.
    pub fn cancel(&self, session: &str, reason: Option<&str>) {
        let _ = reason;
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            // A poisoned pipeline fails soft: its writers already end
            // quietly on an unreadable lock.
            Err(_) => return,
        };
        inner.epochs.remove(session);
        inner.cancelled.insert(session.to_string());
        drop(inner);
        self.available.notify_all();
    }

    /// How many sessions hold a live subscription right now (the
    /// operators' leak detector, issue #3915): cancel releases its
    /// session's entry at once.
    pub fn subscriptions(&self) -> usize {
        self.inner
            .lock()
            .map(|inner| inner.epochs.len())
            .unwrap_or(0)
    }

    /// Park until an event newer than `seen` (the writer's
    /// [`RunStreamWriter::delivered`]), a close, or the timeout. The serve
    /// writer loop calls this between drains.
    pub fn wait(&self, seen: u64, timeout: Duration) {
        let inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if inner.closed || inner.next_seq - 1 > seen {
            return;
        }
        let _ = self.available.wait_timeout(inner, timeout);
    }
}

/// One connected client's cursor into a run stream. Drains write
/// batched frames and flush at boundaries; after a takeover the drain is
/// fenced.
#[derive(Debug, Clone)]
pub struct RunStreamWriter {
    pipeline: Option<Arc<RunEventPipeline>>,
    session: String,
    epoch: u64,
    cursor: u64,
}

impl RunStreamWriter {
    fn new(pipeline: &Arc<RunEventPipeline>, session: String, epoch: u64, cursor: u64) -> Self {
        RunStreamWriter {
            pipeline: Some(Arc::clone(pipeline)),
            session,
            epoch,
            cursor,
        }
    }

    /// The fallback writer (issue #3915): carries no pipeline - the
    /// answered shape when the pipeline state is unreadable. A stream
    /// like this is constructed without any cancel handler: nothing to
    /// detach, nothing to release, and its cancel
    /// ([`RunStreamWriter::cancel`]) is a quiet success.
    pub fn orphaned(item: &str) -> Self {
        let _ = item;
        RunStreamWriter {
            pipeline: None,
            session: String::new(),
            epoch: 0,
            cursor: 0,
        }
    }
    /// The writer's session id.
    pub fn session(&self) -> &str {
        &self.session
    }

    /// The last sequence this writer delivered.
    pub fn delivered(&self) -> u64 {
        self.cursor
    }

    /// Cancel this writer's subscription (issue #3915): release it
    /// through its pipeline - the writer's next drain (a caller's, a
    /// thread's, or nobody's) is [`DrainOutcome::Ended`], and the
    /// session holds no subscription after the call.
    ///
    /// A resource-free or fallback writer carries **no cancel handler at
    /// all**: the orphaned shape ([`RunStreamWriter::orphaned`]) has no
    /// pipeline to release, and its cancel is a quiet success that
    /// installs nothing - never a type error, never a controller misread
    /// of the optional reason. Cancelling twice is the same quiet
    /// success (this writer detaches only once; its session's later
    /// cancels are idempotent at the pipeline). The reason stays opaque
    /// diagnostic text ([`RunEventPipeline::cancel`]).
    pub fn cancel(&mut self, reason: Option<&str>) {
        let Some(pipeline) = self.pipeline.take() else {
            return;
        };
        pipeline.cancel(&self.session, reason);
    }

    /// Deliver the ring events after the cursor to `transport`, batching
    /// the bytes and flushing only at boundaries; the gap marker fires
    /// when the ring's floor already moved past this writer's cursor.
    pub fn drain(&mut self, transport: &mut dyn Transport) -> io::Result<DrainOutcome> {
        let Some(pipeline) = &self.pipeline else {
            return Ok(DrainOutcome::Ended);
        };
        let batch = {
            let inner = match pipeline.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return Ok(DrainOutcome::Ended),
            };
            // A cancelled session detaches quietly (issue #3915): its
            // drain is Ended before any epoch read, so a released
            // subscription never reads as a takeover.
            if inner.cancelled.contains(&self.session) {
                return Ok(DrainOutcome::Ended);
            }
            if inner.epochs.get(&self.session).copied() != Some(self.epoch) {
                return Ok(DrainOutcome::Fenced);
            }
            let delivered_to_head = inner
                .ring
                .back()
                .and_then(|event| event.seq)
                .map(|head| head <= self.cursor)
                .unwrap_or(true);
            if inner.closed && delivered_to_head {
                return Ok(DrainOutcome::Ended);
            }
            let mut events: Vec<RunEvent> = Vec::new();
            let floor = inner.ring.front().and_then(|event| event.seq);
            if let Some(front) = floor {
                if front > self.cursor + 1 {
                    events.push(RunEvent {
                        seq: None,
                        kind: KIND_RESYNC.to_string(),
                        payload: serde_json::json!({ "reason": "outpaced" }),
                        boundary: true,
                        gap: Some((self.cursor + 1, front - 1)),
                        ts: None,
                    });
                    self.cursor = front - 1;
                }
            }
            for event in inner.ring.iter() {
                if event.seq > Some(self.cursor) {
                    events.push(event.clone());
                    self.cursor = event.seq.unwrap_or(self.cursor);
                }
            }
            events
        };
        if batch.is_empty() {
            return Ok(DrainOutcome::Sent {
                events: 0,
                flushed: false,
            });
        }
        // ONE transport write for the whole batch: intermediate frames
        // ride one buffer, the flush lands only at boundaries.
        let item = pipeline.item().to_string();
        let mut bytes = Vec::new();
        let mut boundary = false;
        for event in &batch {
            bytes.extend_from_slice(event.to_wire(&item).as_bytes());
            bytes.push(b'\n');
            if event.boundary {
                boundary = true;
            }
        }
        if transport.write(&bytes).is_err() || (boundary && transport.flush().is_err()) {
            return Ok(DrainOutcome::Disconnected);
        }
        Ok(DrainOutcome::Sent {
            events: batch.len(),
            flushed: boundary,
        })
    }
}

/// The registry of per-item pipelines (one per streamed work item,
/// bounded at [`MAX_PIPELINES`]). The serve layer holds one [`Arc`]; the
/// watcher publishes to the pipelines live subscribers created, and the
/// least recently touched entry is the eviction candidate when the hub
/// fills.
pub struct RunEventHub {
    /// `item -> (touch id, pipeline)`; the touch id is a hub-level
    /// monotonic counter (no wall clock in core, ADR-0001 D2), so the
    /// eviction victim is the least recently touched entry.
    pipelines: Mutex<BTreeMap<String, (u64, Arc<RunEventPipeline>)>>,
    touched: AtomicU64,
}

impl RunEventHub {
    pub fn new() -> Self {
        RunEventHub {
            pipelines: Mutex::new(BTreeMap::new()),
            touched: AtomicU64::new(0),
        }
    }

    /// The pipeline of `item`, created on first subscription. When the
    /// hub is full the least recently touched entry is evicted; a writer
    /// on it observes the disconnect, and reconnecting recreates the
    /// pipeline.
    pub fn pipeline_for<T: AsRef<str>>(self: &Arc<Self>, item: T) -> Arc<RunEventPipeline> {
        let key = item.as_ref().to_string();
        let touched = self.touched.fetch_add(1, Ordering::Relaxed);
        let mut pipelines = match self.pipelines.lock() {
            Ok(pipelines) => pipelines,
            Err(_) => return RunEventPipeline::create(&key, DEFAULT_CAPACITY),
        };
        if let Some((_, existing)) = pipelines.get(&key) {
            let existing = Arc::clone(existing);
            pipelines.insert(key.clone(), (touched, Arc::clone(&existing)));
            return existing;
        }
        while pipelines.len() >= MAX_PIPELINES {
            let victim = pipelines
                .iter()
                .min_by_key(|(_, (stamp, _))| *stamp)
                .map(|(key, _)| key.clone());
            let removed = victim.and_then(|victim| pipelines.remove(&victim));
            if removed.is_none() {
                break;
            }
        }
        let created = RunEventPipeline::create(&key, DEFAULT_CAPACITY);
        pipelines.insert(key, (touched, Arc::clone(&created)));
        created
    }

    /// Every tracked pipeline (the watcher publishes to each).
    pub fn pipelines(&self) -> Vec<Arc<RunEventPipeline>> {
        match self.pipelines.lock() {
            Ok(pipelines) => pipelines
                .values()
                .map(|(_, pipeline)| Arc::clone(pipeline))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// How many pipelines the hub tracks.
    pub fn len(&self) -> usize {
        self.pipelines
            .lock()
            .map(|pipelines| pipelines.len())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for RunEventHub {
    fn default() -> Self {
        Self::new()
    }
}

// ------------------------------------------------------------- tests (#2029)

#[cfg(test)]
mod tests {
    use super::*;

    /// The transport a test drives: it logs an op trail (`w<bytes>`,
    /// `f`) so ordering, batching, and flush placement are all
    /// observable, and writes/flushes are exact assertions.
    struct Harness {
        trail: Vec<String>,
        writes: usize,
        flushes: usize,
        bytes: String,
        fail: bool,
    }

    impl Harness {
        fn new() -> Self {
            Harness {
                trail: Vec::new(),
                writes: 0,
                flushes: 0,
                bytes: String::new(),
                fail: false,
            }
        }

        /// Every delivered event body, as a wire JSON object.
        fn frames(&self) -> Vec<Value> {
            self.bytes
                .lines()
                .map(|line| serde_json::from_str(line).expect("frame json"))
                .collect()
        }

        /// Every write op on the trail (batch sizes in frames).
        fn write_ops(&self) -> Vec<usize> {
            self.trail
                .iter()
                .filter(|op| op.starts_with("w:"))
                .map(|op| op[2..].lines().count())
                .collect()
        }
    }

    impl Transport for Harness {
        fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.writes += 1;
            if self.fail {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            let body = String::from_utf8_lossy(bytes).to_string();
            self.trail.push(format!("w:{}", body.trim_end()));
            self.bytes.push_str(&body);
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            self.trail.push("f".to_string());
            Ok(())
        }
    }

    fn wire_seq(frame: &Value) -> u64 {
        frame["seq"].as_u64().unwrap_or(u64::MAX)
    }

    /// Issue #5324: a client reconnecting with a floor from before a
    /// server restart gets a resync, then every new event - the stale
    /// floor never becomes the cursor. Ring empty and ring restarted.
    #[test]
    fn a_floor_from_a_lost_pipeline_syncs_and_skips_nothing_new() {
        for published in [0, 2] {
            let pipeline = RunEventPipeline::create("o/r#12", 8);
            for n in 0..published {
                pipeline.publish(KIND_SPAN, serde_json::json!({ "n": n }), false);
            }
            let (mut writer, missed) = match pipeline.acquire("s", Some(40)) {
                Acquired::Sync { writer, missed } => (writer, missed),
                other => panic!("expected a sync, got {other:?}"),
            };
            assert_eq!(missed, (40, published));
            pipeline.publish(KIND_STATE, serde_json::json!({ "state": "merged" }), true);
            let mut harness = Harness::new();
            writer.drain(&mut harness).expect("drain");
            let seqs: Vec<u64> = harness.frames().iter().map(wire_seq).collect();
            assert_eq!(seqs, vec![published + 1]);
        }
    }

    /// A writer that drained everything parks: events still held in the
    /// ring are not news to it, or the serve writer loop spins.
    #[test]
    fn wait_parks_a_writer_that_drained_the_ring() {
        let pipeline = RunEventPipeline::create("o/r#12", 8);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        pipeline.publish(KIND_SPAN, serde_json::json!({}), false);
        writer.drain(&mut Harness::new()).expect("drain");
        let (woke, parked) = std::sync::mpsc::channel();
        let waiter = pipeline.clone();
        let seen = writer.delivered();
        std::thread::spawn(move || {
            waiter.wait(seen, Duration::from_secs(5));
            let _ = woke.send(());
        });
        assert!(parked.recv_timeout(Duration::from_millis(100)).is_err());
        pipeline.close();
    }

    /// (a) Throughput: 1000 events with no boundaries go out in one
    /// transport write, not one per event - publish time must not scale
    /// with per-chunk round trips.
    #[test]
    fn batches_into_one_write_until_a_boundary() {
        let pipeline = RunEventPipeline::create("o/r#12", 4096);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        for n in 0..1000 {
            pipeline.publish(KIND_SPAN, serde_json::json!({ "n": n }), false);
        }
        pipeline.publish(KIND_STATE, serde_json::json!({ "state": "merged" }), true);
        for n in 0..99 {
            pipeline.publish(KIND_SPAN, serde_json::json!({ "n": n }), false);
        }
        let mut harness = Harness::new();
        let outcome = writer.drain(&mut harness).expect("drain");
        assert_eq!(
            outcome,
            DrainOutcome::Sent {
                events: 1100,
                flushed: true
            }
        );
        // One batched write, one boundary flush.
        assert_eq!(harness.write_ops(), vec![1100]);
        assert_eq!(harness.flushes, 1);
        // Order preserved across the batch.
        let seqs: Vec<u64> = harness
            .frames()
            .iter()
            .filter(|frame| frame["kind"] != KIND_RESYNC)
            .map(wire_seq)
            .collect();
        let expected: Vec<u64> = (1..=1100).collect();
        assert_eq!(seqs, expected);
    }

    /// (b) Ordering and flush boundaries: interleaved events arrive in
    /// order, every boundary event's batch is flushed right after it, and
    /// the terminal event is the last one delivered.
    #[test]
    fn boundary_flushes_stay_in_order_and_terminal_comes_last() {
        let pipeline = RunEventPipeline::create("o/r#13", 512);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 1 }), false);
        pipeline.publish(KIND_STATE, serde_json::json!({ "state": "building" }), true);
        pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 2 }), false);
        pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 3 }), false);
        // The terminal transition: flushed, and nothing after it.
        pipeline.publish(KIND_STATE, serde_json::json!({ "state": "released" }), true);
        let mut harness = Harness::new();
        let outcome = writer.drain(&mut harness).expect("drain");
        assert_eq!(
            outcome,
            DrainOutcome::Sent {
                events: 5,
                flushed: true
            }
        );
        let ops = harness.trail.clone();
        assert_eq!(ops.len(), 2, "one batched write + one boundary flush");
        // The frame order on the wire is the publish order.
        let kinds: Vec<String> = harness
            .frames()
            .iter()
            .map(|frame| frame["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, vec!["span", "state", "span", "span", "state"]);
        let last = harness.frames().last().cloned().expect("frames");
        assert_eq!(wire_seq(&last), 5);
        assert_eq!(last["payload"]["state"], "released");
    }

    /// (c) The ring is bounded: a stalled consumer's pending memory never
    /// grows past the capacity, and the catch-up drain carries the gap
    /// marker instead of a silent skip.
    #[test]
    fn stalled_consumer_bounded_ring_and_gap_marker() {
        let pipeline = RunEventPipeline::create("o/r#14", 16);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        for n in 0..500 {
            pipeline.publish(KIND_SPAN, serde_json::json!({ "n": n }), false);
            assert!(matches!(
                pipeline.publish(KIND_HEALTH, serde_json::json!({ "tick": n }), false),
                PublishOutcome::Buffered
            ));
        }
        // Producer memory pinned at the capacity, producer never blocked.
        assert!(pipeline.buffered() <= 16, "ring must stay bounded");
        let mut harness = Harness::new();
        writer.drain(&mut harness).expect("drain");
        let frames = harness.frames();
        let first = frames.first().cloned().expect("frames");
        assert_eq!(first["kind"], KIND_RESYNC);
        let gap = (first["gap"]["from"].as_u64(), first["gap"]["upto"].as_u64());
        assert_eq!(gap, (Some(1), Some(984)));
        // The gap marker names EXACTLY the lost range; the frames after
        // it are contiguous with the ring's floor.
        let following: Vec<u64> = frames.iter().skip(1).map(wire_seq).collect();
        let expected: Vec<u64> = (985..=1000).collect();
        assert_eq!(following, expected, "no silent gaps around the marker");
    }

    /// (d) Fencing and replay: reconnecting the same session fences the
    /// stale writer; the new writer replays from the acknowledged
    /// sequence, in order; another session is never fenced by it.
    #[test]
    fn reconnect_fences_old_writer_and_replays_from_acked() {
        let pipeline = RunEventPipeline::create("o/r#15", 256);
        for n in 0..10 {
            pipeline.publish(KIND_SPAN, serde_json::json!({ "n": n }), false);
        }
        let mut stale = pipeline.acquire("s", None).expect_writer().remove(0);
        assert_eq!(
            stale.delivered(),
            10,
            "a fresh subscription starts at the head"
        );
        // A different session subscribes concurrently: nobody is fenced.
        let mut peer = pipeline.acquire("other", None).expect_writer().remove(0);
        // Reconnect on "s": takeover.
        // Reconnect on "s": takeover; the takeover itself publishes nothing.
        for n in 10..20 {
            pipeline.publish(KIND_SPAN, serde_json::json!({ "n": n }), false);
        }
        let reconnect = pipeline.acquire("s", Some(10));
        match &reconnect {
            Acquired::Active { writer, replay } => {
                assert_eq!(replay.len(), 10, "events 11..=20 replay in order");
                assert_eq!(replay.first().unwrap().seq, Some(11));
                assert_eq!(replay.last().unwrap().seq, Some(20));
                assert_eq!(
                    writer.delivered(),
                    20,
                    "replay is the writer's opening cursor"
                );
            }
            other => panic!("expected replay, got {other:?}"),
        }
        let Acquired::Active {
            writer: mut fresh,
            replay: _,
        } = reconnect
        else {
            unreachable!()
        };
        // The stale writer for "s" is fenced; the peer session is not.
        let mut harness = Harness::new();
        assert_eq!(
            stale.drain(&mut harness).expect("drain"),
            DrainOutcome::Fenced
        );
        assert_eq!(
            peer.drain(&mut harness).expect("drain"),
            DrainOutcome::Sent {
                events: 10,
                flushed: false
            }
        );
        // The fresh writer drains 19 already-replayed events as new? No:
        // its cursor starts at the acknowledged 10 - replays land once.
        let mut harness = Harness::new();
        assert_eq!(
            fresh.drain(&mut harness).expect("drain"),
            DrainOutcome::Sent {
                events: 0,
                flushed: false
            }
        );
        // New events after the takeover flow to exactly the fresh writer.
        pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 20 }), false);
        assert_eq!(
            fresh.drain(&mut harness).expect("drain"),
            DrainOutcome::Sent {
                events: 1,
                flushed: false
            }
        );
        assert_eq!(fresh.delivered(), 21);
    }

    /// (e) An out-of-range replay floor falls out of the bounded ring:
    /// the acquisition answers Sync with the exact missed range instead
    /// of a silent skip or an unbounded history.
    #[test]
    fn out_of_range_replay_asks_for_a_snapshot() {
        let pipeline = RunEventPipeline::create("o/r#16", 8);
        for n in 0..100 {
            pipeline.publish(KIND_SPAN, serde_json::json!({ "n": n }), false);
        }
        match pipeline.acquire("s", Some(50)) {
            Acquired::Sync { writer, missed } => {
                assert_eq!(missed, (50, 100));
                assert_eq!(writer.delivered(), 100, "writer sits at the head");
                // It resumes from the head: no duplicate replay.
                pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 101 }), false);
                let mut writer = writer;
                let mut harness = Harness::new();
                assert_eq!(
                    writer.drain(&mut harness).expect("drain"),
                    DrainOutcome::Sent {
                        events: 1,
                        flushed: false
                    }
                );
            }
            other => panic!("expected sync, got {other:?}"),
        }
    }

    /// Close flushes the remaining events (the terminal boundary rides
    /// the final batch), then the drain is Ended, and publishing after a
    /// close is refused.
    #[test]
    fn close_flushes_then_ends() {
        let pipeline = RunEventPipeline::create("o/r#17", 64);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 1 }), false);
        pipeline.publish(KIND_STATE, serde_json::json!({ "state": "failed" }), true);
        pipeline.close();
        let mut harness = Harness::new();
        assert_eq!(
            writer.drain(&mut harness).expect("drain"),
            DrainOutcome::Sent {
                events: 2,
                flushed: true
            }
        );
        assert_eq!(
            writer.drain(&mut harness).expect("drain"),
            DrainOutcome::Ended
        );
        assert_eq!(
            pipeline.publish(KIND_SPAN, serde_json::json!({}), false),
            PublishOutcome::Closed
        );
    }

    /// The hub is bounded: one pipeline per item (reused), least
    /// recently touched evicted at the cap, and a reconnect after
    /// eviction gets a fresh pipeline.
    #[test]
    fn hub_is_bounded_and_reuses_pipelines() {
        let hub = Arc::new(RunEventHub::new());
        let first = hub.pipeline_for("o/r#1");
        assert!(Arc::ptr_eq(&first, &hub.pipeline_for("o/r#1")));
        for n in 0..MAX_PIPELINES + 2 {
            hub.pipeline_for(format!("o/r#fill-{n}"));
        }
        assert!(hub.len() <= MAX_PIPELINES, "hub must stay bounded");
        assert!(!hub.is_empty());
        let round = hub.pipeline_for("o/r#1");
        assert!(!Arc::ptr_eq(&round, &first), "lru eviction recreated it");
    }

    /// A broken transport ends the drain as Disconnected and never
    /// panics the producer side.
    #[test]
    fn disconnected_transport_ends_the_writer() {
        let pipeline = RunEventPipeline::create("o/r#18", 64);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 1 }), false);
        let mut harness = Harness::new();
        harness.fail = true;
        assert_eq!(
            writer.drain(&mut harness).expect("drain"),
            DrainOutcome::Disconnected
        );
        assert!(pipeline.head() >= 1);
    }

    #[test]
    fn wait_wakes_on_publish() {
        let pipeline = RunEventPipeline::create("o/r#19", 64);
        let background = pipeline.clone();
        let publisher = std::thread::spawn(move || {
            for _ in 0..8 {
                background.publish(KIND_HEALTH, serde_json::json!({ "t": 1 }), false);
            }
        });
        pipeline.wait(0, Duration::from_millis(250));
        publisher.join().expect("publisher");
        assert!(pipeline.head() >= 1);
    }

    // The test-side acquire helper: a fresh subscription is Active with
    // no replay; a Sync carries the missed range (asserted in the tests).
    trait AcquireExt {
        fn expect_writer(self) -> Vec<RunStreamWriter>;
    }

    impl AcquireExt for Acquired {
        fn expect_writer(self) -> Vec<RunStreamWriter> {
            match self {
                Acquired::Active { writer, replay } => {
                    assert!(replay.is_empty(), "fresh acquire carries no replay");
                    vec![writer]
                }
                other => panic!("expected an active writer, got {other:?}"),
            }
        }
    }

    // ---------------------------------------------- cancellation (issue #3915)

    /// A fallback (orphaned) writer carries no cancel handler: cancelling
    /// it, with or without a reason, is a quiet success that installs
    /// nothing - no type error, no controller misread of the reason.
    #[test]
    fn cancelling_a_fallback_stream_installs_nothing_and_succeeds_quietly() {
        let mut fallback = RunStreamWriter::orphaned("o/r#21");
        fallback.cancel(Some("panel closed"));
        fallback.cancel(None);
        let mut harness = Harness::new();
        let outcome = fallback.drain(&mut harness);
        match outcome {
            Ok(DrainOutcome::Ended) => {}
            other => panic!("expected ended, got {other:?}"),
        }
        assert!(harness.trail.is_empty(), "nothing was ever written");
    }

    /// A stream on an item whose trail is empty (nothing ever published)
    /// cancels quietly, with a reason, and releases its session.
    #[test]
    fn cancelling_an_empty_stream_with_a_reason_succeeds_and_releases() {
        let pipeline = RunEventPipeline::create("o/r#22", 8);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        assert_eq!(pipeline.subscriptions(), 1);
        let mut harness = Harness::new();
        // Nothing was ever published: the drain before the cancel is the
        // empty batch (the stream is live, it is just never fed).
        match writer.drain(&mut harness) {
            Ok(DrainOutcome::Sent {
                events: 0,
                flushed: false,
            }) => {}
            other => panic!("expected an empty batch, got {other:?}"),
        }
        writer.cancel(Some("consumer left"));
        assert_eq!(pipeline.subscriptions(), 0);
        match writer.drain(&mut harness) {
            Ok(DrainOutcome::Ended) => {}
            other => panic!("expected ended after cancel, got {other:?}"),
        }
    }

    /// An active run's stream cancels with and without a reason while the
    /// run is executing: the cancelled writer ends, the pipeline stays
    /// open (publishes keep flowing), and the reason rides no state.
    #[test]
    fn cancelling_an_active_stream_during_a_run_succeeds_with_and_without_a_reason() {
        let pipeline = RunEventPipeline::create("o/r#23", 64);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        pipeline.publish(KIND_STATE, serde_json::json!({ "state": "building" }), true);
        // Cancel with no reason at all - a caller may pass nothing.
        pipeline.cancel("s", None);
        let mut harness = Harness::new();
        match writer.drain(&mut harness) {
            Ok(DrainOutcome::Ended) => {}
            other => panic!("expected ended, got {other:?}"),
        }
        // The pipeline stays open and keeps its producer: publishes are
        // accepted - a cancel is a consumer contract, never a run-state
        // close.
        assert_eq!(
            pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 1 }), false),
            PublishOutcome::Buffered
        );
        let mut peer = pipeline.acquire("peer", None).expect_writer().remove(0);
        // A fresh subscription streams from now; the event the ring held
        // before the acquire is the serve layer's snapshot's past.
        pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 2 }), false);
        match peer.drain(&mut harness) {
            Ok(DrainOutcome::Sent {
                events: 1,
                flushed: false,
            }) => {}
            other => panic!("expected the peer's one live event, got {other:?}"),
        }
        // The same cancel with a diagnostic reason is the quiet success;
        // idempotent a second time over.
        peer.cancel(Some("panel closed"));
        peer.cancel(Some("panel closed"));
        assert_eq!(pipeline.subscriptions(), 0);
    }

    /// Cancelling an already-completed stream, and twice over, are quiet
    /// successes; another session's subscription is never disturbed.
    #[test]
    fn cancelling_a_finished_stream_and_twice_are_quiet_successes() {
        let pipeline = RunEventPipeline::create("o/r#24", 64);
        let mut gone = pipeline.acquire("s", None).expect_writer().remove(0);
        let mut peer = pipeline.acquire("peer", None).expect_writer().remove(0);
        pipeline.publish(KIND_SPAN, serde_json::json!({}), false);
        let mut harness = Harness::new();
        match gone.drain(&mut harness) {
            Ok(DrainOutcome::Sent { events: 1, .. }) => {}
            other => panic!("expected the one event, got {other:?}"),
        }
        pipeline.close();
        match gone.drain(&mut harness) {
            Ok(DrainOutcome::Ended) => {}
            other => panic!("expected ended after close, got {other:?}"),
        }
        // The stream has ended: the cancel is still a quiet success.
        pipeline.cancel("s", Some("client left"));
        pipeline.cancel("s", Some("client left"));
        // The peer session is untouched by its neighbour's cancel.
        assert_eq!(pipeline.subscriptions(), 1);
        match peer.drain(&mut harness) {
            Ok(DrainOutcome::Sent {
                events: 1,
                flushed: false,
            }) => {}
            other => panic!("expected the peer's one event, got {other:?}"),
        }
    }

    /// The writer-side cancel releases the subscription too: a cancelled
    /// writer ends, the session count drops to zero, and a fresh acquire
    /// of the same session re-arms it (live again, fenced old shape
    /// notwithstanding).
    #[test]
    fn the_writer_side_cancel_releases_and_a_fresh_acquire_re_arms() {
        let pipeline = RunEventPipeline::create("o/r#25", 64);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        pipeline.publish(KIND_SPAN, serde_json::json!({}), false);
        assert_eq!(pipeline.subscriptions(), 1);
        writer.cancel(None);
        assert_eq!(pipeline.subscriptions(), 0);
        let mut harness = Harness::new();
        match writer.drain(&mut harness) {
            Ok(DrainOutcome::Ended) => {}
            other => panic!("expected ended, got {other:?}"),
        }
        // A re-acquired session is live (not cancelled): its own
        // subscription, its own cursor - a fresh subscription streams
        // from now, so the ring event predating the acquire is the
        // snapshot's past, and only what is published live rides.
        let mut armed = pipeline.acquire("s", None).expect_writer().remove(0);
        assert_eq!(pipeline.subscriptions(), 1);
        pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 2 }), false);
        match armed.drain(&mut harness) {
            Ok(DrainOutcome::Sent {
                events: 1,
                flushed: false,
            }) => {}
            other => panic!("expected the re-armed one live event, got {other:?}"),
        }
    }

    /// Cancelling while a producer is mid-emit: the one lock taken
    /// briefly never deadlocks the publisher, and the producer's state
    /// stays consistent (bounded ring, sequences intact, item preserved).
    #[test]
    fn cancelling_concurrent_with_an_emit_never_deadlocks_or_corrupts() {
        let pipeline = RunEventPipeline::create("o/r#26", 32);
        let item = pipeline.item().to_string();
        let background = pipeline.clone();
        let publisher = std::thread::spawn(move || {
            for n in 0..400 {
                let _ = background.publish(KIND_SPAN, serde_json::json!({ "n": n }), false);
            }
        });
        // Two callers cancelling the same session at once, while the
        // emit runs: idempotent and quiet from both sides.
        for _ in 0..25 {
            pipeline.cancel("s", Some("closing"));
            pipeline.cancel("s", None);
        }
        publisher
            .join()
            .unwrap_or_else(|_| panic!("the producer finishes under a concurrent cancel"));
        // The producer's state is consistent: bounded ring, the
        // newest-sequence read sane, the item's stream still itself.
        assert!(pipeline.buffered() <= 32);
        assert!(pipeline.head() >= 400);
        assert_eq!(pipeline.item(), item.as_str());
        // A fresh subscriber after everything is live and streams from
        // now on.
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        pipeline.publish(KIND_SPAN, serde_json::json!({ "n": 400 }), false);
        let mut harness = Harness::new();
        match writer.drain(&mut harness) {
            Ok(DrainOutcome::Sent { events: 1, .. }) => {}
            other => panic!("expected a live drain, got {other:?}"),
        }
    }

    /// Cancellation is a stream-contract fact only: the pipeline's
    /// producer side (ring, head, publish acceptance) is exactly what it
    /// was, and the state fold's and the scorecards' source - the span
    /// store - is never written here (nothing this module carries can
    /// record a cancel as a run fact).
    #[test]
    fn cancel_never_becomes_a_run_state_fact() {
        let pipeline = RunEventPipeline::create("o/r#27", 8);
        let mut writer = pipeline.acquire("s", None).expect_writer().remove(0);
        pipeline.publish(KIND_STATE, serde_json::json!({ "state": "building" }), true);
        let head_before_cancel = pipeline.head();
        let buffered_before_cancel = pipeline.buffered();
        writer.cancel(Some("detached"));
        // The ring, the head and the publish acceptance are unchanged:
        // no run-state mutation, nothing refused, nothing dropped.
        assert_eq!(pipeline.head(), head_before_cancel);
        assert_eq!(pipeline.buffered(), buffered_before_cancel);
        assert_eq!(
            pipeline.publish(KIND_SPAN, serde_json::json!({}), false),
            PublishOutcome::Buffered
        );
    }

    /// Issue #5323: the stamp is the producer's, not the reader's - a
    /// late drain and a reconnect's replay carry it unchanged, and an
    /// unstamped event has no `ts` on the wire.
    #[test]
    fn the_production_stamp_survives_a_late_read_and_a_replay() {
        const AT: &str = "2026-01-01T00:00:01Z";
        let pipeline = RunEventPipeline::create("o/r#1", 8);
        let Acquired::Active { mut writer, .. } = pipeline.acquire("s", None) else {
            unreachable!("a fresh session is active");
        };
        pipeline.publish_at(KIND_SPAN, serde_json::json!({}), false, Some(AT.into()));
        pipeline.publish(KIND_SPAN, serde_json::json!({}), false);
        std::thread::sleep(Duration::from_millis(20));
        let mut harness = Harness::new();
        assert!(writer.drain(&mut harness).is_ok());
        let frames = harness.frames();
        assert_eq!(frames[0]["ts"], AT);
        assert!(frames[1].get("ts").is_none(), "absent stays absent");

        let Acquired::Active { replay, .. } = pipeline.acquire("s", Some(1)) else {
            unreachable!("the floor is still in the ring");
        };
        assert_eq!(replay[0].ts, None);
        pipeline.publish_at(KIND_STATE, serde_json::json!({}), true, Some(AT.into()));
        let Acquired::Active { replay, .. } = pipeline.acquire("s", Some(2)) else {
            unreachable!("the floor is still in the ring");
        };
        assert_eq!(replay[0].ts.as_deref(), Some(AT));
    }
}
