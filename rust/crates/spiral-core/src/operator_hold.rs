//! spiral_core::operator_hold - the operator's parked and snoozed work-item
//! holds (issue #5965).
//!
//! An operator hold is deliberately separate from the append-only span
//! fold's own memory: the durable record lives in `OperatorHoldStore`
//! (`spiral_store::operator_hold_store`) and is written synchronously at
//! the moment the operator makes the choice. On read, the store's active
//! records merge **over** the folded state ([`apply_hold_to_view`],
//! [`merge_holds_over_views`]) so a held item is listed immediately after
//! a restart, even when its trace is missing from a listing or a cached
//! view still carries the pre-hold fold.
//!
//! Spans mirror each choice into the item's trace so the timeline and the
//! plain span fold agree with the store, and so a choice bumps the item's
//! `revision` and invalidates trace-file caches:
//!
//!   - [`HOLD_SPAN_KIND`] (`operator_hold`) - an operator set a parked or
//!     snoozed hold: the fold moves to `Parked` and carries the hold's
//!     kind and expiry;
//!   - [`SNOOZE_EXPIRED_KIND`] (`snooze_expired`) - a snooze reached its
//!     expiry instant (swept from the hold store, never from the visible
//!     list, so an unlisted item's snooze still fires): the fold moves to
//!     `Queued`, which produces a real [`crate::state::Transition`] and a
//!     timeline row;
//!   - [`HOLD_CLEARED_KIND`] (`hold_cleared`) - the operator cleared or
//!     re-opened a held item: the fold moves to `Queued`, attached to the
//!     item's **existing** active run (never a new run).
//!
//! Pure (ADR-0001 D2): no I/O, no clock, no threads. Time arrives as
//! `now_ms` (unix milliseconds) and spans arrive from the caller.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::{fold, ItemState, ItemView};

/// The span kind appended when an operator sets a hold.
pub const HOLD_SPAN_KIND: &str = "operator_hold";
/// The transition span kind appended when a snooze expires.
pub const SNOOZE_EXPIRED_KIND: &str = "snooze_expired";
/// The span kind appended when an operator clears or re-opens a hold.
pub const HOLD_CLEARED_KIND: &str = "hold_cleared";

/// `attrs` keys shared by the span constructors and the fold.
pub const HOLD_KIND_ATTR: &str = "hold_kind";
pub const SET_AT_MS_ATTR: &str = "set_at_ms";
pub const EXPIRES_AT_MS_ATTR: &str = "expires_at_ms";
pub const REASON_ATTR: &str = "reason";

/// The span `source` for operator-hold records (human/operator action via
/// the Spiral edge, matching `stage_moved` and `archived`).
pub const SPAN_SOURCE: &str = "spiral";
/// The default factory stamp for spans minted outside a run.
pub const SPAN_FACTORY: &str = "operator";

/// What kind of hold the operator placed on a work item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldKind {
    /// Held until the operator explicitly clears or re-opens it.
    Parked,
    /// Held until `expires_at_ms`, after which the hold lapses and a
    /// `snooze_expired` transition span is emitted.
    Snoozed,
}

impl HoldKind {
    /// The snake_case wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            HoldKind::Parked => "parked",
            HoldKind::Snoozed => "snoozed",
        }
    }

    /// Parse a wire spelling; unknown words answer `None`.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        match word.trim() {
            "parked" => Some(HoldKind::Parked),
            "snoozed" => Some(HoldKind::Snoozed),
            _ => None,
        }
    }
}

impl fmt::Display for HoldKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One durable operator-hold record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorHold {
    /// Canonical `owner/repo#issue` work-item reference.
    pub item: String,
    /// Parked or snoozed.
    pub kind: HoldKind,
    /// When the operator set the hold (unix milliseconds).
    pub set_at_ms: u64,
    /// For a snooze, the expiry instant (unix milliseconds). `None` on a
    /// parked hold (and omitted from JSON).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// Optional operator reason / note for the hold (rides the timeline
    /// span and the parked note).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Why a hold record or request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldError {
    /// The item reference is not `owner/repo#issue`.
    InvalidItem(String),
    /// An unknown `kind` spelling.
    InvalidKind(String),
    /// A snooze without an expiry instant.
    MissingExpiry,
}

impl HoldError {
    /// Snake_case machine code for JSON APIs.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            HoldError::InvalidItem(_) => "bad_item",
            HoldError::InvalidKind(_) => "bad_hold_kind",
            HoldError::MissingExpiry => "missing_expiry",
        }
    }

    /// Human-readable sentence for JSON APIs and logs.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            HoldError::InvalidItem(item) => {
                format!("'{item}' is not a work item (expected owner/repo#issue)")
            }
            HoldError::InvalidKind(kind) => {
                format!("unknown hold kind '{kind}': expected 'parked' or 'snoozed'")
            }
            HoldError::MissingExpiry => {
                "a snoozed hold needs an expiry instant (expires_at_ms or snooze_ms)".to_string()
            }
        }
    }
}

impl fmt::Display for HoldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for HoldError {}

impl OperatorHold {
    /// Build a validated hold record: canonicalizes `item`, requires an
    /// expiry instant on snoozes, and drops `expires_at_ms` on parked
    /// holds.
    pub fn new(
        item: &str,
        kind: HoldKind,
        set_at_ms: u64,
        expires_at_ms: Option<u64>,
    ) -> Result<Self, HoldError> {
        let parsed = ItemRef::parse(item).map_err(|_| HoldError::InvalidItem(item.to_string()))?;
        let expires_at_ms = match kind {
            HoldKind::Snoozed => Some(expires_at_ms.ok_or(HoldError::MissingExpiry)?),
            HoldKind::Parked => None,
        };
        Ok(Self {
            item: parsed.to_string(),
            kind,
            set_at_ms,
            expires_at_ms,
            reason: None,
        })
    }

    /// Is the hold still active at `now_ms`? A snooze whose expiry
    /// instant has arrived is **not** active, even before the sweep
    /// emits its transition span and removes the record.
    #[must_use]
    pub fn is_active(&self, now_ms: u64) -> bool {
        match self.kind {
            HoldKind::Parked => true,
            HoldKind::Snoozed => self.expires_at_ms.is_some_and(|exp| now_ms < exp),
        }
    }

    /// Is this a snooze whose expiry instant has been reached?
    #[must_use]
    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.kind == HoldKind::Snoozed && self.expires_at_ms.is_some_and(|exp| now_ms >= exp)
    }
}

/// The active holds of `map` at `now_ms` (expired snoozes excluded).
#[must_use]
pub fn active_holds(
    holds: &BTreeMap<String, OperatorHold>,
    now_ms: u64,
) -> BTreeMap<String, OperatorHold> {
    holds
        .iter()
        .filter(|(_, hold)| hold.is_active(now_ms))
        .map(|(key, hold)| (key.clone(), hold.clone()))
        .collect()
}

/// Is `item_key` under an active operator hold at `now_ms`? Count-based
/// eviction and settled-session reapers call this to exempt held items.
#[must_use]
pub fn is_held_exempt(holds: &BTreeMap<String, OperatorHold>, item_key: &str, now_ms: u64) -> bool {
    holds
        .get(item_key)
        .is_some_and(|hold| hold.is_active(now_ms))
}

/// Apply one active hold over a folded [`ItemView`]. Inactive (expired)
/// holds apply nothing. Archived items keep `archived` (the archive
/// clamp is the fold's own rule) while still carrying the hold fields.
pub fn apply_hold_to_view(view: &mut ItemView, hold: &OperatorHold, now_ms: u64) {
    if !hold.is_active(now_ms) {
        return;
    }
    if let Ok(item) = ItemRef::parse(&hold.item) {
        if view.item.is_none() {
            view.item = Some(item);
        }
    }
    if !view.archived {
        view.state = Some(ItemState::Parked);
    }
    view.hold_kind = Some(hold.kind);
    view.hold_set_at_ms = Some(hold.set_at_ms);
    view.hold_expires_at_ms = hold.expires_at_ms;
    if let Some(reason) = hold.reason.as_deref().filter(|r| !r.trim().is_empty()) {
        view.park_note = Some(reason.to_string());
    } else {
        view.park_note.get_or_insert_with(|| match hold.kind {
            HoldKind::Parked => "parked by operator".to_string(),
            HoldKind::Snoozed => "snoozed by operator".to_string(),
        });
    }
}

/// Merge the active holds of `holds` over `views` in place: every view of
/// a held item gets the hold overlay, and any held item missing from
/// `views` is inserted as a held view so a held item is never dropped
/// from the listing. Non-held views are untouched.
pub fn merge_holds_over_views(
    views: &mut Vec<ItemView>,
    holds: &BTreeMap<String, OperatorHold>,
    now_ms: u64,
) {
    for view in views.iter_mut() {
        let Some(item) = view.item.as_ref().map(ToString::to_string) else {
            continue;
        };
        if let Some(hold) = holds.get(&item) {
            apply_hold_to_view(view, hold, now_ms);
        }
    }
    let present: std::collections::BTreeSet<String> = views
        .iter()
        .filter_map(|view| view.item.as_ref().map(ToString::to_string))
        .collect();
    for (key, hold) in holds {
        if !hold.is_active(now_ms) || present.contains(key) {
            continue;
        }
        let mut view = ItemView {
            item: ItemRef::parse(key).ok(),
            ..ItemView::default()
        };
        apply_hold_to_view(&mut view, hold, now_ms);
        views.push(view);
    }
}

/// [`merge_holds_over_views`] for the `(ItemRef, ItemView)` pair lists
/// `views_from_store` returns. Items already present are updated in
/// place; held items missing from `views` are appended once (callers
/// that promise canonical ordering sort afterwards).
pub fn merge_holds_over_pairs(
    views: &mut Vec<(ItemRef, ItemView)>,
    holds: &BTreeMap<String, OperatorHold>,
    now_ms: u64,
) {
    for (item, view) in views.iter_mut() {
        if let Some(hold) = holds.get(&item.to_string()) {
            apply_hold_to_view(view, hold, now_ms);
        }
    }
    let present: std::collections::BTreeSet<String> =
        views.iter().map(|(item, _)| item.to_string()).collect();
    for (key, hold) in holds {
        if !hold.is_active(now_ms) || present.contains(key) {
            continue;
        }
        if let Ok(item) = ItemRef::parse(key) {
            let mut view = ItemView {
                item: Some(item.clone()),
                ..ItemView::default()
            };
            apply_hold_to_view(&mut view, hold, now_ms);
            views.push((item, view));
        }
    }
}

/// Overlay an active hold onto a serialized work-item row (the
/// dashboard/JSON API row cache stores un-overlaid rows, so applying the
/// overlay on the outgoing copy keeps cached rows pure and never lets a
/// stale cached row hide a hold).
pub fn apply_hold_to_row(row: &mut Value, hold: &OperatorHold, now_ms: u64) {
    if !hold.is_active(now_ms) {
        return;
    }
    if let Some(obj) = row.as_object_mut() {
        if obj.get("archived").and_then(Value::as_bool) != Some(true) {
            obj.insert("state".into(), Value::String("parked".into()));
        }
        obj.insert("hold_kind".into(), Value::String(hold.kind.as_str().into()));
        obj.insert("hold_set_at_ms".into(), Value::from(hold.set_at_ms));
        match hold.expires_at_ms {
            Some(exp) => {
                obj.insert("hold_expires_at_ms".into(), Value::from(exp));
            }
            None => {
                obj.remove("hold_expires_at_ms");
            }
        }
        if let Some(reason) = hold.reason.as_deref().filter(|r| !r.trim().is_empty()) {
            obj.insert("park_note".into(), Value::String(reason.to_string()));
        }
        let tier = crate::desk::activity_tier(Some(ItemState::Parked), &ItemView::default());
        obj.insert(
            "activity_tier".into(),
            serde_json::to_value(tier).unwrap_or(Value::Null),
        );
    }
}

/// Evict non-held entries from `map` until `map.len() <= cap`, **never**
/// removing an entry whose item key is under an active operator hold
/// (issue #5965). Held entries are exempt even when their own count
/// exceeds `cap`. Non-held entries leave in key order.
pub fn retain_within_cap<K, V, F>(
    map: &mut BTreeMap<K, V>,
    cap: usize,
    holds: &BTreeMap<String, OperatorHold>,
    now_ms: u64,
    item_of_key: F,
) where
    K: Ord + Clone,
    F: Fn(&K) -> Option<String>,
{
    if map.len() <= cap {
        return;
    }
    let victims: Vec<K> = map
        .keys()
        .filter(|key| {
            let held = item_of_key(key).is_some_and(|item| is_held_exempt(holds, &item, now_ms));
            !held
        })
        .take(map.len().saturating_sub(cap))
        .cloned()
        .collect();
    for key in victims {
        map.remove(&key);
    }
}

/// Existing active run of an item's trace: the newest run already on
/// record, never a newly minted run number. Re-opening a held item and
/// emitting its transition spans attach to this run.
#[must_use]
pub fn existing_run(spans: &[Span]) -> Option<u64> {
    fold(spans).runs.last().copied()
}

fn span_ts(spans: &[Span], now_ms: u64) -> String {
    let now_s = now_ms as f64 / 1000.0;
    let ts = crate::archive::ts_after(spans, now_s);
    crate::lifecycle::iso(Some(ts)).unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

fn base_attrs(hold: &OperatorHold) -> Map<String, Value> {
    let mut attrs = Map::new();
    attrs.insert(
        HOLD_KIND_ATTR.into(),
        Value::String(hold.kind.as_str().into()),
    );
    attrs.insert(SET_AT_MS_ATTR.into(), Value::from(hold.set_at_ms));
    if let Some(exp) = hold.expires_at_ms {
        attrs.insert(EXPIRES_AT_MS_ATTR.into(), Value::from(exp));
    }
    attrs
}

/// The `operator_hold` span mirroring a choice into the item's trace. Its
/// `id` is deterministic on `(item, set_at_ms)`, so retrying the same
/// choice dedups in `TraceStore::append`. `run` is the item's existing
/// run (never a new one).
#[must_use]
pub fn hold_span(
    hold: &OperatorHold,
    spans: &[Span],
    now_ms: u64,
    reason: Option<&str>,
) -> Option<Span> {
    let item = ItemRef::parse(&hold.item).ok()?;
    let ts = span_ts(spans, now_ms);
    let mut attrs = base_attrs(hold);
    let reason = reason.or(hold.reason.as_deref());
    if let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        attrs.insert(
            REASON_ATTR.into(),
            Value::String(reason.chars().take(500).collect()),
        );
    }
    Some(Span::new(
        span_id(
            "operator_hold",
            &format!("set:{}:{}", hold.item, hold.set_at_ms),
        ),
        ts,
        Some(item),
        existing_run(spans),
        Stage::Run,
        HOLD_SPAN_KIND,
        SPAN_SOURCE,
        SPAN_FACTORY,
        attrs,
    ))
}

/// The `hold_cleared` span for an explicit clear/re-open of `cleared`
/// (when one was stored). Attached to the item's existing run; `id` is
/// deterministic on `(item, set_at_ms)` so re-opening twice appends once.
#[must_use]
pub fn hold_cleared_span(
    item: &ItemRef,
    cleared: Option<&OperatorHold>,
    spans: &[Span],
    now_ms: u64,
) -> Span {
    let ts = span_ts(spans, now_ms);
    let seed = match cleared {
        Some(hold) => format!("clear:{}:{}", hold.item, hold.set_at_ms),
        None => format!("clear:item:{item}:{now_ms}"),
    };
    Span::new(
        span_id("operator_hold", &seed),
        ts,
        Some(item.clone()),
        existing_run(spans),
        Stage::Intake,
        HOLD_CLEARED_KIND,
        SPAN_SOURCE,
        SPAN_FACTORY,
        base_attrs_opt(cleared),
    )
}

/// The `snooze_expired` transition span for an expired snooze `hold`.
/// Attached to the item's existing run; deterministic `id` keyed on
/// `(item, set_at_ms)` makes the sweep crash-safe and idempotent.
#[must_use]
pub fn snooze_expired_span(hold: &OperatorHold, spans: &[Span], now_ms: u64) -> Option<Span> {
    let item = ItemRef::parse(&hold.item).ok()?;
    let ts = span_ts(spans, now_ms);
    Some(Span::new(
        span_id(
            "operator_hold",
            &format!("snooze_expired:{}:{}", hold.item, hold.set_at_ms),
        ),
        ts,
        Some(item),
        existing_run(spans),
        Stage::Intake,
        SNOOZE_EXPIRED_KIND,
        SPAN_SOURCE,
        SPAN_FACTORY,
        base_attrs(hold),
    ))
}

fn base_attrs_opt(hold: Option<&OperatorHold>) -> Map<String, Value> {
    hold.map(base_attrs).unwrap_or_default()
}

/// Fold-side state of an `operator_hold` span's attrs.
pub(crate) fn fold_hold_attrs(
    attrs: &Map<String, Value>,
) -> (Option<HoldKind>, Option<u64>, Option<u64>) {
    let kind = attrs
        .get(HOLD_KIND_ATTR)
        .and_then(Value::as_str)
        .and_then(HoldKind::parse);
    let set_at = attrs.get(SET_AT_MS_ATTR).and_then(Value::as_u64);
    let exp = attrs.get(EXPIRES_AT_MS_ATTR).and_then(Value::as_u64);
    (kind, set_at, exp)
}
