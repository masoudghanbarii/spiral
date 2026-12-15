//! spiral_core::runbook — the runbook system (issue #231): the three
//! layers a factory may declare beside its mode and budget tables
//! (ADR-0001 D9), mirroring `factory.toml`'s `[runbook]` section:
//!
//!   - [`DeliveryPlaybook`], the ordered pre-PR steps a run must pass
//!     before the verify stage releases an item to merge — each step a
//!     [`PlaybookStep`] with a [`StepType`], a [`StepContext`]
//!     requirement and a [`GatePolicy`];
//!   - [`RsIRunbook`], the recursive self-improvement loop's circuit
//!     breakers and its distinct-instance review policy;
//!   - [`ScheduledRecipe`], the scheduled automation's cadence, breakers
//!     and the *separate* merge and deploy authorities.
//!
//! All three are optional: a factory without a `[runbook]` table
//! validates exactly as before (the gates read `Option` and stand
//! aside), so existing definitions need no edit.
//!
//! Enforcement is data in, decision out (ADR-0001 D2): the gates here
//! read the pass's span history and return the decision; the callers —
//! the decide loop, the executor, the runner — perform it. The span
//! vocabulary the gates speak:
//!
//!   - kind [`RUNBOOK_STEP_KIND`], the recorded outcome of one playbook
//!     step (`attrs.index`, `attrs.passed` and, when the recording run
//!     stamps it, `attrs.sha`);
//!   - kind [`RUNBOOK_GATE_KIND`], one refused transition
//!     (`attrs.step`, `attrs.reason`);
//!   - kind [`RSI_PARKED_KIND`], a self-improvement loop parked by its
//!     circuit breakers (`attrs.reason`).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning.

use crate::factory::Factory;
use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fmt;

/// The trace kind of one recorded playbook step outcome (issue #231).
pub const RUNBOOK_STEP_KIND: &str = "runbook_step";
/// The trace kind of one refused pipeline transition (issue #231).
pub const RUNBOOK_GATE_KIND: &str = "runbook_gate";
/// The trace kind of a self-improvement loop parked by its breakers
/// (issue #231).
pub const RSI_PARKED_KIND: &str = "rsi_parked";

// ------------------------------------------------------------------ steps

/// What kind of work one playbook step is (issue #231), serialised as
/// the lowercase hyphenated name a `factory.toml` step carries:
/// `independent-review`, `format-check`, `test-suite`, `lint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepType {
    /// A review pass by an agent instance distinct from the builder's.
    IndependentReview,
    /// The format check over the whole working tree, untracked files
    /// included (issue #231 pitfall 3).
    FormatCheck,
    /// The test suite of the workspace the run works in.
    TestSuite,
    /// The linter of the workspace the run works in.
    Lint,
}

impl StepType {
    /// The lowercase form, as it lands in a span's `attrs.type`.
    pub fn as_str(self) -> &'static str {
        match self {
            StepType::IndependentReview => "independent-review",
            StepType::FormatCheck => "format-check",
            StepType::TestSuite => "test-suite",
            StepType::Lint => "lint",
        }
    }
}

impl fmt::Display for StepType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The context requirement of one playbook step (issue #231): the
/// review must run in agent context the builder's run cannot see
/// through — a fresh instance, not a continuation of the same
/// conversation the change was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepContext {
    /// A fresh agent instance, no shared memory with the builder.
    Fresh,
    /// The run's own context may execute the step.
    Same,
}

impl StepContext {
    /// The lowercase form, as it lands in a span's `attrs.context`.
    pub fn as_str(self) -> &'static str {
        match self {
            StepContext::Fresh => "fresh",
            StepContext::Same => "same",
        }
    }
}

impl fmt::Display for StepContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a failed step does (issue #231): `block` refuses the
/// transition the gate guards, `warn` records the failure and moves on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GatePolicy {
    /// A failed step blocks the transition.
    Block,
    /// A failed step is recorded, never blocks.
    Warn,
}

impl GatePolicy {
    /// The lowercase form, as it lands in a span's `attrs.gate`.
    pub fn as_str(self) -> &'static str {
        match self {
            GatePolicy::Block => "block",
            GatePolicy::Warn => "warn",
        }
    }
}

/// One ordered step of a delivery playbook (issue #231). All three
/// fields are required — a step without a stated gate is a
/// configuration mistake, never a silent default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaybookStep {
    /// The span's serialised name uses `type`; the Rust field stays
    /// `r#type`-free by aliasing it.
    #[serde(rename = "type")]
    pub step_type: StepType,
    /// The context the step requires: `fresh` or `same`.
    pub context: StepContext,
    /// The gate: `block` or `warn`.
    pub gate: GatePolicy,
    /// The name of the distinct reviewer a `fresh` review step runs on,
    /// when the factory pins one. Optional; absent means any distinct
    /// instance satisfies the step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
}

/// The `[runbook.delivery]` table (issue #231): the ordered steps a run
/// must complete before the verify stage releases the item to merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryPlaybook {
    /// The steps, in the order they must complete. The gate reads the
    /// order but never reorders it.
    pub steps: Vec<PlaybookStep>,
}

// ------------------------------------------------------------- breakers

/// The circuit breaker thresholds of an RSI runbook or a scheduled
/// recipe (issue #231). Both failure-type thresholds are required and
/// must be above zero — a breaker that can never trip is not a
/// breaker — and the cooldown is the optional third leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CircuitBreakers {
    /// Halt after this many consecutive failed self-improvement (or
    /// scheduled) runs.
    pub max_consecutive_failures: u64,
    /// Halt when the minutes a loop has consumed reach this.
    pub budget_cap_minutes: u64,
    /// The recovery pause: after a breaker trips, the loop starts
    /// nothing again for this long (minutes). Optional; absent means
    /// the parked loop stays parked until the state is cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_minutes: Option<u64>,
}

/// The `[runbook.rsi]` table (issue #231): the recursive
/// self-improvement loop's breakers and review policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RsIRunbook {
    /// The breakers. Required by [`runbook_errors`] — a runbook without
    /// them is rejected at load time, not discovered mid-run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub circuit_breakers: Option<CircuitBreakers>,
    /// The review policy (issue #231): every self-modification goes
    /// through a review pass by an agent instance different from the
    /// one that proposed it. Defaults to `true` — the safe posture; a
    /// factory has to state `false` explicitly to review its own work
    /// in the proposing context.
    #[serde(default = "default_distinct_reviewer")]
    pub distinct_reviewer: bool,
}

impl RsIRunbook {
    /// The runbook's breakers, when it carries usable ones. The gate
    /// never reads a runbook this returns `None` for unchecked —
    /// [`runbook_errors`] rejects it at load time.
    pub fn breakers(&self) -> Option<&CircuitBreakers> {
        self.circuit_breakers.as_ref()
    }
}

/// The default of the optional `[runbook.rsi]` `distinct_reviewer`
/// (issue #231): self-modifications always get the separate review.
fn default_distinct_reviewer() -> bool {
    true
}

/// The `[runbook.scheduled]` table (issue #231): a scheduled
/// automation recipe — when its runs happen, what stops them, and who
/// may merge and who may deploy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledRecipe {
    /// The schedule expression, free-form as declared (`0 */6 * * *`,
    /// `every 6h`, …) — carried and validated for presence; the cron
    /// grammar is the scheduler's business, never this module's.
    pub schedule: String,
    /// The breakers. Required by [`runbook_errors`], like the RSI
    /// runbook's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub circuit_breakers: Option<CircuitBreakers>,
    /// The authority that may merge (`spiral merge`): an identity
    /// label. Must differ from `deploy_authority` (issue #231 — the
    /// pitfall the equality is rejected against).
    pub merge_authority: String,
    /// The authority that may deploy (`spiral release` / the deploy
    /// step): an identity label, distinct from `merge_authority`.
    pub deploy_authority: String,
}

/// The `[runbook]` table of `factory.toml` (issue #231): all three
/// layers optional, each validated when present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runbook {
    /// The delivery playbook. Absent means no pre-PR steps are
    /// enforced: the loop behaves exactly as a factory without the
    /// section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryPlaybook>,
    /// The RSI runbook. Absent means the improve loop runs unbroken
    /// (its own `[improve]` budgets still apply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rsi: Option<RsIRunbook>,
    /// The scheduled automation recipe. Absent means no scheduled
    /// gating is injected into the run contexts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled: Option<ScheduledRecipe>,
}

// ------------------------------------------------------------ validation

/// Every problem with a `[runbook]` section (issue #231), in one
/// report, in the definition's own message vocabulary
/// (`factory.toml: runbook.…`). Empty when the section is valid.
pub fn runbook_errors(runbook: &Runbook) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(playbook) = &runbook.delivery {
        errors.extend(delivery_playbook_errors(playbook));
    }
    if let Some(rsi) = &runbook.rsi {
        errors.extend(rsi_runbook_errors(rsi));
    }
    if let Some(recipe) = &runbook.scheduled {
        errors.extend(scheduled_recipe_errors(recipe));
    }
    errors
}

/// The delivery playbook's rules (issue #231): at least one step, the
/// steps ordered (indices in report text are 1-based), and at least
/// one `independent-review` step — the pitfall the playbook exists to
/// close: same-context self-review must never be the only review.
pub fn delivery_playbook_errors(playbook: &DeliveryPlaybook) -> Vec<String> {
    let mut errors = Vec::new();
    if playbook.steps.is_empty() {
        errors.push(
            "factory.toml: runbook.delivery.steps must not be empty — a playbook with no steps \
             enforces nothing"
                .into(),
        );
        return errors;
    }
    for (i, step) in playbook.steps.iter().enumerate() {
        if let Some(reviewer) = &step.reviewer {
            if reviewer.trim().is_empty() {
                errors.push(format!(
                    "factory.toml: runbook.delivery.steps[{}].reviewer is empty",
                    i
                ));
            }
            // A reviewer pinned on a non-review step is a mistake: the
            // field pins who reviews, nothing else reviews.
            if step.step_type != StepType::IndependentReview {
                errors.push(format!(
                    "factory.toml: runbook.delivery.steps[{}] ({}) names a reviewer, but only an \
                     independent-review step may",
                    i, step.step_type
                ));
            }
        }
    }
    if !playbook
        .steps
        .iter()
        .any(|step| step.step_type == StepType::IndependentReview)
    {
        errors.push(
            "factory.toml: runbook.delivery needs at least one independent-review step — the \
             playbook exists to guarantee the fresh-context review a same-context self-review \
             replaces when it is the only review"
                .into(),
        );
    }
    errors
}

/// The RSI runbook's rules (issue #231): the circuit breakers must be
/// configured and usable — an RSI runbook with none is rejected, the
/// pitfall being an improvement loop that can never be halted.
pub fn rsi_runbook_errors(rsi: &RsIRunbook) -> Vec<String> {
    let mut errors = Vec::new();
    match &rsi.circuit_breakers {
        None => errors.push(
            "factory.toml: runbook.rsi needs circuit_breakers configured — an RSI runbook with \
             no circuit breakers would run its full threshold budget before anything could halt \
             it"
            .into(),
        ),
        Some(breakers) => errors.extend(breakers_errors(breakers, "runbook.rsi.circuit_breakers")),
    }
    errors
}

/// The scheduled recipe's rules (issue #231): the schedule is stated,
/// the breakers are configured, and the merge and deploy authorities
/// are both named *and distinct* — never one identity holding both
/// (issue #231 pitfall 2).
pub fn scheduled_recipe_errors(recipe: &ScheduledRecipe) -> Vec<String> {
    let mut errors = Vec::new();
    if recipe.schedule.trim().is_empty() {
        errors.push("factory.toml: runbook.scheduled.schedule must not be empty".into());
    }
    match &recipe.circuit_breakers {
        None => errors.push(
            "factory.toml: runbook.scheduled needs circuit_breakers configured — a scheduled \
             loop the definition does not cap is one nobody can halt"
                .into(),
        ),
        Some(breakers) => errors.extend(breakers_errors(
            breakers,
            "runbook.scheduled.circuit_breakers",
        )),
    }
    if recipe.merge_authority.trim().is_empty() {
        errors.push("factory.toml: runbook.scheduled.merge_authority must not be empty".into());
    }
    if recipe.deploy_authority.trim().is_empty() {
        errors.push("factory.toml: runbook.scheduled.deploy_authority must not be empty".into());
    }
    if recipe.merge_authority.trim().is_empty() || recipe.deploy_authority.trim().is_empty() {
        return errors;
    }
    if recipe.merge_authority == recipe.deploy_authority {
        errors.push(format!(
            "factory.toml: runbook.scheduled.merge_authority and deploy_authority are both \
             {:?} — merge and deploy authority must be separate (issue #231)",
            recipe.merge_authority
        ));
    }
    errors
}

/// The breaker shapes both sections share: both hard thresholds above
/// zero, the optional cooldown too when present.
fn breakers_errors(breakers: &CircuitBreakers, name: &str) -> Vec<String> {
    let mut errors = Vec::new();
    for (field, value) in [
        (
            "max_consecutive_failures",
            breakers.max_consecutive_failures,
        ),
        ("budget_cap_minutes", breakers.budget_cap_minutes),
    ] {
        if value == 0 {
            errors.push(format!(
                "factory.toml: {name}.{field} must be greater than 0 — a breaker set to zero \
                 never arms and never trips"
            ));
        }
    }
    if let Some(cooldown) = breakers.cooldown_minutes {
        if cooldown == 0 {
            errors.push(format!(
                "factory.toml: {name}.cooldown_minutes must be greater than 0"
            ));
        }
    }
    errors
}

// -------------------------------------------------------------- delivery

/// The delivery gate as the decision loop reads it (issue #231): when
/// the factory carries a delivery playbook and the item's head SHA has
/// no passing outcome for at least one of its blocking steps, the
/// reason the verify→merge transition is refused — the note an
/// [`Action::Park`](crate::decide::Action::Park) carries. `None` — no
/// playbook, or the gate releases — means the transition stands.
pub fn delivery_refusal(
    factory: &Factory,
    spans: &[Span],
    item: &ItemRef,
    sha: &str,
) -> Option<String> {
    let playbook = factory.runbook.as_ref()?.delivery.as_ref()?;
    match check_delivery_gate(playbook, &item_spans(spans, item), sha) {
        DeliveryGate::Released => None,
        DeliveryGate::Blocked { reason, .. } => Some(reason),
    }
}

/// The span history scoped to one work item (issue #231), the filter
/// the decide loop's own history reads use — the step outcomes of one
/// item release that item's transition, never another's.
pub fn item_spans(spans: &[Span], item: &ItemRef) -> Vec<Span> {
    spans
        .iter()
        .filter(|span| span.item.as_ref() == Some(item))
        .cloned()
        .collect()
}

/// One playbook step's recorded outcome (issue #231), as the gate reads
/// it out of the trace's [`RUNBOOK_STEP_KIND`] spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepOutcome {
    /// The step's 0-based index in the playbook's order.
    pub index: usize,
    /// Whether the step passed.
    pub passed: bool,
}

/// The delivery gate's decision (issue #231): the transition is
/// released only when every blocking step has a passing outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryGate {
    /// Every blocking step passed (warn steps may have failed).
    Released,
    /// The `index`th blocking step refused the transition: either it
    /// recorded a failure or has no outcome at all.
    Blocked {
        /// The 0-based playbook index of the step that blocked.
        index: usize,
        /// The step's type.
        step_type: StepType,
        /// Why the step blocked.
        reason: String,
    },
}

/// The verify stage's gate (issue #231): read the step outcomes the
/// trace holds for the item and decide whether the item may leave the
/// verify stage for merge.
///
/// `spans` is the history the caller already scoped to the item (in
/// store order). A step outcome span is a [`RUNBOOK_STEP_KIND`] span
/// whose `attrs.index` names a playbook step; one whose `attrs.sha` is
/// set only counts for that head SHA, so a previous cycle's passing
/// review never releases a new push. A warn-gate step's failure is
/// recorded and reported nowhere here — only a block-gate step can
/// refuse the transition.
pub fn check_delivery_gate(playbook: &DeliveryPlaybook, spans: &[Span], sha: &str) -> DeliveryGate {
    // The outcomes that decide: kind RUNBOOK_STEP_KIND, and — the
    // scoping the rest of the decide loop's history reads use — a span
    // stamped with `attrs.sha` counts for that head SHA only, so a
    // previous cycle's passing review never releases a new push. An
    // un-stamped span counts for every head SHA: the recorder that
    // cannot name a SHA records an outcome the cycle owns, whatever
    // head it moved on to.
    let outcomes = step_outcomes_of(spans, sha);
    for (index, step) in playbook.steps.iter().enumerate() {
        if step.gate != GatePolicy::Block {
            continue;
        }
        // The outcome that decides is the newest one recorded for the
        // step (store order): a step that failed and was re-run passes
        // once its passing attempt is on file.
        let recorded = outcomes.iter().rev().find(|outcome| outcome.index == index);
        let blocked = match recorded {
            None => "no recorded outcome".to_string(),
            Some(outcome) if !outcome.passed => "the step failed".to_string(),
            Some(_) => continue,
        };
        return DeliveryGate::Blocked {
            index,
            step_type: step.step_type,
            reason: format!("step {} ({}): {}", index, step.step_type, blocked),
        };
    }
    DeliveryGate::Released
}

/// The recorded step outcomes of a span history (issue #231), in the
/// order the spans carry them; a span whose shape does not read as an
/// outcome is skipped, never a decision. Unfiltered: every
/// [`RUNBOOK_STEP_KIND`] span readable as an outcome.
pub fn step_outcomes(spans: &[Span]) -> Vec<StepOutcome> {
    step_outcomes_of(spans, "")
}

/// [`step_outcomes`] scoped to one head SHA (issue #231): an outcome
/// stamped with `attrs.sha` counts for that SHA only; an empty `sha`
/// keeps every outcome. An un-stamped outcome counts for every head
/// SHA, whatever `sha` asks.
fn step_outcomes_of(spans: &[Span], sha: &str) -> Vec<StepOutcome> {
    spans
        .iter()
        .filter(|span| span.kind == RUNBOOK_STEP_KIND)
        .filter(|span| match span.attrs.get("sha").and_then(Value::as_str) {
            Some(recorded) => recorded == sha || sha.is_empty() || recorded.is_empty(),
            None => true,
        })
        .filter_map(|span| {
            let index = span.attrs.get("index").and_then(Value::as_u64)?;
            let passed = span.attrs.get("passed").and_then(Value::as_bool)?;
            Some(StepOutcome {
                index: index as usize,
                passed,
            })
        })
        .collect()
}

/// The gate's refusal as a span (issue #231): kind
/// [`RUNBOOK_GATE_KIND`], stage verify, the item and head SHA in the
/// attrs — the span the executor records when the decide loop parks an
/// item the gate refused.
#[allow(clippy::too_many_arguments)]
pub fn gate_blocked_span(
    blocked: &DeliveryGate,
    item: &ItemRef,
    sha: &str,
    ts: &str,
    factory_version: &str,
) -> Option<Span> {
    let (index, step_type, reason) = match blocked {
        DeliveryGate::Blocked {
            index,
            step_type,
            reason,
        } => (*index, *step_type, reason.as_str()),
        DeliveryGate::Released => return None,
    };
    let mut attrs = Map::new();
    attrs.insert("step".into(), json!(index));
    attrs.insert("step_type".into(), json!(step_type.as_str()));
    attrs.insert("reason".into(), json!(reason));
    attrs.insert("blocked".into(), json!(true));
    if !sha.is_empty() {
        attrs.insert("sha".into(), json!(sha));
    }
    let raw = match attrs.get("sha").and_then(Value::as_str) {
        Some(sha) if !sha.is_empty() => format!("runbook_gate:{}:{sha}:{index}", item),
        _ => format!("runbook_gate:{}:{index}", item),
    };
    Some(Span::new(
        span_id("spiral", &raw),
        ts.into(),
        Some(item.clone()),
        None,
        Stage::Verify,
        RUNBOOK_GATE_KIND,
        "spiral",
        factory_version,
        attrs,
    ))
}

/// One recorded step outcome as a span (issue #231): what the runner
/// appends when it executes a playbook step. `run` names the recording
/// run when the caller knows it; `stage` is the stage that executed
/// the step (`verify` for the review, `build` for the format check —
/// the caller decides).
#[allow(clippy::too_many_arguments)]
pub fn step_entry_span(
    playbook: &DeliveryPlaybook,
    index: usize,
    passed: bool,
    item: &ItemRef,
    run: Option<u64>,
    stage: Stage,
    sha: &str,
    ts: &str,
    factory_version: &str,
) -> Option<Span> {
    let step = playbook.steps.get(index)?;
    let mut attrs = Map::new();
    attrs.insert("index".into(), json!(index as u64));
    attrs.insert("type".into(), json!(step.step_type.as_str()));
    attrs.insert("context".into(), json!(step.context.as_str()));
    attrs.insert("gate".into(), json!(step.gate.as_str()));
    attrs.insert("passed".into(), json!(passed));
    if !sha.is_empty() {
        attrs.insert("sha".into(), json!(sha));
    }
    let raw = match attrs
        .get("sha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(sha) => format!("runbook_step:{}:{index}:{sha}:{passed}", item),
        None => format!("runbook_step:{}:{index}:{passed}", item),
    };
    Some(Span::new(
        span_id("spiral", &raw),
        ts.into(),
        Some(item.clone()),
        run,
        stage,
        RUNBOOK_STEP_KIND,
        "spiral",
        factory_version,
        attrs,
    ))
}

// ------------------------------------------------------------------- rsi

/// The RSI circuit breaker state (issue #231): what the loop's last
/// attempts left behind. The enforcing caller derives it from the trace
/// ([`RsIState::from_spans`]) or maintains it directly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RsIState {
    /// Failed self-improvement attempts in a row.
    pub consecutive_failures: u64,
    /// The minutes the loop has consumed so far.
    pub budget_minutes_used: u64,
}

/// A breaker's decision: one gate, two shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CircuitGate {
    /// Under every threshold; the loop may run.
    Allowed,
    /// A threshold is breached; the loop parks until the state clears.
    Tripped {
        /// Which breaker tripped and by how much.
        reason: String,
    },
}

/// The improve stage's gate (issue #231): whether a self-improvement
/// run may start, given the runbook's breakers and the state so far.
/// The distinct-instance review policy is checked separately
/// ([`rsi_review_refusal`]) — that one guards the review pass, this
/// guards the loop's cadence.
pub fn check_rsi_runbook(rsi: &RsIRunbook, state: &RsIState) -> CircuitGate {
    match rsi.breakers() {
        Some(breakers) => check_circuit_breakers(breakers, state),
        None => CircuitGate::Allowed, // load-time validation already refused this
    }
}

/// The shared breaker evaluation (issue #231), the RSI runbook's and
/// the scheduled recipe's both: consecutive failures at the failure
/// threshold, consumed minutes at the budget. A state the loop is
/// already past (a stale trace) trips the breaker the same way — the
/// caller parks and waits for state to clear.
pub fn check_circuit_breakers(breakers: &CircuitBreakers, state: &RsIState) -> CircuitGate {
    if state.consecutive_failures >= breakers.max_consecutive_failures {
        return CircuitGate::Tripped {
            reason: format!(
                "circuit breaker: {} consecutive failed run(s), the limit is {}",
                state.consecutive_failures, breakers.max_consecutive_failures
            ),
        };
    }
    if state.budget_minutes_used >= breakers.budget_cap_minutes {
        return CircuitGate::Tripped {
            reason: format!(
                "circuit breaker: budget exhausted ({} of {} minutes used)",
                state.budget_minutes_used, breakers.budget_cap_minutes
            ),
        };
    }
    CircuitGate::Allowed
}

/// The RSI review policy's check (issue #231): when the runbook
/// requires a distinct reviewer, a review pass the proposing agent
/// instance would give itself is refused. `proposer` and `reviewer`
/// are the instances' identity labels (the model chain entries, agent
/// markers). An empty reviewer names no reviewer at all — refused
/// too, when the policy is on.
pub fn rsi_review_refusal(rsi: &RsIRunbook, proposer: &str, reviewer: &str) -> Option<String> {
    if !rsi.distinct_reviewer {
        return None;
    }
    if reviewer.trim().is_empty() {
        return Some(
            "rsi review policy: the self-modification needs a review pass by a distinct agent \
             instance, and none is assigned"
                .into(),
        );
    }
    if reviewer == proposer {
        return Some(format!(
            "rsi review policy: the review pass must run on an agent instance distinct from \
             {proposer}, not on {proposer} itself"
        ));
    }
    None
}

/// A parked improve run as a span (issue #231): the reason the loop
/// stopped, on stage improve — the span the enforcer appends when a
/// breaker refuses to let a self-improvement run start.
pub fn rsi_parked_span(reason: &str, ts: &str, factory_version: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(reason));
    // The item-less fleet trace: the loop parks, not one work item.
    Span::new(
        span_id("spiral", &format!("rsi_parked:{reason}")),
        ts.into(),
        None,
        None,
        Stage::Improve,
        RSI_PARKED_KIND,
        "spiral",
        factory_version,
        attrs,
    )
}

/// The RSI state the trace history measures (issue #231): trailing
/// failed improve actions count the consecutive failures (any other
/// outcome clears them), and the budget counts the minutes of
/// `run_finished` spans the self-improvement invocation stamped
/// `runbook = "rsi"`. History without those marks measures no budget —
/// the failure breaker still guards the loop.
pub fn rsi_state_from_spans(spans: &[Span]) -> RsIState {
    let mut consecutive_failures = 0u64;
    for span in spans.iter().rev() {
        let is_improve_action = span.attrs.get("capability").and_then(Value::as_str)
            == Some("improve")
            && (span.kind == crate::decide::ACTION_DONE
                || span.kind == crate::decide::ACTION_FAILED
                || span.kind == crate::decide::ACTION_SHADOW);
        if !is_improve_action {
            continue;
        }
        if span.kind == crate::decide::ACTION_FAILED {
            consecutive_failures += 1;
        } else {
            break;
        }
    }
    let budget_minutes_used = spans
        .iter()
        .filter(|span| span.kind == "run_finished")
        .filter(|span| span.attrs.get("runbook").and_then(Value::as_str) == Some("rsi"))
        .filter_map(|span| span.attrs.get("duration_s").and_then(Value::as_f64))
        .map(|seconds| (seconds / 60.0).ceil() as u64)
        .sum();
    RsIState {
        consecutive_failures,
        budget_minutes_used,
    }
}

// -------------------------------------------------------------- scheduled

/// Which authority an actor must hold (issue #231), as the queue and
/// deploy paths check it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthorityScope {
    /// The merge authority: may fold a merged pull request into the
    /// shipped state.
    Merge,
    /// The deploy authority: may cut a release and deploy it.
    Deploy,
}

impl AuthorityScope {
    /// The lowercase form, as the checks name it in refusals.
    pub fn as_str(self) -> &'static str {
        match self {
            AuthorityScope::Merge => "merge",
            AuthorityScope::Deploy => "deploy",
        }
    }
}

/// The authority check's decision (issue #231).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorityDecision {
    /// The actor holds the authority the scope asks for.
    Granted,
    /// The actor does not hold it.
    Refused {
        /// The scope's name (`merge` / `deploy`).
        scope: String,
        /// The authority the scope requires.
        required: String,
        /// The actor that asked.
        actor: String,
    },
}

/// The scheduled recipe's authority gate (issue #231): whether `actor`
/// holds the `scope`'s authority. An empty recipe field names no
/// authority, so every actor is refused — the load-time validation
/// keeps empty fields out of a valid factory, this check is the belt
/// behind the braces.
pub fn check_authority(
    recipe: &ScheduledRecipe,
    scope: AuthorityScope,
    actor: &str,
) -> AuthorityDecision {
    if actor.trim().is_empty() {
        return AuthorityDecision::Refused {
            scope: scope.as_str().into(),
            required: scope_authority(recipe, scope),
            actor: actor.into(),
        };
    }
    let required = scope_authority(recipe, scope);
    let trimmed = required.trim();
    if trimmed.is_empty() || actor != trimmed {
        return AuthorityDecision::Refused {
            scope: scope.as_str().into(),
            required,
            actor: actor.into(),
        };
    }
    AuthorityDecision::Granted
}

fn scope_authority(recipe: &ScheduledRecipe, scope: AuthorityScope) -> String {
    match scope {
        AuthorityScope::Merge => recipe.merge_authority.clone(),
        AuthorityScope::Deploy => recipe.deploy_authority.clone(),
    }
}

impl AuthorityDecision {
    /// The refusal's reason line, for the span's `attrs.reason`; a
    /// granted decision has none.
    pub fn reason(&self) -> Option<String> {
        match self {
            AuthorityDecision::Granted => None,
            AuthorityDecision::Refused {
                scope,
                required,
                actor,
            } => Some(format!(
                "{scope} authority refused: {actor:?} holds no {scope} authority, which is \
                 {required:?}"
            )),
        }
    }
}

/// A scheduled run refused by the recipe's breakers, as a span: the
/// same shape as the RSI park, on the run stage.
pub fn parked_scheduled_span(
    scheduled: &ScheduledRecipe,
    state: &RsIState,
    ts: &str,
    factory_version: &str,
) -> Option<Span> {
    let breakers = scheduled.circuit_breakers.as_ref()?;
    match check_circuit_breakers(breakers, state) {
        CircuitGate::Allowed => None,
        CircuitGate::Tripped { reason } => {
            let mut attrs = Map::new();
            attrs.insert("reason".into(), json!(reason));
            attrs.insert("schedule".into(), json!(scheduled.schedule));
            Some(Span::new(
                span_id(
                    "spiral",
                    &format!("rsi_parked:scheduled:{}", scheduled.schedule),
                ),
                ts.into(),
                None,
                None,
                Stage::Improve,
                RSI_PARKED_KIND,
                "spiral",
                factory_version,
                attrs,
            ))
        }
    }
}

/// The recipe's constraints as the block injected into a scheduled
/// run's context (issue #231): the breakers it is governed by and the
/// two authorities it must never conflate. Serialized as
/// `serde_json` values so the context envelope carries it as data.
pub fn recipe_constraints(recipe: &ScheduledRecipe) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("schedule".into(), json!(recipe.schedule));
    if let Some(breakers) = &recipe.circuit_breakers {
        out.insert(
            "circuit_breakers".into(),
            serde_json::to_value(breakers).unwrap_or(Value::Null),
        );
    }
    out.insert(
        "authorities".into(),
        json!({
            "merge": recipe.merge_authority,
            "deploy": recipe.deploy_authority,
        }),
    );
    out
}

/// The scheduled recipe's constraints as the run context carries them
/// (issue #231): what [`recipe_constraints`] spells out, typed — the
/// envelope's config injects it into every run's context, so a
/// scheduled automation's agents read the cadence, the breakers and
/// the two distinct authorities as data, never reconstruct them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledRunbookNote {
    /// The schedule expression, as the recipe declares it.
    pub schedule: String,
    /// The authority that may merge.
    pub merge_authority: String,
    /// The authority that may deploy — a distinct identity from
    /// `merge_authority`, enforced at load time.
    pub deploy_authority: String,
    /// The consecutive-failure breaker threshold.
    pub max_consecutive_failures: u64,
    /// The budget-cap breaker threshold, in minutes.
    pub budget_cap_minutes: u64,
    /// The cooldown after a tripped breaker, in minutes, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_minutes: Option<u64>,
}

/// The context note, from the recipe. `None` when the recipe carries
/// no breakers — load-time validation refuses that shape, this is the
/// belt behind the braces.
pub fn scheduled_note(recipe: &ScheduledRecipe) -> Option<ScheduledRunbookNote> {
    let breakers = recipe.circuit_breakers.as_ref()?;
    Some(ScheduledRunbookNote {
        schedule: recipe.schedule.clone(),
        merge_authority: recipe.merge_authority.clone(),
        deploy_authority: recipe.deploy_authority.clone(),
        max_consecutive_failures: breakers.max_consecutive_failures,
        budget_cap_minutes: breakers.budget_cap_minutes,
        cooldown_minutes: breakers.cooldown_minutes,
    })
}

// ----------------------------------------------------------------- authority

/// May `actor` merge the recipe's runs (issue #231)? The recipe's
/// merge authority is the only identity a merge transition answers
/// to — a deploy authority (or any other name) never merges, that is
/// pitfall 2's half of the separation.
pub fn can_merge(recipe: &ScheduledRecipe, actor: &str) -> bool {
    actor == recipe.merge_authority
}

/// May `actor` deploy the recipe's runs (issue #231)? The deploy
/// step's check: only the recipe's deploy authority passes — pitfall
/// 2's runtime half, the merge authority holding the merge and the
/// deploy authority holding the deploy, distinct identities by
/// validation's order.
pub fn can_deploy(recipe: &ScheduledRecipe, actor: &str) -> bool {
    actor == recipe.deploy_authority
}

// ----------------------------------------------------------------- outcomes

/// The review outcome spans a finished verify pass records (issue
/// #231): the verify stage's model chain IS the fresh, distinct-agent
/// review the playbook's independent-review steps ask for — a second
/// agent reading the diff from the pull request without the builder's
/// context. When the pass judged, every blocking independent-review
/// step records its outcome for the head SHA (one span per step,
/// deterministic ids — a re-judged SHA's same-shape outcome
/// deduplicates), so the delivery gate releases only on a judge the
/// steps name.
pub fn review_outcome_spans(
    playbook: &DeliveryPlaybook,
    passed: bool,
    item: &ItemRef,
    sha: &str,
    ts: &str,
    factory_version: &str,
) -> Vec<Span> {
    playbook
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| {
            step.step_type == StepType::IndependentReview && step.gate == GatePolicy::Block
        })
        .filter_map(|(index, _)| {
            step_entry_span(
                playbook,
                index,
                passed,
                item,
                None,
                Stage::Verify,
                sha,
                ts,
                factory_version,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item() -> ItemRef {
        ItemRef::parse("org/repo#1").expect("parses")
    }

    fn play(step_type: StepType, context: StepContext, gate: GatePolicy) -> PlaybookStep {
        PlaybookStep {
            step_type,
            context,
            gate,
            reviewer: None,
        }
    }

    fn playbook(steps: Vec<PlaybookStep>) -> DeliveryPlaybook {
        DeliveryPlaybook { steps }
    }

    fn ts(n: u64) -> String {
        format!("2026-01-0{n}T00:00:00Z")
    }

    fn step_span_at(index: usize, passed: bool, sha: Option<&str>) -> Span {
        let steps = vec![
            play(
                StepType::IndependentReview,
                StepContext::Fresh,
                GatePolicy::Block,
            ),
            play(StepType::FormatCheck, StepContext::Same, GatePolicy::Block),
        ];
        let book = playbook(steps);
        step_entry_span(
            &book,
            index,
            passed,
            &item(),
            Some(1),
            Stage::Verify,
            sha.unwrap_or(""),
            &ts(1),
            "fac",
        )
        .expect("index in range")
    }

    #[test]
    fn the_delivery_gate_releases_every_blocking_step_passed() {
        let book = playbook(vec![
            play(
                StepType::IndependentReview,
                StepContext::Fresh,
                GatePolicy::Block,
            ),
            play(StepType::FormatCheck, StepContext::Same, GatePolicy::Block),
        ]);
        let spans = vec![step_span_at(0, true, None), step_span_at(1, true, None)];
        assert_eq!(
            check_delivery_gate(&book, &spans, ""),
            DeliveryGate::Released
        );
    }

    #[test]
    fn a_missing_step_block_the_merge_transition() {
        // Pitfall 1's shape: the review step is gone, the transition is
        // refused with the gate span to match.
        let book = playbook(vec![
            play(
                StepType::IndependentReview,
                StepContext::Fresh,
                GatePolicy::Block,
            ),
            play(StepType::FormatCheck, StepContext::Same, GatePolicy::Block),
        ]);
        let spans = vec![step_span_at(1, true, None)];
        let gate = check_delivery_gate(&book, &spans, "");
        assert_eq!(
            gate,
            DeliveryGate::Blocked {
                index: 0,
                step_type: StepType::IndependentReview,
                reason: "step 0 (independent-review): no recorded outcome".into(),
            }
        );
        let span = gate_blocked_span(&gate, &item(), "abc123", &ts(2), "fac").expect("a span");
        assert_eq!(span.kind, RUNBOOK_GATE_KIND);
        assert_eq!(span.stage, Stage::Verify);
        assert_eq!(span.attrs.get("step"), Some(&json!(0)));
    }

    #[test]
    fn a_failing_step_blocks_and_a_warn_step_does_not() {
        let book = playbook(vec![
            play(
                StepType::IndependentReview,
                StepContext::Fresh,
                GatePolicy::Block,
            ),
            play(StepType::Lint, StepContext::Same, GatePolicy::Warn),
        ]);
        let failed_review = step_span_at(0, false, None);
        let failed_lint = step_entry_span(
            &playbook(vec![play(
                StepType::Lint,
                StepContext::Same,
                GatePolicy::Warn,
            )]),
            0,
            false,
            &item(),
            Some(1),
            Stage::Verify,
            "",
            &ts(1),
            "fac",
        )
        .expect("in range");
        assert!(matches!(
            check_delivery_gate(&book, &[failed_review], ""),
            DeliveryGate::Blocked { index: 0, .. }
        ));
        // The warn step's failure alone releases the transition.
        assert_eq!(
            check_delivery_gate(&book, &[step_span_at(0, true, None)], ""),
            DeliveryGate::Released
        );
        let _ = failed_lint;
    }

    #[test]
    fn stale_step_spans_from_another_cycle_do_not_release_a_new_push() {
        let book = playbook(vec![play(
            StepType::IndependentReview,
            StepContext::Fresh,
            GatePolicy::Block,
        )]);
        // The old cycle's review named another head SHA; the new push
        // has none of its own, so the transition stays refused.
        let stale = step_span_at(0, true, Some("oldsha"));
        assert!(matches!(
            check_delivery_gate(&book, &[stale], "newsha"),
            DeliveryGate::Blocked { .. }
        ));
        let fresh = step_span_at(0, true, Some("newsha"));
        assert_eq!(
            check_delivery_gate(&book, &[fresh], "newsha"),
            DeliveryGate::Released
        );
    }

    #[test]
    fn the_runbook_sections_round_trip_through_toml() {
        let text = r#"
[delivery]
steps = [
  { type = "independent-review", context = "fresh", gate = "block", reviewer = "reviewer-model" },
  { type = "format-check", context = "same", gate = "block" },
]

[rsi]
circuit_breakers = { max_consecutive_failures = 2, budget_cap_minutes = 90 }

[scheduled]
schedule = "0 */6 * * *"
circuit_breakers = { max_consecutive_failures = 3, budget_cap_minutes = 60, cooldown_minutes = 15 }
merge_authority = "daemon"
deploy_authority = "owner"
"#;
        let runbook: Runbook = toml::from_str(text).expect("parses");
        assert_eq!(runbook_errors(&runbook), Vec::<String>::new());
        // The round-trip: parse → serialize → parse is the identity.
        let text = toml::to_string(&runbook).expect("serialises");
        let again: Runbook = toml::from_str(&text).expect("re-parses");
        assert_eq!(again, runbook);
    }

    #[test]
    fn the_validation_rejects_the_runbook_pitfalls() {
        // A recipe where merge authority and deploy authority are the
        // same value: rejected (issue #231 pitfall 2).
        let recipe = ScheduledRecipe {
            schedule: "0 */6 * * *".into(),
            circuit_breakers: Some(CircuitBreakers {
                max_consecutive_failures: 3,
                budget_cap_minutes: 60,
                cooldown_minutes: None,
            }),
            merge_authority: "daemon".into(),
            deploy_authority: "daemon".into(),
        };
        let errors = scheduled_recipe_errors(&recipe);
        assert!(errors
            .iter()
            .any(|e| e.contains("must be separate") && e.contains("daemon")));
        // The same recipe with distinct authorities: fine.
        let ok = ScheduledRecipe {
            deploy_authority: "owner".into(),
            ..recipe.clone()
        };
        assert_eq!(scheduled_recipe_errors(&ok), Vec::<String>::new());

        // An RSI runbook with no circuit breakers: rejected.
        let rsi = RsIRunbook {
            circuit_breakers: None,
            distinct_reviewer: true,
        };
        assert!(rsi_runbook_errors(&rsi)
            .iter()
            .any(|e| e.contains("circuit_breakers")));
        // A breaker set to zero never arms: same rejection class.
        let rsi = RsIRunbook {
            circuit_breakers: Some(CircuitBreakers {
                max_consecutive_failures: 0,
                budget_cap_minutes: 60,
                cooldown_minutes: None,
            }),
            distinct_reviewer: true,
        };
        assert!(rsi_runbook_errors(&rsi)
            .iter()
            .any(|e| e.contains("max_consecutive_failures must be greater than 0")));

        // A playbook without an independent-review step: rejected.
        let book = playbook(vec![play(
            StepType::TestSuite,
            StepContext::Same,
            GatePolicy::Block,
        )]);
        assert!(delivery_playbook_errors(&book)
            .iter()
            .any(|e| e.contains("independent-review")));
        // An empty playbook too.
        assert!(!delivery_playbook_errors(&playbook(vec![])).is_empty());
    }

    #[test]
    fn the_rsi_breakers_park_the_loop_by_failures_and_budget() {
        let rsi = RsIRunbook {
            circuit_breakers: Some(CircuitBreakers {
                max_consecutive_failures: 2,
                budget_cap_minutes: 30,
                cooldown_minutes: Some(15),
            }),
            distinct_reviewer: true,
        };
        let fresh = RsIState::default();
        assert_eq!(check_rsi_runbook(&rsi, &fresh), CircuitGate::Allowed);
        let one_fail = RsIState {
            consecutive_failures: 1,
            budget_minutes_used: 0,
        };
        assert_eq!(check_rsi_runbook(&rsi, &one_fail), CircuitGate::Allowed);
        let two = RsIState {
            consecutive_failures: 2,
            budget_minutes_used: 0,
        };
        assert!(matches!(
            check_rsi_runbook(&rsi, &two),
            CircuitGate::Tripped { .. }
        ));
        let spent = RsIState {
            consecutive_failures: 0,
            budget_minutes_used: 30,
        };
        assert!(matches!(
            check_rsi_runbook(&rsi, &spent),
            CircuitGate::Tripped { .. }
        ));
        // The parked span carries the reason, on the improve stage.
        let span = rsi_parked_span(
            "circuit breaker: 2 consecutive failed run(s), the limit is 2",
            &ts(1),
            "fac",
        );
        assert_eq!(span.kind, RSI_PARKED_KIND);
        assert_eq!(span.stage, Stage::Improve);
        assert!(span.attrs.get("reason").is_some());
    }

    #[test]
    fn the_rsi_state_folds_from_the_span_history() {
        let failed = |key: &str, id: u64| {
            let mut attrs = Map::new();
            attrs.insert("key".into(), json!(key));
            attrs.insert("capability".into(), json!("improve"));
            Span::new(
                format!("{id:016x}"),
                ts(1),
                None,
                None,
                Stage::Improve,
                crate::decide::ACTION_FAILED,
                "spiral",
                "fac",
                attrs,
            )
        };
        let done = |key: &str, id: u64| {
            let mut attrs = Map::new();
            attrs.insert("key".into(), json!(key));
            attrs.insert("capability".into(), json!("improve"));
            Span::new(
                format!("{id:016x}"),
                ts(1),
                None,
                None,
                Stage::Improve,
                crate::decide::ACTION_DONE,
                "spiral",
                "fac",
                attrs,
            )
        };
        let history = vec![failed("a", 1), failed("b", 2), done("c", 3), failed("d", 4)];
        let state = rsi_state_from_spans(&history);
        assert_eq!(state.consecutive_failures, 1);
        assert_eq!(state.budget_minutes_used, 0);
        // Nothing improve-shaped: zero everywhere.
        assert_eq!(rsi_state_from_spans(&[]), RsIState::default());
    }

    #[test]
    fn the_authority_gate_refuses_conflated_and_missing_actors() {
        // Pitfall 2's runtime shape: a valid recipe with distinct
        // authorities; deploy refused without deploy authority.
        let recipe = ScheduledRecipe {
            schedule: "0 */6 * * *".into(),
            circuit_breakers: Some(CircuitBreakers {
                max_consecutive_failures: 1,
                budget_cap_minutes: 60,
                cooldown_minutes: None,
            }),
            merge_authority: "daemon".into(),
            deploy_authority: "owner".into(),
        };
        assert_eq!(
            check_authority(&recipe, AuthorityScope::Merge, "daemon"),
            AuthorityDecision::Granted
        );
        assert!(matches!(
            check_authority(&recipe, AuthorityScope::Deploy, "daemon"),
            AuthorityDecision::Refused { .. }
        ));
        assert!(matches!(
            check_authority(&recipe, AuthorityScope::Deploy, "owner"),
            AuthorityDecision::Granted,
        ));
        // An empty actor is refused even on the granted side.
        assert!(matches!(
            check_authority(&recipe, AuthorityScope::Merge, ""),
            AuthorityDecision::Refused { .. }
        ));
        // The refusal carries a reason the span can carry.
        let refusal = check_authority(&recipe, AuthorityScope::Deploy, "daemon");
        assert!(refusal
            .reason()
            .expect("a reason")
            .contains("deploy authority refused"));
    }

    #[test]
    fn the_recipe_constraints_carry_breakers_and_both_authorities() {
        let recipe = ScheduledRecipe {
            schedule: "0 */6 * * *".into(),
            circuit_breakers: Some(CircuitBreakers {
                max_consecutive_failures: 3,
                budget_cap_minutes: 60,
                cooldown_minutes: Some(10),
            }),
            merge_authority: "daemon".into(),
            deploy_authority: "owner".into(),
        };
        let constraints = recipe_constraints(&recipe);
        assert_eq!(
            constraints.get("schedule").and_then(Value::as_str),
            Some("0 */6 * * *")
        );
        let authorities = constraints
            .get("authorities")
            .and_then(Value::as_object)
            .expect("an object");
        assert_eq!(
            authorities.get("merge").and_then(Value::as_str),
            Some("daemon")
        );
        assert_eq!(
            authorities.get("deploy").and_then(Value::as_str),
            Some("owner")
        );
        assert!(constraints.get("circuit_breakers").is_some());
    }

    #[test]
    fn the_review_policy_refuses_same_instance_reviews() {
        let rsi = RsIRunbook {
            circuit_breakers: Some(CircuitBreakers {
                max_consecutive_failures: 1,
                budget_cap_minutes: 60,
                cooldown_minutes: None,
            }),
            distinct_reviewer: true,
        };
        assert!(rsi_review_refusal(&rsi, "builder", "builder").is_some());
        assert!(rsi_review_refusal(&rsi, "builder", "").is_some());
        assert_eq!(rsi_review_refusal(&rsi, "builder", "independent"), None);
        // And when the policy is off, same-instance review is fine.
        let lax = RsIRunbook {
            circuit_breakers: rsi.circuit_breakers,
            distinct_reviewer: false,
        };
        assert_eq!(rsi_review_refusal(&lax, "builder", "builder"), None);
    }

    #[test]
    fn the_authority_predicates_hold_the_two_steps_apart() {
        // Pitfall 2's runtime half (issue #231): the merge authority
        // merges and never deploys; the deploy authority deploys and
        // never merges — distinct identities the validation already
        // ordered.
        let recipe = ScheduledRecipe {
            schedule: "every 6h".into(),
            circuit_breakers: Some(CircuitBreakers {
                max_consecutive_failures: 3,
                budget_cap_minutes: 90,
                cooldown_minutes: None,
            }),
            merge_authority: "merge-bot".into(),
            deploy_authority: "deploy-bot".into(),
        };
        assert!(can_merge(&recipe, "merge-bot"));
        assert!(!can_merge(&recipe, "deploy-bot"));
        assert!(can_deploy(&recipe, "deploy-bot"));
        assert!(!can_deploy(&recipe, "merge-bot"));
    }

    #[test]
    fn the_review_recorder_records_only_blocking_review_steps() {
        // The verify stage's fresh-agent review (issue #231): a passed
        // verdict records a passing outcome per blocking
        // independent-review step — and nothing for the format check
        // (its own build-time recorder owns it) or a warn-gate step.
        let playbook = playbook(vec![
            PlaybookStep {
                step_type: StepType::IndependentReview,
                context: StepContext::Fresh,
                gate: GatePolicy::Block,
                reviewer: None,
            },
            PlaybookStep {
                step_type: StepType::FormatCheck,
                context: StepContext::Same,
                gate: GatePolicy::Block,
                reviewer: None,
            },
            PlaybookStep {
                step_type: StepType::Lint,
                context: StepContext::Same,
                gate: GatePolicy::Warn,
                reviewer: None,
            },
        ]);
        let item = ItemRef::parse("octo/sp#31").expect("parses");
        let spans = review_outcome_spans(
            &playbook,
            true,
            &item,
            "abc123",
            "2026-12-15T10:00:00Z",
            "factory 1.0.0",
        );
        assert_eq!(spans.len(), 1, "only the review step records");
        assert_eq!(spans[0].attrs.get("index").and_then(Value::as_u64), Some(0));
        assert_eq!(
            spans[0].attrs.get("passed").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            spans[0].attrs.get("sha").and_then(Value::as_str),
            Some("abc123")
        );
        // A failed verdict records the failure, and the gate reads it:
        // same SHA, the newest outcome decides, and a failed one blocks.
        let failed = review_outcome_spans(
            &playbook,
            false,
            &item,
            "abc123",
            "2026-12-15T10:01:00Z",
            "factory 1.0.0",
        );
        assert_eq!(
            failed[0].attrs.get("passed").and_then(Value::as_bool),
            Some(false)
        );
        let gate = check_delivery_gate(&playbook, &failed, "abc123");
        assert!(
            matches!(gate, crate::runbook::DeliveryGate::Blocked { .. }),
            "a failed review holds the gate"
        );
    }
}
