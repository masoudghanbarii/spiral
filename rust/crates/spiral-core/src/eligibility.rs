//! Environment-eligibility spans — the assignment map's missing
//! half (issue #1699, SPR-1465): *why* a candidate environment was
//! ineligible and *where* a fallback went.
//!
//! The assignment map decides which environment takes the work. Before
//! issue #1699 the map's decisions were opaque: a rejected candidate
//! left no record (silent fallback — the rejected environment's
//! reason could not be inspected after the fact), and the chosen
//! environment's eligibility rested on whatever the caller had
//! checked. This module adds the two span kinds that make the
//! decision inspectable:
//!
//!   - `eligibility_evaluated` — one environment's evaluation: its id,
//!     the run/job it was evaluated under, the verdict (eligible or
//!     ineligible), a stable machine-checkable reason code, a
//!     human-readable message, the observed values the verdict rests
//!     on, and the evaluation timestamp.
//!   - `fallback_chosen` — a reassignment: the rejected environment,
//!     its reason, and the chosen replacement.
//!
//! ## Hard failures and soft conditions
//!
//! Every rejection carries a reason code ([`ReasonCode`]). The codes
//! split in two families, and the distinction is the whole point:
//!
//!   - **Hard disqualifications** ([`ReasonCode::is_hard`]) do not
//!     recover on their own: a missing or unwritable scratch root, a
//!     frozen-path conflict, a capability mode switched off. A hard
//!     code on the current record means the environment is out.
//!   - **Soft conditions** are retryable by construction: a budget
//!     exhausted for this run, a cooldown that expires, an hourly cap
//!     that rolls over, a worktree lock another job holds. The same
//!     environment may be eligible an hour later — which the fold
//!     records by marking the earlier record stale when a newer
//!     evaluation for the same environment supersedes it. An
//!     environment whose scratch root failed once and works now folds
//!     to the fresh verdict: the failure is never permanent by default.
//!
//! The codes are stable strings: UI and API consumers gate on the code,
//! never on the message prose (the message is for humans reading the
//! trace).
//!
//! ## Fold contract
//!
//! The fold's arms (state.rs) read these spans through
//! [`evaluation_of_span`] / [`fallback_of_span`] — gated on
//! [`SOURCE`] and the kinds below, so a foreign span can never pose as
//! a verdict. Evaluation records accumulate per environment (the
//! newest per environment wins the "current" slot; superseded ones
//! stay in the list marked stale so the trace keeps every
//! evaluation, never only the last). Fallback decisions accumulate
//! newest-first: a reassignment without a named rejected environment
//! is the silent fallback this issue exists to stop.
//!
//! Pure: takes data and returns data; time is passed in (ADR-0001 D2,
//! enforced by `tests/purity.rs`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::span::{span_id, ItemRef, Span, Stage};

/// The span source every span of this module carries: the daemon's
/// evaluation pass, never an agent-injected span. The fold arms gate
/// on it exactly the way the confidence gate does.
pub const SOURCE: &str = "daemon";

/// One environment's evaluation record (issue #1699): the span kind
/// `eligibility_evaluated`.
pub const KIND_EVALUATED: &str = "eligibility_evaluated";

/// A reassignment's record (issue #1699): the span kind
/// `fallback_chosen`.
pub const KIND_FALLBACK: &str = "fallback_chosen";

/// The stable, machine-checkable reason code of an eligibility verdict.
///
/// The string values are the API's contract — UI and clients gate on
/// them, never on the human message. New codes may be added; existing
/// codes never change meaning.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReasonCode {
    /// The environment's scratch root path does not exist: nothing to
    /// run in. Hard — the environment cannot take work until an
    /// operator recreates it.
    #[serde(rename = "scratch_root_missing")]
    ScratchRootMissing,
    /// The scratch root exists but is not writable: the run could not
    /// prepare its workspace. Hard.
    #[serde(rename = "scratch_root_unwritable")]
    ScratchRootUnwritable,
    /// The work the item needs collides with a frozen path: running
    /// here would violate an invariant. Hard.
    #[serde(rename = "frozen_path_conflict")]
    FrozenPathConflict,
    /// The capability's mode is off (ADR-0001 D10): the environment
    /// is not allowed to act at all. Hard.
    #[serde(rename = "capability_mode_off")]
    CapabilityModeOff,
    /// The run's budget is exhausted: the environment declines for
    /// this run, and the next run may accept. Soft.
    #[serde(rename = "budget_exhausted")]
    BudgetExhausted,
    /// The cooldown has not elapsed since the last run on this
    /// environment. Soft — it expires by itself.
    #[serde(rename = "cooldown_active")]
    CooldownActive,
    /// The hourly run cap is reached. Soft — it rolls over.
    #[serde(rename = "hourly_cap_reached")]
    HourlyCapReached,
    /// Another job holds the environment's worktree lock. Soft — the
    /// holder finishes and releases it.
    #[serde(rename = "worktree_lock_held")]
    WorktreeLockHeld,
}

impl ReasonCode {
    /// Every code's stable string form — the API's contract.
    pub fn as_str(&self) -> &'static str {
        match self {
            ReasonCode::ScratchRootMissing => "scratch_root_missing",
            ReasonCode::ScratchRootUnwritable => "scratch_root_unwritable",
            ReasonCode::FrozenPathConflict => "frozen_path_conflict",
            ReasonCode::CapabilityModeOff => "capability_mode_off",
            ReasonCode::BudgetExhausted => "budget_exhausted",
            ReasonCode::CooldownActive => "cooldown_active",
            ReasonCode::HourlyCapReached => "hourly_cap_reached",
            ReasonCode::WorktreeLockHeld => "worktree_lock_held",
        }
    }

    /// Parse a code's stable string back. Unknown codes are `None` —
    /// a reader never guesses what a future code means.
    pub fn parse(text: &str) -> Option<ReasonCode> {
        Some(match text {
            "scratch_root_missing" => ReasonCode::ScratchRootMissing,
            "scratch_root_unwritable" => ReasonCode::ScratchRootUnwritable,
            "frozen_path_conflict" => ReasonCode::FrozenPathConflict,
            "capability_mode_off" => ReasonCode::CapabilityModeOff,
            "budget_exhausted" => ReasonCode::BudgetExhausted,
            "cooldown_active" => ReasonCode::CooldownActive,
            "hourly_cap_reached" => ReasonCode::HourlyCapReached,
            "worktree_lock_held" => ReasonCode::WorktreeLockHeld,
            _ => return None,
        })
    }

    /// Whether the condition is a hard disqualification: it does not
    /// recover on its own and the environment is out until an operator
    /// acts. Soft conditions (budget, cooldown, hourly cap, lock) are
    /// retryable by construction.
    pub fn is_hard(&self) -> bool {
        match self {
            ReasonCode::ScratchRootMissing
            | ReasonCode::ScratchRootUnwritable
            | ReasonCode::FrozenPathConflict
            | ReasonCode::CapabilityModeOff => true,
            ReasonCode::BudgetExhausted
            | ReasonCode::CooldownActive
            | ReasonCode::HourlyCapReached
            | ReasonCode::WorktreeLockHeld => false,
        }
    }
}

impl std::fmt::Display for ReasonCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The verdict of one environment's evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// The environment may take the work.
    Eligible,
    /// The environment may not — always carrying a [`ReasonCode`].
    Ineligible,
}

/// One environment's evaluation record, as folded (issue #1699).
///
/// Every field the issue names: the environment id, the run/job the
/// evaluation belongs to, the verdict, the machine-checkable reason
/// code, the human-readable message, the observed values (scratch root
/// path, the error, permissions), the evaluation timestamp, and the
/// staleness marker the fold sets when a newer evaluation for the same
/// environment supersedes this one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EligibilityEvaluation {
    /// The environment's stable id — never a mutable display name.
    pub environment: String,
    /// The run/job this evaluation was recorded under, when the
    /// evaluation belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// The verdict: eligible or ineligible.
    pub verdict: Verdict,
    /// The machine-checkable reason the verdict rests on. An eligible
    /// evaluation carries none; an ineligible one always does — a
    /// verdict without a reason is the hidden-reason failure this
    /// issue exists to stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ReasonCode>,
    /// The human-readable message: what was observed, in words.
    /// Display data only — consumers gate on [`Self::reason`], never
    /// on this prose.
    pub message: String,
    /// The observed values the verdict rests on — the scratch root
    /// path, the error text, the permission bits — as recorded. The
    /// lossy-logging guard: the values survive into the fold, not
    /// only into a log line.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub observed: Map<String, Value>,
    /// The evaluation timestamp, as the span carried it.
    pub timestamp: String,
    /// Set by the fold when a newer evaluation for the same environment
    /// supersedes this one: the record stays (the trace keeps every
    /// evaluation) but is no longer the current verdict.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale: bool,
}

/// One reassignment's record, as folded (issue #1699): the rejected
/// environment, its reason, and the chosen replacement. A fallback
/// without the rejected environment's name is the silent fallback —
/// this struct's shape makes the record unspellable without it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FallbackDecision {
    /// The environment that was rejected.
    pub rejected: String,
    /// Why it was rejected: the same stable code as the evaluation
    /// record's.
    pub reason: ReasonCode,
    /// The environment chosen as the replacement.
    pub chosen: String,
    /// The human-readable message the decision carries.
    pub message: String,
    /// The decision's timestamp, as the span carried it.
    pub timestamp: String,
}

/// The span's attrs for an evaluation record: the issue's field list,
/// spelled once so writer and reader cannot drift.
mod attrs {
    pub const ENVIRONMENT: &str = "environment";
    pub const VERDICT: &str = "verdict";
    pub const REASON: &str = "reason";
    pub const MESSAGE: &str = "message";
    pub const OBSERVED: &str = "observed";
    pub const STALE: &str = "stale";
    pub const REJECTED: &str = "rejected";
    pub const CHOSEN: &str = "chosen";
}

/// An attrs map as a non-empty string.
fn attr_str(attrs: &Map<String, Value>, key: &str) -> Option<String> {
    attrs
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Build one environment's evaluation record from its span.
///
/// Gates on the source and kind exactly the way the confidence gate's
/// parsers do — a foreign span is never a verdict. An ineligible
/// record without a parsable reason is refused (the hidden-reason
/// guard): the fold never carries a verdict it cannot explain.
pub fn evaluation_of_span(span: &Span) -> Option<EligibilityEvaluation> {
    if span.source != SOURCE || span.kind != KIND_EVALUATED {
        return None;
    }
    let environment = attr_str(&span.attrs, attrs::ENVIRONMENT)?;
    let verdict = match attr_str(&span.attrs, attrs::VERDICT)?.as_str() {
        "eligible" => Verdict::Eligible,
        "ineligible" => Verdict::Ineligible,
        _ => return None,
    };
    let message = attr_str(&span.attrs, attrs::MESSAGE).unwrap_or_default();
    let observed = span
        .attrs
        .get(attrs::OBSERVED)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let reason = match attr_str(&span.attrs, attrs::REASON) {
        Some(code) => Some(ReasonCode::parse(&code)?),
        None => None,
    };
    // An ineligible record must carry its reason: a verdict without a
    // reason is exactly the hidden-reason failure this issue exists to
    // stop, and the fold refuses to carry one.
    if verdict == Verdict::Ineligible && reason.is_none() {
        return None;
    }
    Some(EligibilityEvaluation {
        environment,
        run: span.run.map(|run| run.to_string()),
        verdict,
        reason,
        message,
        observed,
        timestamp: span.ts.clone(),
        stale: span
            .attrs
            .get(attrs::STALE)
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Build one reassignment's record from its span.
pub fn fallback_of_span(span: &Span) -> Option<FallbackDecision> {
    if span.source != SOURCE || span.kind != KIND_FALLBACK {
        return None;
    }
    let rejected = attr_str(&span.attrs, attrs::REJECTED)?;
    let chosen = attr_str(&span.attrs, attrs::CHOSEN)?;
    let reason = ReasonCode::parse(&attr_str(&span.attrs, attrs::REASON)?)?;
    let message = attr_str(&span.attrs, attrs::MESSAGE).unwrap_or_default();
    Some(FallbackDecision {
        rejected,
        reason,
        chosen,
        message,
        timestamp: span.ts.clone(),
    })
}

/// The environment a span names through its `environment` field: the
/// candidate identity the evaluation spans are keyed on when the fold
/// marks superseded records stale. `None` when the span carries none.
pub fn environment_of_span(span: &Span) -> Option<&str> {
    span.environment
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// Build the attrs map of an evaluation span from a record.
pub fn evaluation_attrs(evaluation: &EligibilityEvaluation) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        attrs::ENVIRONMENT.to_string(),
        Value::String(evaluation.environment.clone()),
    );
    map.insert(
        attrs::VERDICT.to_string(),
        Value::String(match evaluation.verdict {
            Verdict::Eligible => "eligible".to_string(),
            Verdict::Ineligible => "ineligible".to_string(),
        }),
    );
    if let Some(reason) = &evaluation.reason {
        map.insert(
            attrs::REASON.to_string(),
            Value::String(reason.as_str().to_string()),
        );
    }
    map.insert(
        attrs::MESSAGE.to_string(),
        Value::String(evaluation.message.clone()),
    );
    if !evaluation.observed.is_empty() {
        map.insert(
            attrs::OBSERVED.to_string(),
            Value::Object(evaluation.observed.clone()),
        );
    }
    if evaluation.stale {
        map.insert(attrs::STALE.to_string(), Value::Bool(true));
    }
    map
}

/// Build the attrs map of a fallback span from a record.
pub fn fallback_attrs(fallback: &FallbackDecision) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        attrs::REJECTED.to_string(),
        Value::String(fallback.rejected.clone()),
    );
    map.insert(
        attrs::REASON.to_string(),
        Value::String(fallback.reason.as_str().to_string()),
    );
    map.insert(
        attrs::CHOSEN.to_string(),
        Value::String(fallback.chosen.clone()),
    );
    map.insert(
        attrs::MESSAGE.to_string(),
        Value::String(fallback.message.clone()),
    );
    map
}

/// The span id of an evaluation record: same `(source, raw)` seeds
/// produce the same id, so the store's dedup (ADR-0001 D4) drops a
/// re-delivered evaluation of the same environment under the same run
/// instead of recording it twice.
fn evaluation_span_id(evaluation: &EligibilityEvaluation) -> String {
    span_id(
        SOURCE,
        &format!(
            "{}:{}:{}:{}",
            evaluation.environment,
            evaluation.run.as_deref().unwrap_or("-"),
            evaluation.timestamp,
            evaluation.verdict_label(),
        ),
    )
}

/// `skip_serializing_if` for the staleness flag: a false never
/// serialises, so a record that is not stale keeps the pre-#1699
/// field set.
fn is_false(flag: &bool) -> bool {
    !*flag
}

impl EligibilityEvaluation {
    /// The verdict's wire label, shared by the span id and the attrs.
    fn verdict_label(&self) -> &'static str {
        match self.verdict {
            Verdict::Eligible => "eligible",
            Verdict::Ineligible => "ineligible",
        }
    }
}

/// Build the `eligibility_evaluated` span of one evaluation record
/// (issue #1699). The span's `environment` field carries the same
/// identity as the attrs' — the field is the candidate environment's
/// stable name (issue #1816's field, reused).
pub fn evaluation_span(
    evaluation: &EligibilityEvaluation,
    item: &ItemRef,
    factory_version: &str,
) -> Span {
    let mut span = Span::new(
        evaluation_span_id(evaluation),
        evaluation.timestamp.clone(),
        Some(item.clone()),
        evaluation
            .run
            .as_deref()
            .and_then(|text| text.parse::<u64>().ok()),
        Stage::Plan,
        KIND_EVALUATED,
        SOURCE,
        factory_version,
        evaluation_attrs(evaluation),
    );
    span.environment = Some(evaluation.environment.clone());
    span
}

/// Build the `fallback_chosen` span of one reassignment record.
pub fn fallback_span(fallback: &FallbackDecision, item: &ItemRef, factory_version: &str) -> Span {
    let id = span_id(
        SOURCE,
        &format!(
            "{}:{}:{}:{}",
            fallback.rejected, fallback.reason, fallback.chosen, fallback.timestamp
        ),
    );
    Span::new(
        id,
        fallback.timestamp.clone(),
        Some(item.clone()),
        None,
        Stage::Plan,
        KIND_FALLBACK,
        SOURCE,
        factory_version,
        fallback_attrs(fallback),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;

    fn item() -> ItemRef {
        ItemRef::parse("acme/widgets#1699").unwrap()
    }

    fn evaluation() -> EligibilityEvaluation {
        let mut observed = Map::new();
        observed.insert(
            "scratch_root".to_string(),
            Value::String("/var/spiral/ws".to_string()),
        );
        EligibilityEvaluation {
            environment: "runner-eu-1".to_string(),
            run: Some("42".to_string()),
            verdict: Verdict::Ineligible,
            reason: Some(ReasonCode::ScratchRootMissing),
            message: "scratch root /var/spiral/ws does not exist".to_string(),
            observed,
            timestamp: "2026-12-22T00:00:00Z".to_string(),
            stale: false,
        }
    }

    #[test]
    fn evaluation_span_round_trips_through_the_reader() {
        let record = evaluation();
        let span = evaluation_span(&record, &item(), "3fa9c1e2b7d0");
        let read = evaluation_of_span(&span).expect("daemon-sourced record parses");
        assert_eq!(read.environment, record.environment);
        assert_eq!(read.run, record.run);
        assert_eq!(read.verdict, record.verdict);
        assert_eq!(read.reason, record.reason);
        assert_eq!(read.message, record.message);
        assert_eq!(read.observed, record.observed);
        assert_eq!(read.timestamp, record.timestamp);
        assert!(!read.stale);
    }

    #[test]
    fn foreign_spans_are_never_verdicts() {
        let record = evaluation();
        let mut span = evaluation_span(&record, &item(), "3fa9c1e2b7d0");
        span.source = "agent".to_string();
        assert!(evaluation_of_span(&span).is_none());
        let mut span = evaluation_span(&record, &item(), "3fa9c1e2b7d0");
        span.kind = "something_else".to_string();
        assert!(evaluation_of_span(&span).is_none());
    }

    #[test]
    fn ineligible_without_a_reason_is_refused() {
        // The hidden-reason guard: an ineligible record whose reason
        // does not parse (or is absent) never becomes a folded verdict.
        let record = evaluation();
        let mut span = evaluation_span(&record, &item(), "3fa9c1e2b7d0");
        span.attrs.remove(attrs::REASON);
        assert!(evaluation_of_span(&span).is_none());
        span.attrs.insert(
            attrs::REASON.to_string(),
            Value::String("vibes".to_string()),
        );
        assert!(evaluation_of_span(&span).is_none());
    }

    #[test]
    fn reason_codes_are_stable_strings_and_split_correctly() {
        assert_eq!(
            ReasonCode::ScratchRootMissing.as_str(),
            "scratch_root_missing"
        );
        assert_eq!(
            ReasonCode::ScratchRootUnwritable.as_str(),
            "scratch_root_unwritable"
        );
        assert_eq!(
            ReasonCode::FrozenPathConflict.as_str(),
            "frozen_path_conflict"
        );
        assert_eq!(
            ReasonCode::CapabilityModeOff.as_str(),
            "capability_mode_off"
        );
        assert_eq!(ReasonCode::BudgetExhausted.as_str(), "budget_exhausted");
        assert_eq!(ReasonCode::CooldownActive.as_str(), "cooldown_active");
        assert_eq!(ReasonCode::HourlyCapReached.as_str(), "hourly_cap_reached");
        assert_eq!(ReasonCode::WorktreeLockHeld.as_str(), "worktree_lock_held");
        for hard in [
            ReasonCode::ScratchRootMissing,
            ReasonCode::ScratchRootUnwritable,
            ReasonCode::FrozenPathConflict,
            ReasonCode::CapabilityModeOff,
        ] {
            assert!(hard.is_hard(), "{hard} is a hard disqualification");
            assert_eq!(ReasonCode::parse(hard.as_str()), Some(hard.clone()));
        }
        for soft in [
            ReasonCode::BudgetExhausted,
            ReasonCode::CooldownActive,
            ReasonCode::HourlyCapReached,
            ReasonCode::WorktreeLockHeld,
        ] {
            assert!(!soft.is_hard(), "{soft} is a soft condition");
            assert_eq!(ReasonCode::parse(soft.as_str()), Some(soft.clone()));
        }
        assert_eq!(ReasonCode::parse("not_a_code"), None);
    }

    #[test]
    fn fallback_span_round_trips() {
        let fallback = FallbackDecision {
            rejected: "runner-eu-1".to_string(),
            reason: ReasonCode::ScratchRootMissing,
            chosen: "runner-us-1".to_string(),
            message: "runner-eu-1 ineligible (scratch_root_missing); chose runner-us-1".to_string(),
            timestamp: "2026-12-22T00:00:01Z".to_string(),
        };
        let span = fallback_span(&fallback, &item(), "3fa9c1e2b7d0");
        let read = fallback_of_span(&span).expect("daemon-sourced record parses");
        assert_eq!(read.rejected, fallback.rejected);
        assert_eq!(read.reason, fallback.reason);
        assert_eq!(read.chosen, fallback.chosen);
        assert_eq!(read.timestamp, fallback.timestamp);
        let mut span = span;
        span.source = "agent".to_string();
        assert!(fallback_of_span(&span).is_none());
    }

    #[test]
    fn the_same_evaluation_delivered_twice_spans_to_one_id() {
        // ADR-0001 D4's dedup: same (source, raw seed) → same id → the
        // store drops the duplicate instead of recording it twice.
        let record = evaluation();
        let first = evaluation_span(&record, &item(), "3fa9c1e2b7d0");
        let second = evaluation_span(&record, &item(), "3fa9c1e2b7d0");
        assert_eq!(first.id, second.id);
        let mut changed = evaluation();
        changed.run = Some("43".to_string());
        assert_ne!(
            evaluation_span(&record, &item(), "3fa9c1e2b7d0").id,
            evaluation_span(&changed, &item(), "3fa9c1e2b7d0").id,
        );
    }
}
