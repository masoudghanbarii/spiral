//! spiral_core::stage_action - the stage-action catalog (issue #188).
//!
//! Stage transitions of a work item - `queued`, `building`, `verifying`,
//! `merged`, `released`, `live`, `closed`, `failed`, `parked`, `rolled
//! back`, and `backlog` (the re-open stage, the fold's `seen`) - happen
//! today implicitly: spans the daemon ingests fold into states, but
//! nothing can *ask* for a move under explicit authority. This module is
//! the shared, typed answer: a registry of transition actions both the
//! CLI (`spiral stage …`) and the JSON API's MCP surface serve from one
//! construction, with per-action capability gating, authority validation
//! and the lifecycle semantics the special stages carry.
//!
//! The pieces and their jobs:
//!
//!   - [`TargetStage`] - the stage vocabulary a move names, mapped onto
//!     the fold's [`ItemState`]; the special stages are classified here
//!     once ([`TargetStage::closes_item`], the Done-like stages;
//!     [`TargetStage::reopens_item`], back into Backlog) instead of
//!     sprouting ad-hoc `if` chains along the write path;
//!   - [`Caller`] and [`authorize`] - the authority model: a caller
//!     presenting a run identity may move only the item the run
//!     belongs to, only within its own scope, and a superseded caller
//!     (the item's run set moved past its run - a retry, a fallback)
//!     fails authorization at the attempt, so a stale caller can never
//!     double-advance an item;
//!   - [`StageHooks`] and [`hook_firing`] - the per-stage enter/leave
//!     automation hooks, declared alongside the stage table so
//!     automations are wired in from the start (leaving verifying
//!     checks the release policy; entering parked is recorded) rather
//!     than bolted on;
//!   - [`UpdateFields`] and [`merge_update`] - the update-style fields
//!     of a move, every one `Option` internally so a partially
//!     specified update never clears a flag it did not name (omitted =
//!     keep current value), and [`current_fields`], the folded current
//!     value read back off the item's newest move span;
//!   - [`admission`] - the admission check a move shares with the
//!     queue: the per-item cooldown the intake already applies
//!     (`factory.toml` `[budgets] cooldown_seconds`);
//!   - [`plan`] - the whole decision in one pure function: capability
//!     mode, authority, optimistic from-stage, merge gate, admission -
//!     returning the append recipe the edge applies, in shadow mode as
//!     a record-only decision that the fold ignores;
//!   - [`catalog`] - the catalog itself: the typed action definitions
//!     with input schemas, built once into a static ([`OnceLock`]) and
//!     reused by every request that names it - never reconstructed per
//!     call, the pitfall a hot request path would pay on every
//!     request.
//!
//! The merge gate: raw merge operations stay internal to the store
//! edge - the catalog carries only the guarded [`CATALOG_MERGE`]
//! action, whose plan refuses to merge without a passing verdict (and
//! a live reviewer's approval when the item sits at the human review
//! gate), so no caller can merge around the gate.
//!
//! Like every core module: pure, data in, data out - no I/O, no clock,
//! no spawning (ADR-0001 D2). Tests may rely on [`catalog()`] returning
//! the same static: reuse IS the contract.

use crate::factory::Mode;
use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::{fold, ItemState, ItemView};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

/// The span kind the append recipe emits (issue #188). The kind is open
/// (ADR-0001 D4); the state fold maps it by [`TargetStage`], and a
/// shadow one only ever records the decision.
pub const STAGE_MOVED_KIND: &str = "stage_moved";

/// The `attrs` key carrying a move's target stage spelling.
pub const TO_ATTR: &str = "to";
/// The `attrs` key carrying a move's from-stage spelling (the fold's
/// state at the move, recorded for the audit trail).
pub const FROM_ATTR: &str = "from";
/// The `attrs` key marking a shadow decision: the fold ignores it, the
/// trail keeps it (ADR-0001 D10's shadow semantics for a move).
pub const SHADOW_ATTR: &str = "shadow";
/// The `attrs` key carrying the caller's run.
pub const CALLER_RUN_ATTR: &str = "caller_run";
/// The `attrs` key carrying the caller's reason.
pub const REASON_ATTR: &str = "reason";
/// The `attrs` key carrying the urgent flag an update or move set.
pub const URGENT_ATTR: &str = "urgent";
/// The `attrs` key carrying the request's declared from-stage (the
/// caller's optimistic read, checked against the fold).
pub const EXPECTED_ATTR: &str = "expected";

// ------------------------------------------------------------ stages

/// The catalog's stage vocabulary (issue #188): the moving stages of
/// the fold plus `backlog`, the re-open stage a move back names (the
/// fold's `seen`, `reopened`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetStage {
    /// The re-open stage: a move back into it re-drafts the item (the
    /// fold answers `seen` and re-opens).
    Backlog,
    Queued,
    Building,
    Verifying,
    Merged,
    Released,
    Live,
    Closed,
    Failed,
    Parked,
    RolledBack,
}

impl TargetStage {
    /// Every stage, in catalog order (the API's and CLI's stage list).
    pub const ALL: [TargetStage; 11] = [
        TargetStage::Backlog,
        TargetStage::Queued,
        TargetStage::Building,
        TargetStage::Verifying,
        TargetStage::Merged,
        TargetStage::Released,
        TargetStage::Live,
        TargetStage::Closed,
        TargetStage::Failed,
        TargetStage::Parked,
        TargetStage::RolledBack,
    ];

    /// The lowercase spelling a request names, a span `attrs.to`
    /// carries and the fold reads back.
    pub fn as_str(self) -> &'static str {
        match self {
            TargetStage::Backlog => "backlog",
            TargetStage::Queued => "queued",
            TargetStage::Building => "building",
            TargetStage::Verifying => "verifying",
            TargetStage::Merged => "merged",
            TargetStage::Released => "released",
            TargetStage::Live => "live",
            TargetStage::Closed => "closed",
            TargetStage::Failed => "failed",
            TargetStage::Parked => "parked",
            TargetStage::RolledBack => "rolled_back",
        }
    }

    /// The stage by its spelling; `None` for anything else.
    pub fn parse(text: &str) -> Option<TargetStage> {
        TargetStage::ALL
            .into_iter()
            .find(|stage| stage.as_str() == text)
    }

    /// The fold state the move leaves the item in ([`ItemState::Seen`]
    /// for Backlog, the re-open stage).
    pub fn state(self) -> ItemState {
        match self {
            TargetStage::Backlog => ItemState::Seen,
            TargetStage::Queued => ItemState::Queued,
            TargetStage::Building => ItemState::Building,
            TargetStage::Verifying => ItemState::Verifying,
            TargetStage::Merged => ItemState::Merged,
            TargetStage::Released => ItemState::Released,
            TargetStage::Live => ItemState::Live,
            TargetStage::Closed => ItemState::Closed,
            TargetStage::Failed => ItemState::Failed,
            TargetStage::Parked => ItemState::Parked,
            TargetStage::RolledBack => ItemState::RolledBack,
        }
    }

    /// Is this one of the Done-like, closing stages (issue #188's
    /// special lifecycle handling)? A move into one closes the item:
    /// the fold answers [`ItemState::Closed`] for `closed`, and nothing
    /// later reopens it short of an explicit re-open. `closed` - the
    /// only closing stage the catalog names; `merged`/`released`/`live`
    /// are progression, not closure (their items stay open for the
    /// release-and-watch loop), `failed`/`parked`/`rolled_back` hold
    /// for another decision.
    pub fn closes_item(self) -> bool {
        matches!(self, TargetStage::Closed)
    }

    /// Is this a re-open stage (issue #188's Backlog handling)? A move
    /// into one re-drafts the item: the fold answers `seen` and the
    /// item's `reopened` flag turns on, so the board shows the
    /// re-draft and the intake may queue it again.
    pub fn reopens_item(self) -> bool {
        matches!(self, TargetStage::Backlog)
    }
}

/// The [`TargetStage`] a fold reader parses out of a span's `attrs`:
/// the `to` spelling, missing or unreadable spellings skipped (the
/// fold never guesses). The bool answers `reopened` - the re-open
/// stage's fold side effect.
pub fn fold_target(attrs: &Map<String, Value>) -> Option<(TargetStage, bool)> {
    let to = attrs.get(TO_ATTR).and_then(Value::as_str)?;
    let stage = TargetStage::parse(to)?;
    Some((stage, stage.reopens_item()))
}

// ------------------------------------------------------------ stages: the move's span stage

/// The pipeline [`Stage`] a move span carries: the stage of the
/// pipeline work closest to the target, so stage-scoped views
/// (`stage_history`, the trigger engine's indexes) read moves in place.
pub fn pipeline_stage(to: TargetStage) -> Stage {
    match to {
        TargetStage::Backlog | TargetStage::Queued => Stage::Intake,
        TargetStage::Building => Stage::Build,
        TargetStage::Verifying => Stage::Verify,
        TargetStage::Merged => Stage::Merge,
        TargetStage::Released => Stage::Release,
        TargetStage::Live => Stage::Deploy,
        TargetStage::Closed | TargetStage::Failed | TargetStage::RolledBack => Stage::Run,
        TargetStage::Parked => Stage::Run,
    }
}

// ------------------------------------------------------------ caller and authority

/// The caller presenting itself: the run identity it acts for and the
/// move scopes it carries (`move:owner/repo`, `move:*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// The run identity the caller acts for, the item's run numbers the
    /// fold tracks (the item's `runs` list, first-appearance order).
    pub run: u64,
    /// The move scopes: `move:<owner/repo>` entries or `move:*`.
    pub scopes: Vec<String>,
}

/// Why a caller may not move the item right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorityRefusal {
    /// The caller's run is not the item's newest: something superseded
    /// it (a retry, a fallback, a newer attempt), the older caller's
    /// authority is revoked and the item may not be double-advanced.
    StaleRun { current_run: u64, caller_run: u64 },
    /// The caller's run is unknown to the item entirely.
    UnknownRun { caller_run: u64 },
    /// The item has no run at all, so run-based authority has nothing
    /// to answer against.
    NoRun,
    /// No scope the caller carries covers the item's repository.
    OutOfScope { item: String },
}

impl AuthorityRefusal {
    /// The API/CLI reason spelling.
    pub fn code(&self) -> &'static str {
        match self {
            AuthorityRefusal::StaleRun { .. } => "stale_run",
            AuthorityRefusal::UnknownRun { .. } => "unknown_run",
            AuthorityRefusal::NoRun => "no_run",
            AuthorityRefusal::OutOfScope { .. } => "scope",
        }
    }
}

/// The item run a caller may act for: the item's newest run - the
/// active run (the authority question is never history-wide, it is the
/// run the item is on right now).
pub fn active_run(view: &ItemView) -> Option<u64> {
    view.runs.last().copied()
}

/// The authority verdict of one caller against one item's fold: the
/// active-run identity and the scope cover. `Ok(())` moves;
/// every refusal is typed, and a superseded caller is refused before
/// any state is considered - the stale caller can never double-advance
/// (issue #188's authority model).
pub fn authorize(item: &ItemRef, view: &ItemView, caller: &Caller) -> Result<(), AuthorityRefusal> {
    authorize_scoped(item, view, caller.run, &caller.scopes)
}

/// [`authorize`] with the scopes taken separately (the JSON API's
/// credential carries the scopes, the run rides the request body).
pub fn authorize_scoped(
    item: &ItemRef,
    view: &ItemView,
    run: u64,
    scopes: &[String],
) -> Result<(), AuthorityRefusal> {
    let active = active_run(view).ok_or(AuthorityRefusal::NoRun)?;
    if active != run {
        if view.runs.contains(&run) {
            return Err(AuthorityRefusal::StaleRun {
                current_run: active,
                caller_run: run,
            });
        }
        return Err(AuthorityRefusal::UnknownRun { caller_run: run });
    }
    let covered = scopes
        .iter()
        .any(|scope| scope == "move:*" || scope == &format!("move:{}/{}", item.owner, item.repo));
    if !covered {
        return Err(AuthorityRefusal::OutOfScope {
            item: item.to_string(),
        });
    }
    Ok(())
}

// ------------------------------------------------------------ stage hooks

/// One declared automation hook: its name and whether it fires on
/// entering or on leaving a stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookFire {
    pub name: &'static str,
    pub leave: bool,
}

/// The enter/leave automation hooks declared with the stage table
/// (issue #188, handoff step 1): each stage names what fires around it
/// so the automations are wired in from the start. The catalog's hook
/// list is the *declaration*; its firing is the trigger event the move
/// span becomes - the store pass evaluates the declared-automation
/// rules keyed on the move (see `trigger_engine::EventKind`).
pub fn stage_hooks(to: TargetStage) -> &'static [&'static str] {
    match to {
        TargetStage::Backlog => &["reopen_item"],
        TargetStage::Queued => &["queue_admit"],
        TargetStage::Building => &["builder_started"],
        TargetStage::Verifying => &["verify_requested"],
        TargetStage::Merged => &["merge_recorded"],
        TargetStage::Released => &["release_watch"],
        TargetStage::Live => &["health_probe"],
        TargetStage::Closed => &["close_item"],
        TargetStage::Failed => &["failure_signature"],
        TargetStage::Parked => &["park_emit"],
        TargetStage::RolledBack => &["rollback_watch"],
    }
}

/// What one move fires, in order: the hooks of the stage left (the
/// fold's spellings of the current state, when the state names a
/// stage), then the hooks of the stage entered. Leaving verifying
/// triggers the release policy check (`verify_requested`'s leave
/// partner); entering parked emits the parked span hook. An unknown or
/// non-stage current state fires no leave hooks.
pub fn hook_firing(to: TargetStage, current: Option<ItemState>) -> Vec<HookFire> {
    let mut firing = Vec::new();
    if let Some(state) = current {
        let from = TargetStage::ALL
            .into_iter()
            .find(|stage| stage.state() == state);
        if let Some(from) = from {
            if from != to {
                for name in stage_hooks(from) {
                    firing.push(HookFire { name, leave: true });
                }
            }
        }
    }
    for name in stage_hooks(to) {
        firing.push(HookFire { name, leave: false });
    }
    firing
}

// ------------------------------------------------------------ update fields (option-typed)

/// The update-style fields a move (or a no-move update - moving to the
/// current stage) may carry. Every field is `Option` internally: an
/// omitted field means *keep the current value*, never *clear*
/// (issue #188's zero-value pitfall - a partially specified update
/// never wipes what it did not name).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateFields {
    /// The urgent flag. `None` = unchanged.
    pub urgent: Option<bool>,
    /// The human-readable reason, recorded on the move span. `None` =
    /// unchanged.
    pub reason: Option<String>,
}

/// [`UpdateFields::urgent`] with the current value folded in: the
/// effective flag after the update.
pub fn resolve_urgent(current: bool, update: &UpdateFields) -> bool {
    update.urgent.unwrap_or(current)
}

/// [`UpdateFields::reason`] with the current value folded in.
pub fn resolve_reason(current: Option<&str>, update: &UpdateFields) -> Option<String> {
    match &update.reason {
        Some(reason) => Some(reason.clone()),
        None => current.map(str::to_string),
    }
}

/// The update-style fields an item currently carries, read back off
/// its newest `stage_moved` span's attrs (the flags live there, on the
/// span - the store is append-only, so the newest move speaks).
pub fn current_fields(spans: &[Span]) -> UpdateFields {
    for span in spans.iter().rev() {
        if span.kind == STAGE_MOVED_KIND {
            return UpdateFields {
                urgent: Some(
                    span.attrs
                        .get(URGENT_ATTR)
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
                reason: span
                    .attrs
                    .get(REASON_ATTR)
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
        }
    }
    UpdateFields::default()
}

// ------------------------------------------------------------ admission

/// Why admission refused the move (the per-item admission the queue
/// already applies - cooldown and the cap state, issue #188's reuse of
/// the admission point).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionRefusal {
    /// The item moved too recently: its cooldown is still running.
    CooldownActive { remaining_s: u64 },
    /// The budget check says the run's spend is exhausted.
    BudgetExhausted { reason: &'static str },
}

/// The per-item cooldown the `[budgets] cooldown_seconds` applies to
/// stage moves: a move at `last_move_ts` (its span's `ts` keyable) may
/// move again only after the cooldown. Pure - `now_s` goes in. No
/// prior move never refuses.
pub fn admission(
    last_move_ts: Option<&str>,
    now_s: f64,
    cooldown_seconds: u64,
) -> Result<(), AdmissionRefusal> {
    let Some(last_s) = last_move_ts.and_then(ts_epoch_s) else {
        return Ok(());
    };
    let delta = now_s - last_s;
    if delta < 0.0 {
        // A last move stamped in the caller's future: treat as at-most-now.
        return Ok(());
    }
    if delta < cooldown_seconds as f64 {
        return Err(AdmissionRefusal::CooldownActive {
            remaining_s: (cooldown_seconds as f64 - delta).ceil() as u64,
        });
    }
    Ok(())
}

/// An RFC 3339 UTC timestamp in epoch seconds - the span's `ts_key`
/// civil key folded to a comparable number (monotonic; leap-seconds
/// ignored, the house convention).
pub fn ts_epoch_s(ts: &str) -> Option<f64> {
    let key = crate::span::ts_key(ts)?;
    let days = days_from_civil(key.0 as i64, key.1 as u32, key.2 as u32);
    let seconds_of_day = key.3 as f64 * 3600.0 + key.4 as f64 * 60.0 + key.5 as f64;
    Some((days * 86400) as f64 + seconds_of_day)
}

/// Civil-calendar days from 1970-01-01 to y/m/d (Howard Hinnant's
/// algorithm; monotonic across years, leap-correct).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

// ------------------------------------------------------------ the plan

/// A move request: the typed input the catalog names (issue #188's
/// `target item, from-stage, to-stage, reason`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveRequest {
    pub item: ItemRef,
    /// The target stage (the `to`).
    pub to: TargetStage,
    /// The caller's optimistic `from` - when present, it must match the
    /// fold, otherwise the item moved under the caller.
    pub expected_from: Option<TargetStage>,
    /// The caller's reason (recorded, never gating).
    pub reason: Option<String>,
    /// The update-style fields of the request (omitted = keep).
    pub fields: UpdateFields,
}

/// Why the plan refuses the move, with the API spellings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The item is already on the same stage and the request carries no
    /// field/reason to update - a no-op move is refused.
    SameStage { state: ItemState },
    /// The caller's optimistic from-stage names a different state - the
    /// item moved under the caller; re-read before moving again.
    FromStageChanged { actual: Option<String> },
    /// The capability mode is off: the action is not callable at
    /// all (ADR-0001 D10), whatever else the request says.
    ModeOff,
    /// The stage spelling is unknown (an open vocabulary, but the move
    /// target is the catalog's stage table).
    UnknownStage { text: String },
    /// The caller is not authorized - see [`AuthorityRefusal`].
    Authority(AuthorityRefusal),
    /// The guarded merge's gate holds: no passing verdict (or no live
    /// approval at the review gate), so no merge.
    MergeGateHolds { reason: String },
    /// Admission refused.
    Admission(AdmissionRefusal),
}

impl Refusal {
    /// The API/CLI `reason` spelling.
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::SameStage { .. } => "same_stage",
            Refusal::FromStageChanged { .. } => "from_changed",
            Refusal::ModeOff => "mode_off",
            Refusal::UnknownStage { .. } => "unknown_stage",
            // The authority refusals spell themselves (stale_run,
            // unknown_run, no_run, scope): typed all the way out.
            Refusal::Authority(refusal) => refusal.code(),
            Refusal::MergeGateHolds { .. } => "merge_gate",
            Refusal::Admission(_) => "admission",
        }
    }
}

/// The plan's appendix - what the edge appends when accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The span id prefix seed (the edge derives the span id from it,
    /// deduping repeats by nature).
    pub id_seed: String,
    pub to: TargetStage,
    pub attrs: Map<String, Value>,
    /// A shadow decision: the span records, the fold ignores (no
    /// effect), ADR-0001 D10.
    pub shadow: bool,
}

/// The whole move decision in one pure function (issue #188's handoff
/// step 2, the edge calls exactly this): authority → capability mode →
/// optimistic from → guarded-merge gate → admission; the return value
/// is the append recipe. The scopes the caller presents arrive
/// separately (`spans` are the item's read spans, `run` the caller's
/// run identity).
pub fn plan(
    spans: &[Span],
    run: u64,
    scopes: &[String],
    request: &MoveRequest,
    capability: Mode,
    now_s: f64,
    cooldown_seconds: u64,
) -> Result<Plan, Refusal> {
    // Capability mode first: an off mode is not callable at all, even
    // to bad requests - the refusal reveals nothing else.
    if capability == Mode::Off {
        return Err(Refusal::ModeOff);
    }
    let view: ItemView = fold(spans);
    // The merge gate (issue #188, handoff step 3): only the catalog's
    // guarded merge path may merge; it requires a passing verdict, and
    // a live reviewer's approval at the review gate. There is no raw
    // merge on the catalog: a caller cannot bypass the gate.
    if request.to == TargetStage::Merged && !gate_allows_merge(&view) {
        return Err(Refusal::MergeGateHolds {
            reason: "a stage move to merged requires a passing verdict (and a live approval at the review gate)".into(),
        });
    }
    // Authority (issue #188, handoff step 2): active-run identity and
    // scope cover; superseded callers are out before anything else.
    authorize_scoped(&request.item, &view, run, scopes).map_err(Refusal::Authority)?;
    // The optimistic from-stage: a stale expectation is refused.
    if let Some(expected) = request.expected_from {
        if Some(expected.state()) != view.state {
            return Err(Refusal::FromStageChanged {
                actual: view.state.map(state_spelling),
            });
        }
    }
    // The same-stage no-op gate reads the whole update: the request's
    // top-level reason is its explicit named reason (recorded, never
    // gating) - it folds into the fields, so a reason-carrying move is
    // a real change and a bare move of the same stage is not.
    let update = UpdateFields {
        urgent: request.fields.urgent,
        reason: request
            .reason
            .clone()
            .or_else(|| request.fields.reason.clone()),
    };
    if Some(request.to.state()) == view.state && update.urgent.is_none() && update.reason.is_none()
    {
        return Err(Refusal::SameStage {
            state: view.state.unwrap_or(ItemState::Seen),
        });
    }
    // Admission (issue #188, handoff step 2): the per-item cooldown.
    let last_move = spans
        .iter()
        .filter(|span| span.kind == STAGE_MOVED_KIND)
        .map(|span| span.ts.clone())
        .next_back();
    admission(last_move.as_deref(), now_s, cooldown_seconds).map_err(Refusal::Admission)?;
    // The append recipe: the fold's attrs, the carried-forward fields
    // (omitted = keep), never a second span - single-span atomicity.
    let effective_urgent = resolve_urgent(current_fields(spans).urgent.unwrap_or(false), &update);
    let effective_reason = resolve_reason(current_fields(spans).reason.as_deref(), &update);
    let mut attrs = Map::new();
    attrs.insert(TO_ATTR.into(), json!(request.to.as_str()));
    if let Some(state) = view.state {
        attrs.insert(FROM_ATTR.into(), json!(state_spelling(state)));
    }
    attrs.insert(CALLER_RUN_ATTR.into(), json!(run));
    attrs.insert(URGENT_ATTR.into(), json!(effective_urgent));
    if let Some(reason) = effective_reason {
        attrs.insert(REASON_ATTR.into(), json!(reason));
    }
    let shadow = capability == Mode::Shadow;
    if shadow {
        attrs.insert(SHADOW_ATTR.into(), json!(true));
    }
    Ok(Plan {
        id_seed: format!("stage:{}:{}:{}", request.item, request.to.as_str(), now_s),
        to: request.to,
        attrs,
        shadow,
    })
}

/// The guarded merge gate's verdict: a passing verdict is the floor;
/// an item at the human review gate additionally needs a live
/// reviewer's approval on file (the fold's reviewer/token pair, set by
/// the review spans alone - issue #129's source-stamped kinds).
pub fn gate_allows_merge(view: &ItemView) -> bool {
    if view.verdict != Some(crate::verify::Overall::Pass) {
        return false;
    }
    if view.state == Some(ItemState::ReviewPending) {
        // A review-gated item may merge only when an approval of the
        // current round is on file - the merge path the review module
        // owns. The fold keeps the reviewer/token of the newest review
        // span; their presence is the approval's evidence here.
        return view.reviewer.is_some() && view.review_token.is_some();
    }
    true
}

/// The fold state's lowercase spelling for the attrs and refusals.
pub fn state_spelling(state: ItemState) -> String {
    match state {
        ItemState::Seen => "seen".into(),
        ItemState::Queued => "queued".into(),
        ItemState::Planning => "planning".into(),
        ItemState::Building => "building".into(),
        ItemState::Verifying => "verifying".into(),
        ItemState::ReviewPending => "review_pending".into(),
        ItemState::AwaitingApproval => "awaiting_approval".into(),
        ItemState::Merged => "merged".into(),
        ItemState::Released => "released".into(),
        ItemState::Live => "live".into(),
        ItemState::Closed => "closed".into(),
        ItemState::Answered => "answered".into(),
        ItemState::Failed => "failed".into(),
        ItemState::Parked => "parked".into(),
        ItemState::RolledBack => "rolled_back".into(),
        ItemState::Cancelled => "cancelled".into(),
        ItemState::Interrupted => "interrupted".into(),
        ItemState::Partial => "partial".into(),
        ItemState::AwaitingInput => "awaiting_input".into(),
        ItemState::Archived => "archived".into(),
        ItemState::Stopped => "stopped".into(),
        ItemState::Resuming => "resuming".into(),
        ItemState::Continued => "continued".into(),
        ItemState::Blocked => "blocked".into(),
    }
}

/// The fold state by its spelling - the parse the trigger event and
/// the request's `expected` use.
pub fn state_parse(text: &str) -> Option<ItemState> {
    Some(match text {
        "seen" => ItemState::Seen,
        "queued" => ItemState::Queued,
        "planning" => ItemState::Planning,
        "building" => ItemState::Building,
        "verifying" => ItemState::Verifying,
        "review_pending" => ItemState::ReviewPending,
        "awaiting_approval" | "awaiting-approval" => ItemState::AwaitingApproval,
        "merged" => ItemState::Merged,
        "released" => ItemState::Released,
        "live" => ItemState::Live,
        "closed" => ItemState::Closed,
        "answered" => ItemState::Answered,
        "failed" => ItemState::Failed,
        "parked" => ItemState::Parked,
        "rolled_back" => ItemState::RolledBack,
        "cancelled" => ItemState::Cancelled,
        "interrupted" => ItemState::Interrupted,
        "partial" => ItemState::Partial,
        "archived" => ItemState::Archived,
        "stopped" => ItemState::Stopped,
        "resuming" => ItemState::Resuming,
        "continued" => ItemState::Continued,
        "blocked" => ItemState::Blocked,
        _ => return None,
    })
}

/// The plan's appendix carried to the span builder (issue #188): the
/// whole span the edge appends on acceptance - one span carrying the
/// item (the move is the item's record), atomic, never a partial
/// sequence.
pub fn span_of(plan: &Plan, item: &ItemRef, run: u64, factory: &str, ts: String) -> Span {
    Span::new(
        span_id("spiral", &format!("{}:{}", plan.id_seed, ts)),
        ts,
        Some(item.clone()),
        Some(run),
        pipeline_stage(plan.to),
        STAGE_MOVED_KIND,
        "spiral",
        factory,
        plan.attrs.clone(),
    )
}

// ------------------------------------------------------------ catalog

/// One catalog action: name, description and its typed input schema
/// (issue #188, handoff step 2: the MCP tool list and the CLI verbs
/// are generated from these, one construction, both callers).
#[derive(Debug, PartialEq)]
pub struct ActionDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

/// The catalog: the typed registry of callable stage actions - and of
/// nothing else. The raw merge operation is deliberately absent: raw
/// merging stays internal to the store edge, never callable through
/// the catalog, the MCP tools, or the CLI.
#[derive(Debug, PartialEq)]
pub struct Catalog {
    pub actions: Vec<ActionDef>,
}

/// The raw-merge name - a negative test asserts the catalog (and thus
/// the MCP and CLI surfaces generated from it) does NOT carry it.
pub const RAW_MERGE_NAME: &str = "raw_merge";

fn build_catalog() -> Catalog {
    Catalog {
        actions: vec![
            ActionDef {
                name: "stage_move",
                description:
                    "Move a work item between stages, with authority and lifecycle checks.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "item": {"type": "string", "description": "owner/repo#issue"},
                        "to": {"type": "string", "enum": stage_spellings()},
                        "from": {"type": "string", "description": "the caller's optimistic read of the current stage"},
                        "reason": {"type": "string"},
                        "urgent": {"type": "boolean"},
                        "run": {"type": "integer", "description": "the caller's run identity"}
                    },
                    "required": ["item", "to", "run"]
                }),
            },
            ActionDef {
                name: CATALOG_MERGE,
                description:
                    "Merge a work item's pull request - the guarded merge: a passing verdict and, at the review gate, a live approval are required.",
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "item": {"type": "string", "description": "owner/repo#issue"},
                        "run": {"type": "integer", "description": "the caller's run identity"}
                    },
                    "required": ["item", "run"]
                }),
            },
        ],
    }
}

/// The `to` spellings of the schema's enum, in catalog order.
pub fn stage_spellings() -> [&'static str; 11] {
    [
        "backlog",
        "queued",
        "building",
        "verifying",
        "merged",
        "released",
        "live",
        "closed",
        "failed",
        "parked",
        "rolled_back",
    ]
}

/// The guarded merge action's catalog name (issue #188, handoff step
/// 3): the only merge-flavored action in the catalog.
pub const CATALOG_MERGE: &str = "merge";

/// The catalog by its static reference: built once per process, then
/// reused - a hot request path never rebuilds it (issue #188 pitfall;
/// the regression test asserts the pointer is stable).
pub fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(build_catalog)
}

/// The catalog by name: the tool an MCP call names, and `None` for a
/// name the catalog never carried (the raw merge among them).
pub fn catalog_action(name: &str) -> Option<&'static ActionDef> {
    catalog().actions.iter().find(|action| action.name == name)
}
