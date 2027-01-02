//! spiral_core::confidence - the merge-confidence assessment (issue #211).
//!
//! A work item's merge confidence is computed from its spans - the CI
//! rollup, the verifier verdict, the failure history - by a pure function
//! over the same trace the state fold reads. The verdict is published as
//! span kind [`MERGE_CONFIDENCE`] (source `spiral`, stage Merge), so it
//! persists beside the merge and release bookkeeping and folds into the
//! item view. The check-run publishing lives in `spiral-exec`; this
//! module owns the computation and the span codec.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::{span_id, ItemRef, Span, Stage};
use crate::verify::verdict_from_span;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The span kind the ingest appends when a confidence assessment is
/// published (issue #211): the verdict rides the trace, the check run on
/// the pull request is its GitHub-facing shadow.
pub const MERGE_CONFIDENCE: &str = "merge_confidence";
/// The span kind the ingest appends when the merge gate refuses a merge
/// (issue #211): the refusal is a fact of the pipeline, never a silent skip.
pub const MERGE_REFUSED: &str = "merge_refused";
/// The span kind the ingest appends when a check-run write fails in a way
/// that suppresses it (a soft-deleted repo, revoked credentials): the
/// failure is visible in the fold, never a silent no-op (issue #211).
pub const CHECK_WRITE_FAILED: &str = "check_write_failed";

/// The span source every confidence-record span carries - the same
/// `spiral` source the review gate uses; the fold ignores the kinds from
/// any other source, so an agent-injected span can never pose as a verdict.
pub const SOURCE: &str = crate::review::SOURCE;

/// The verdict level of one assessment, serialised in snake_case (`high`,
/// `medium`, `low` - the vocabulary the check run's output and the fold
/// carry). The thresholds live in [`assess`]: a score of 70 or more is
/// high, 40 or more is medium, anything less is low.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    High,
    Medium,
    Low,
}

impl Level {
    /// The stable string form the spans and the API carry.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::High => "high",
            Level::Medium => "medium",
            Level::Low => "low",
        }
    }
}

/// One named component signal of an assessment (issue #211): whether the
/// component (`ci`, `verifier`, `history`) supports the merge, and the
/// score points it contributed. The list is the check run's summary - a
/// reviewer reads which signal failed, not just a score.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signal {
    /// The stable component name.
    pub name: String,
    /// Whether the component supports the merge.
    pub ok: bool,
    /// The points the component contributed to the score.
    pub points: u8,
}

/// The assessment of one work item's merge confidence (issue #211):
/// the 0..=100 score, its [`Level`], the component signals, and the two
/// raw readings the gate also consults (the CI rollup conclusion and the
/// verifier verdict's overall).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assessment {
    /// The score, 0..=100 — `None` when the item's newest run result is
    /// an errored one: a crashed, timed out or killed run yields **no
    /// verification score** (issue #4690). Consumers treat `None` as no
    /// data, never as a value.
    pub score: Option<u8>,
    /// The run-result error that nullified the score, when set.
    pub error: Option<String>,
    /// The verdict level the score folds into; meaningless while the
    /// score is `None` (readers check [`Assessment::error`] first).
    pub level: Level,
    /// The 0..=100 risk score: retry and action-failure penalties plus a
    /// share for missing readings - beyond a policy risk ceiling the gate
    /// refuses regardless of the confidence score.
    pub risk: u8,
    /// The newest CI rollup conclusion on the trace (`success`, `failure`,
    /// `pending`, …), `None` when CI never spoke.
    pub ci: Option<String>,
    /// The newest verifier verdict's overall (`pass`, `fail`, …), `None`
    /// when the verifier never spoke.
    pub verifier: Option<String>,
    /// The component signals, in the check run's reading order.
    pub signals: Vec<Signal>,
}

impl Assessment {
    /// The verdict as a check-run conclusion (issue #211): `neutral` when
    /// the signals never spoke (nothing to assess yet), `success` when the
    /// assessment read passing, `failure` otherwise. An errored run (a
    /// `None` score, issue #4690) is no data either: the conclusion stays
    /// `neutral` — never a pass for an errored run, never a fake regression.
    pub fn conclusion(&self) -> &'static str {
        if self.error.is_some() {
            // An errored run's score is null (issue #4690): no data, never
            // a pass, never a numeric regression.
            return "neutral";
        }
        if self.ci.is_none() && self.verifier.is_none() {
            return "neutral";
        }
        match self.level {
            Level::High | Level::Medium => "success",
            Level::Low => "failure",
        }
    }
}

/// The confidence verdict as the fold reads it off a [`MERGE_CONFIDENCE`]
/// span (issue #211): the score and its level, plus the two raw readings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfidenceVerdict {
    /// The score, 0..=100.
    pub score: u8,
    /// The verdict level of the score.
    pub level: Level,
    /// The CI rollup the verdict read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci: Option<String>,
    /// The verifier verdict the verdict read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<String>,
}

// ------------------------------------------------------------ the weights

/// Weight of the CI rollup signal: the strongest single input - a red CI
/// must never fold into a confident verdict.
pub const CI_WEIGHT: u8 = 45;
/// Weight of the verifier verdict signal (issue #211: the independent
/// verifier's accepted verdict is the second verifiable signal).
pub const VERIFIER_WEIGHT: u8 = 30;
/// Partial credit when the verifier skipped (a skip is a verdict - a
/// missing reading is not).
pub const VERIFIER_SKIP: u8 = 15;
/// Weight of the failure-history signal: clean retries and clean actions
/// contribute it in full.
pub const HISTORY_WEIGHT: u8 = 25;
/// Risk penalty per verifier retry.
pub const RISK_PER_RETRY: u8 = 20;
/// Risk penalty per failed discrete action (issue #151's vocabulary).
pub const RISK_PER_ACTION_FAILURE: u8 = 10;
/// Risk penalty when CI never completed a rollup on the trace.
pub const RISK_CI_MISSING: u8 = 20;
/// Risk penalty when the verifier never produced a readable verdict.
pub const RISK_VERIFIER_MISSING: u8 = 10;

/// The score thresholds between the levels (see [`Level`]).
const HIGH_THRESHOLD: u8 = 70;
const MEDIUM_THRESHOLD: u8 = 40;

/// Assess one work item's merge confidence from its spans (issue #211).
/// The newest reading of each signal wins: the CI rollup is the newest
/// `ci_completed`'s `attrs.conclusion`, the verifier verdict the newest
/// readable `verdict` span's overall, and the failure history the retry
/// and action-failure counts over every span in trace order.
///
/// This is the item-wide assessment - every head's readings compete.
/// The check run and the gate read [`assess_for_head`], which scopes the
/// signal readings to one commit.
pub fn assess(spans: &[Span]) -> Assessment {
    assess_for_head(spans, None)
}

/// The newest run's error, as the classified outcome states it (issue
/// #4690): a run whose result carries a real failure — a crash, a
/// timeout, a signal kill, the verifier's own refusal — returns why.
/// A run that shipped, answered, changed nothing or split clears it.
/// The classified [`crate::scorecard::classify_outcome`] verdict is the
/// single source of truth the scorer consumes, never a re-derivation.
pub fn run_error_of(spans: &[Span]) -> Option<String> {
    let card = crate::scorecard::scorecards(spans).pop()?;
    if !card.classification.is_failure {
        return None;
    }
    Some(
        card.failure_reason
            .clone()
            .filter(|reason| !reason.trim().is_empty())
            .or_else(|| {
                card.failed_step
                    .clone()
                    .map(|step| format!("run failed at {step}"))
            })
            .unwrap_or_else(|| String::from("run failed")),
    )
}

/// Assess the merge confidence of one commit's readings (issue #211):
/// the same fold as [`assess`], with the CI rollup and the verifier
/// verdict read only from spans that carry no `attrs.sha` or carry
/// exactly `head` - a force-push moved the readings' commits, and a
/// green rollup from an abandoned commit must never vouch for the new
/// head. The failure history (the retry and action-failure counts)
/// stays item-wide: the journey to this head is the history, whatever
/// its earlier commits.
///
/// `None` reads item-wide (the [`assess`] behavior).
pub fn assess_for_head(spans: &[Span], head: Option<&str>) -> Assessment {
    let on_head = |span: &Span| match head {
        None => true,
        // A span without a sha attr carries no commit claim, so it
        // reads from anywhere; one with a sha reads only on a match.
        Some(head) => span
            .attrs
            .get("sha")
            .and_then(Value::as_str)
            .is_none_or(|sha| sha == head),
    };
    let mut ci: Option<String> = None;
    let mut verifier: Option<String> = None;
    let mut retries = 0u8;
    let mut action_failures = 0u8;
    for span in spans {
        match span.kind.as_str() {
            "ci_completed" => {
                if on_head(span) {
                    if let Some(conclusion) = span.attrs.get("conclusion").and_then(Value::as_str) {
                        ci = Some(conclusion.to_string());
                    }
                }
            }
            "verdict" => {
                if let Some(verdict) = verdict_from_span(span) {
                    let overall = verdict.overall.as_str().to_string();
                    // The failure history is item-wide: a fail verdict is
                    // a spent retry whatever it judged.
                    if overall == "fail" {
                        retries += 1;
                    }
                    if on_head(span) {
                        verifier = Some(overall);
                    }
                }
            }
            "action_failed"
                if span.attrs.get("status").and_then(Value::as_str) == Some("failed") =>
            {
                action_failures += 1;
            }
            // Every other kind is out of the assessment's vocabulary.
            _ => {}
        }
    }
    let ci_ok = ci.as_deref() == Some("success");
    let verifier_ok = verifier.as_deref() == Some("pass");
    let verifier_skipped = verifier.as_deref() == Some("skipped");

    let ci_points = if ci_ok { CI_WEIGHT } else { 0 };
    let verifier_points = if verifier_ok {
        VERIFIER_WEIGHT
    } else if verifier_skipped {
        VERIFIER_SKIP
    } else {
        0
    };
    let history_points = HISTORY_WEIGHT.saturating_sub(retries * 5 + action_failures * 5);
    let score = ci_points
        .saturating_add(verifier_points)
        .saturating_add(history_points);
    let level = if score >= HIGH_THRESHOLD {
        Level::High
    } else if score >= MEDIUM_THRESHOLD {
        Level::Medium
    } else {
        Level::Low
    };
    // The null rule (issue #4690): the item's newest run result carries a
    // real failure — the run never produced a trustworthy result, so the
    // signals' arithmetic cannot be a verification score. The error is
    // attached and the score is no number.
    let run_error = run_error_of(spans);
    let score = if run_error.is_some() {
        None
    } else {
        Some(score)
    };
    let risk = (retries * RISK_PER_RETRY)
        .saturating_add(action_failures * RISK_PER_ACTION_FAILURE)
        .saturating_add(if ci.is_none() { RISK_CI_MISSING } else { 0 })
        .saturating_add(if verifier.is_none() {
            RISK_VERIFIER_MISSING
        } else {
            0
        });
    Assessment {
        score,
        error: run_error,
        level,
        risk,
        ci,
        verifier,
        signals: vec![
            Signal {
                name: "ci".into(),
                ok: ci_ok,
                points: ci_points,
            },
            Signal {
                name: "verifier".into(),
                ok: verifier_ok,
                points: verifier_points,
            },
            Signal {
                name: "history".into(),
                ok: history_points == HISTORY_WEIGHT,
                points: history_points,
            },
        ],
    }
}

/// The confidence verdict a [`MERGE_CONFIDENCE`] span carries, read back
/// off its attrs (`None` when the span is not one, or its payload is not
/// a readable verdict - one broken line is skipped, never an error).
pub fn verdict_of_span(span: &Span) -> Option<ConfidenceVerdict> {
    if span.source != SOURCE || span.kind != MERGE_CONFIDENCE {
        return None;
    }
    // A null score (an errored run, issue #4690) reads None too: no
    // numeric verdict exists for the item to read back.
    let score = span.attrs.get("score")?.as_u64()?;
    if score > 100 {
        return None;
    }
    let level = match span.attrs.get("level").and_then(Value::as_str) {
        Some("high") => Level::High,
        Some("medium") => Level::Medium,
        Some("low") => Level::Low,
        _ => return None,
    };
    Some(ConfidenceVerdict {
        score: score as u8,
        level,
        ci: span
            .attrs
            .get("ci")
            .and_then(Value::as_str)
            .map(str::to_string),
        verifier: span
            .attrs
            .get("verifier")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// The refusal reasons a [`MERGE_REFUSED`] span carries, in record order
/// (`None` when the span is not one, or the reason list is unreadable).
pub fn refusal_of_span(span: &Span) -> Option<Vec<String>> {
    if span.source != SOURCE || span.kind != MERGE_REFUSED {
        return None;
    }
    let reasons: Vec<String> = match span.attrs.get("reasons")? {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => return None,
    };
    if reasons.is_empty() {
        return None;
    }
    Some(reasons)
}

/// The failure reason a [`CHECK_WRITE_FAILED`] span carries (`None` when
/// the span is not one, or the reason is empty - no reason is no record).
pub fn write_failure_of_span(span: &Span) -> Option<String> {
    if span.source != SOURCE || span.kind != CHECK_WRITE_FAILED {
        return None;
    }
    span.attrs
        .get("reason")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

// ------------------------------------------------------------------ spans

fn attrs_of(extra: &[(&str, Value)]) -> Map<String, Value> {
    let mut map = Map::new();
    for (key, value) in extra {
        map.insert((*key).to_string(), value.clone());
    }
    map
}

/// One spiral-record span as the trace stores it (source [`SOURCE`], the
/// stage the record belongs to, factory-stamped; the id dedupes, so the
/// same record appended twice lands once).
fn record_span(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    kind: &str,
    seed: &str,
    stage: Stage,
    attrs: Vec<(&str, Value)>,
) -> Span {
    Span::new(
        span_id(SOURCE, seed),
        ts.to_string(),
        Some(item.clone()),
        None,
        stage,
        kind,
        SOURCE,
        factory_version,
        attrs_of(&attrs),
    )
}

/// The [`MERGE_CONFIDENCE`] span the ingest appends before the check-run
/// writes (issue #211: the intent is on the trace first, so a crashed
/// write has its handle). The id carries the head SHA, the score and the
/// risk - one verdict record per (assessed commit, computed verdict): a
/// reading that changes (CI completes) lands as its own record, the
/// fold reads the newest, and a repeat pass lands as a duplicate.
pub fn span_merge_confidence(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    sha: &str,
    assessment: &Assessment,
    external_id: &str,
) -> Span {
    let id_seed = format!(
        "{MERGE_CONFIDENCE}:{item}:{sha}:{}:{}",
        assessment
            .score
            .map(|s| s.to_string())
            .unwrap_or_else(|| "none".into()),
        assessment.risk
    );
    record_span(
        ts,
        item,
        factory_version,
        MERGE_CONFIDENCE,
        &id_seed,
        Stage::Merge,
        vec![
            ("sha", json!(sha)),
            ("score", json!(assessment.score)),
            ("error", json!(assessment.error)),
            ("level", json!(assessment.level.as_str())),
            ("risk", json!(assessment.risk)),
            ("ci", json!(assessment.ci)),
            ("verifier", json!(assessment.verifier)),
            ("external_id", json!(external_id)),
        ],
    )
}

/// The [`MERGE_REFUSED`] span the ingest appends when the merge gate
/// refuses a merged-pr fact (issue #211): the merge is real on GitHub;
/// the reasons say why the item does not ride it. The id carries the
/// reasons in the gate's own order - one refusal record per
/// (item, pr, reason set).
pub fn span_merge_refused(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    pr: u64,
    sha: &str,
    reasons: &[String],
) -> Span {
    let joined = reasons.join(",");
    let id_seed = format!("{MERGE_REFUSED}:{item}:{pr}:{joined}");
    record_span(
        ts,
        item,
        factory_version,
        MERGE_REFUSED,
        &id_seed,
        Stage::Merge,
        vec![
            ("pr", json!(pr)),
            ("sha", json!(sha)),
            ("reasons", json!(reasons)),
        ],
    )
}

/// The [`CHECK_WRITE_FAILED`] span the ingest appends when a check-run
/// write is suppressed or exhausts its retries (issue #211): the failure
/// surfaces in the fold instead of a silent no-op. The id carries the
/// external id, the phase and the reason.
pub fn span_check_write_failed(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    external_id: &str,
    phase: &str,
    reason: &str,
) -> Span {
    let id_seed = format!("{CHECK_WRITE_FAILED}:{item}:{external_id}:{phase}:{reason}");
    record_span(
        ts,
        item,
        factory_version,
        CHECK_WRITE_FAILED,
        &id_seed,
        Stage::Merge,
        vec![
            ("external_id", json!(external_id)),
            ("phase", json!(phase)),
            ("reason", json!(reason)),
        ],
    )
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn span(source: &str, kind: &str, attrs: Vec<(&str, Value)>) -> Span {
        let mut map = Map::new();
        for (key, value) in attrs {
            map.insert(key.to_string(), value);
        }
        Span::new(
            "0123456789abcdef".to_string(),
            "2026-12-15T10:00:00Z".to_string(),
            Some(ItemRef::parse("octo/sp#1").unwrap()),
            None,
            Stage::Verify,
            kind,
            source,
            "factory-1",
            map,
        )
    }

    fn item() -> ItemRef {
        ItemRef::parse("octo/sp#1").unwrap()
    }

    // ---- the null rule's regression set (issue #4690) ----------------

    /// The spans of one errored run: the runner stopped it with its own
    /// failure named and the failing step attached (a crash-then-finish,
    /// the shape `rust/crates/spiral-core/src/failed_step.rs` reads).
    /// Each span carries its run number and an ascending ts — the fold's
    /// window facts.
    fn failed_run_spans() -> Vec<Span> {
        let base = |index: usize, kind: &str, attrs: Vec<(&str, Value)>| {
            let mut s = span("test", kind, attrs);
            s.run = Some(7);
            s.ts = format!("2026-12-15T10:00:{:02}Z", index);
            s
        };
        vec![
            base(1, "run_started", vec![("run", json!(7))]),
            base(
                2,
                "ci_completed",
                vec![("conclusion", json!("success")), ("sha", json!("a"))],
            ),
            base(
                3,
                "verdict",
                vec![("overall", json!("pass")), ("sha", json!("a"))],
            ),
            base(
                4,
                "action_failed",
                vec![("status", json!("failed")), ("step", json!("verify"))],
            ),
            base(
                5,
                "run_finished",
                vec![
                    ("run", json!(7)),
                    ("status", json!("failed")),
                    ("failed_step", json!("verify")),
                ],
            ),
        ]
    }

    #[test]
    fn a_failed_run_yields_a_null_score_with_the_error_attached() {
        // The run produced no usable output: the signals' arithmetic must
        // never become a verification score (the average-inflation trap).
        let a = assess(&failed_run_spans());
        assert_eq!(
            a.error.as_deref(),
            Some("real_failure"),
            "the reason comes from the classified outcome (issue #212)"
        );
        assert_eq!(a.score, None, "a failed run is never scored");
        assert_eq!(a.conclusion(), "neutral");
    }

    #[test]
    fn a_failed_run_then_a_shipping_run_clears_the_error() {
        // The trajectory carries the failure and the recovery: only the
        // newest run result decides.
        let mut spans = failed_run_spans();
        let recover = |index: usize| {
            let mut s = span("test", "run_started", vec![("run", json!(8))]);
            s.run = Some(8);
            s.ts = format!("2026-12-15T10:00:{:02}Z", index);
            s
        };
        let mut finished = recover(7);
        finished.kind = "run_finished".into();
        finished.attrs = {
            let mut map = serde_json::Map::new();
            map.insert("run".to_string(), json!(8));
            map.insert("status".to_string(), json!("success"));
            map
        };
        spans.push(recover(6));
        spans.push(finished);
        let a = assess(&spans);
        assert_eq!(a.error, None, "the newest run result decided");
        // The score returns to the whole item's signal arithmetic — the
        // errored run is no longer the newest result (the history keeps
        // the item-wide retry/action tally: 100 - 5 for the failed action).
        assert_eq!(a.score, Some(95));
    }

    #[test]
    fn the_head_scopes_the_signal_readings() {
        // Green CI and a passing verdict belong to the abandoned head;
        // the pushed head has spoken nothing. The readings must not
        // vouch for the new head; the history still sees the spent
        // retry on the old one.
        let spans = vec![
            span(
                "test",
                "verdict",
                vec![("overall", json!("fail")), ("sha", json!("old"))],
            ),
            span(
                "test",
                "verdict",
                vec![("overall", json!("pass")), ("sha", json!("old"))],
            ),
            span(
                "test",
                "ci_completed",
                vec![("conclusion", json!("success")), ("sha", json!("old"))],
            ),
        ];
        let a = assess_for_head(&spans, Some("new"));
        assert_eq!(a.ci, None, "the abandoned commit's rollup never vouches");
        assert_eq!(
            a.verifier, None,
            "the abandoned commit's verdict never vouches"
        );
        assert_eq!(
            a.risk,
            RISK_PER_RETRY + RISK_CI_MISSING + RISK_VERIFIER_MISSING,
            "the history stays item-wide; the silent head adds its own risk"
        );
        // The same trace read item-wide keeps all its readings.
        let wide = assess(&spans);
        assert_eq!(wide.ci.as_deref(), Some("success"));
        assert_eq!(wide.verifier.as_deref(), Some("pass"));
        // A span without a sha claim reads from anywhere.
        let headless = std::iter::once(span("test", "verdict", vec![("overall", json!("pass"))]))
            .chain(spans)
            .collect::<Vec<_>>();
        let scoped = assess_for_head(&headless, Some("new"));
        assert_eq!(scoped.verifier.as_deref(), Some("pass"));
    }

    #[test]
    fn a_green_ci_and_a_passing_verdict_score_high() {
        let spans = vec![
            span("test", "run_started", vec![]),
            span(
                "test",
                "verdict",
                vec![("overall", json!("pass")), ("sha", json!("a"))],
            ),
            span(
                "test",
                "ci_completed",
                vec![("conclusion", json!("success"))],
            ),
        ];
        let a = assess(&spans);
        assert_eq!(a.ci.as_deref(), Some("success"));
        assert_eq!(a.verifier.as_deref(), Some("pass"));
        assert_eq!(a.score, Some(CI_WEIGHT + VERIFIER_WEIGHT + HISTORY_WEIGHT));
        assert_eq!(a.level, Level::High);
        assert_eq!(a.risk, 0);
        assert_eq!(a.conclusion(), "success");
    }

    #[test]
    fn a_failed_ci_is_not_confident() {
        let spans = vec![
            span(
                "test",
                "verdict",
                vec![("overall", json!("pass")), ("sha", json!("a"))],
            ),
            span(
                "test",
                "ci_completed",
                vec![("conclusion", json!("failure"))],
            ),
        ];
        let a = assess(&spans);
        assert_eq!(a.ci.as_deref(), Some("failure"));
        assert_eq!(a.score, Some(VERIFIER_WEIGHT + HISTORY_WEIGHT));
        assert_eq!(a.level, Level::Medium);
        assert!(!a
            .signals
            .iter()
            .any(|signal| signal.name == "ci" && signal.ok));
        assert_eq!(
            a.conclusion(),
            "success",
            "medium is still a complete reading"
        );
    }

    #[test]
    fn a_silent_trace_is_neutral_low_and_risky() {
        let spans = vec![span("test", "run_started", vec![])];
        let a = assess(&spans);
        assert_eq!(a.ci, None);
        assert_eq!(a.verifier, None);
        assert_eq!(a.score, Some(HISTORY_WEIGHT));
        assert_eq!(a.level, Level::Low);
        assert_eq!(a.conclusion(), "neutral");
        assert_eq!(a.risk, RISK_CI_MISSING + RISK_VERIFIER_MISSING);
    }

    #[test]
    fn retries_and_action_failures_press_the_score_down() {
        let spans = vec![
            span(
                "test",
                "verdict",
                vec![("overall", json!("fail")), ("sha", json!("a"))],
            ),
            span(
                "test",
                "action_failed",
                vec![("status", json!("failed")), ("tool", json!("edit"))],
            ),
            span(
                "test",
                "verdict",
                vec![("overall", json!("pass")), ("sha", json!("b"))],
            ),
            span(
                "test",
                "ci_completed",
                vec![("conclusion", json!("success"))],
            ),
        ];
        let a = assess(&spans);
        // one retry and one action failure lose 10 of the history points
        assert_eq!(
            a.score,
            Some(CI_WEIGHT + VERIFIER_WEIGHT + HISTORY_WEIGHT - 10)
        );
        assert!(a.risk >= RISK_PER_RETRY + RISK_PER_ACTION_FAILURE);
    }

    #[test]
    fn a_skipped_verdict_carries_partial_credit() {
        let spans = vec![span(
            "test",
            "verdict",
            vec![("overall", json!("skipped")), ("sha", json!("a"))],
        )];
        let a = assess(&spans);
        assert_eq!(a.verifier.as_deref(), Some("skipped"));
        let verifier = a
            .signals
            .iter()
            .find(|signal| signal.name == "verifier")
            .expect("the verifier signal is always present");
        assert!(verifier.points >= VERIFIER_SKIP);
        assert!(!verifier.ok);
    }

    #[test]
    fn the_verdict_span_round_trips_through_the_store() {
        let item = item();
        let assessment = Assessment {
            score: Some(75),
            error: None,
            level: Level::High,
            risk: 10,
            ci: Some("success".into()),
            verifier: Some("pass".into()),
            signals: Vec::new(),
        };
        let span = span_merge_confidence(
            "2026-12-15T10:00:00Z",
            &item,
            "factory-1",
            "abc123",
            &assessment,
            "spiral:octo/sp#1:attempt:2",
        );
        assert_eq!(span.kind, MERGE_CONFIDENCE);
        assert_eq!(span.source, SOURCE);
        assert_eq!(
            span.attrs.get("external_id").unwrap(),
            "spiral:octo/sp#1:attempt:2"
        );
        assert_eq!(span.attrs.get("sha").unwrap(), "abc123");
        let verdict = verdict_of_span(&span).expect("the span reads back");
        assert_eq!(verdict.score, 75);
        assert_eq!(verdict.level, Level::High);
        assert_eq!(verdict.ci.as_deref(), Some("success"));
        assert_eq!(verdict.verifier.as_deref(), Some("pass"));
    }

    #[test]
    fn a_foreign_source_or_broken_payload_is_no_verdict() {
        let item = item();
        let mut span = span_merge_confidence(
            "2026-12-15T10:00:00Z",
            &item,
            "factory-1",
            "abc",
            &Assessment {
                score: Some(75),
                error: None,
                level: Level::High,
                risk: 0,
                ci: None,
                verifier: None,
                signals: Vec::new(),
            },
            "spiral:x",
        );
        assert!(verdict_of_span(&span).is_some());
        span.source = "github".into();
        assert!(verdict_of_span(&span).is_none());
        let mut missing = span.clone();
        missing.source = SOURCE.into();
        missing.attrs.remove("score");
        assert!(verdict_of_span(&missing).is_none());
        let mut over = span.clone();
        over.source = SOURCE.into();
        over.attrs.insert("score".into(), json!(101));
        assert!(verdict_of_span(&over).is_none());
    }

    #[test]
    fn the_refusal_span_carries_the_reasons() {
        let span = span_merge_refused(
            "2026-12-15T10:00:00Z",
            &item(),
            "factory-1",
            42,
            "abc",
            &[
                "confidence_below_threshold".to_string(),
                "verifier_not_accepted".to_string(),
            ],
        );
        assert_eq!(refusal_of_span(&span).expect("the reasons read").len(), 2);
        // The same refusal dedupes to the same id on a later pass - the id
        // carries item, pr and the reason set, never the timestamp.
        let again = span_merge_refused(
            "2026-12-15T11:00:00Z",
            &item(),
            "factory-2",
            42,
            "abc",
            &[
                "confidence_below_threshold".to_string(),
                "verifier_not_accepted".to_string(),
            ],
        );
        assert_eq!(span.id, again.id, "one refusal record per item/pr/reasons");
    }

    #[test]
    fn the_write_failure_span_surfaces_a_suppressed_write() {
        let failure = span_check_write_failed(
            "2026-12-15T10:00:00Z",
            &item(),
            "factory-1",
            "spiral:octo/sp#1:attempt:1",
            "start",
            "404: Repository not found",
        );
        assert_eq!(
            write_failure_of_span(&failure).as_deref(),
            Some("404: Repository not found")
        );
        assert_eq!(failure.attrs.get("phase").unwrap(), "start");
        assert!(write_failure_of_span(&span("test", "run_started", vec![])).is_none());
    }
}
