//! spiral_exec::approval_gate — operator approval gate manager
//! (issue #3370).
//!
//! Owns the run-time half of `awaiting-approval`:
//! - a gate writes a unique temporary answers file on disk and persists a
//!   `request.json` describing the pending decision;
//! - the operator (via the JSON API handler) writes `approve` or `deny`
//!   into that answers file;
//! - the run polls the answers file: an empty file means no decision yet,
//!   while a deleted or unreadable file fails cleanly with reason
//!   `"approval-file-lost"` within one poll interval (never hangs);
//! - notifications (dashboard channel / webhook / API push) are delivered
//!   through an injected notifier with exponential backoff on failure.
//!   A transport outage never fails or times the run out — the run stays
//!   in `awaiting-approval` until an operator decision arrives (or an
//!   explicit rule timeout elapses, when one was configured).
//!
//! Every state transition also appends a `gate-pause`, `gate-resume`,
//! `gate-deny` or `gate-failed` span to the trace store (scrubbed by the
//! store's per-run scrubber), so the pure state fold computes
//! `awaiting-approval`, `building` or `failed` from spans.

use serde_json::{json, Map, Value};
use spiral_core::approval::{
    ACTION_GATE_DENY, ACTION_GATE_FAILED, ACTION_GATE_PAUSE, ACTION_GATE_RESUME,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::run_registry::{RunRegistry, RunState};
use spiral_store::trace::TraceStore;
use std::fs;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Failure reason when the answers file is deleted or becomes unreadable.
pub const REASON_APPROVAL_FILE_LOST: &str = "approval-file-lost";
/// Structured reason code for an operator denial.
pub const REASON_APPROVAL_DENIED: &str = "approval-denied";
/// Structured reason code when a configured rule timeout elapses.
pub const REASON_APPROVAL_TIMEOUT: &str = "approval-timeout";

static GATE_SERIAL: AtomicU64 = AtomicU64::new(1);

/// Epoch seconds (f64) from the system clock.
pub fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// RFC 3339 UTC timestamp with millisecond fraction, strictly increasing
/// across calls in this process so spans emitted inside one gate step
/// (`gate-pause` → `gate-resume`) never reorder on `ts` ties.
pub fn rfc3339_utc(epoch: f64) -> String {
    static LAST_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    let target_ms = (epoch.max(0.0) * 1000.0).round() as i64;
    let mut prev = LAST_MS.load(Ordering::Relaxed);
    loop {
        let next = target_ms.max(prev + 1);
        match LAST_MS.compare_exchange(prev, next, Ordering::SeqCst, Ordering::Relaxed) {
            Ok(_) => {
                let total = next.div_euclid(1000);
                let ms = next.rem_euclid(1000);
                let days = total.div_euclid(86_400);
                let secs = total.rem_euclid(86_400);
                let (y, m, d) = civil_from_days(days);
                let hh = secs / 3600;
                let mm = (secs % 3600) / 60;
                let ss = secs % 60;
                return format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{ms:03}Z");
            }
            Err(cur) => prev = cur,
        }
    }
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn sanitize_key(text: &str) -> String {
    let s: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "item".to_string()
    } else {
        s.chars().take(120).collect()
    }
}

/// Operator decision written to an answers file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    Approve,
    Deny,
}

impl GateDecision {
    pub fn as_str(&self) -> &'static str {
        match self {
            GateDecision::Approve => "approve",
            GateDecision::Deny => "deny",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "approve" | "approved" | "allow" | "allow_once" => Some(GateDecision::Approve),
            "deny" | "denied" | "reject" | "rejected" | "block" => Some(GateDecision::Deny),
            _ => None,
        }
    }
}

/// Final outcome of waiting at an approval gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    Approved,
    Denied {
        reason: String,
        detail: Option<String>,
    },
    Failed {
        reason: String,
        detail: String,
    },
}

impl GateOutcome {
    pub fn is_approved(&self) -> bool {
        matches!(self, GateOutcome::Approved)
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            GateOutcome::Approved => None,
            GateOutcome::Denied { reason, .. } | GateOutcome::Failed { reason, .. } => Some(reason),
        }
    }
}

/// What a run pauses for.
#[derive(Debug, Clone)]
pub struct GatePrompt {
    pub work_item: String,
    pub run: Option<u64>,
    pub reason: String,
    pub pattern: Option<String>,
    /// Optional decision timeout. `None` (default) waits indefinitely —
    /// notification outages never start or shorten it.
    pub timeout: Option<Duration>,
}

impl GatePrompt {
    pub fn new(work_item: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            work_item: work_item.into(),
            run: None,
            reason: reason.into(),
            pattern: None,
            timeout: None,
        }
    }
}

/// One open gate's on-disk paths.
#[derive(Debug, Clone)]
pub struct ActiveGate {
    pub gate_id: String,
    pub work_item: String,
    pub run: Option<u64>,
    pub reason: String,
    pub pattern: Option<String>,
    pub dir: PathBuf,
    pub answers_file: PathBuf,
    pub request_file: PathBuf,
    pub timeout: Option<Duration>,
    pub created_epoch: f64,
}

impl ActiveGate {
    pub fn to_json(&self) -> Value {
        json!({
            "gate_id": self.gate_id,
            "work_item": self.work_item,
            "item": self.work_item,
            "run": self.run,
            "reason": self.reason,
            "pattern": self.pattern,
            "state": "awaiting-approval",
            "status": "awaiting-approval",
            "answers_file": self.answers_file.to_string_lossy(),
            "created_epoch": self.created_epoch,
            "timeout_seconds": self.timeout.map(|d| d.as_secs()),
        })
    }
}

/// Where a triggered gate writes its spans and run-slot state.
#[derive(Debug, Clone, Copy)]
pub struct GateTarget<'a> {
    pub store: &'a TraceStore,
    pub registry: &'a RunRegistry,
    pub work_item: &'a str,
    pub run: Option<u64>,
}

/// Retry/poll tuning for the gate wait loop.
#[derive(Debug, Clone)]
pub struct GateConfig {
    pub poll_interval: Duration,
    pub notify_initial_backoff: Duration,
    pub notify_max_backoff: Duration,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(200),
            notify_initial_backoff: Duration::from_millis(250),
            notify_max_backoff: Duration::from_secs(10),
        }
    }
}

/// Transport abstraction for surfacing a pending approval to the
/// dashboard / operator channel. `Err` means transport failure (retry).
pub trait ApprovalNotifier {
    fn notify(&self, request: &Value) -> Result<(), String>;
}

impl<F> ApprovalNotifier for F
where
    F: Fn(&Value) -> Result<(), String>,
{
    fn notify(&self, request: &Value) -> Result<(), String> {
        self(request)
    }
}

/// Manages approval gates stored under `<home>/gates/`.
#[derive(Debug, Clone)]
pub struct GateManager {
    root: PathBuf,
    config: GateConfig,
}

impl GateManager {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self::with_config(home, GateConfig::default())
    }

    pub fn with_config(home: impl Into<PathBuf>, config: GateConfig) -> Self {
        Self {
            root: home.into().join("gates"),
            config,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Create a new gate with its own unique answers file. The answers
    /// file is created empty right now so that a later deletion or
    /// permission failure is unambiguously detected (never confused with
    /// "not answered yet").
    pub fn open_gate(&self, prompt: &GatePrompt) -> io::Result<ActiveGate> {
        let serial = GATE_SERIAL.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let gate_id = format!("gate-{}-{serial}", sanitize_key(&prompt.work_item));
        let dir = self
            .root
            .join(sanitize_key(&prompt.work_item))
            .join(format!("{pid}-{serial}"));
        fs::create_dir_all(&dir)?;
        let answers_file = dir.join(format!("answers-{pid}-{serial}.json"));
        let request_file = dir.join("request.json");
        // Create the unique answers file (0600) before announcing the gate.
        {
            let _f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&answers_file)?;
        }
        let gate = ActiveGate {
            gate_id,
            work_item: prompt.work_item.clone(),
            run: prompt.run,
            reason: prompt.reason.clone(),
            pattern: prompt.pattern.clone(),
            dir,
            answers_file,
            request_file,
            timeout: prompt.timeout,
            created_epoch: epoch_now(),
        };
        write_json_atomic(&gate.request_file, &scrub_json(gate.to_json()))?;
        Ok(gate)
    }

    /// Find a pending gate by `gate_id` or `work_item` (path-safe: never
    /// joins caller strings as path components).
    pub fn find_gate(&self, key: &str) -> io::Result<Option<ActiveGate>> {
        let mut candidates = Vec::new();
        let entries = match fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        for item_dir in entries.flatten() {
            if !item_dir.path().is_dir() {
                continue;
            }
            for gate_dir in fs::read_dir(item_dir.path())?.flatten() {
                let req = gate_dir.path().join("request.json");
                if !req.is_file() {
                    continue;
                }
                if let Ok(text) = fs::read_to_string(&req) {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        let gid = v.get("gate_id").and_then(Value::as_str).unwrap_or("");
                        let wi = v.get("work_item").and_then(Value::as_str).unwrap_or("");
                        if gid == key || wi == key {
                            candidates.push((gid.to_string(), v, gate_dir.path()));
                        }
                    }
                }
            }
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(candidates
            .into_iter()
            .next()
            .map(|(gid, v, path)| ActiveGate {
                gate_id: gid,
                work_item: v
                    .get("work_item")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                run: v.get("run").and_then(Value::as_u64),
                reason: v
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                pattern: v.get("pattern").and_then(Value::as_str).map(str::to_string),
                answers_file: path.join(
                    Path::new(
                        v.get("answers_file")
                            .and_then(Value::as_str)
                            .unwrap_or("answers.json"),
                    )
                    .file_name()
                    .unwrap_or_default(),
                ),
                request_file: path.join("request.json"),
                dir: path,
                timeout: v
                    .get("timeout_seconds")
                    .and_then(Value::as_u64)
                    .map(Duration::from_secs),
                created_epoch: v
                    .get("created_epoch")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            }))
    }

    /// All open (pending) gates on disk, newest `created_epoch` last.
    pub fn list_pending(&self) -> Vec<Value> {
        let mut out = Vec::new();
        if let Ok(items) = fs::read_dir(&self.root) {
            for item in items.flatten() {
                if let Ok(gates) = fs::read_dir(item.path()) {
                    for g in gates.flatten() {
                        if let Ok(text) = fs::read_to_string(g.path().join("request.json")) {
                            if let Ok(mut v) = serde_json::from_str::<Value>(&text) {
                                if let Some(obj) = v.as_object_mut() {
                                    obj.insert(
                                        "answers_exists".into(),
                                        Value::Bool(
                                            obj.get("answers_file")
                                                .and_then(Value::as_str)
                                                .is_some_and(|p| Path::new(p).is_file()),
                                        ),
                                    );
                                }
                                out.push(v);
                            }
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            let ea = a
                .get("created_epoch")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let eb = b
                .get("created_epoch")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            ea.partial_cmp(&eb).unwrap_or(std::cmp::Ordering::Equal)
        });
        out
    }

    /// Operator API entry point: write the decision into the pending
    /// gate's answers file. Returns `false` if no pending gate matches
    /// `item_or_gate_id`.
    pub fn submit_decision(
        &self,
        item_or_gate_id: &str,
        decision: GateDecision,
        note: Option<&str>,
    ) -> io::Result<bool> {
        let Some(gate) = self.find_gate(item_or_gate_id)? else {
            return Ok(false);
        };
        write_decision_to_file(&gate.answers_file, decision, note)?;
        Ok(true)
    }

    /// Poll the answers file until a decision arrives, the file is lost,
    /// or an explicit rule timeout elapses. Notification failures retry
    /// with exponential backoff and NEVER fail or time out the run.
    pub fn wait_for_decision<N>(&self, gate: &ActiveGate, notifier: N) -> GateOutcome
    where
        N: ApprovalNotifier,
    {
        self.wait_for_decision_with(gate, notifier, std::thread::sleep)
    }

    /// Same as [`Self::wait_for_decision`] with an injected sleep function
    /// (for deterministic tests). `now` still measures elapsed wall time
    /// via `Instant` for timeout comparison only.
    pub fn wait_for_decision_with<N, S>(
        &self,
        gate: &ActiveGate,
        notifier: N,
        mut sleep: S,
    ) -> GateOutcome
    where
        N: ApprovalNotifier,
        S: FnMut(Duration),
    {
        let start = Instant::now();
        let request_json = gate.to_json();
        let mut notified = false;
        let mut next_notify_at = Duration::ZERO;
        let mut backoff = self
            .config
            .notify_initial_backoff
            .max(Duration::from_millis(1));

        loop {
            // 1. Check the answers file: existence, readability, content.
            match read_answers_file(&gate.answers_file) {
                Err(detail) => {
                    return GateOutcome::Failed {
                        reason: REASON_APPROVAL_FILE_LOST.to_string(),
                        detail,
                    };
                }
                Ok(Some((decision, note))) => {
                    let _ = fs::remove_dir_all(&gate.dir);
                    return match decision {
                        GateDecision::Approve => GateOutcome::Approved,
                        GateDecision::Deny => GateOutcome::Denied {
                            reason: REASON_APPROVAL_DENIED.to_string(),
                            detail: note,
                        },
                    };
                }
                Ok(None) => {}
            }

            // 2. Optional explicit rule timeout (default: none — indefinite).
            let elapsed = start.elapsed();
            if let Some(limit) = gate.timeout {
                if elapsed >= limit {
                    return GateOutcome::Failed {
                        reason: REASON_APPROVAL_TIMEOUT.to_string(),
                        detail: format!(
                            "approval gate timed out after {}s without operator decision",
                            limit.as_secs_f64()
                        ),
                    };
                }
            }

            // 3. Dashboard / operator notification with exponential backoff.
            //    Transport failures never fail the run or consume its timeout.
            if !notified && elapsed >= next_notify_at {
                match notifier.notify(&request_json) {
                    Ok(()) => {
                        notified = true;
                    }
                    Err(_outage) => {
                        next_notify_at = elapsed + backoff;
                        backoff = (backoff.saturating_mul(2)).min(self.config.notify_max_backoff);
                    }
                }
            }

            let poll = self.config.poll_interval.max(Duration::from_millis(1));
            let nap = if !notified {
                let until_notify = next_notify_at.saturating_sub(elapsed);
                if until_notify.is_zero() {
                    poll
                } else {
                    poll.min(until_notify).max(Duration::from_millis(1))
                }
            } else {
                poll
            };
            sleep(nap);
        }
    }

    /// Inspect one agent output line against factory `approval_policy`
    /// rules; when a marker or `block` tool-use rule triggers, run the
    /// full gate lifecycle (`gate-pause` → wait → `gate-resume` /
    /// `gate-deny`). Non-triggering lines return `GateOutcome::Approved`
    /// without opening a gate or touching the store.
    pub fn gate_output_line<N>(
        &self,
        rules: &[spiral_core::factory::ApprovalRule],
        target: GateTarget<'_>,
        line: &str,
        notifier: N,
    ) -> GateOutcome
    where
        N: ApprovalNotifier,
    {
        match spiral_core::approval::gate_trigger_from_output(rules, line) {
            None => GateOutcome::Approved,
            Some(trigger) => {
                let prompt = GatePrompt {
                    work_item: target.work_item.to_string(),
                    run: target.run,
                    reason: trigger.reason,
                    pattern: trigger.pattern,
                    timeout: trigger.timeout_seconds.map(Duration::from_secs),
                };
                self.pause_and_wait(target.store, target.registry, &prompt, notifier)
            }
        }
    }

    /// Run the full gate lifecycle: emit `gate-pause`, move registry entry
    /// to `awaiting-approval`, wait for the operator decision (retrying
    /// notification outages forever), then emit `gate-resume` (approve →
    /// `building`), `gate-deny` (deny → `failed` with structured reason),
    /// or `gate-failed` (`approval-file-lost` → `failed`).
    pub fn pause_and_wait<N>(
        &self,
        store: &TraceStore,
        registry: &RunRegistry,
        prompt: &GatePrompt,
        notifier: N,
    ) -> GateOutcome
    where
        N: ApprovalNotifier,
    {
        let now = epoch_now();
        let item_ref = ItemRef::parse(&prompt.work_item).ok();
        let gate = match self.open_gate(prompt) {
            Ok(g) => g,
            Err(e) => {
                let detail = format!("could not create approval answers file: {e}");
                append_gate_span(
                    store,
                    item_ref.as_ref(),
                    prompt,
                    ACTION_GATE_FAILED,
                    &[
                        ("status", json!("failed")),
                        ("reason", json!(REASON_APPROVAL_FILE_LOST)),
                        ("detail", json!(detail)),
                    ],
                    None,
                );
                return GateOutcome::Failed {
                    reason: REASON_APPROVAL_FILE_LOST.to_string(),
                    detail,
                };
            }
        };

        append_gate_span(
            store,
            item_ref.as_ref(),
            prompt,
            ACTION_GATE_PAUSE,
            &[
                ("status", json!("awaiting-approval")),
                ("gate_id", json!(gate.gate_id)),
                ("answers_file", json!(gate.answers_file.to_string_lossy())),
            ],
            Some(&gate.gate_id),
        );
        let _ = registry.set_state(
            &prompt.work_item,
            RunState::AwaitingApproval,
            Some(prompt.reason.clone()),
            now,
        );

        let outcome = self.wait_for_decision(&gate, notifier);
        let now_after = epoch_now();
        match &outcome {
            GateOutcome::Approved => {
                append_gate_span(
                    store,
                    item_ref.as_ref(),
                    prompt,
                    ACTION_GATE_RESUME,
                    &[
                        ("status", json!("approved")),
                        ("gate_decision", json!("approve")),
                        ("reason", json!("approved")),
                    ],
                    Some(&gate.gate_id),
                );
                let _ = registry.set_state(
                    &prompt.work_item,
                    RunState::Running,
                    Some("approved".to_string()),
                    now_after,
                );
            }
            GateOutcome::Denied { reason, detail } => {
                append_gate_span(
                    store,
                    item_ref.as_ref(),
                    prompt,
                    ACTION_GATE_DENY,
                    &[
                        ("status", json!("failed")),
                        ("gate_decision", json!("deny")),
                        ("reason", json!(reason)),
                        ("detail", json!(detail.clone().unwrap_or_default())),
                    ],
                    Some(&gate.gate_id),
                );
                let _ = registry.set_state(
                    &prompt.work_item,
                    RunState::Failed,
                    Some(reason.clone()),
                    now_after,
                );
                let _ = registry.release(&prompt.work_item);
            }
            GateOutcome::Failed { reason, detail } => {
                append_gate_span(
                    store,
                    item_ref.as_ref(),
                    prompt,
                    ACTION_GATE_FAILED,
                    &[
                        ("status", json!("failed")),
                        ("reason", json!(reason)),
                        ("detail", json!(detail)),
                    ],
                    Some(&gate.gate_id),
                );
                let _ = registry.set_state(
                    &prompt.work_item,
                    RunState::Failed,
                    Some(reason.clone()),
                    now_after,
                );
                let _ = registry.release(&prompt.work_item);
            }
        }
        store.flush_run_scrubber(prompt.run.unwrap_or(0));
        outcome
    }
}

fn append_gate_span(
    store: &TraceStore,
    item_ref: Option<&ItemRef>,
    prompt: &GatePrompt,
    kind: &str,
    extra: &[(&str, Value)],
    gate_id: Option<&str>,
) {
    let now = epoch_now();
    let mut attrs = Map::new();
    attrs.insert("action".into(), json!(kind));
    attrs.insert("gate".into(), json!("approval"));
    attrs.insert("gate_reason".into(), json!(prompt.reason));
    if let Some(p) = &prompt.pattern {
        attrs.insert("pattern".into(), json!(p));
    }
    if let Some(gid) = gate_id {
        attrs.insert("gate_id".into(), json!(gid));
    }
    for (k, v) in extra {
        attrs.insert((*k).to_string(), v.clone());
    }
    let raw_id = match gate_id {
        Some(gid) => format!("{kind}:{gid}"),
        None => format!(
            "{kind}:{:?}:{now}:{}",
            prompt.run,
            GATE_SERIAL.fetch_add(1, Ordering::Relaxed)
        ),
    };
    let span = Span::new(
        span_id("approval-gate", &raw_id),
        rfc3339_utc(now),
        item_ref.cloned(),
        prompt.run,
        Stage::Build,
        kind,
        "daemon",
        "gate",
        attrs,
    );
    let _ = store.append(&span);
}

fn read_answers_file(path: &Path) -> Result<Option<(GateDecision, Option<String>)>, String> {
    match fs::metadata(path) {
        Err(e) => {
            return Err(format!(
                "answers file {} missing or inaccessible: {e}",
                path.display()
            ))
        }
        Ok(meta) if !meta.is_file() => {
            return Err(format!(
                "answers path {} is no longer a regular file",
                path.display()
            ));
        }
        Ok(_) => {}
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("answers file {} unreadable: {e}", path.display()))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(parse_decision_text(trimmed))
}

fn parse_decision_text(trimmed: &str) -> Option<(GateDecision, Option<String>)> {
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if let Some(s) = v.as_str() {
            return GateDecision::parse(s).map(|d| (d, None));
        }
        if let Some(obj) = v.as_object() {
            let decision = obj
                .get("decision")
                .or_else(|| obj.get("action"))
                .and_then(Value::as_str)
                .and_then(GateDecision::parse)
                .or_else(|| {
                    obj.get("approved").and_then(Value::as_bool).map(|b| {
                        if b {
                            GateDecision::Approve
                        } else {
                            GateDecision::Deny
                        }
                    })
                });
            let note = obj
                .get("reason")
                .or_else(|| obj.get("note"))
                .and_then(Value::as_str)
                .map(str::to_string);
            return decision.map(|d| (d, note));
        }
        return None;
    }
    GateDecision::parse(trimmed).map(|d| (d, None))
}

/// Atomically write an operator decision into an existing answers file
/// (rename-over inside the same directory keeps the path continuously
/// present while never exposing partial JSON).
pub fn write_decision_to_file(
    answers_file: &Path,
    decision: GateDecision,
    note: Option<&str>,
) -> io::Result<()> {
    // Only write if the gate's answers file still exists — never resurrect
    // a file a cleanup deleted.
    if !answers_file.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("answers file {} does not exist", answers_file.display()),
        ));
    }
    let body = scrub_json(json!({
        "decision": decision.as_str(),
        "note": note,
    }));
    write_json_atomic(answers_file, &body)
}

fn write_json_atomic(path: &Path, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        use io::Write;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// Scrub secret patterns out of gate metadata JSON before persisting it.
fn scrub_json(value: Value) -> Value {
    let mut scrubber = spiral_core::scrubber::CredentialScrubber::with_defaults();
    let mut v = value;
    scrubber.scrub_value(&mut v);
    v
}

/// Shared helper exposed so tests and callers can scrub arbitrary log
/// files through the same credential rules as transcripts.
pub fn scrub_log_file(path: &Path) -> io::Result<()> {
    crate::scrub_log(path)
}

/// Append a `gate-resume` or `gate-deny` span directly (used by the JSON
/// API handler when recording an operator decision; deterministic span
/// id per gate deduplicates with the gate's own wake-up span).
pub fn append_gate_decision_span(
    store: &TraceStore,
    prompt: &GatePrompt,
    decision: GateDecision,
    detail: Option<&str>,
    gate_id: &str,
) -> bool {
    let item_ref = ItemRef::parse(&prompt.work_item).ok();
    let Some(item_ref) = item_ref else {
        return false;
    };
    let (status, reason, dec_str) = match decision {
        GateDecision::Approve => ("approved", "approved", "approve"),
        GateDecision::Deny => ("failed", REASON_APPROVAL_DENIED, "deny"),
    };
    let span_kind = match decision {
        GateDecision::Approve => ACTION_GATE_RESUME,
        GateDecision::Deny => ACTION_GATE_DENY,
    };
    let mut extra = vec![
        ("status", json!(status)),
        ("gate_decision", json!(dec_str)),
        ("reason", json!(reason)),
    ];
    if let Some(d) = detail {
        extra.push(("detail", json!(d)));
    }
    append_gate_span(
        store,
        Some(&item_ref),
        prompt,
        span_kind,
        &extra,
        Some(gate_id),
    );
    true
}
