//! spiral_core::prompt_delivery — the prompt delivery-confirmation gate
//! (issue #6119).
//!
//! A review note (or any operator-supplied prompt) handed to a custom CLI
//! agent is held durably before launch and released only after positive
//! evidence of process liveness past the startup window. Early exit or a
//! launch failure restores the note to the holding store with a named
//! [`RestoreReason`], and never re-sends the same `(item, attempt)` pair.
//!
//! Pure: holds no clock, touches no files and spawns nothing. The caller
//! passes timestamps and factory version and persists [`HoldingStore`]
//! (`spiral-store`) and the emitted spans (`TraceStore`).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::factory::Mode;
use crate::span::{span_id, ItemRef, Span, Stage};

/// Span kind of a prompt written to the holding store (`state: pending`).
pub const PROMPT_HELD: &str = "prompt_held";
/// Span kind of a prompt released after confirmed process liveness.
pub const PROMPT_DELIVERED: &str = "prompt_delivered";
/// Span kind of a prompt returned to the holding store on early failure.
pub const PROMPT_RESTORED: &str = "prompt_restored";

/// Factory capability name and `attrs.capability` value.
pub const CAPABILITY: &str = "prompt_delivery";
/// `source` of the spans this gate emits.
pub const SOURCE: &str = "spiral";

/// Lifecycle of one held prompt. Serialised in snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptState {
    /// Persisted in the holding store and awaiting confirmed liveness.
    Pending,
    /// Liveness confirmed past the startup window; released from the
    /// active holding area (a delivered receipt remains for dedupe).
    Delivered,
    /// Restored to the holding store after an early exit or launch
    /// failure; the attempt failed with [`HeldPrompt::reason`].
    Restored,
}

impl PromptState {
    pub fn as_str(self) -> &'static str {
        match self {
            PromptState::Pending => "pending",
            PromptState::Delivered => "delivered",
            PromptState::Restored => "restored",
        }
    }
}

impl fmt::Display for PromptState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Span metadata shared by the three prompt transition spans (the
/// caller passes `run`, timestamp and factory version — core takes no
/// clock, ADR-0001 D2).
#[derive(Debug, Clone, Copy)]
pub struct SpanContext<'a> {
    pub run: Option<u64>,
    pub ts: &'a str,
    pub factory: &'a str,
}

/// The cause of a restore transition: distinct reason, human detail and
/// the captured process exit status when a child exited.
#[derive(Debug, Clone, Copy)]
pub struct RestoreCause<'a> {
    pub reason: RestoreReason,
    pub detail: &'a str,
    pub exit_code: Option<i64>,
}

/// Why a held prompt was restored to the holding store. Distinct codes so
/// the trace and run view tell a missing binary apart from bad config, a
/// sign-in failure or a process that exited early for another reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreReason {
    /// Spawned and exited before the startup window closed (other reason).
    EarlyExit,
    /// The launch binary was not found (or vanished before spawn).
    MissingBinary,
    /// Empty/invalid launch configuration or a configuration error exit.
    BadConfig,
    /// The agent exited complaining about sign-in / authentication.
    SignInFailure,
    /// Any other OS-level failure to start the process.
    LaunchFailed,
}

impl RestoreReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RestoreReason::EarlyExit => "early_exit",
            RestoreReason::MissingBinary => "missing_binary",
            RestoreReason::BadConfig => "bad_config",
            RestoreReason::SignInFailure => "sign_in_failure",
            RestoreReason::LaunchFailed => "launch_failed",
        }
    }
}

impl fmt::Display for RestoreReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One prompt record keyed by `(item, attempt)` in [`HoldingStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldPrompt {
    pub item: ItemRef,
    pub attempt: u64,
    /// The operator's words, kept verbatim for recovery (never discarded).
    pub note: String,
    pub state: PromptState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RestoreReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The process whose observed liveness confirmed delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The launch attempt failed and was restored.
    #[serde(default)]
    pub attempt_failed: bool,
    pub updated_ts: String,
}

/// Result of asking to hold a note for `(item, attempt)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldOutcome {
    /// Newly persisted as `pending` in the holding store.
    Held,
    /// `(item, attempt)` is already known (held, delivered or restored):
    /// nothing was overwritten and nothing will be sent twice.
    Duplicate,
}

/// Result of a `deliver` or `restore` transition request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    Applied,
    /// Already in the requested end state — idempotent no-op.
    Duplicate,
    /// Transition not allowed from the current state (e.g. confirm after
    /// restore, or restore after confirmed delivery).
    Rejected,
}

/// The durable prompt holding store's in-memory state. Keyed by work item
/// and attempt; `records` keeps delivered receipts for dedupe while
/// [`HoldingStore::held`] / [`HoldingStore::held_notes`] expose only what
/// is still in the holding area.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldingStore {
    #[serde(default)]
    pub records: BTreeMap<String, HeldPrompt>,
}

impl HoldingStore {
    /// Canonical key of one `(item, attempt)` slot.
    pub fn key_for(item: &ItemRef, attempt: u64) -> String {
        format!("{item}:{attempt}")
    }

    /// The record including delivered receipts (audit / dedupe read).
    pub fn record(&self, item: &ItemRef, attempt: u64) -> Option<&HeldPrompt> {
        self.records.get(&Self::key_for(item, attempt))
    }

    /// The note only if it is still in the holding area (`pending` or
    /// `restored`). `None` once confirmed delivery removed it.
    pub fn held(&self, item: &ItemRef, attempt: u64) -> Option<&HeldPrompt> {
        self.record(item, attempt)
            .filter(|r| r.state != PromptState::Delivered)
    }

    /// Every note currently in the holding area, in key order.
    pub fn held_notes(&self) -> Vec<&HeldPrompt> {
        self.records
            .values()
            .filter(|r| r.state != PromptState::Delivered)
            .collect()
    }

    /// Whether `(item, attempt)` was already attempted in any state — the
    /// dedupe guard that stops a restore from causing a duplicate send.
    pub fn contains_attempt(&self, item: &ItemRef, attempt: u64) -> bool {
        self.record(item, attempt).is_some()
    }

    /// Next fresh attempt number for `item` (1 when never attempted).
    pub fn next_attempt(&self, item: &ItemRef) -> u64 {
        self.records
            .values()
            .filter(|r| &r.item == item)
            .map(|r| r.attempt)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
    }

    /// Persist a note as `pending` before launch. A repeat hold for the
    /// same `(item, attempt)` never overwrites the note or its state.
    pub fn hold(&mut self, item: &ItemRef, attempt: u64, note: &str, ts: &str) -> HoldOutcome {
        let key = Self::key_for(item, attempt);
        if self.records.contains_key(&key) {
            return HoldOutcome::Duplicate;
        }
        self.records.insert(
            key,
            HeldPrompt {
                item: item.clone(),
                attempt,
                note: note.to_string(),
                state: PromptState::Pending,
                reason: None,
                detail: None,
                pid: None,
                attempt_failed: false,
                updated_ts: ts.to_string(),
            },
        );
        HoldOutcome::Held
    }

    /// Mark `pending` as delivered after observed liveness of `pid`. Only
    /// now does `held()` / `held_notes()` stop returning the note.
    pub fn confirm(
        &mut self,
        item: &ItemRef,
        attempt: u64,
        pid: u32,
        ts: &str,
    ) -> TransitionOutcome {
        match self.records.get_mut(&Self::key_for(item, attempt)) {
            None => TransitionOutcome::Rejected,
            Some(record) if record.state == PromptState::Delivered => TransitionOutcome::Duplicate,
            // An attempt already marked failed and restored never flips
            // to delivered from a late, stale signal.
            Some(record) if record.state == PromptState::Restored => TransitionOutcome::Rejected,
            Some(record) => {
                record.state = PromptState::Delivered;
                record.pid = Some(pid);
                record.updated_ts = ts.to_string();
                TransitionOutcome::Applied
            }
        }
    }

    /// Restore a `pending` note to the holding store with its reason and
    /// mark the attempt failed. Idempotent for an already-restored attempt
    /// (so a restore can never emit a duplicate send); refuses to pull
    /// back a note already confirmed delivered.
    pub fn restore(
        &mut self,
        item: &ItemRef,
        attempt: u64,
        reason: RestoreReason,
        detail: &str,
        ts: &str,
    ) -> TransitionOutcome {
        match self.records.get_mut(&Self::key_for(item, attempt)) {
            None => TransitionOutcome::Rejected,
            Some(record) if record.state == PromptState::Restored => TransitionOutcome::Duplicate,
            Some(record) if record.state == PromptState::Delivered => TransitionOutcome::Rejected,
            Some(record) => {
                record.state = PromptState::Restored;
                record.reason = Some(reason);
                record.detail = (!detail.is_empty()).then(|| detail.to_string());
                record.attempt_failed = true;
                record.updated_ts = ts.to_string();
                TransitionOutcome::Applied
            }
        }
    }
}

/// Per-work-item prompt delivery state folded from trace spans — read by
/// the item header, run view preview and inspector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptDeliveryView {
    pub state: PromptState,
    pub attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RestoreReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default)]
    pub attempt_failed: bool,
}

/// Factory-mode-gated holding store: `On` mutates `live` and emits acting
/// spans; `Shadow` mutates only the separate `shadow` rehearsal store and
/// emits `mode: "shadow"` spans, leaving `live` and real delivery untouched;
/// `Off` does nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptGate {
    pub mode: Mode,
    pub live: HoldingStore,
    pub shadow: HoldingStore,
}

impl PromptGate {
    pub fn new(mode: Mode, live: HoldingStore) -> Self {
        Self {
            mode,
            live,
            shadow: HoldingStore::default(),
        }
    }

    /// The store a caller inspects for live held notes (`shadow` never
    /// shows in `live`).
    pub fn active(&self) -> &HoldingStore {
        match self.mode {
            Mode::Shadow => &self.shadow,
            Mode::Off | Mode::On => &self.live,
        }
    }

    fn active_mut(&mut self) -> Option<&mut HoldingStore> {
        match self.mode {
            Mode::Off => None,
            Mode::Shadow => Some(&mut self.shadow),
            Mode::On => Some(&mut self.live),
        }
    }

    /// Hold a note before launch and build the `prompt_held` span if this
    /// attempt was newly held in the mode's store.
    pub fn hold(
        &mut self,
        item: &ItemRef,
        attempt: u64,
        note: &str,
        ctx: SpanContext<'_>,
    ) -> Vec<Span> {
        let mode = self.mode;
        let Some(store) = self.active_mut() else {
            return Vec::new();
        };
        if store.hold(item, attempt, note, ctx.ts) == HoldOutcome::Duplicate {
            return Vec::new();
        }
        let Some(record) = store.record(item, attempt) else {
            return Vec::new();
        };
        vec![base_span(
            PROMPT_HELD,
            record,
            mode,
            ctx,
            json!({
                "state": PromptState::Pending.as_str(),
                "note_chars": record.note.chars().count(),
            }),
        )]
    }

    /// Mark delivered after confirmed process liveness.
    pub fn deliver(
        &mut self,
        item: &ItemRef,
        attempt: u64,
        pid: u32,
        ctx: SpanContext<'_>,
    ) -> Vec<Span> {
        let mode = self.mode;
        let Some(store) = self.active_mut() else {
            return Vec::new();
        };
        if store.confirm(item, attempt, pid, ctx.ts) != TransitionOutcome::Applied {
            return Vec::new();
        }
        let Some(record) = store.record(item, attempt) else {
            return Vec::new();
        };
        vec![base_span(
            PROMPT_DELIVERED,
            record,
            mode,
            ctx,
            json!({
                "state": PromptState::Delivered.as_str(),
                "pid": pid,
                "note_chars": record.note.chars().count(),
            }),
        )]
    }

    /// Restore a note to the holding store with its reason and exit
    /// status; emits `prompt_restored` once per `(item, attempt)`.
    pub fn restore(
        &mut self,
        item: &ItemRef,
        attempt: u64,
        cause: RestoreCause<'_>,
        ctx: SpanContext<'_>,
    ) -> Vec<Span> {
        let mode = self.mode;
        let Some(store) = self.active_mut() else {
            return Vec::new();
        };
        if store.restore(item, attempt, cause.reason, cause.detail, ctx.ts)
            != TransitionOutcome::Applied
        {
            return Vec::new();
        }
        let Some(record) = store.record(item, attempt) else {
            return Vec::new();
        };
        vec![base_span(
            PROMPT_RESTORED,
            record,
            mode,
            ctx,
            json!({
                "state": PromptState::Restored.as_str(),
                "reason": cause.reason.as_str(),
                "detail": cause.detail,
                "exit_code": cause.exit_code,
                "attempt_failed": true,
            }),
        )]
    }
}

fn base_span(
    kind: &str,
    record: &HeldPrompt,
    mode: Mode,
    ctx: SpanContext<'_>,
    extra: Value,
) -> Span {
    let mut attrs: Map<String, Value> = extra.as_object().cloned().unwrap_or_default();
    attrs.insert("attempt".into(), json!(record.attempt));
    attrs.insert("mode".into(), json!(mode.to_string()));
    attrs.insert("shadow".into(), json!(mode == Mode::Shadow));
    attrs.insert("capability".into(), json!(CAPABILITY));
    Span::new(
        span_id(
            "prompt_delivery",
            &format!(
                "{}:{kind}:{}",
                HoldingStore::key_for(&record.item, record.attempt),
                ctx.ts
            ),
        ),
        ctx.ts.to_string(),
        Some(record.item.clone()),
        ctx.run,
        Stage::Run,
        kind,
        SOURCE,
        ctx.factory,
        attrs,
    )
}

/// Read a folded view update from a span, if it is one of the three gate
/// kinds. Shadow spans still fold into `prompt_delivery` with their
/// `mode` field (`"shadow"`) so rehearsals are visible and distinguishable;
/// `mode` is exposed separately as `prompt_delivery_live` by the fold.
pub fn view_from_span(span: &Span) -> Option<PromptDeliveryView> {
    let state = match span.kind.as_str() {
        PROMPT_HELD => PromptState::Pending,
        PROMPT_DELIVERED => PromptState::Delivered,
        PROMPT_RESTORED => PromptState::Restored,
        _ => return None,
    };
    let reason = span
        .attrs
        .get("reason")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<RestoreReason>(&format!("\"{s}\"")).ok());
    Some(PromptDeliveryView {
        state,
        attempt: span
            .attrs
            .get("attempt")
            .and_then(Value::as_u64)
            .unwrap_or(1),
        reason,
        detail: span
            .attrs
            .get("detail")
            .and_then(Value::as_str)
            .map(str::to_string),
        mode: span
            .attrs
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("on")
            .to_string(),
        pid: span
            .attrs
            .get("pid")
            .and_then(Value::as_u64)
            .map(|p| p as u32),
        attempt_failed: span
            .attrs
            .get("attempt_failed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Whether a span came from a shadow rehearsal rather than a live launch.
pub fn is_shadow_span(span: &Span) -> bool {
    span.attrs.get("shadow").and_then(Value::as_bool) == Some(true)
}
