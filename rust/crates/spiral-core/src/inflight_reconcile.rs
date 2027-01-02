//! spiral_core::inflight_reconcile - pure rules for recovering in-flight
//! child-agent runs after a daemon restart (issue #841).
//!
//! Binding rule: a child run is bound to a parent dispatch ONLY by the exact
//! output/call identifier (`call_id`, the identifier the model returns and the
//! runtime matches output on) paired with the exact `child_run` identifier.
//! Task names, titles, worktree paths, transcript text and time windows are
//! NEVER binding criteria and are never read here.
//!
//! ## On-disk layout (under the Spiral home)
//!
//! - `state/dispatch-roster.jsonl` — append-only JSONL. Each non-settlement
//!   line is one [`RosterRecord`] (`schema: 1`) written on dispatch BEFORE the
//!   child spawns. Settlement lines carry `"settlement"` and are
//!   [`RosterSettlement`] records (`proven_non_delivery`, `killed`, `not_live`,
//!   `parked_unknown`, `resumed`). Lines are mode `0600` in a `0700` dir.
//! - `state/roster-meta/<span_id("roster-meta", call_id)>.json` — the on-disk
//!   kill/terminal/liveness metadata ([`AssignmentMeta`]) for one exact
//!   `(call_id, child_run)` binding, written atomically (temp file + rename).
//!   `liveness: 1` / `state: "running"` means live, `liveness: 0` or a terminal
//!   `state` means not live, and `killed: true` / `state: "killed"` (or
//!   `killed_ts`) is an explicit kill that is NEVER resurrected.
//! - `state/drained-spans.jsonl` — pending drained span updates written during
//!   a pause or backpressure window. Applied in file order AFTER reconciliation
//!   completes; `TraceStore::append` drops repeats by span id.
//! - `state/reconcile-fence.json` — the admission fence state. While closed
//!   for census, only call ids already admitted before the fence closed may
//!   dispatch; a new dispatch refused by the fence is settled immediately as
//!   `proven_non_delivery` (span + roster settlement), never left ambiguous.

use crate::lifecycle::{iso, to_epoch};
use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::{ItemState, ItemView};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Schema version of roster records and settlement lines.
pub const ROSTER_SCHEMA: u64 = 1;
/// Roster journal relative path under `$SPIRAL_HOME`.
pub const ROSTER_REL_PATH: &str = "state/dispatch-roster.jsonl";
/// Directory of per-call kill/liveness metadata files.
pub const ROSTER_META_REL_DIR: &str = "state/roster-meta";
/// Durable journal of pending drained spans.
pub const DRAINED_SPANS_REL_PATH: &str = "state/drained-spans.jsonl";
/// Persisted admission fence state.
pub const FENCE_REL_PATH: &str = "state/reconcile-fence.json";

/// Maximum serialized size of one roster or metadata record. Larger records
/// are refused as oversized without ever being used as task text.
pub const MAX_RECORD_BYTES: usize = 65_536;
/// Hard ceiling on how many bytes of the roster file one pass reads.
pub const MAX_TOTAL_READ_BYTES: u64 = 32 * 1024 * 1024;
/// Default maximum roster lines one reconciliation pass examines.
pub const DEFAULT_MAX_RECORDS: usize = 256;
/// Default wall-clock budget of one reconciliation pass, in milliseconds.
pub const DEFAULT_DEADLINE_MS: u64 = 2_000;
/// Activation grace window, in seconds. Restart-stopped items stay on the
/// polling schedule both before AND after this window elapses — the window
/// never promotes a restart-stopped item to a terminal state.
pub const ACTIVATION_GRACE_S: f64 = 600.0;

/// Span kind of the `'resumed'` entry transition into the fold.
pub const RUN_RESUMED_KIND: &str = "run_resumed";
/// Span kind of a restart-stopped marker (stays on the polling schedule).
pub const RESTART_STOPPED_KIND: &str = "restart_stopped";
/// Span kind marking an assignment unknown and parking its work item.
pub const ASSIGNMENT_UNKNOWN_KIND: &str = "assignment_unknown";
/// Span kind recording a proven non-delivery settlement.
pub const NON_DELIVERY_KIND: &str = "dispatch_non_delivery";
/// Span source of every reconciliation-emitted span.
pub const RECONCILE_SOURCE: &str = "reconcile";

fn default_schema() -> u64 {
    ROSTER_SCHEMA
}

/// The deterministic exact dispatch call identifier for `(delivery, run)`.
/// Derived from the immutable dispatch delivery id and run serial, never from
/// a task title or transcript.
pub fn dispatch_call_id(delivery: &str, run: u64) -> String {
    format!(
        "call_{}",
        span_id("dispatch-call", &format!("{delivery}:{run}"))
    )
}

/// The deterministic child-run identifier for one dispatch's log/run pair.
pub fn child_run_id(log_name: &str, run: u64) -> String {
    format!(
        "child_{}",
        span_id("child-run", &format!("{log_name}:{run}"))
    )
}

/// Ownership identity of a Spiral home: roster records are only eligible in
/// the home (and owner id) that wrote them.
pub fn owner_id_for_home_key(home_key: &str) -> String {
    format!("owner_{}", span_id("roster-owner", home_key))
}

/// One durable dispatch roster record: binds a parent dispatch to a child run
/// by exact output/call identifier plus exact child run id, carrying the work
/// item, factory version, dispatch timestamp and owning Spiral instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterRecord {
    #[serde(default = "default_schema")]
    pub schema: u64,
    pub call_id: String,
    pub child_run: String,
    pub item: ItemRef,
    pub factory_version: String,
    pub dispatched_ts: String,
    pub owner_id: String,
    pub run: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
}

impl RosterRecord {
    /// Build a new record with `schema = 1`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        call_id: impl Into<String>,
        child_run: impl Into<String>,
        item: ItemRef,
        factory_version: impl Into<String>,
        dispatched_ts: impl Into<String>,
        owner_id: impl Into<String>,
        run: u64,
    ) -> Self {
        Self {
            schema: ROSTER_SCHEMA,
            call_id: call_id.into(),
            child_run: child_run.into(),
            item,
            factory_version: factory_version.into(),
            dispatched_ts: dispatched_ts.into(),
            owner_id: owner_id.into(),
            run,
            delivery: None,
        }
    }

    /// Structural validity of the exact binding fields. No transcript or
    /// display-name fallback is consulted anywhere.
    pub fn validate_binding(&self) -> Result<(), &'static str> {
        if self.schema != ROSTER_SCHEMA {
            return Err("unsupported_schema");
        }
        if !valid_id_token(&self.call_id) {
            return Err("invalid_call_id");
        }
        if !valid_id_token(&self.child_run) {
            return Err("invalid_child_run");
        }
        if self.owner_id.trim().is_empty() || self.owner_id.len() > 256 {
            return Err("invalid_owner_id");
        }
        if self.factory_version.trim().is_empty() {
            return Err("missing_factory_version");
        }
        if self.dispatched_ts.trim().is_empty() {
            return Err("missing_dispatched_ts");
        }
        Ok(())
    }
}

fn valid_id_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.chars()
            .all(|c| !c.is_whitespace() && !c.is_control() && c != '/' && c != '\\')
}

/// Append-only settlement tombstone in `state/dispatch-roster.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterSettlement {
    #[serde(default = "default_schema")]
    pub schema: u64,
    pub record_type: String,
    pub call_id: String,
    pub child_run: String,
    pub settlement: String,
    pub ts: String,
}

impl RosterSettlement {
    pub fn new(call_id: &str, child_run: &str, settlement: &str, ts: &str) -> Self {
        Self {
            schema: ROSTER_SCHEMA,
            record_type: "settlement".into(),
            call_id: call_id.into(),
            child_run: child_run.into(),
            settlement: settlement.into(),
            ts: ts.into(),
        }
    }

    /// Whether this settlement prevents any future resurrection for the call.
    /// A `"resumed"` settlement is a record of a past admission only: on a later
    /// restart the still-running child may be resurrected again (span ids are
    /// deterministic so duplicates are dropped by the store).
    pub fn blocks_resurrection(&self) -> bool {
        self.settlement != "resumed"
    }
}

/// On-disk kill/terminal/liveness metadata bound to one exact
/// `(call_id, child_run)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignmentMeta {
    pub call_id: String,
    pub child_run: String,
    pub owner_id: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub killed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub killed_ts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveness: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
}

impl AssignmentMeta {
    pub fn running(call_id: &str, child_run: &str, owner_id: &str) -> Self {
        Self {
            call_id: call_id.into(),
            child_run: child_run.into(),
            owner_id: owner_id.into(),
            state: "running".into(),
            killed: false,
            killed_ts: None,
            liveness: Some(1),
            pid: None,
            exit_code: None,
        }
    }

    /// Explicit kill recorded on disk. Never resurrected.
    pub fn explicit_kill(&self) -> bool {
        self.killed
            || self.killed_ts.is_some()
            || matches!(
                self.state.as_str(),
                "killed" | "sigkill" | "sigterm" | "killed_by_operator"
            )
    }

    /// Terminal (exited/finished) state recorded on disk.
    pub fn terminal(&self) -> bool {
        matches!(
            self.state.as_str(),
            "exited" | "finished" | "completed" | "done" | "settled"
        )
    }

    /// `Some(true)` verified live, `Some(false)` verified not live, and `None`
    /// when liveness is unknown/unreadable — `None` is NEVER collapsed to zero.
    pub fn liveness_value(&self) -> Option<bool> {
        if self.explicit_kill() || self.terminal() {
            return Some(false);
        }
        if matches!(self.state.as_str(), "running" | "live" | "building") {
            return Some(true);
        }
        self.liveness.map(|v| v > 0)
    }
}

/// Result of reading a record's on-disk metadata/liveness: read failures and
/// missing metadata are distinct from `Found`, and neither is ever treated as
/// `liveness == 0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaRead {
    Found(AssignmentMeta),
    Missing,
    ReadFailed(String),
}

/// One non-settlement line parsed from the roster journal.
#[derive(Debug, Clone, PartialEq)]
pub enum RosterEntry {
    Valid(RosterRecord),
    Unusable {
        item: Option<ItemRef>,
        call_id: Option<String>,
        reason: &'static str,
    },
}

impl RosterEntry {
    pub fn item(&self) -> Option<ItemRef> {
        match self {
            RosterEntry::Valid(r) => Some(r.item.clone()),
            RosterEntry::Unusable { item, .. } => item.clone(),
        }
    }

    pub fn call_id(&self) -> Option<&str> {
        match self {
            RosterEntry::Valid(r) => Some(&r.call_id),
            RosterEntry::Unusable { call_id, .. } => call_id.as_deref(),
        }
    }
}

/// One parsed roster journal line (entry or settlement).
#[derive(Debug, Clone, PartialEq)]
pub enum RosterLine {
    Entry(RosterEntry),
    Settlement(RosterSettlement),
}

/// What the startup reconciliation pass decides for one roster entry.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Resurrect(RosterRecord),
    Defer {
        item: Option<ItemRef>,
        call_id: Option<String>,
        reason: &'static str,
    },
    ParkUnknown {
        item: Option<ItemRef>,
        call_id: Option<String>,
        reason: &'static str,
    },
    RefusedKilled {
        item: ItemRef,
        call_id: String,
    },
    NotLive {
        item: ItemRef,
        call_id: String,
    },
    AlreadySettled {
        item: ItemRef,
        call_id: String,
    },
}

/// Exact output-bound pairing: returns the record only when BOTH `call_id`
/// and `child_run` match exactly. Deliberately takes no task name, title,
/// path or transcript argument — heuristics cannot be expressed here.
pub fn exact_bind<'a>(
    records: &'a [RosterRecord],
    call_id: &str,
    child_run: &str,
) -> Option<&'a RosterRecord> {
    if !valid_id_token(call_id) || !valid_id_token(child_run) {
        return None;
    }
    records
        .iter()
        .find(|r| r.call_id == call_id && r.child_run == child_run)
}

fn structured_item(v: &Value) -> Option<ItemRef> {
    v.get("item")
        .and_then(Value::as_str)
        .and_then(|s| ItemRef::parse(s).ok())
}

fn structured_call_id(v: &Value) -> Option<String> {
    v.get("call_id")
        .and_then(Value::as_str)
        .filter(|s| valid_id_token(s))
        .map(str::to_string)
}

fn looks_encrypted_value(v: &Value) -> bool {
    if v.get("encrypted").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    for key in ["ciphertext", "sealed", "encrypted_data"] {
        if v.get(key).is_some_and(|x| !x.is_null()) {
            return true;
        }
    }
    for key in ["payload", "blob", "data"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            let t = s.trim_start();
            if t.starts_with("Salted__")
                || t.starts_with("age-encryption.org/")
                || t.starts_with("-----BEGIN PGP MESSAGE-----")
            {
                return true;
            }
        }
    }
    false
}

/// Whether raw record bytes look encrypted, binary/undecodable or oversized.
pub fn is_encrypted_or_undecodable(raw: &[u8]) -> bool {
    if raw.is_empty() || raw.len() > MAX_RECORD_BYTES {
        return true;
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return true;
    };
    if text
        .chars()
        .any(|c| c == '\0' || (c.is_control() && c != '\t'))
    {
        return true;
    }
    let t = text.trim_start();
    if t.starts_with("Salted__")
        || t.starts_with("age-encryption.org/")
        || t.starts_with("-----BEGIN PGP MESSAGE-----")
        || t.starts_with("-----BEGIN ENCRYPTED")
    {
        return true;
    }
    match serde_json::from_slice::<Value>(raw) {
        Ok(v) => looks_encrypted_value(&v),
        Err(_) => true,
    }
}

/// Parse one non-empty roster line (without its trailing newline) into a
/// typed entry or settlement. Refused lines carry only the structured `item`
/// reference (when recoverable) — never transcript text or task descriptions.
pub fn parse_roster_line(raw: &[u8]) -> RosterLine {
    if raw.len() > MAX_RECORD_BYTES {
        let item = std::str::from_utf8(raw)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| structured_item(&v));
        return RosterLine::Entry(RosterEntry::Unusable {
            item,
            call_id: None,
            reason: "oversized",
        });
    }
    if is_encrypted_or_undecodable(raw) {
        let v = serde_json::from_slice::<Value>(raw).ok();
        let item = v.as_ref().and_then(structured_item);
        return RosterLine::Entry(RosterEntry::Unusable {
            item,
            call_id: None,
            reason: if v.is_some() {
                "encrypted"
            } else {
                "undecodable"
            },
        });
    }
    let Ok(v) = serde_json::from_slice::<Value>(raw) else {
        return RosterLine::Entry(RosterEntry::Unusable {
            item: None,
            call_id: None,
            reason: "undecodable",
        });
    };
    if !v.is_object() {
        return RosterLine::Entry(RosterEntry::Unusable {
            item: None,
            call_id: None,
            reason: "not_object",
        });
    }
    if v.get("settlement").is_some() {
        if let Ok(s) = serde_json::from_value::<RosterSettlement>(v.clone()) {
            if s.schema == ROSTER_SCHEMA && valid_id_token(&s.call_id) {
                return RosterLine::Settlement(s);
            }
        }
        return RosterLine::Entry(RosterEntry::Unusable {
            item: structured_item(&v),
            call_id: structured_call_id(&v),
            reason: "invalid_settlement",
        });
    }
    match serde_json::from_value::<RosterRecord>(v.clone()) {
        Ok(rec) if rec.validate_binding().is_ok() => RosterLine::Entry(RosterEntry::Valid(rec)),
        _ => RosterLine::Entry(RosterEntry::Unusable {
            item: structured_item(&v),
            call_id: structured_call_id(&v),
            reason: "corrupt_record",
        }),
    }
}

/// Pure reconciliation decision for one entry. Ownership and kill metadata
/// are both required; read failures defer; explicit kills are never
/// resurrected; unreadable/unrelated records are refused as unknown.
pub fn evaluate_entry(
    entry: &RosterEntry,
    expected_owner: &str,
    meta: &MetaRead,
    prior_settlement: Option<&RosterSettlement>,
) -> Decision {
    if let Some(s) = prior_settlement {
        if s.blocks_resurrection() {
            let (item, call_id) = match entry {
                RosterEntry::Valid(r) => (Some(r.item.clone()), r.call_id.clone()),
                RosterEntry::Unusable { item, call_id, .. } => (
                    item.clone(),
                    call_id.clone().unwrap_or_else(|| s.call_id.clone()),
                ),
            };
            if let Some(item) = item {
                return Decision::AlreadySettled { item, call_id };
            }
        }
    }

    let RosterEntry::Valid(rec) = entry else {
        let RosterEntry::Unusable {
            item,
            call_id,
            reason,
        } = entry
        else {
            unreachable!()
        };
        return Decision::ParkUnknown {
            item: item.clone(),
            call_id: call_id.clone(),
            reason,
        };
    };

    if rec.owner_id != expected_owner {
        return Decision::ParkUnknown {
            item: Some(rec.item.clone()),
            call_id: Some(rec.call_id.clone()),
            reason: "foreign_owner",
        };
    }

    match meta {
        MetaRead::Missing => Decision::Defer {
            item: Some(rec.item.clone()),
            call_id: Some(rec.call_id.clone()),
            reason: "metadata_missing",
        },
        MetaRead::ReadFailed(_) => Decision::Defer {
            item: Some(rec.item.clone()),
            call_id: Some(rec.call_id.clone()),
            reason: "metadata_read_failed",
        },
        MetaRead::Found(m) => {
            if m.call_id != rec.call_id || m.child_run != rec.child_run {
                return Decision::Defer {
                    item: Some(rec.item.clone()),
                    call_id: Some(rec.call_id.clone()),
                    reason: "metadata_binding_mismatch",
                };
            }
            if m.owner_id != rec.owner_id {
                return Decision::Defer {
                    item: Some(rec.item.clone()),
                    call_id: Some(rec.call_id.clone()),
                    reason: "metadata_owner_mismatch",
                };
            }
            if m.explicit_kill() {
                return Decision::RefusedKilled {
                    item: rec.item.clone(),
                    call_id: rec.call_id.clone(),
                };
            }
            match m.liveness_value() {
                Some(true) => Decision::Resurrect(rec.clone()),
                Some(false) => Decision::NotLive {
                    item: rec.item.clone(),
                    call_id: rec.call_id.clone(),
                },
                None => Decision::Defer {
                    item: Some(rec.item.clone()),
                    call_id: Some(rec.call_id.clone()),
                    reason: "liveness_unknown",
                },
            }
        }
    }
}

/// Whether a work item stays on the GitHub polling schedule. Restart-stopped
/// entries remain scheduled past the activation grace window (they are never
/// retired to terminal by the passage of time alone); resumed entries are
/// live admissions and remain scheduled as building/verifying work.
pub fn on_polling_schedule(view: &ItemView, _now_epoch: f64) -> bool {
    view.unreleased
        || view.resumed
        || view.restart_stopped
        || matches!(
            view.state,
            Some(ItemState::Building | ItemState::Verifying | ItemState::ReviewPending)
        )
}

/// Whether a restart-stopped item is past its activation grace window (a
/// status/report fact only — never a reason to drop it from polling).
pub fn past_activation_grace(view: &ItemView, now_epoch: f64) -> bool {
    if !view.restart_stopped {
        return false;
    }
    view.restart_stopped_ts
        .as_ref()
        .and_then(|ts| to_epoch(&Value::String(ts.clone())))
        .map(|t| now_epoch - t > ACTIVATION_GRACE_S)
        .unwrap_or(false)
}

fn base_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    factory: &str,
    ts: &str,
    kind: &str,
    key: &str,
    attrs: Map<String, Value>,
) -> Span {
    let id = span_id(RECONCILE_SOURCE, key);
    Span::new(
        id,
        ts.to_string(),
        item,
        run,
        Stage::Build,
        kind,
        RECONCILE_SOURCE,
        factory,
        attrs,
    )
}

/// Build the deterministic `'resumed'` entry span for a resurrected run. The
/// span id is content-derived from `(call_id, child_run)` so re-running
/// reconciliation never appends a duplicate span.
pub fn resumed_span(record: &RosterRecord, phase: &str, now_ts: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("call_id".into(), json!(record.call_id));
    attrs.insert("child_run".into(), json!(record.child_run));
    attrs.insert("resumed".into(), json!(true));
    attrs.insert("binding".into(), json!("exact_call_id"));
    attrs.insert("phase".into(), json!(phase));
    let key = format!("resumed:{}:{}", record.call_id, record.child_run);
    base_span(
        Some(record.item.clone()),
        Some(record.run),
        &record.factory_version,
        now_ts,
        RUN_RESUMED_KIND,
        &key,
        attrs,
    )
}

/// Build the deterministic restart-stopped span for an item that was not
/// resurrected. Keeps it on the polling schedule, never marks it terminal.
pub fn restart_stopped_span(
    item: &ItemRef,
    run: u64,
    call_id: &str,
    factory: &str,
    now_ts: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("call_id".into(), json!(call_id));
    attrs.insert("restart_stopped".into(), json!(true));
    let key = format!("restart-stopped:{call_id}");
    base_span(
        Some(item.clone()),
        Some(run),
        factory,
        now_ts,
        RESTART_STOPPED_KIND,
        &key,
        attrs,
    )
}

/// Build the deterministic assignment-unknown span: marks the binding
/// unknown and parks the work item. Never reads transcript text.
pub fn assignment_unknown_span(
    item: &ItemRef,
    run: Option<u64>,
    call_id: Option<&str>,
    reason: &str,
    factory: &str,
    now_ts: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("assignment".into(), json!("unknown"));
    attrs.insert("reason".into(), json!(reason));
    if let Some(c) = call_id {
        attrs.insert("call_id".into(), json!(c));
    }
    let cid = call_id.unwrap_or("no-call-id");
    let key = format!("assignment-unknown:{cid}:{item}");
    base_span(
        Some(item.clone()),
        run,
        factory,
        now_ts,
        ASSIGNMENT_UNKNOWN_KIND,
        &key,
        attrs,
    )
}

/// Build the deterministic proven non-delivery span for a dispatch refused
/// by the admission fence after the fence closed.
pub fn non_delivery_span(
    item: &ItemRef,
    run: u64,
    call_id: &str,
    factory: &str,
    now_ts: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("call_id".into(), json!(call_id));
    attrs.insert("settled".into(), json!("proven_non_delivery"));
    attrs.insert("reason".into(), json!("admission_fence_closed"));
    let key = format!("non-delivery:{call_id}");
    base_span(
        Some(item.clone()),
        Some(run),
        factory,
        now_ts,
        NON_DELIVERY_KIND,
        &key,
        attrs,
    )
}

/// A lifecycle log entry for a reconciled run (`kind: "run_resumed"`), consumed
/// by `lifecycle::pair_runs`, `queue_snapshot`, `stream_health` and
/// `assignment_map`.
pub fn resumed_log_entry(record: &RosterRecord, now_epoch: f64) -> Value {
    let ts = iso(Some(now_epoch)).unwrap_or_default();
    json!({
        "kind": RUN_RESUMED_KIND,
        "ts": ts,
        "run_id": record.run,
        "repo": format!("{}/{}", record.item.owner, record.item.repo),
        "issue": record.item.issue,
        "event": "reconcile",
        "action": "resumed",
        "call_id": record.call_id,
        "child_run": record.child_run,
        "resumed": true,
    })
}

/// The desktop fleet list's state label with the distinct resumed marker on
/// a reconciled run (`"Building · resumed"` / `"Verifying · resumed"`), and
/// the plain state label otherwise.
pub fn fleet_row_state_label(view: &ItemView) -> String {
    let base = view
        .state
        .map(|s| format!("{s:?}"))
        .unwrap_or_else(|| "unknown".into());
    if view.resumed {
        format!("{base} · resumed")
    } else {
        base
    }
}

/// Whether a daemon log entry is a reconciled (`run_resumed`) admission.
pub fn is_resumed_entry(entry: &Value) -> bool {
    entry.get("kind").and_then(Value::as_str) == Some(RUN_RESUMED_KIND)
        || entry.get("resumed").and_then(Value::as_bool) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(call: &str, child: &str) -> RosterRecord {
        RosterRecord::new(
            call,
            child,
            ItemRef::parse("acme/spiral#841").unwrap(),
            "fv1",
            "2027-01-02T00:00:00Z",
            "owner_x",
            7,
        )
    }

    #[test]
    fn exact_bind_refuses_name_only_or_wrong_child() {
        let r = rec("call_1", "child_1");
        assert!(exact_bind(std::slice::from_ref(&r), "call_1", "child_1").is_some());
        assert!(exact_bind(std::slice::from_ref(&r), "call_2", "child_1").is_none());
        assert!(exact_bind(std::slice::from_ref(&r), "call_1", "child_2").is_none());
        assert!(exact_bind(std::slice::from_ref(&r), "call 1", "child_1").is_none());
    }
}
