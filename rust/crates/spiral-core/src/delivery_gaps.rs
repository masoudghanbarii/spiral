//! spiral_core::delivery_gaps - the gap-to-improvement-issue loop for the
//! delivery-quality sweep (spiral #92, wiring the audit's H1 lineage):
//! each failed delivery gate opens exactly ONE `factory-improvement`
//! issue per (issue, gate) pair, idempotent.
//!
//!   - [`gap_issue_title`], [`gap_issue_body`]: the issue text with the
//!     idempotency marker `<!-- spiral:delivery-gap:"<repo>#<issue>/<gate>" -->`;
//!   - [`gap_issue_label`]: `factory-improvement` (re-exported from the
//!     signatures module's constant);
//!   - [`openings_due`], the pure decision: given the verdict gaps and
//!     the idempotency keys of the already-open gap issues, which ones
//!     the edge (`spiral-cli`) should still open;
//!   - [`delivery_gap_key`], the identity of one gap.
//!
//! Pure: takes the verdict gaps and returns the issue texts - the `gh`
//! effect lives in `spiral-cli` (edge) behind the sweep's mode `on`.

use crate::delivery::{DeliveryGap, DeliveryVerdict};
use crate::signatures::IMPROVE_LABEL;
use serde::Serialize;

/// The label every delivery-quality gap issue carries
/// (`factory-improvement`, the H1/H2 loop's label).
pub fn gap_issue_label() -> &'static str {
    IMPROVE_LABEL
}

/// The idempotency identity of one gap: `<repo>#<issue>/<gate>`.
pub fn delivery_gap_key(repo: &str, issue: u64, gap: &DeliveryGap) -> String {
    format!("{repo}#{issue}/{}", gap.gate.as_str())
}

/// The idempotency marker body line of a gap issue.
pub fn gap_issue_marker(key: &str) -> String {
    format!("<!-- spiral:delivery-gap:'''{key}''' -->").replace("'''", "\"")
}

/// The gap issue's title: repo, issue number, the gate.
pub fn gap_issue_title(verdict: &DeliveryVerdict, gap: &DeliveryGap) -> String {
    format!(
        "delivery-quality gap: {}#{}/{} - {}",
        verdict.repo,
        verdict.issue,
        gap.gate.as_str(),
        gap.detail
    )
}

/// The gap issue's body: provenance, the DQS verdict, the recheck command.
pub fn gap_issue_body(verdict: &DeliveryVerdict, gap: &DeliveryGap) -> String {
    let key = delivery_gap_key(&verdict.repo, verdict.issue, gap);
    let recheck = format!("gh api repos/{}/commits/master", verdict.repo);
    format!(
        "{}\n\n**Delivery Quality Score:** {}/{} for {}#{}.\n\n**The failed gate:** \
         {}\n\n**Recheck:** `{}` - the DQS sweep re-runs on the next push; this issue \
         closes when the sweep reports the gate green.\n\nThis issue is idempotent by the \
         marker above: the sweep never re-opens it while it stays open.\n",
        gap_issue_marker(&key),
        verdict.max,
        verdict.score,
        verdict.repo,
        verdict.issue,
        gap.detail,
        recheck
    )
}

/// One gap the edge should open (the key is not covered by an open gap
/// issue yet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct Opening {
    pub key: String,
    pub repo: String,
    pub issue: u64,
    pub title: String,
    pub body: String,
    pub label: String,
}

/// The pure decision: of the sweep's gaps, which ones still need an open
/// improvement issue. `open_keys` = the idempotency keys parsed from the
/// bodies of the currently-OPEN `factory-improvement` issues.
pub fn openings_due(
    verdict: &DeliveryVerdict,
    open_keys: &std::collections::BTreeSet<String>,
) -> Vec<Opening> {
    verdict
        .gaps
        .iter()
        .map(|gap| {
            let key = delivery_gap_key(&verdict.repo, verdict.issue, gap);
            Opening {
                key: key.clone(),
                repo: verdict.repo.clone(),
                issue: verdict.issue,
                title: gap_issue_title(verdict, gap),
                body: gap_issue_body(verdict, gap),
                label: gap_issue_label().to_string(),
            }
        })
        .filter(|opening| !open_keys.contains(&opening.key))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::DeliveryGate;

    fn verdict_factory(gap: &str) -> DeliveryVerdict {
        DeliveryVerdict {
            repo: "masoudghanbarii/spiral".into(),
            issue: 40,
            score: 6,
            max: 10,
            gaps: vec![DeliveryGap {
                gate: if gap.contains("deployed") {
                    DeliveryGate::Deployed
                } else {
                    DeliveryGate::VerifiedAtShip
                },
                detail: gap.to_string(),
            }],
        }
    }

    #[test]
    fn openings_carry_the_marker_and_the_label() {
        let v = verdict_factory("not deployed");
        let openings = openings_due(&v, &std::collections::BTreeSet::new());
        assert_eq!(openings.len(), 1);
        let opening = &openings[0];
        assert_eq!(opening.label, "factory-improvement");
        assert_eq!(opening.key, "masoudghanbarii/spiral#40/deployed");
        assert!(opening
            .body
            .contains("spiral:delivery-gap:\"masoudghanbarii/spiral#40/deployed\""));
        assert!(opening
            .title
            .starts_with("delivery-quality gap: masoudghanbarii/spiral#40/deployed"));
    }

    #[test]
    fn an_open_gap_issue_suppresses_a_duplicate() {
        let v = verdict_factory("not deployed");
        let mut open = std::collections::BTreeSet::new();
        open.insert("masoudghanbarii/spiral#40/deployed".to_string());
        assert!(openings_due(&v, &open).is_empty());
    }

    #[test]
    fn two_gaps_open_two_issues() {
        let mut v = verdict_factory("not deployed");
        v.gaps = vec![
            DeliveryGap {
                gate: DeliveryGate::Deployed,
                detail: "not deployed".into(),
            },
            DeliveryGap {
                gate: DeliveryGate::VerifiedAtShip,
                detail: "no green full ci run".into(),
            },
        ];
        let openings = openings_due(&v, &std::collections::BTreeSet::new());
        assert_eq!(openings.len(), 2);
        assert!(openings.iter().any(|o| o.key.ends_with("/deployed")));
        assert!(openings
            .iter()
            .any(|o| o.key.ends_with("/verified_at_ship")));
    }
}
