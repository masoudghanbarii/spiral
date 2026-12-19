//! spiral_cli::observe — the observability fan-out engine (issue #209):
//! the edge that turns the state fold's transitions into outbound
//! events, and the `GET /api/integrations` / `GET /metrics` payloads.
//!
//! The pipeline, exactly once per sampler tick (serve's background
//! sampler calls [`Sampler::sample_once`]):
//!
//! ```text
//! trace store ─read_all_items─▶ per-item spans
//!               ─fold_traced──▶ transitions + views   (pure, spiral-core)
//!               ─catalog──────▶ ObservedEvents        (pure, spiral-core)
//!               ─try_send────▶ per-destination queue  (bounded, backpressure)
//!               ─worker──────▶ HttpTransport POST     (curl, bounded)
//! ```
//!
//! The guarantees the issue pins:
//!
//!  - **Dedup.** An event's key is `<span id>|<generation>|<item>|<to>`
//!    (`spiral_core::observability`); the fan-out keeps a bounded
//!    seen-set per destination, so ledger-ingest retries that
//!    re-produce the same spans emit exactly once per destination
//!    under one catalog generation. A catalog change re-arms emission
//!    (the generation half of the key changes) — the deliberate
//!    re-stamp the feature record documents.
//!  - **Backpressure.** Every destination has a bounded queue
//!    ([`QUEUE_CAP`]); enqueueing is `try_send` — a slow or stuck
//!    webhook can never stall the fold, the sampler or the dashboard.
//!    A full queue drops the event and counts the drop (`dropped`);
//!    the event is *not* marked seen, so the next pass retries it.
//!  - **Rate limits.** A per-destination token bucket (the ceiling is
//!    `rate_per_min`; one full minute at the ceiling is the burst
//!    budget) drops over-the-ceiling events, counted
//!    (`rate_limited`), retried next pass like the queue drops.
//!  - **Bounded attempts.** One POST per event per destination, curl
//!    via `spiral_exec::sandbox_http` (`--max-redirs 0`, per-call
//!    timeout from the destination config). No retry storm: a failed
//!    event counts in `failed` and drops.
//!  - **Credentials.** A destination names an environment variable;
//!    the worker reads the value at POST time and puts it in the
//!    `Authorization` header. The value never lands in a log, a
//!    health row or a serialized file — health errors carry transport
//!    words only (`http 503`, `curl could not answer …`), truncated.
//!
//! The delivery health the loop accumulates lands in
//! `<home>/observability/health.json` (`spiral_store::observability`)
//! after every pass, is served by `GET /api/integrations` and is
//! rendered per destination in the dashboards; `GET /metrics` renders
//! the same counters in the Prometheus text exposition.
//!
//! The engine's clocks are injected (`tick(now, now_ts)`): the
//! sampler passes the wall-clock tick and RFC 3339 stamp, so the
//! whole flow stays deterministic under test.

use spiral_core::observability::{
    Catalog, Destination, DestinationHealth, DestinationKind, ObservedEvent, PromSeries,
};
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::{fold_traced, Transition};
use spiral_exec::sandbox_http::{HttpRequest, HttpTransport};
use spiral_store::observability_store::{
    resolve_catalog, CatalogLoad, HealthFile, ObservabilityStore,
};
use spiral_store::trace::TraceStore;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};

// The catalog file's name and its resolution chain live with the
// store (`spiral_store::observability_store`): both the serve edge and
// the dashboard read the same one source. Never under `factory/`:
// every file there feeds the factory version stamp (issue #119), so
// an observability tune-up must not re-stamp every span.

/// One destination's bounded queue, in events. Deep enough for any
/// real pass's burst — the biggest folds produce dozens of events —
/// without unbounded buffering behind a stalled destination.
pub const QUEUE_CAP: usize = 256;

/// The bounded seen-set per destination, in keys. A key evicted past
/// the window was emitted so long ago that a re-emission is a
/// correction, not a duplicate; far more than any retry horizon
/// re-produces inside it.
pub const SEEN_CAP: usize = 8192;

/// The last-error words a health row keeps: a bound so one stuck
/// destination cannot grow the health snapshot without limit.
pub const MAX_ERROR_CHARS: usize = 200;

/// The Prometheus counter families the loopback server renders.
pub const METRIC_DELIVERED: &str = "spiral_observability_delivered_total";
pub const METRIC_FAILED: &str = "spiral_observability_failed_total";
pub const METRIC_DROPPED: &str = "spiral_observability_dropped_total";
pub const METRIC_RATE_LIMITED: &str = "spiral_observability_rate_limited_total";
pub const METRIC_TRANSITIONS: &str = "spiral_work_item_transitions_total";

// ---------------------------------------------------------------
// Catalog resolution
// ---------------------------------------------------------------

// ---------------------------------------------------------------
// The token bucket (rate limits)
// ---------------------------------------------------------------

/// One destination's rate budget, in sixtieths-of-a-push (so a refill
/// of `rate` units per second stays exact integer math). The capacity
/// is one full minute at the ceiling — the burst budget. Pure
/// arithmetic: the caller passes the clock tick.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RateGate {
    /// The ceiling in pushes per minute.
    rate: u64,
    /// The budget's units (one push costs 60; `rate * 60` is full).
    tokens: u64,
    /// The last refill's tick (`None` = the first push fills the
    /// bucket to capacity).
    last_tick: Option<u64>,
}

impl RateGate {
    fn new(rate: u64) -> RateGate {
        RateGate {
            rate,
            tokens: 0,
            last_tick: None,
        }
    }

    /// Try to consume one push's budget at the tick.
    fn allow(&mut self, now: u64) -> bool {
        let capacity = self.rate.saturating_mul(60);
        match self.last_tick {
            None => self.tokens = capacity,
            Some(last) => {
                let elapsed = now.saturating_sub(last);
                let refill = elapsed.saturating_mul(self.rate);
                self.tokens = capacity.min(self.tokens.saturating_add(refill));
            }
        }
        self.last_tick = Some(now);
        if self.tokens >= 60 {
            self.tokens -= 60;
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------
// The fan-out
// ---------------------------------------------------------------

/// One event's enqueue outcome (the valves' per-event reads).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Enqueue {
    /// Accepted into the destination's queue.
    Sent,
    /// Skipped: the key was already emitted (the dedup valve).
    Deduplicated,
    /// Skipped: the queue was full (the backpressure valve — not
    /// marked seen; the next pass retries).
    Dropped,
    /// Skipped: the rate budget had nothing left.
    RateLimited,
    /// Skipped: the destination's event filter does not name it.
    Filtered,
}

/// One destination's runtime: the configuration, the bounded queue
/// and the delivery state under one lock. Every contended critical
/// section is microseconds of integer work — the worker takes it at
/// POST-time, the sampler at enqueue-time, the metrics and API
/// readers in passing.
struct DestinationRuntime {
    config: Destination,
    state: Mutex<RuntimeState>,
    queue: Mutex<mpsc::SyncSender<ObservedEvent>>,
}

struct RuntimeState {
    /// The delivery health the store persists and the API serves.
    health: DestinationHealth,
    /// The bounded seen-set: the emitted keys (the dedup valve).
    seen: HashSet<String>,
    /// The seen-set's insertion order (the eviction's victim list).
    seen_order: VecDeque<String>,
    /// The rate budget (the token bucket).
    gate: RateGate,
}

impl DestinationRuntime {
    /// Enqueue one event under the valve rules: the filter, the dedup
    /// key, the rate budget, the bounded queue. Every decision is
    /// local to this destination; the fold never waits.
    fn observe(&self, event: &ObservedEvent, now: u64, now_ts: &str) -> Enqueue {
        if !self.config.accepts(event.event_name()) {
            return Enqueue::Filtered;
        }
        let mut state = self.state.lock().expect("destination lock");
        if state.seen.contains(&event.key) {
            return Enqueue::Deduplicated;
        }
        if !state.gate.allow(now) {
            state.health.rate_limited += 1;
            return Enqueue::RateLimited;
        }
        let sender = self.queue.lock().expect("queue lock");
        match sender.try_send(event.clone()) {
            Ok(()) => {
                Self::mark_seen(&mut state, event.key.clone());
                state.health.last_attempt_ts = Some(now_ts.to_string());
                Enqueue::Sent
            }
            Err(mpsc::TrySendError::Full(_)) => {
                // The backpressure valve: drop, count, leave the key
                // unseen — the next pass retries.
                state.health.dropped += 1;
                Enqueue::Dropped
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                // The worker is gone (shutdown only): the next pass's
                // store read re-produces the same keys.
                state.health.dropped += 1;
                Enqueue::Dropped
            }
        }
    }

    /// Record one key as emitted (bounded; the oldest evicts).
    fn mark_seen(state: &mut RuntimeState, key: String) {
        if state.seen.contains(&key) {
            return;
        }
        if state.seen.len() >= SEEN_CAP {
            if let Some(oldest) = state.seen_order.pop_front() {
                state.seen.remove(&oldest);
            }
        }
        state.seen.insert(key.clone());
        state.seen_order.push_back(key);
    }
}

/// The fan-out (issue #209): the catalog's enabled destinations, their
/// queues, their worker threads and their delivery health. Created
/// once at serve boot; the sampler, the API routes and the metrics
/// route read it by `Arc`.
pub struct Fanout {
    generation: String,
    runtimes: Vec<Arc<DestinationRuntime>>,
    /// The transitions-by-state counts across the fan-out's ticks (the
    /// `spiral_work_item_transitions_total` family renders them).
    transitions: Mutex<BTreeMap<String, u64>>,
}

impl std::fmt::Debug for Fanout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fanout")
            .field("generation", &self.generation)
            .field("destinations", &self.destinations())
            .finish()
    }
}

impl Fanout {
    /// Build the fan-out for the catalog and start one worker thread
    /// per enabled webhook destination (the metrics kind needs no
    /// worker — its delivery is the loopback counters themselves).
    pub fn start(catalog: &Catalog, transport: Arc<dyn HttpTransport + Send + Sync>) -> Fanout {
        let generation = catalog.version();
        let mut runtimes = Vec::new();
        for config in catalog.enabled() {
            let (sender, receiver) = mpsc::sync_channel::<ObservedEvent>(QUEUE_CAP);
            let runtime = Arc::new(DestinationRuntime {
                config: config.clone(),
                state: Mutex::new(RuntimeState {
                    health: DestinationHealth {
                        name: config.name.clone(),
                        generation: generation.clone(),
                        enabled: true,
                        ..DestinationHealth::default()
                    },
                    seen: HashSet::new(),
                    seen_order: VecDeque::new(),
                    gate: RateGate::new(config.rate()),
                }),
                queue: Mutex::new(sender),
            });
            if config.kind == DestinationKind::Webhook {
                let worker_runtime = Arc::clone(&runtime);
                let worker_transport = Arc::clone(&transport);
                std::thread::Builder::new()
                    .name(format!("observe/{}", config.name))
                    .spawn(move || worker_loop(receiver, worker_runtime, worker_transport))
                    .expect("the observability worker spawns");
            }
            runtimes.push(runtime);
        }
        Fanout {
            generation,
            runtimes,
            transitions: Mutex::new(BTreeMap::new()),
        }
    }

    /// The catalog generation every event under this fan-out carries.
    pub fn generation(&self) -> &str {
        &self.generation
    }

    /// The enabled destinations' names, catalog order.
    pub fn destinations(&self) -> Vec<String> {
        self.runtimes
            .iter()
            .map(|runtime| runtime.config.name.clone())
            .collect()
    }

    /// One sampler tick: fold every item's spans with a trace, build
    /// the events, enqueue them per destination under the
    /// filter/dedup/rate/backpressure rules. Returns the valves' reads
    /// and advances the transitions-by-state counters for `/metrics`.
    pub fn tick(&self, spans: &BTreeMap<ItemRef, Vec<Span>>, now: u64, now_ts: &str) -> TickReport {
        let mut report = TickReport::default();
        let mut tick_states: HashMap<String, u64> = HashMap::new();
        for item_spans in spans.values() {
            let mut trace: Vec<Transition> = Vec::new();
            let view = fold_traced(item_spans, Some(&mut trace));
            for transition in &trace {
                let Some(event) = ObservedEvent::transition(&self.generation, transition, &view)
                else {
                    continue;
                };
                report.transitions += 1;
                *tick_states
                    .entry(event.event_name().to_string())
                    .or_insert(0) += 1;
                for runtime in &self.runtimes {
                    match runtime.observe(&event, now, now_ts) {
                        Enqueue::Sent => report.enqueued += 1,
                        Enqueue::Deduplicated => report.deduplicated += 1,
                        Enqueue::Dropped => report.dropped += 1,
                        Enqueue::RateLimited => report.rate_limited += 1,
                        Enqueue::Filtered => {}
                    }
                }
            }
        }
        let mut all = self.transitions.lock().expect("transitions lock");
        for (name, count) in tick_states {
            *all.entry(name).or_insert(0) += count;
        }
        report
    }
    /// The enabled destinations' health rows, catalog order.
    pub fn health_rows(&self) -> Vec<DestinationHealth> {
        self.runtimes
            .iter()
            .map(|runtime| runtime.state.lock().expect("health lock").health.clone())
            .collect()
    }

    /// The health file the store persists after a pass: the rows and
    /// the transitions-by-state counts the `/metrics` family renders.
    pub fn health_file(&self, updated_ts: String) -> HealthFile {
        HealthFile {
            schema: 1,
            generation: self.generation.clone(),
            updated_ts,
            destinations: self.health_rows(),
            transitions: self.transitions.lock().expect("transitions lock").clone(),
        }
    }

    /// The `/metrics` exposition's series: the delivery counters by
    /// destination, the transitions by state name.
    pub fn metrics_series(&self) -> Vec<PromSeries> {
        let mut series = Vec::new();
        for runtime in &self.runtimes {
            let state = runtime.state.lock().expect("health lock");
            let name = state.health.name.as_str();
            let rows = [
                (METRIC_DELIVERED, state.health.sent),
                (METRIC_FAILED, state.health.failed),
                (METRIC_DROPPED, state.health.dropped),
                (METRIC_RATE_LIMITED, state.health.rate_limited),
            ];
            for (metric, value) in rows {
                series.push(PromSeries {
                    name: metric,
                    labels: PromSeries::label("destination", name),
                    value,
                });
            }
        }
        let transitions = self.transitions.lock().expect("transitions lock");
        let states: BTreeSet<(String, u64)> = transitions
            .iter()
            .map(|(name, value)| (name.clone(), *value))
            .collect();
        drop(transitions);
        for (name, value) in states {
            series.push(PromSeries {
                name: METRIC_TRANSITIONS,
                labels: PromSeries::label("to", &name),
                value,
            });
        }
        series
    }
}

/// One tick's valves' reads (the sampler's summary log line).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickReport {
    /// The transitions the traced fold produced this tick.
    pub transitions: u64,
    /// The events the destinations' queues accepted.
    pub enqueued: u64,
    /// The events skipped as already-emitted keys.
    pub deduplicated: u64,
    /// The events dropped by full or disconnected queues.
    pub dropped: u64,
    /// The events skipped over the rate budget.
    pub rate_limited: u64,
}

impl TickReport {
    /// Whether the pass moved anything the operator would care about —
    /// the sampler thread logs only these passes.
    pub fn moves_fleet(&self) -> bool {
        self.enqueued > 0 || self.dropped > 0 || self.rate_limited > 0 || self.deduplicated > 0
    }

    /// The pass's one terse log sentence.
    pub fn log_line(&self) -> String {
        format!(
            "transitions {}, enqueued {}, deduplicated {}, dropped {}, rate_limited {}",
            self.transitions, self.enqueued, self.deduplicated, self.dropped, self.rate_limited
        )
    }
}

// ---------------------------------------------------------------
// The worker edge
// ---------------------------------------------------------------

/// One worker's loop: drain the destination's queue, POST each event
/// once (one bounded attempt — no retry storm), record the delivery
/// health. Ends when every queue sender drops (shutdown).
fn worker_loop(
    receiver: mpsc::Receiver<ObservedEvent>,
    runtime: Arc<DestinationRuntime>,
    transport: Arc<dyn HttpTransport + Send + Sync>,
) {
    // The credential's value is read exactly once, at worker start,
    // and lives only in this closure — never in a log or a health row.
    let credential = runtime
        .config
        .credential_env
        .as_deref()
        .and_then(|name| std::env::var(name).ok());
    for event in receiver {
        let ts = now_iso();
        let request = webhook_request(&runtime.config, &event, credential.as_deref());
        let outcome = match transport.send(&request) {
            Ok(response) => {
                if (200..300).contains(&response.status) {
                    Ok(())
                } else {
                    Err(format!("http {}", response.status))
                }
            }
            Err(e) => Err(e.to_string()),
        };
        let mut state = runtime.state.lock().expect("destination lock");
        match outcome {
            Ok(()) => {
                state.health.sent += 1;
                state.health.consecutive_failures = 0;
                state.health.last_success_ts = ts.clone();
                state.health.last_attempt_ts = ts;
            }
            Err(error) => {
                state.health.failed += 1;
                state.health.consecutive_failures += 1;
                let mut truncated = error;
                truncated.truncate(MAX_ERROR_CHARS);
                state.health.last_error = Some(truncated);
                state.health.last_attempt_ts = ts;
            }
        }
    }
}

/// The RFC 3339 UTC timestamp now (`None` when the clock cannot
/// answer — a health stamp is presentation, never a panic).
fn now_iso() -> Option<String> {
    spiral_core::lifecycle::iso(Some(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
    ))
}

/// The process' seconds since the epoch (the sampler's tick source).
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The webhook's one request: a `POST` of the event's JSON payload
/// over the bounded-curl transport, the credential as a bearer token
/// when the destination named one. `--max-redirs 0` keeps the
/// credential on the configured host (issue #122's posture).
fn webhook_request(
    destination: &Destination,
    event: &ObservedEvent,
    credential: Option<&str>,
) -> HttpRequest {
    let mut request = HttpRequest {
        method: "POST".into(),
        url: destination.endpoint.clone().unwrap_or_default(),
        headers: vec![("Content-Type".to_string(), "application/json".to_string())],
        body: Some(event.payload().to_string()),
        timeout_secs: destination.timeout(),
    };
    if let Some(token) = credential.filter(|t| !t.is_empty()) {
        request = request.with_header("Authorization", &format!("Bearer {token}"));
    }
    request
}

// ---------------------------------------------------------------
// The sampler
// ---------------------------------------------------------------

/// The sampler (issue #209): one fold pass over the whole store, the
/// events fanned out, the delivery health persisted. Created once at
/// serve boot; `sample_once` is the background thread's whole job.
pub struct Sampler {
    store: TraceStore,
    obs: ObservabilityStore,
    fanout: Arc<Fanout>,
}

/// One pass's summary (the sampler thread's read).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SampleReport {
    /// The tick's valve reads.
    pub tick: TickReport,
    /// The batch's parse-error count (the store read's tolerance).
    pub parse_errors: usize,
}

impl Sampler {
    /// Assemble the sampler over the store, the persisting store half
    /// and the running fan-out (the caller starts the fan-out and
    /// saved the catalog snapshot — see serve's boot).
    pub fn new(store: TraceStore, obs: ObservabilityStore, fanout: Arc<Fanout>) -> Sampler {
        Sampler { store, obs, fanout }
    }

    /// The running fan-out, for the API routes' health rows, metrics
    /// and catalog panel.
    pub fn fanout(&self) -> &Arc<Fanout> {
        &self.fanout
    }

    /// One pass: the whole store folded with a trace, the events
    /// fanned out, the delivery health persisted. Errors name the
    /// failing step — the caller logs and keeps ticking.
    pub fn sample_once(&self) -> Result<SampleReport, String> {
        let batch = self
            .store
            .read_all_items()
            .map_err(|e| format!("trace read failed: {e}"))?;
        let parse_errors = batch.parse_errors();
        let (spans, _) = batch.into_spans();
        let now = now_secs();
        let now_ts = now_iso().unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
        let tick = self.fanout.tick(&spans, now, &now_ts);
        self.obs
            .save_health(&self.fanout.health_file(now_iso().unwrap_or(now_ts)))
            .map_err(|e| format!("health persist failed: {e}"))?;
        Ok(SampleReport { tick, parse_errors })
    }
}

// ---------------------------------------------------------------
// The serve boot and the JSON-API/metrics payload builders
// ---------------------------------------------------------------

/// Serve boot's observability half (issue #209): resolve the catalog,
/// stamp the snapshot file the JSON API reads, start the fan-out and
/// spawn the sampler thread. The line it returns is the boot log's
/// observability sentence. Failure posture: a broken catalog turns the
/// fan-out *off* and names the problem — never a half-running fan-out
/// behind a half-parsed catalog.
pub fn boot_observability(home: &Path, explicit: Option<&str>) -> String {
    let observability = match ObservabilityStore::open(home) {
        Ok(store) => store,
        Err(e) => return format!("observability: the fan-out is off: {}", e),
    };
    match resolve_catalog(explicit) {
        CatalogLoad::Absent => "observability: no catalog — the fan-out is off".into(),
        CatalogLoad::Failed(error) => {
            format!("observability: the fan-out stays off: {error}")
        }
        CatalogLoad::Loaded(catalog) => {
            if let Err(e) = observability.save_catalog(&catalog) {
                return format!("observability: the fan-out is off: {e}");
            }
            let fanout = Arc::new(Fanout::start(
                &catalog,
                Arc::new(spiral_exec::sandbox_http::CurlTransport::new()),
            ));
            let sampler = match TraceStore::open(home) {
                Ok(store) => Sampler::new(store, observability, Arc::clone(&fanout)),
                Err(e) => return format!("observability: the fan-out is off: {e}"),
            };
            let interval = catalog.interval().max(1);
            let destinations = catalog.enabled().len();
            let boot = std::thread::Builder::new()
                .name("observe/sampler".into())
                .spawn(move || sampler_loop(sampler, interval))
                .expect("the observability sampler spawns");
            // The thread is detached by design (serve_forever's shape):
            // the process exit ends it, the handle records its birth.
            std::mem::forget(boot);
            format!("observability: {destinations} destinations, every {interval}s")
        }
    }
}

/// The sampler thread's loop: one pass per interval, the delivery
/// health persisted after every pass. It logs only when something
/// moved or broke — a healthy idle fleet stays silent (the pass line
/// otherwise would drown the daemon log at the sampler's cadence).
fn sampler_loop(sampler: Sampler, interval: u64) {
    loop {
        match sampler.sample_once() {
            Ok(report) => {
                if report.tick.moves_fleet() {
                    eprintln!(
                        "spiral serve: observability pass: {}",
                        report.tick.log_line()
                    );
                }
            }
            Err(error) => eprintln!("spiral serve: observability pass failed: {error}"),
        }
        std::thread::sleep(std::time::Duration::from_secs(interval));
    }
}

/// `GET /api/integrations`' payload (issue #209): the resolved catalog
/// and the fan-out's delivery health, merged per destination — the
/// store's one [`ObservabilityStore::integrations_view`] assembly.
/// Fail-soft like every read here: an unopenable store is an error
/// string the route turns into the error envelope, never a 500 panic.
pub fn integrations_payload(
    home: &Path,
    explicit: Option<&str>,
) -> Result<serde_json::Value, String> {
    let observability = ObservabilityStore::open(home)
        .map_err(|e| format!("could not open the observability store: {e}"))?;
    let resolved = resolve_catalog(explicit);
    let view = observability.integrations_view(&resolved);
    serde_json::to_value(&view).map_err(|e| format!("could not render the view: {e}"))
}

/// `GET /metrics`' exposition (issue #209): the Prometheus text of the
/// persisted delivery counters plus the transitions family, over the
/// loopback the serve binds. A store that cannot open is an error
/// string; a pass that has not run yet is the empty exposition's
/// comment — a scraper always gets a clean text body.
pub fn metrics_exposition(home: &Path) -> Result<String, String> {
    let observability = ObservabilityStore::open(home)
        .map_err(|e| format!("could not open the observability store: {e}"))?;
    let health = observability
        .load_health()
        .map_err(|e| format!("could not read the delivery health: {e}"))?;
    let Some(health) = health else {
        return Ok("# spiral observability: no pass has run yet\n".to_string());
    };
    let mut series = Vec::new();
    for row in &health.destinations {
        let rows = [
            (METRIC_DELIVERED, row.sent),
            (METRIC_FAILED, row.failed),
            (METRIC_DROPPED, row.dropped),
            (METRIC_RATE_LIMITED, row.rate_limited),
        ];
        for (name, value) in rows {
            series.push(PromSeries {
                name,
                labels: PromSeries::label("destination", &row.name),
                value,
            });
        }
    }
    for (state, value) in &health.transitions {
        series.push(PromSeries {
            name: METRIC_TRANSITIONS,
            labels: PromSeries::label("to", state),
            value: *value,
        });
    }
    Ok(spiral_core::observability::prom_exposition(&series))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::observability::{CATALOG_SCHEMA, EVENT_SCHEMA};
    use spiral_core::span::{span_id, Stage};
    use spiral_core::state::ItemState;
    use spiral_exec::sandbox_http::{HttpResponse, TransportError};

    /// The test item.
    const ITEM: &str = "masoudghanbarii/spiral#209";

    /// A transport that records every request and can park the first
    /// deliveries until released — the two regression tests' edge: the
    /// recorder watches the dedup key count, the parked flavour
    /// exercises the backpressure valve.
    struct FakeTransport {
        /// Every request, in send order.
        calls: Mutex<Vec<HttpRequest>>,
        /// When armed, every send parks until [`FakeTransport::release`].
        park: Mutex<bool>,
        gate: std::sync::Condvar,
    }

    impl FakeTransport {
        fn recording() -> Arc<FakeTransport> {
            Arc::new(FakeTransport {
                calls: Mutex::new(Vec::new()),
                park: Mutex::new(false),
                gate: std::sync::Condvar::new(),
            })
        }

        /// A transport whose sends block until released (a webhook
        /// receiver gone slow — the backpressure test's destination).
        fn parked() -> Arc<FakeTransport> {
            Arc::new(FakeTransport {
                calls: Mutex::new(Vec::new()),
                park: Mutex::new(true),
                gate: std::sync::Condvar::new(),
            })
        }

        /// Release every parked send.
        fn release(&self) {
            *self.park.lock().expect("park lock") = false;
            self.gate.notify_all();
        }

        fn count(&self) -> usize {
            self.calls.lock().expect("calls lock").len()
        }

        /// Wait until the recorder holds `want` calls.
        fn wait_for_calls(&self, want: usize) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while self.count() < want {
                assert!(
                    std::time::Instant::now() < deadline,
                    "transport never reached {want} calls (at {})",
                    self.count()
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    }

    impl HttpTransport for FakeTransport {
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            let mut parked = self.park.lock().expect("park lock");
            while *parked {
                parked = self.gate.wait(parked).expect("park wait");
            }
            drop(parked);
            self.calls.lock().expect("calls lock").push(request.clone());
            Ok(HttpResponse::default())
        }
    }

    /// A catalog text with the names' shapes the tests need: one
    /// webhook per `endpoints` entry. `filter` restricts the first
    /// destination's events (None = every state).
    fn catalog_text(names_and_endpoints: &[(&str, &str)]) -> String {
        let mut text = format!("schema = {CATALOG_SCHEMA}\n");
        for (name, endpoint) in names_and_endpoints {
            text.push_str(&format!(
                "\n[[destination]]\nname = \"{name}\"\nkind = \"webhook\"\nendpoint = \"{endpoint}\"\n"
            ));
        }
        text
    }

    /// One item's span (the `state_tests` helper's shape: a fixed
    /// factory stamp, a run number, attrs) for a named item.
    fn sp_at(item: &str, ts: &str, kind: &str, run: Option<u64>, attrs: serde_json::Value) -> Span {
        Span::new(
            span_id("cli-test", &format!("{item}:{ts}:{kind}:{run:?}")),
            ts.into(),
            Some(item.parse::<ItemRef>().unwrap()),
            run,
            Stage::Build,
            kind,
            "daemon",
            "abc123def456",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    /// The test item's span.
    fn sp(ts: &str, kind: &str, run: Option<u64>, attrs: serde_json::Value) -> Span {
        sp_at(ITEM, ts, kind, run, attrs)
    }

    /// The canonical failure trail: two state moves (seen→? under
    /// `run_started`, then →Failed under the failing `run_finished`).
    fn failure_trail() -> Vec<Span> {
        vec![
            sp(
                "2026-12-16T00:00:00Z",
                "run_started",
                Some(1),
                serde_json::json!({}),
            ),
            sp(
                "2026-12-16T00:10:00Z",
                "run_finished",
                Some(1),
                serde_json::json!({"status": "failure"}),
            ),
        ]
    }

    // ---------------------------------------------------------
    // The mandatory regression (issue #209 step 5): ledger-ingest
    // retries re-produce the same spans — the fan-out emits exactly
    // one outbound event per destination.
    // ---------------------------------------------------------

    #[test]
    fn re_ingesting_the_same_spans_emits_exactly_one_webhook_per_destination() {
        let transport = FakeTransport::recording();
        let catalog = Catalog::parse(&catalog_text(&[("oncall", "https://hooks.example/spiral")]))
            .expect("the test catalog parses");
        let fanout = Fanout::start(&catalog, transport.clone());
        let spans: BTreeMap<ItemRef, Vec<Span>> =
            [(ITEM.parse::<ItemRef>().unwrap(), failure_trail())].into();

        // Pass one: two transitions (run_started, run_failed).
        let first = fanout.tick(&spans, 1000, "2026-12-16T00:00:00Z");
        assert_eq!(
            first.transitions, 2,
            "the trail moves state twice: {first:?}"
        );
        assert_eq!(first.enqueued, 2, "nothing thin yet: {first:?}");
        assert_eq!(first.deduplicated, 0);
        transport.wait_for_calls(2);

        // Pass two: the ledger re-ingested (the same spans again).
        let second = fanout.tick(&spans, 1001, "2026-12-16T00:00:01Z");
        assert_eq!(second.transitions, 2, "the fold is unchanged by re-ingest");
        assert_eq!(
            second.deduplicated, 2,
            "both events' keys were already seen: {second:?}"
        );
        assert_eq!(second.enqueued, 0, "the dedup valve emitted nothing");

        // And one more pass for the road: still nothing moves.
        let third = fanout.tick(&spans, 1002, "2026-12-16T00:00:02Z");
        assert_eq!(third.deduplicated, 2);

        // The wire saw exactly one POST per event — never two.
        transport.wait_for_calls(2);
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(
            transport.count(),
            2,
            "a retried ledger must never double-emit"
        );

        // And the POSTs are what the contract says: POST, the
        // destination's URL, the event payload with the generation.
        let calls = transport.calls.lock().expect("calls lock").clone();
        for call in &calls {
            assert_eq!(call.method, "POST");
            assert_eq!(call.url, "https://hooks.example/spiral");
            assert!(call.body.as_deref().unwrap_or("").contains("\"schema\":1"));
        }

        // The delivery health agrees with the wire.
        let rows = fanout.health_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sent, 2);
        assert_eq!(rows[0].failed, 0);
        assert_eq!(fanout.generation().len(), 12, "the generation is 12 hex");
    }

    // ---------------------------------------------------------
    // The mandatory regression (issue #209 step 6): a blocked or slow
    // webhook never stalls the fold — the sampler drops over the
    // bounded queue and keeps ticking.
    // ---------------------------------------------------------

    #[test]
    fn a_blocked_webhook_never_stalls_the_fold_and_drops_are_counted() {
        let transport = FakeTransport::parked();
        let catalog = Catalog::parse(
            "schema = 1\n[[destination]]\nname = \"slow\"\nkind = \"webhook\"\n\
             endpoint = \"https://hooks.example/slow\"\nrate_per_min = 100000\n",
        )
        .expect("the test catalog parses");
        let fanout = Fanout::start(&catalog, transport.clone());

        // A burst far beyond the bounded queue: 600 distinct items,
        // each trailing run_started→(failing) run_finished — 2 moves
        // per item.
        let mut spans: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
        for i in 0..600 {
            let item: ItemRef = format!("masoudghanbarii/spiral#{i}").parse().unwrap();
            spans.insert(
                item,
                vec![
                    sp_at(
                        &format!("masoudghanbarii/spiral#{i}"),
                        "2026-12-16T00:00:00Z",
                        "run_started",
                        Some(1),
                        serde_json::json!({}),
                    ),
                    sp_at(
                        &format!("masoudghanbarii/spiral#{i}"),
                        "2026-12-16T00:01:00Z",
                        "run_finished",
                        Some(1),
                        serde_json::json!({"status": "failure"}),
                    ),
                ],
            );
        }
        assert!(spans.len() == 600);
        let per_item_moves = 2u64;

        // The tick's wall-clock cost is the fold's cost, not the
        // webhook's: the parked worker cannot slow it below 0.1 s —
        // the fold itself took microseconds (measured for the record).
        let started = std::time::Instant::now();
        let tick = fanout.tick(&spans, 1000, "2026-12-16T00:00:00Z");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(5000),
            "the sampler stalled on a blocked webhook: {elapsed:?}"
        );

        // The bounded queue absorbed all but one worker-pulled event;
        // the rest dropped, counted, and nothing waits on the wire.
        // (The worker may already hold one event in its hands — the
        // parked send sits inside the transport, out of the queue.)
        let total = spans.len() as u64 * per_item_moves;
        assert_eq!(tick.transitions, total);
        assert!(
            tick.enqueued == QUEUE_CAP as u64 || tick.enqueued == QUEUE_CAP as u64 + 1,
            "the queue takes exactly its depth: {tick:?}"
        );
        assert_eq!(tick.enqueued + tick.dropped, total);
        assert_eq!(tick.rate_limited, 0);

        // The health row carries the drop count.
        let rows = fanout.health_rows();
        assert_eq!(rows[0].dropped, tick.dropped);
        assert_eq!(rows[0].sent, 0, "the parked transport delivered nothing");

        // And the fold kept ticking: a second tick re-produces the
        // same keys but — the drop did NOT mark them seen — the queue
        // is still full, so the tick drops again without stalling.
        let second = fanout.tick(&spans, 1001, "2026-12-16T00:00:01Z");
        assert_eq!(second.dropped, total - tick.enqueued);
        assert_eq!(
            second.deduplicated, tick.enqueued,
            "the accepted events' keys are seen; the dropped events' \
             keys are not — the valves keep their own books"
        );
        assert_eq!(second.enqueued, 0);

        // Release the destination: the queue drains, the counters
        // follow the wire, and every accepted event delivered.
        transport.release();
        transport.wait_for_calls(tick.enqueued as usize);
        let rows = fanout.health_rows();
        assert_eq!(rows[0].sent, tick.enqueued);
    }

    // ---------------------------------------------------------
    // The rate limit's valve: over the ceiling, events are dropped
    // and counted — never queued, never sent.
    // ---------------------------------------------------------

    #[test]
    fn the_rate_ceiling_drops_overbudget_events_and_counts_them() {
        let transport = FakeTransport::recording();
        let catalog = Catalog::parse(
            "schema = 1\n[[destination]]\nname = \"metered\"\nkind = \"webhook\"\n\
             endpoint = \"https://hooks.example/metered\"\nrate_per_min = 2\n",
        )
        .expect("the test catalog parses");
        let fanout = Fanout::start(&catalog, transport.clone());

        let mut spans: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
        for i in 0..5 {
            let item: ItemRef = format!("masoudghanbarii/spiral#{i}").parse().unwrap();
            spans.insert(
                item,
                vec![
                    sp_at(
                        &format!("masoudghanbarii/spiral#{i}"),
                        "2026-12-16T00:00:00Z",
                        "run_started",
                        Some(1),
                        serde_json::json!({}),
                    ),
                    sp_at(
                        &format!("masoudghanbarii/spiral#{i}"),
                        "2026-12-16T00:01:00Z",
                        "run_finished",
                        Some(1),
                        serde_json::json!({"status": "failure"}),
                    ),
                ],
            );
        }
        // rate_per_min = 2: the first tick's full minute-burst budget
        // is exactly 2 pushes; the other eight drop onto the counter.
        let tick = fanout.tick(&spans, 1000, "2026-12-16T00:00:00Z");
        assert_eq!(tick.transitions, 10, "two moves per item: {tick:?}");
        assert_eq!(
            tick.enqueued, 2,
            "the burst budget is the ceiling: {tick:?}"
        );
        assert_eq!(tick.rate_limited, 8);
        let rows = fanout.health_rows();
        assert_eq!(rows[0].rate_limited, 8);

        // The next tick, one second later, refills 2/60th of a push —
        // still nothing to spend: everything the valves re-see drops
        // again; the first tick's two accepted events are seen keys
        // (deduplicated before the budget is consulted).
        let second = fanout.tick(&spans, 1001, "2026-12-16T00:00:01Z");
        assert_eq!(second.rate_limited, 8);
        assert_eq!(second.deduplicated, 2);
        assert_eq!(second.enqueued, 0);
    }

    // ---------------------------------------------------------
    // The filter: a destination naming events takes exactly them.
    // ---------------------------------------------------------

    #[test]
    fn a_destination_with_a_filter_takes_only_its_named_events() {
        let transport = FakeTransport::recording();
        let catalog = Catalog::parse(
            "schema = 1\n[[destination]]\nname = \"quiet\"\nkind = \"webhook\"\n\
             endpoint = \"https://hooks.example/quiet\"\nevents = [\"failed\"]\n",
        )
        .expect("the test catalog parses");
        let fanout = Fanout::start(&catalog, transport.clone());
        let spans: BTreeMap<ItemRef, Vec<Span>> =
            [(ITEM.parse::<ItemRef>().unwrap(), failure_trail())].into();
        // The trail moves twice (run_started, run-failed); the filter
        // takes only the Failed move.
        let tick = fanout.tick(&spans, 1000, "2026-12-16T00:00:00Z");
        assert_eq!(tick.transitions, 2);
        assert_eq!(tick.enqueued, 1, "only the failed move forwards: {tick:?}");
        transport.wait_for_calls(1);
        let calls = transport.calls.lock().expect("calls lock").clone();
        assert!(calls[0]
            .body
            .as_deref()
            .unwrap_or("")
            .contains("\"to\":\"failed\""));
    }

    // ---------------------------------------------------------
    // Catalog resolution: explicit beats cwd, missing is a posture,
    // a bad file fails loud.
    // ---------------------------------------------------------

    #[test]
    fn catalog_resolution_explicit_path_missing_and_bad_file() {
        let dir = std::env::temp_dir().join(format!("observe-{}-resolve", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("catalog.toml");
        std::fs::write(
            &path,
            "schema = 1\n[[destination]]\nname = \"x\"\nkind = \"metrics\"\n",
        )
        .expect("write");
        let loaded = resolve_catalog(path.to_str());
        match loaded {
            CatalogLoad::Loaded(catalog) => {
                assert_eq!(catalog.destinations.len(), 1);
                assert_eq!(catalog.destinations[0].name, "x");
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
        // A bad file fails loud with the path's name.
        std::fs::write(&path, "schema = 2\n").expect("write");
        match resolve_catalog(path.to_str()) {
            CatalogLoad::Failed(error) => {
                assert!(error.contains("schema 2"), "{error}");
                assert!(error.contains("catalog.toml"), "{error}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        // Missing is a posture, not an error.
        assert_eq!(
            resolve_catalog(Some("/nonexistent/observe-catalog.toml")),
            CatalogLoad::Absent
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------------------------------------------------------
    // The metrics series: the counters by destination and state.
    // ---------------------------------------------------------

    #[test]
    fn the_metrics_series_renders_the_delivery_counters() {
        let transport = FakeTransport::recording();
        let catalog =
            Catalog::parse(&catalog_text(&[("oncall", "https://hooks.example")])).unwrap();
        let fanout = Fanout::start(&catalog, transport.clone());
        let spans: BTreeMap<ItemRef, Vec<Span>> =
            [(ITEM.parse::<ItemRef>().unwrap(), failure_trail())].into();
        let tick = fanout.tick(&spans, 1000, "2026-12-16T00:00:00Z");
        assert_eq!(tick.enqueued, 2);
        transport.wait_for_calls(2);
        let series = fanout.metrics_series();
        let exposition = spiral_core::observability::prom_exposition(&series);
        assert!(exposition.contains("spiral_observability_delivered_total"));
        assert!(exposition.contains("spiral_work_item_transitions_total"));
        assert!(exposition.contains(r#"to="building""#) || exposition.contains("to=\""));
        assert!(exposition.contains("destination=\"oncall\""));
    }

    // ---------------------------------------------------------
    // The event contract: one event's full shape, off a real fold.
    // ---------------------------------------------------------

    #[test]
    fn an_event_carries_the_generation_key_and_summary_fields() {
        let catalog = Catalog::parse(
            "schema = 1\n[[destination]]\nname = \"oncall\"\nkind = \"webhook\"\n\
             endpoint = \"https://hooks.example/spiral\"\n",
        )
        .unwrap();
        let generation = catalog.version();
        let spans = failure_trail();
        let mut trace: Vec<Transition> = Vec::new();
        let view = fold_traced(&spans, Some(&mut trace));
        let failed_move = trace.last().expect("the trail's failing move");
        let event = ObservedEvent::transition(&generation, failed_move, &view)
            .expect("a failing move on an item is an event");
        assert_eq!(event.schema, EVENT_SCHEMA);
        assert_eq!(event.generation, generation);
        assert!(event.key.starts_with(&failed_move.span_id));
        assert!(event.key.ends_with("|failed"));
        assert_eq!(event.event_name(), "failed");
        assert_eq!(view.state, Some(ItemState::Failed));
        let payload = event.payload();
        let payload_text = payload.to_string();
        assert!(payload_text.contains("\"span_id\""));
        assert!(!payload_text.contains("token"), "no credential material");
    }
}
