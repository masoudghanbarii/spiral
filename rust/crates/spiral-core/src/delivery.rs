//! spiral_core::delivery — the Delivery Quality Score (DQS) policy
//! (spiral #91): per closed issue, two points per verified delivery gate
//! and a named gap for every failed one.
//!
//!   - D1 implemented on master: the merge commit is contained in the
//!     master tip (compare status `ahead`);
//!   - D2 released: some release's target commit descends from the merge
//!     commit (compare `ahead` or identical);
//!   - D3 deployed: the repo's `deployed` marker (when the target ships a
//!     deploy step — `cd = true`) descends from the merge commit;
//!     targets without a deploy step scale the maximum by two points;
//!   - D4 verified at ship: a green FULL `ci` run exists on the released
//!     tree (incl. the landed-commit proof run);
//!   - D5 runtime-asserted: the issue's surface probe returned 200
//!     (optional — `None` skips the check and its points, scaling the
//!     maximum like D3).
//!
//! Pure: facts in, score and gaps out — the GitHub reads and probes live
//! in spiral-exec::deliveries (issue #91).

use crate::span::{Span, Stage};
use serde::Serialize;
use serde_json::{json, Map};

/// The two-point delivery gates, in audit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryGate {
    MergedOnMaster,
    Released,
    Deployed,
    VerifiedAtShip,
    RuntimeAsserted,
}

impl DeliveryGate {
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryGate::MergedOnMaster => "merged_on_master",
            DeliveryGate::Released => "released",
            DeliveryGate::Deployed => "deployed",
            DeliveryGate::VerifiedAtShip => "verified_at_ship",
            DeliveryGate::RuntimeAsserted => "runtime_asserted",
        }
    }
}

/// A failed gate, with the reason vocabulary the audit used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct DeliveryGap {
    pub gate: DeliveryGate,
    pub detail: String,
}

/// The collected facts for one closed issue. `None` facts are gates the
/// sweep could not observe (e.g. no deploy step, no probe URL) — they
/// scale the maximum instead of failing the issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryFact {
    pub repo: String,
    pub issue: u64,
    /// The squashed/merge commit resolved for the issue (`None` = the
    /// issue never landed a merge on master — the worst gap).
    pub merge_sha: Option<String>,
    pub master_tip_sha: String,
    /// `true` when the merge commit is contained in the master tip
    /// (compare status `ahead` from `merge...tip`).
    pub merged_on_master: Option<bool>,
    /// One release whose target commit contains the merge commit.
    pub released: Option<String>,
    /// `deployed`-marker containment, only for `cd = true` targets.
    pub deployed: Option<bool>,
    /// A green FULL ci run on the released tree sha.
    pub ci_green_on_released_tree: Option<bool>,
    /// The surfaced probe result (HTTP 200), when a probe URL exists.
    pub probe_ok: Option<bool>,
}

/// The per-issue verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryVerdict {
    pub repo: String,
    pub issue: u64,
    pub score: u8,
    pub max: u8,
    pub gaps: Vec<DeliveryGap>,
}

/// One gate's outcome applied to the score: +2 on pass, a gap on fail,
/// and absent gates scale the maximum instead of failing.
fn push_gate(
    fact: Option<bool>,
    applies: bool,
    gate: DeliveryGate,
    detail: &str,
    gaps: &mut Vec<DeliveryGap>,
    score: &mut u8,
    max: &mut u8,
) {
    if !applies {
        return;
    }
    *max += 2;
    match fact {
        Some(true) => *score += 2,
        Some(false) => gaps.push(DeliveryGap {
            gate,
            detail: detail.to_string(),
        }),
        None => gaps.push(DeliveryGap {
            gate,
            detail: format!("{detail} (unobserved)"),
        }),
    }
}

/// Classify one closed issue into its DQS verdict.
///   - `releases`: (tag, target_commit) pairs, newest first;
///   - `has_deploy_step`: the factory target's `cd = true`;
///   - `ci_green_on_released_tree`: a green FULL ci run on the released
///     tree; `None` when no release was found (the gate folds into D2);
///   - `probe_ok`: `None` when the target has no probe URL.
pub fn classify(
    repo: &str,
    issue: u64,
    fact: &DeliveryFact,
    releases: &[(String, String)],
    has_deploy_step: bool,
    ci_green_on_released_tree: Option<bool>,
    probe_ok: Option<bool>,
) -> DeliveryVerdict {
    let mut score: u8 = 0;
    let mut max: u8 = 0;
    let mut gaps: Vec<DeliveryGap> = Vec::new();

    // D1 implemented on master.
    let on_master = fact.merged_on_master;
    push_gate(
        on_master,
        true,
        DeliveryGate::MergedOnMaster,
        "no merged pull request found on master for this issue",
        &mut gaps,
        &mut score,
        &mut max,
    );
    // D2 released: one release whose target commit contains the merge.
    let released = fact.released.is_some();
    push_gate(
        Some(released),
        true,
        DeliveryGate::Released,
        "no release contains the merge commit",
        &mut gaps,
        &mut score,
        &mut max,
    );
    // D3 deployed: only for targets with a deploy step.
    let deployed_applies = has_deploy_step;
    push_gate(
        fact.deployed,
        deployed_applies,
        DeliveryGate::Deployed,
        "merged but the `deployed` marker has not reached the merge",
        &mut gaps,
        &mut score,
        &mut max,
    );
    // D4 verified at ship: full CI green on the released tree.
    let ci_applies = released;
    push_gate(
        ci_green_on_released_tree,
        ci_applies,
        DeliveryGate::VerifiedAtShip,
        "no green full ci run on the released tree",
        &mut gaps,
        &mut score,
        &mut max,
    );
    // D5 runtime-asserted: present only when a probe URL exists.
    push_gate(
        probe_ok,
        probe_ok.is_some(),
        DeliveryGate::RuntimeAsserted,
        "the live-surface probe failed",
        &mut gaps,
        &mut score,
        &mut max,
    );
    let _ = releases;
    DeliveryVerdict {
        repo: repo.to_string(),
        issue,
        score,
        max,
        gaps,
    }
}

// ----------------------------------------------------------------- spans

fn attrs(extra: &[(&str, serde_json::Value)]) -> Map<String, serde_json::Value> {
    let mut map = Map::new();
    for (k, v) in extra {
        map.insert((*k).to_string(), v.clone());
    }
    map
}

/// `delivery_verified` — a closed issue passed every applied gate at the
/// observed DQS.
pub fn delivery_verified_span(
    ts: &str,
    factory_version: &str,
    repo: &str,
    issue: u64,
    score: u8,
    max: u8,
) -> Span {
    let item = format!("{repo}#{issue}");
    Span::new(
        crate::span::span_id("spiral", &format!("{}|delivery_verified|{}", ts, item)),
        ts.to_string(),
        crate::span::ItemRef::parse(&item).ok(),
        None,
        Stage::Intake,
        "delivery_verified",
        "spiral",
        factory_version,
        attrs(&[("dqs", json!(score)), ("max", json!(max))]),
    )
}

/// `delivery_gap` — one or more gates failed; the gaps list names them.
pub fn delivery_gap_span(
    ts: &str,
    factory_version: &str,
    repo: &str,
    issue: u64,
    score: u8,
    max: u8,
    gaps: &[DeliveryGap],
) -> Span {
    let item = format!("{repo}#{issue}");
    Span::new(
        crate::span::span_id("spiral", &format!("{}|delivery_gap|{}", ts, item)),
        ts.to_string(),
        crate::span::ItemRef::parse(&item).ok(),
        None,
        Stage::Intake,
        "delivery_gap",
        "spiral",
        factory_version,
        attrs(&[
            ("dqs", json!(score)),
            ("max", json!(max)),
            (
                "gaps",
                json!(gaps
                    .iter()
                    .map(|g| json!({"gate": g.gate.as_str(), "detail": g.detail}))
                    .collect::<Vec<_>>()),
            ),
        ]),
    )
}
