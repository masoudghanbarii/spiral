//! spiral_core::confidence_gate - the gated auto-merge policy (issue #211).
//!
//! A target's confidence gate says what "safe to merge" means *before*
//! the merge rides: a minimum confidence score, the check names that
//! must be present on the pull request, a required verifier verdict, a
//! risk ceiling - each a verifiable signal, never a blanket merge-on-
//! green (CI alone may be weak or absent). The policy lives in the
//! factory definition (a `[confidence_gate]` table per target, or one
//! factory-wide default every target without its own inherits) and is
//! evaluated by a pure gate the ingest consults before recording a
//! `pr_merged` fact. It stands beside the other gates - the human
//! review gate (issue #129), the flag gate (issue #238), the standing
//! merge authorization (issue #229) and the deterministic tripwire
//! (issue #235) - none of which it replaces or re-answers.
//!
//! Like the whole core: no I/O, no clock - time is a parameter.

use serde::{Deserialize, Serialize};

/// The policy's mode, the factory's own vocabulary (ADR-0001 D10):
///
/// - `off`: no confidence reporting, no gate - exactly the pre-#211
///   behavior, the default so an existing factory needs no edit;
/// - `shadow`: compute, publish the confidence check run and record the
///   `<confidence span>` - but never block a merge (the promotion
///   window: the verdicts are visible while everything still merges);
/// - `on`: the gate is live - a merge below the policy's signals refuses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Off,
    Shadow,
    On,
}

impl Mode {
    /// The mode string the policy serialises.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Shadow => "shadow",
            Mode::On => "on",
        }
    }
}

/// The merge policy of one target (issue #211). Every threshold is a
/// verifiable signal or a limit over one; the zero-value policy (`off`,
/// no thresholds) is the neutral default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfidenceGatePolicy {
    /// The mode (`off` | `shadow` | `on`); absent means [`Mode::Off`].
    #[serde(default)]
    pub mode: Mode,
    /// The smallest confidence score (0..=100) a merge rides; absent
    /// means the score gates nothing (`shadow` still publishes it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_confidence: Option<u8>,
    /// The check names that must be present on the pull request's rollup
    /// for the merge to ride - a missing required check is a refusal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_checks: Vec<String>,
    /// Whether the verifier's verdict must read `pass` on the head being
    /// merged (issue #211: the independent verifier's signal).
    #[serde(default)]
    pub require_verifier: bool,
    /// The risk score ceiling (0..=100); a higher risk refuses regardless
    /// of the confidence score.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_ceiling: Option<u8>,
    /// The check run's name on the pull request (issue #211). Absent
    /// means the default name; the CI-optimizer's allowlist never reads
    /// it (the run is Spiral's own report, not a CI job).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_name: Option<String>,
}

impl ConfidenceGatePolicy {
    /// The policy resolved for `target`'s repo (issue #211): the
    /// target's own `confidence_gate` table when it carries one, else the
    /// factory-wide default, else `None` - the capability off.
    pub fn for_target(
        target_policy: Option<&ConfidenceGatePolicy>,
        factory_default: Option<&ConfidenceGatePolicy>,
    ) -> Option<ConfidenceGatePolicy> {
        target_policy.cloned().or_else(|| factory_default.cloned())
    }

    /// The check name the target's check run carries (issue #211).
    pub fn check_run_name(&self) -> &str {
        self.check_name.as_deref().unwrap_or(DEFAULT_CHECK_NAME)
    }
}

/// The default check name of the confidence check run (issue #211).
pub const DEFAULT_CHECK_NAME: &str = "spiral/merge-confidence";

/// The verifiable signals one gate evaluation reads (issue #211): the
/// confidence assessment, the CI rollup and check names on the head
/// being merged, and the verifier verdict for that head. `check_names`
/// is the rollup's names - the gate reads the *actual* checks, not what
/// the factory hopes exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateSignals<'a> {
    /// The merge-confidence assessment of the item's spans.
    pub confidence: &'a crate::confidence::Assessment,
    /// The CI rollup conclusion on the merge head (`success`, `failure`,
    /// …), `None` when CI never completed on it.
    pub ci_rollup: Option<&'a str>,
    /// The names of the checks on the merge head.
    pub check_names: &'a [String],
    /// Whether the verifier's verdict for the merge head reads `pass`.
    /// `None` when the verifier never spoke about the head.
    pub verifier_pass: Option<bool>,
}

/// The merge gate's verdict (issue #211): a merge rides only when every
/// configured signal agrees. `Refuse` carries the reasons in the gate's
/// own order - the order of [`self::evaluate`]'s checks - as the stable
/// strings the `<MERGE_REFUSED>` span and the check run's summary carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// All configured gates pass: the merge rides.
    Allow,
    /// The merge refuses; the reasons say what failed, never silently.
    Refuse(Vec<String>),
}

// ------------------------------------------------------- the refusal names

/// The refusal reason when the confidence score is under the threshold.
pub const REFUSAL_CONFIDENCE: &str = "confidence_below_threshold";
/// The refusal reason when CI did not conclude `success` on the head.
pub const REFUSAL_CI: &str = "ci_not_green";
/// The refusal reason prefix for a named required check that is missing;
/// the check name rides after the colon.
pub const REFUSAL_MISSING_CHECK: &str = "required_check_missing";
/// The refusal reason when the verifier's verdict is not a pass and the
/// policy requires one.
pub const REFUSAL_VERIFIER: &str = "verifier_not_accepted";
/// The refusal reason when the risk score is over the ceiling.
pub const REFUSAL_RISK: &str = "risk_above_ceiling";
/// The refusal reason when the item's newest run errored: the run never
/// produced a score, so the gate has insufficient data (issue #4690) —
/// never a pass, never a numeric comparison.
pub const REFUSAL_NO_SCORE: &str = "no_verification_score";

/// One required check's full refusal reason (`required_check_missing:<name>`).
pub fn missing_check_reason(name: &str) -> String {
    format!("{REFUSAL_MISSING_CHECK}:{name}")
}

/// Evaluate the gate over one item's signals (issue #211). Only mode
/// [`Mode::On`] refuses: `off` sees nothing, `shadow` reports. The
/// reasons come back in the gate's own order (confidence, CI, required
/// checks, verifier, risk), so the recorded refusal is stable across
/// passes - the same refusal dedupes to one span.
pub fn evaluate(policy: &ConfidenceGatePolicy, signals: &GateSignals) -> Verdict {
    if policy.mode != Mode::On {
        return Verdict::Allow;
    }
    let mut reasons = Vec::new();
    // The null rule (issue #4690): a run whose result errored has no
    // verification score — the gate reports insufficient data instead of
    // running any numeric comparison pass or regression.
    match signals.confidence.score {
        None => reasons.push(REFUSAL_NO_SCORE.to_string()),
        Some(score) => {
            if let Some(min) = policy.min_confidence {
                if score < min {
                    reasons.push(REFUSAL_CONFIDENCE.to_string());
                }
            }
        }
    }
    if signals.ci_rollup != Some("success") {
        reasons.push(REFUSAL_CI.to_string());
    }
    for name in &policy.required_checks {
        if !signals.check_names.iter().any(|present| present == name) {
            reasons.push(missing_check_reason(name));
        }
    }
    if policy.require_verifier && signals.verifier_pass != Some(true) {
        reasons.push(REFUSAL_VERIFIER.to_string());
    }
    if let Some(ceiling) = policy.risk_ceiling {
        if signals.confidence.risk > ceiling {
            reasons.push(REFUSAL_RISK.to_string());
        }
    }
    if reasons.is_empty() {
        Verdict::Allow
    } else {
        Verdict::Refuse(reasons)
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confidence::{Assessment, Level};

    fn errored() -> Assessment {
        Assessment {
            score: None,
            error: Some("real_failure".into()),
            level: Level::Low,
            risk: 0,
            ci: None,
            verifier: None,
            signals: Vec::new(),
        }
    }

    #[test]
    fn an_errored_run_refuses_as_insufficient_data_never_pass() {
        // The average-inflation trap (issue #4690): the gate never reads a
        // number for an errored run's score - the refusal is the
        // insufficient-data reason, whatever the thresholds would allow.
        let policy = ConfidenceGatePolicy {
            mode: Mode::On,
            min_confidence: Some(40),
            ..ConfidenceGatePolicy::default()
        };
        let verdict = evaluate(
            &policy,
            &GateSignals {
                confidence: &errored(),
                ci_rollup: Some("success"),
                check_names: &[],
                verifier_pass: Some(true),
            },
        );
        assert_eq!(verdict, Verdict::Refuse(vec![REFUSAL_NO_SCORE.to_string()]));
    }

    #[test]
    fn a_comparison_of_two_errored_runs_refuses_instead_of_no_regression() {
        // The no-regression and false-regression traps: two nulls compared
        // in either direction name the missing score alongside whatever
        // else the gate reads - they never land on a pass and never on a
        // numeric regression.
        let errored = errored();
        let policy = ConfidenceGatePolicy {
            mode: Mode::On,
            min_confidence: None,
            ..ConfidenceGatePolicy::default()
        };
        let signals = GateSignals {
            confidence: &errored,
            // The green rollup isolates the null: the only refusal left is
            // the missing score itself.
            ci_rollup: Some("success"),
            check_names: &[],
            verifier_pass: Some(true),
        };
        assert_eq!(
            evaluate(&policy, &signals),
            Verdict::Refuse(vec![REFUSAL_NO_SCORE.to_string()])
        );
        // The reverse direction: the same nulls against a strict risk
        // ceiling refuse as insufficient data too — a missing score can
        // never be carried as a numeric regression or a pass.
        let strict = ConfidenceGatePolicy {
            mode: Mode::On,
            risk_ceiling: Some(0),
            ..ConfidenceGatePolicy::default()
        };
        assert_eq!(
            evaluate(&strict, &signals),
            Verdict::Refuse(vec![REFUSAL_NO_SCORE.to_string()])
        );
    }

    fn assessment(score: u8, risk: u8) -> Assessment {
        Assessment {
            score: Some(score),
            error: None,
            level: if score >= 70 {
                Level::High
            } else if score >= 40 {
                Level::Medium
            } else {
                Level::Low
            },
            risk,
            ci: None,
            verifier: None,
            signals: Vec::new(),
        }
    }

    fn signals<'a>(
        confidence: &'a Assessment,
        ci_rollup: Option<&'a str>,
        check_names: &'a [String],
        verifier_pass: Option<bool>,
    ) -> GateSignals<'a> {
        GateSignals {
            confidence,
            ci_rollup,
            check_names,
            verifier_pass,
        }
    }

    #[test]
    fn the_defaults_are_neutral() {
        let policy: ConfidenceGatePolicy = toml::from_str("").unwrap();
        assert_eq!(policy.mode, Mode::Off);
        assert_eq!(policy.min_confidence, None);
        assert!(!policy.require_verifier);
        assert_eq!(policy.check_run_name(), DEFAULT_CHECK_NAME);
    }

    #[test]
    fn the_policy_parses_the_documented_fields() {
        let policy: ConfidenceGatePolicy = toml::from_str(
            r#"
            mode = "on"
            min_confidence = 70
            required_checks = ["ci", "guard"]
            require_verifier = true
            risk_ceiling = 30
            check_name = "spiral/merge-confidence"
            "#,
        )
        .unwrap();
        assert_eq!(policy.mode, Mode::On);
        assert_eq!(policy.min_confidence, Some(70));
        assert_eq!(
            policy.required_checks,
            vec!["ci".to_string(), "guard".to_string()]
        );
        assert!(policy.require_verifier);
        assert_eq!(policy.risk_ceiling, Some(30));
        assert_eq!(policy.check_run_name(), "spiral/merge-confidence");
    }

    #[test]
    fn an_unknown_field_is_rejected_never_taken() {
        assert!(toml::from_str::<ConfidenceGatePolicy>("mode = \"on\"\nsurprise = true").is_err());
    }

    #[test]
    fn the_target_policy_wins_over_the_factory_default() {
        let target = ConfidenceGatePolicy {
            mode: Mode::On,
            min_confidence: Some(50),
            ..Default::default()
        };
        let factory = ConfidenceGatePolicy {
            mode: Mode::Shadow,
            min_confidence: Some(90),
            ..Default::default()
        };
        assert_eq!(
            ConfidenceGatePolicy::for_target(Some(&target), Some(&factory)).expect("resolves"),
            target
        );
        assert_eq!(
            ConfidenceGatePolicy::for_target(None, Some(&factory)).expect("resolves"),
            factory
        );
        assert_eq!(ConfidenceGatePolicy::for_target(None, None), None);
    }

    #[test]
    fn off_and_shadow_never_refuse() {
        let assessment = assessment(0, 100);
        let checks: Vec<String> = Vec::new();
        for mode in [Mode::Off, Mode::Shadow] {
            let policy = ConfidenceGatePolicy {
                mode,
                min_confidence: Some(100),
                require_verifier: true,
                risk_ceiling: Some(0),
                ..Default::default()
            };
            assert_eq!(
                evaluate(&policy, &signals(&assessment, None, &checks, None)),
                Verdict::Allow,
                "{mode:?} reports, never gates"
            );
        }
    }

    #[test]
    fn on_refuses_below_the_confidence_threshold() {
        let policy = ConfidenceGatePolicy {
            mode: Mode::On,
            min_confidence: Some(70),
            ..Default::default()
        };
        let low = assessment(69, 0);
        let high = assessment(70, 0);
        let checks: Vec<String> = Vec::new();
        assert_eq!(
            evaluate(&policy, &signals(&low, Some("success"), &checks, None)),
            Verdict::Refuse(vec![REFUSAL_CONFIDENCE.to_string()])
        );
        assert_eq!(
            evaluate(&policy, &signals(&high, Some("success"), &checks, None)),
            Verdict::Allow
        );
    }

    #[test]
    fn on_refuses_a_weak_or_absent_ci_rollup() {
        let policy = ConfidenceGatePolicy {
            mode: Mode::On,
            ..Default::default()
        };
        let assessment = assessment(100, 0);
        let checks: Vec<String> = Vec::new();
        assert_eq!(
            evaluate(
                &policy,
                &signals(&assessment, Some("failure"), &checks, None)
            ),
            Verdict::Refuse(vec![REFUSAL_CI.to_string()])
        );
        assert_eq!(
            evaluate(&policy, &signals(&assessment, None, &checks, None)),
            Verdict::Refuse(vec![REFUSAL_CI.to_string()]),
            "no CI is not a green CI - never a blanket merge-on-green"
        );
    }

    #[test]
    fn on_refuses_each_missing_required_check_by_name() {
        let policy = ConfidenceGatePolicy {
            mode: Mode::On,
            required_checks: vec!["ci".to_string(), "guard".to_string()],
            ..Default::default()
        };
        let assessment = assessment(100, 0);
        let checks: Vec<String> = vec!["ci".to_string()];
        assert_eq!(
            evaluate(
                &policy,
                &signals(&assessment, Some("success"), &checks, None)
            ),
            Verdict::Refuse(vec![missing_check_reason("guard")])
        );
        let both: Vec<String> = vec!["ci".to_string(), "guard".to_string()];
        assert_eq!(
            evaluate(&policy, &signals(&assessment, Some("success"), &both, None)),
            Verdict::Allow
        );
    }

    #[test]
    fn on_refuses_without_the_required_verifier_verdict() {
        let policy = ConfidenceGatePolicy {
            mode: Mode::On,
            require_verifier: true,
            ..Default::default()
        };
        let assessment = assessment(100, 0);
        let checks: Vec<String> = Vec::new();
        for verdict in [None, Some(false)] {
            assert_eq!(
                evaluate(
                    &policy,
                    &signals(&assessment, Some("success"), &checks, verdict)
                ),
                Verdict::Refuse(vec![REFUSAL_VERIFIER.to_string()]),
                "verifier {verdict:?} never satisfies a required pass"
            );
        }
        assert_eq!(
            evaluate(
                &policy,
                &signals(&assessment, Some("success"), &checks, Some(true))
            ),
            Verdict::Allow
        );
    }

    #[test]
    fn on_refuses_over_the_risk_ceiling() {
        let policy = ConfidenceGatePolicy {
            mode: Mode::On,
            risk_ceiling: Some(20),
            ..Default::default()
        };
        let risky = assessment(100, 21);
        let safe = assessment(100, 20);
        let checks: Vec<String> = Vec::new();
        assert_eq!(
            evaluate(&policy, &signals(&risky, Some("success"), &checks, None)),
            Verdict::Refuse(vec![REFUSAL_RISK.to_string()])
        );
        assert_eq!(
            evaluate(&policy, &signals(&safe, Some("success"), &checks, None)),
            Verdict::Allow
        );
    }

    #[test]
    fn the_reasons_come_back_in_the_gates_own_order() {
        let policy = ConfidenceGatePolicy {
            mode: Mode::On,
            min_confidence: Some(70),
            required_checks: vec!["ci".to_string(), "guard".to_string()],
            require_verifier: true,
            risk_ceiling: Some(10),
            ..Default::default()
        };
        let assessment = assessment(30, 50);
        let checks: Vec<String> = vec!["guard".to_string()];
        assert_eq!(
            evaluate(
                &policy,
                &signals(&assessment, Some("failure"), &checks, Some(false))
            ),
            Verdict::Refuse(vec![
                REFUSAL_CONFIDENCE.to_string(),
                REFUSAL_CI.to_string(),
                missing_check_reason("ci"),
                REFUSAL_VERIFIER.to_string(),
                REFUSAL_RISK.to_string(),
            ])
        );
    }
}
