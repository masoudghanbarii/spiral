//! spiral-core::tests — the environment-eligibility regression tests
//! (issue #1699).
//!
//! One pitfall per test, in the issue's words:
//!
//! - **Silent fallback** — a reassignment without a fallback span that
//!   names the rejected environment, its reason, and the chosen
//!   replacement leaves the gap visible: the rejection is on record and
//!   no fallback claims a replacement.
//! - **Hidden reasons** — an ineligible record without a parsable reason
//!   is refused, never dropped silently.
//! - **No alternatives listed** — every evaluated candidate, not just the
//!   chosen one, lands in the item's record.
//! - **Lossy logging** — the observed values (scratch root path, error,
//!   permissions) and the evaluation timestamp survive the round trip.
//! - **Stale permanence** — an environment that failed and later
//!   recovered: the old record is marked stale, never treated as still
//!   disqualifying.
//! - **Prose as API** — the verdict and the reason codes serialize
//!   machine-readably; the human message rides along beside them, and
//!   consumers gate on codes, never on prose.
//!
//! The fold path is the same one the desktop and the API share: spans in,
//! [`spiral_core::state::fold`] out.

use serde_json::{json, Value};
use spiral_core::eligibility::{
    evaluation_of_span, evaluation_span, fallback_of_span, FallbackDecision, ReasonCode, Verdict,
    KIND_EVALUATED, KIND_FALLBACK, SOURCE,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::fold;

fn item() -> ItemRef {
    ItemRef::parse("masoudghanbarii/spiral#1699").expect("the test item parses")
}

/// One daemon span of the test item, named by `(kind, ts)` so the id stays
/// stable and distinct per entry.
fn sp(ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id(kind, ts),
        ts.into(),
        Some(item()),
        Some(7),
        Stage::Plan,
        kind,
        SOURCE,
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The item's eligibility record after folding `spans`: `(evaluations,
/// fallbacks)`.
fn folded(
    spans: &[Span],
) -> (
    Vec<spiral_core::eligibility::EligibilityEvaluation>,
    Vec<FallbackDecision>,
) {
    let view = fold(spans);
    (view.eligibility_evaluations, view.fallbacks)
}

/// An evaluation span the daemon would write.
fn evaluated(
    ts: &str,
    environment: &str,
    verdict: &str,
    reason: Option<&str>,
    message: &str,
) -> Span {
    let mut attrs = json!({
        "environment": environment,
        "verdict": verdict,
        "message": message,
    });
    if let Some(reason) = reason {
        attrs["reason"] = json!(reason);
    }
    sp(ts, KIND_EVALUATED, attrs)
}

/// A fallback span the daemon would write.
fn fallback(ts: &str, rejected: &str, reason: &str, chosen: &str, message: &str) -> Span {
    sp(
        ts,
        KIND_FALLBACK,
        json!({
            "rejected": rejected,
            "reason": reason,
            "chosen": chosen,
            "message": message,
        }),
    )
}

// ---------------------------------------------------------------------------
// The records themselves.
// ---------------------------------------------------------------------------

#[test]
fn a_complete_record_parses_with_every_field() {
    let span = sp(
        "2026-12-20T10:00:00Z",
        KIND_EVALUATED,
        json!({
            "environment": "runner-eu-1",
            "verdict": "ineligible",
            "reason": "scratch_root_missing",
            "message": "the scratch root /var/spiral is gone",
            "observed": {
                "scratch_root": "/var/spiral",
                "error": "no such file or directory",
                "permissions": "drwxr-xr-x",
            },
        }),
    );
    let evaluation = evaluation_of_span(&span).expect("a complete record parses");
    assert_eq!(evaluation.environment, "runner-eu-1");
    assert_eq!(evaluation.run.as_deref(), Some("7"));
    assert_eq!(evaluation.verdict, Verdict::Ineligible);
    assert_eq!(evaluation.reason, Some(ReasonCode::ScratchRootMissing));
    assert!(evaluation.reason.expect("reason set").is_hard());
    assert_eq!(evaluation.message, "the scratch root /var/spiral is gone");
    assert_eq!(
        evaluation
            .observed
            .get("scratch_root")
            .and_then(Value::as_str),
        Some("/var/spiral")
    );
    assert_eq!(evaluation.timestamp, "2026-12-20T10:00:00Z");
    assert!(!evaluation.stale);
}

#[test]
fn an_ineligible_record_without_a_reason_is_refused_not_hidden() {
    // The hidden-reason pitfall: an ineligible record with no parsable
    // reason must never read as a settled fact — it is refused.
    for attrs in [
        json!({ "environment": "e", "verdict": "ineligible", "message": "something went wrong" }),
        json!({ "environment": "e", "verdict": "ineligible", "reason": "vibes", "message": "m" }),
    ] {
        let span = sp("2026-12-20T10:00:00Z", KIND_EVALUATED, attrs);
        assert!(
            evaluation_of_span(&span).is_none(),
            "an ineligible record without a parsable reason must be refused"
        );
    }
    // An eligible record needs no reason; it parses.
    let span = sp(
        "2026-12-20T10:00:00Z",
        KIND_EVALUATED,
        json!({ "environment": "e", "verdict": "eligible", "message": "all good" }),
    );
    let evaluation = evaluation_of_span(&span).expect("an eligible record parses");
    assert_eq!(evaluation.verdict, Verdict::Eligible);
    assert_eq!(evaluation.reason, None);
}

#[test]
fn every_reason_code_round_trips_and_splits_hard_from_soft() {
    for (code, hard) in [
        (ReasonCode::ScratchRootMissing, true),
        (ReasonCode::ScratchRootUnwritable, true),
        (ReasonCode::FrozenPathConflict, true),
        (ReasonCode::CapabilityModeOff, true),
        (ReasonCode::BudgetExhausted, false),
        (ReasonCode::CooldownActive, false),
        (ReasonCode::HourlyCapReached, false),
        (ReasonCode::WorktreeLockHeld, false),
    ] {
        let text = code.as_str();
        assert_eq!(
            ReasonCode::parse(text),
            Some(code.clone()),
            "{text} round-trips"
        );
        assert_eq!(code.is_hard(), hard, "{text} hard/soft split");
    }
    assert_eq!(ReasonCode::parse("not_a_code"), None);
}

#[test]
fn a_fallback_names_the_rejected_environment_its_reason_and_the_replacement() {
    let span = fallback(
        "2026-12-20T10:01:00Z",
        "runner-eu-1",
        "scratch_root_unwritable",
        "runner-us-2",
        "runner-eu-1 is unwritable; running on runner-us-2 instead",
    );
    let decision = fallback_of_span(&span).expect("a complete fallback parses");
    assert_eq!(decision.rejected, "runner-eu-1");
    assert_eq!(decision.reason, ReasonCode::ScratchRootUnwritable);
    assert_eq!(decision.chosen, "runner-us-2");
    assert!(!decision.message.is_empty());
    assert_eq!(decision.timestamp, "2026-12-20T10:01:00Z");
}

#[test]
fn a_fallback_without_a_reason_is_refused() {
    let span = sp(
        "2026-12-20T10:01:00Z",
        KIND_FALLBACK,
        json!({ "rejected": "a", "chosen": "b", "message": "moved on" }),
    );
    assert!(fallback_of_span(&span).is_none());
    let span = sp(
        "2026-12-20T10:01:00Z",
        KIND_FALLBACK,
        json!({ "rejected": "a", "reason": "nope", "chosen": "b", "message": "m" }),
    );
    assert!(fallback_of_span(&span).is_none());
}

// ---------------------------------------------------------------------------
// The fold: the pitfalls the issue names.
// ---------------------------------------------------------------------------

#[test]
fn the_fold_carries_every_candidate_not_just_the_chosen_one() {
    // The no-alternatives pitfall: three environments evaluated, one
    // rejected, one chosen — the record must carry all three.
    let spans = vec![
        evaluated("2026-12-20T10:00:00Z", "eu-1", "eligible", None, "all good"),
        evaluated(
            "2026-12-20T10:00:01Z",
            "us-2",
            "ineligible",
            Some("budget_exhausted"),
            "the hourly budget is spent",
        ),
        evaluated(
            "2026-12-20T10:00:02Z",
            "ap-3",
            "ineligible",
            Some("frozen_path_conflict"),
            "the frozen path collides",
        ),
        fallback(
            "2026-12-20T10:00:03Z",
            "eu-1",
            "capability_mode_off",
            "us-2",
            "eu-1 lost capability mode; running on us-2",
        ),
    ];
    let (evaluations, fallbacks) = folded(&spans);
    let environments: Vec<&str> = evaluations
        .iter()
        .map(|evaluation| evaluation.environment.as_str())
        .collect();
    // The fold carries the arrival order: newest first.
    assert_eq!(environments, vec!["ap-3", "us-2", "eu-1"]);
    assert_eq!(evaluations.len(), 3);
    assert_eq!(fallbacks.len(), 1);
    assert_eq!(fallbacks[0].rejected, "eu-1");
    assert_eq!(fallbacks[0].chosen, "us-2");
    // The fold never touches the state enum: a fallback is not a
    // reassignment by itself.
    assert_eq!(fold(&spans).state, None);
}

#[test]
fn the_fold_orders_newest_first_and_marks_superseded_records_stale() {
    // The stale-permanence pitfall: eu-1 failed, recovered, and was
    // reevaluated. The old record must read as stale; the fresh one is
    // the fact. Spans arrive in arrival order (oldest first), which is
    // how the store delivers them.
    let spans = vec![
        evaluated(
            "2026-12-20T09:00:00Z",
            "eu-1",
            "ineligible",
            Some("scratch_root_missing"),
            "the scratch root was gone",
        ),
        evaluated("2026-12-20T09:10:00Z", "us-2", "eligible", None, "all good"),
        evaluated(
            "2026-12-20T09:30:00Z",
            "eu-1",
            "eligible",
            None,
            "the scratch root is back",
        ),
    ];
    let (evaluations, _) = folded(&spans);
    // The fold carries the arrival order: newest first.
    assert_eq!(
        evaluations
            .iter()
            .map(|evaluation| evaluation.timestamp.as_str())
            .collect::<Vec<_>>(),
        vec![
            "2026-12-20T09:30:00Z",
            "2026-12-20T09:10:00Z",
            "2026-12-20T09:00:00Z",
        ]
    );
    // The superseded eu-1 record is stale; the fresh one is not. In
    // newest-first order: eu-1's fresh record leads, its stale one
    // trails.
    let eu1 = evaluations
        .iter()
        .filter(|evaluation| evaluation.environment == "eu-1")
        .collect::<Vec<_>>();
    assert_eq!(eu1.len(), 2);
    assert!(!eu1[0].stale, "the newer eu-1 record is current");
    assert!(eu1[1].stale, "the older eu-1 record is stale");
    assert_eq!(eu1[0].verdict, Verdict::Eligible);
    assert_eq!(eu1[1].verdict, Verdict::Ineligible);
    // A different environment's records are untouched.
    assert!(
        !evaluations
            .iter()
            .find(|evaluation| evaluation.environment == "us-2")
            .expect("us-2 record")
            .stale
    );
}

#[test]
fn a_foreign_source_span_never_enters_the_record() {
    // The same kinds from another source (an agent, say) are not the
    // daemon's evaluations.
    let mut span = evaluated(
        "2026-12-20T10:00:00Z",
        "eu-1",
        "ineligible",
        Some("cooldown_active"),
        "on cooldown",
    );
    span.source = "agent".into();
    let (evaluations, fallbacks) = folded(&[span]);
    assert!(evaluations.is_empty());
    assert!(fallbacks.is_empty());
}

#[test]
fn the_api_shape_carries_verdicts_and_reasons_not_prose() {
    // The prose-as-API pitfall: the serialized record must be
    // machine-checkable — the verdict and the reason code as stable
    // strings — with the human message beside them.
    let span = evaluated(
        "2026-12-20T10:00:00Z",
        "eu-1",
        "ineligible",
        Some("hourly_cap_reached"),
        "this hour's cap is reached",
    );
    let value =
        serde_json::to_value(evaluation_of_span(&span).expect("parses")).expect("serializes");
    assert_eq!(value["verdict"], json!("ineligible"));
    assert_eq!(value["reason"], json!("hourly_cap_reached"));
    assert_eq!(value["environment"], json!("eu-1"));
    assert_eq!(value["message"], json!("this hour's cap is reached"));
    assert!(value["timestamp"].is_string());
    // The freshness contract: a record that is not stale carries no
    // `stale` field at all — a false never travels (the API's
    // staleness markers are additive).
    assert!(value.get("stale").is_none());
    // The reason code is machine-checkable: parse it back.
    assert_eq!(
        value["reason"].as_str().and_then(ReasonCode::parse),
        Some(ReasonCode::HourlyCapReached)
    );
}

#[test]
fn the_observed_values_survive_the_round_trip() {
    // The lossy-logging pitfall: the observed values — the scratch root
    // path, the error, the permissions — must survive to the reader.
    let observed = json!({
        "scratch_root": "/var/spiral/work",
        "error": "permission denied",
        "permissions": "drwx------",
    });
    let span = sp(
        "2026-12-20T10:00:00Z",
        KIND_EVALUATED,
        json!({
            "environment": "eu-1",
            "verdict": "ineligible",
            "reason": "scratch_root_unwritable",
            "message": "the scratch root is not writable",
            "observed": observed,
        }),
    );
    let evaluation = evaluation_of_span(&span).expect("parses");
    let value = serde_json::to_value(&evaluation).expect("serializes");
    assert_eq!(value["observed"], observed);
    assert_eq!(
        value["observed"]["scratch_root"].as_str(),
        Some("/var/spiral/work")
    );
    assert_eq!(
        value["observed"]["error"].as_str(),
        Some("permission denied")
    );
    assert_eq!(
        value["observed"]["permissions"].as_str(),
        Some("drwx------")
    );
    // And the constructors carry the same record onto a span.
    let carried = evaluation_span(&evaluation, &item(), "3fa9c1e2b7d0");
    let round = evaluation_of_span(&carried).expect("the constructor's span parses");
    assert_eq!(round.observed, evaluation.observed);
    assert_eq!(round.verdict, evaluation.verdict);
    assert_eq!(round.reason, evaluation.reason);
}

#[test]
fn the_item_view_defaults_to_empty_lists() {
    // A trace without eligibility spans reads as "no record", never as a
    // crash and never as an invented verdict.
    let view = fold(&[]);
    assert!(view.eligibility_evaluations.is_empty());
    assert!(view.fallbacks.is_empty());
}

#[test]
fn a_reassignment_without_a_fallback_span_is_refused() {
    // The silent-fallback pitfall, end to end: an environment evaluated
    // ineligible with no fallback recorded is a gap the API must show —
    // the record lists the rejection even though no replacement was
    // chosen.
    let spans = vec![
        evaluated(
            "2026-12-20T10:00:00Z",
            "eu-1",
            "ineligible",
            Some("scratch_root_unwritable"),
            "the scratch root is not writable",
        ),
        evaluated("2026-12-20T10:00:01Z", "us-2", "eligible", None, "all good"),
    ];
    let (evaluations, fallbacks) = folded(&spans);
    // The rejection is on record…
    let rejected = evaluations
        .iter()
        .find(|evaluation| evaluation.environment == "eu-1")
        .expect("the rejected environment is on record");
    assert_eq!(rejected.reason, Some(ReasonCode::ScratchRootUnwritable));
    // …and the missing fallback is visible: nothing claims a replacement
    // was chosen.
    assert!(fallbacks.is_empty());
}

#[test]
fn the_ui_reads_codes_not_prose() {
    // The prose-independence guard: two records with different message
    // text but the same reason code produce the same hard/soft verdict.
    let hard_a = evaluated(
        "2026-12-20T10:00:00Z",
        "eu-1",
        "ineligible",
        Some("frozen_path_conflict"),
        "the frozen path collides",
    );
    let hard_b = evaluated(
        "2026-12-20T10:00:01Z",
        "eu-1",
        "ineligible",
        Some("frozen_path_conflict"),
        "Totally different wording, same code.",
    );
    let soft = evaluated(
        "2026-12-20T10:00:02Z",
        "eu-1",
        "ineligible",
        Some("worktree_lock_held"),
        "another run holds the lock",
    );
    let hard_a = evaluation_of_span(&hard_a).expect("parses");
    let hard_b = evaluation_of_span(&hard_b).expect("parses");
    let soft = evaluation_of_span(&soft).expect("parses");
    let hard = |evaluation: &spiral_core::eligibility::EligibilityEvaluation| {
        evaluation.reason.as_ref().is_some_and(ReasonCode::is_hard)
    };
    assert_eq!(hard(&hard_a), hard(&hard_b));
    assert!(hard(&hard_a));
    assert!(!hard(&soft));
}
