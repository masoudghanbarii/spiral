//! Delivery-quality sweep tests (spiral #91): the pure classifier - one
//! test per gap branch, a full-10 fixture, and the span shapes. Pure: no
//! test spawns a process or uses the network.

use spiral_core::delivery::{
    classify, delivery_gap_span, delivery_verified_span, DeliveryFact, DeliveryGate,
};

fn fact() -> DeliveryFact {
    DeliveryFact {
        repo: "masoudghanbarii/spiral".to_string(),
        issue: 40,
        merge_sha: Some("fed5e5a".into()),
        master_tip_sha: "tip".into(),
        merged_on_master: Some(true),
        released: None, // filled per test
        deployed: None, // None = no deploy step (gate scales down)
        ci_green_on_released_tree: None,
        probe_ok: None, // None = no probe URL (gate scales down)
    }
}

fn releases() -> Vec<(String, String)> {
    vec![("v1".to_string(), "fed5e5a".to_string())]
}

fn classify10(fact: &DeliveryFact) -> spiral_core::delivery::DeliveryVerdict {
    let releases = releases();
    classify(
        fact.repo.as_str(),
        fact.issue,
        fact,
        &releases,
        false,
        fact.ci_green_on_released_tree,
        fact.probe_ok,
    )
}

#[test]
fn full_score_when_every_applied_gate_passes() {
    let mut f = fact();
    f.released = Some("v1".into());
    f.ci_green_on_released_tree = Some(true);
    let v = classify10(&f);
    // cd = false and no probe: three gates applied → max 6, all pass.
    assert_eq!(v.max, 6);
    assert_eq!(v.score, 6);
    assert!(v.gaps.is_empty());
}

#[test]
fn not_merged_is_the_worst_gap() {
    let mut f = fact();
    f.merge_sha = None;
    f.merged_on_master = None;
    f.released = None;
    f.ci_green_on_released_tree = None;
    let v = classify10(&f);
    assert_eq!(v.score, 0);
    assert_eq!(v.max, 4); // merged + released gates; ci folds away (no merge)
    assert!(v
        .gaps
        .iter()
        .any(|g| g.gate == DeliveryGate::MergedOnMaster));
}

#[test]
fn merged_but_not_released_reports_the_release_gap() {
    let mut f = fact();
    f.released = None;
    let v = classify10(&f);
    assert_eq!(v.score, 2);
    assert!(v
        .gaps
        .iter()
        .any(|g| g.gate == DeliveryGate::Released && g.detail.contains("no release contains")));
}

#[test]
fn a_cd_false_target_scales_the_deployed_gate_out() {
    let mut f = fact();
    f.released = Some("v1".into());
    f.ci_green_on_released_tree = Some(true);
    // deployed: None + no deploy step → the gate is absent, not failing.
    let v = classify10(&f);
    assert!(v.gaps.iter().all(|g| g.gate != DeliveryGate::Deployed));
}

#[test]
fn a_cd_true_target_defaults_deployed_to_unobserved() {
    let mut f = fact();
    f.released = Some("v1".into());
    f.ci_green_on_released_tree = Some(true);
    // simulate a deploy-step target: the classifier takes has_deploy_step
    // from the caller - same call with true exercises the deployed gate.
    let v = classify(
        f.repo.as_str(),
        f.issue,
        &f,
        &releases(),
        true, // the target ships a deploy step
        f.ci_green_on_released_tree,
        f.probe_ok,
    );
    assert!(v.gaps.iter().any(|g| g.gate == DeliveryGate::Deployed));
    assert_eq!(v.max, 8); // merged + released + ci + deployed(unobserved)
    assert_eq!(v.score, 6);
}

#[test]
fn ci_that_did_not_run_on_the_released_tree_is_a_gap() {
    let mut f = fact();
    f.released = Some("v1".into());
    f.ci_green_on_released_tree = Some(false);
    let v = classify10(&f);
    assert_eq!(v.score, 4);
    assert!(v
        .gaps
        .iter()
        .any(|g| g.gate == DeliveryGate::VerifiedAtShip));
}

#[test]
fn a_failed_runtime_probe_costs_two_points() {
    let mut f = fact();
    f.released = Some("v1".into());
    f.ci_green_on_released_tree = Some(true);
    f.probe_ok = Some(false);
    // With a probe URL the gate applies (max 10).
    let v = classify(
        f.repo.as_str(),
        f.issue,
        &f,
        &releases(),
        false,
        f.ci_green_on_released_tree,
        f.probe_ok,
    );
    assert_eq!(v.max, 8); // merged + released + ci + probe
    assert_eq!(v.score, 6); // the failed probe costs 2
    assert!(v
        .gaps
        .iter()
        .any(|g| g.gate == DeliveryGate::RuntimeAsserted));
}

#[test]
fn the_spans_carry_the_score_and_the_gap_names() {
    let ts = "2026-12-13T10:00:00Z";
    let mut f = fact();
    f.released = Some("v1".into());
    f.ci_green_on_released_tree = Some(true);
    let v = classify10(&f);
    let verified = delivery_verified_span(ts, "unversioned", &v.repo, v.issue, v.score, v.max);
    assert_eq!(verified.kind, "delivery_verified");
    assert_eq!(verified.attrs.get("dqs").and_then(|x| x.as_u64()), Some(6));
    let mut f2 = fact();
    f2.released = None;
    let v2 = classify10(&f2);
    let gap = delivery_gap_span(
        ts,
        "unversioned",
        &v2.repo,
        v2.issue,
        v2.score,
        v2.max,
        &v2.gaps,
    );
    assert_eq!(gap.kind, "delivery_gap");
    assert_eq!(gap.attrs.get("dqs").and_then(|x| x.as_u64()), Some(2));
    assert!(gap
        .attrs
        .get("gaps")
        .and_then(|x| x.as_array())
        .map(|g| !g.is_empty())
        .unwrap_or(false));
}

// ------------------------------------------------------------- #93 wiring

#[test]
fn delivery_rows_and_summary_fold_the_spans() {
    use spiral_core::delivery::{delivery_quality_rows, delivery_quality_summary};
    let ts = "2026-12-12T19:20:00Z";
    let mut f = fact();
    f.released = Some("v1".into());
    f.ci_green_on_released_tree = Some(true);
    let ok = classify10(&f);
    let verified = delivery_verified_span(ts, "unversioned", &ok.repo, ok.issue, ok.score, ok.max);
    let mut f2 = fact();
    f2.released = None;
    let gapped = classify10(&f2);
    let gap = delivery_gap_span(
        ts,
        "unversioned",
        &gapped.repo,
        gapped.issue,
        gapped.score,
        gapped.max,
        &gapped.gaps,
    );
    let spans = vec![verified, gap];
    let rows = delivery_quality_rows(&spans);
    assert_eq!(rows.len(), 2);
    let row0 = &rows[0];
    assert_eq!(row0["item"], "masoudghanbarii/spiral#40");
    assert_eq!(row0["state"], "delivery_verified");
    assert_eq!(row0["dqs"], 6);
    let summary = delivery_quality_summary(&rows);
    assert_eq!(summary["verified"], 1);
    assert_eq!(summary["gapped"], 1);
    assert_eq!(summary["issues"], 2);
    assert!(summary["ratio"].is_number());
}
