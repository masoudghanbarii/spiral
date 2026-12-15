//! Tests for `spiral_core::decide` (ADR-0001 D5/D10, issue #26): the
//! action types and their keys, the pure `decide` over folded views, and
//! the pure `effective_mode` promotion rule. All data in, all data out —
//! no I/O, no clock, no spawning (ADR-0001 D2).

use serde_json::{json, Map, Value};
use spiral_core::decide::{
    base_mode, decide, effective_mode, is_settled_kind, Action, Capability, CommentPurpose,
    StatusState, VERIFY_CONTEXT, VERIFY_DESCRIPTION,
};
use spiral_core::factory::{Factory, Mode, Watch};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{ItemState, ItemView};
use spiral_core::verify::{
    verdict_span, Criterion, CriterionResult, Overall, Verdict, DAEMON_MARKER,
};

const FACTORY_VERSION: &str = "ab12cd34ef56";

fn item(issue: u64) -> spiral_core::span::ItemRef {
    format!("masoudghanbarii/spiral#{issue}").parse().unwrap()
}

/// A span of the given kind with `attrs.capability` set, the shape the
/// executor writes and `effective_mode` reads.
fn evidence(kind: &str, capability: &str, ts: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("capability".into(), json!(capability));
    Span::new(
        span_id("spiral", &format!("{kind}:{capability}:{ts}")),
        ts.into(),
        None,
        None,
        Stage::Verify,
        kind,
        "spiral",
        FACTORY_VERSION,
        attrs,
    )
}

/// A verifiable item: in `Verifying` with a head SHA.
fn verifying(issue: u64, sha: &str) -> (spiral_core::span::ItemRef, ItemView) {
    let view = ItemView {
        state: Some(ItemState::Verifying),
        head_sha: Some(sha.into()),
        ..ItemView::default()
    };
    (item(issue), view)
}

fn set_status() -> Action {
    Action::SetStatus {
        item: item(26),
        repo: "masoudghanbarii/spiral".into(),
        sha: "0123456789abcdef".into(),
        context: VERIFY_CONTEXT.into(),
        state: StatusState::Pending,
        description: VERIFY_DESCRIPTION.into(),
    }
}

fn done_keys(keys: &[&str]) -> std::collections::HashSet<String> {
    keys.iter().map(|key| key.to_string()).collect()
}

/// An empty factory, no bigger than `decide` needs (it does not read it
/// in V2; the signature keeps the factory in, per ADR-0001 D5).
fn empty_factory() -> Factory {
    Factory {
        builder: Default::default(),
        loop_guard: spiral_core::factory::LoopGuardConfig::default(),
        stuck: None,
        merge_gate: Default::default(),
        flags: None,
        runbook: None,
        intake_routing: spiral_core::factory::IntakeRouting::default(),
        ci: spiral_core::factory::Ci::default(),
        schema: 1,
        trusted_authors: vec!["masoudghanbarii".into()],
        modes: spiral_core::factory::Modes {
            optimize: spiral_core::factory::Mode::Off,
            delivery: spiral_core::factory::Mode::Off,
            verify: Mode::Shadow,
            release: Mode::Shadow,
            rollback: Mode::Off,
            improve: Mode::Shadow,
            intake: Mode::Off,
        },
        promotion: spiral_core::factory::Promotion { after: 5 },
        budgets: spiral_core::factory::Budgets {
            retries_per_item: 3,
            run_minutes: 60,
            runs_per_hour: 10,
            cooldown_seconds: 420,
            max_pending: 12,
        },
        models: spiral_core::factory::Models {
            chain: vec!["test/model".into()],
            efforts: std::collections::BTreeMap::new(),
            routes: std::collections::BTreeMap::new(),
            aliases: std::collections::BTreeMap::new(),
        },
        release: spiral_core::factory::Release { quiet_minutes: 5 },
        watch: Watch {
            minutes: 10,
            interval_seconds: 30,
            fail_threshold: 3,
            min_success_rate: 0.8,
        },
        improve: spiral_core::factory::Improve {
            max_open: 5,
            trial_items: 2,
            min_count: 3,
            window_items: 30,
            every_hours: 24,
            guard_delta: 0.1,
        },
        frozen: spiral_core::factory::Frozen {
            paths: vec!["scripts/ci.sh".into()],
        },
        target: Vec::new(),
        quality_budget: None,
        // Issue #157: no manifest in the fixture — the permission
        // layer is inert, the runs behave exactly as before.
        permissions: Default::default(),
        merge: None,
        diff_guard: Default::default(),
        scheduling: Default::default(),
    }
}

// ------------------------------------------------------------------- types

#[test]
fn set_status_capability_and_key() {
    let action = set_status();
    assert_eq!(action.capability(), Capability::Verify);
    assert_eq!(
        action.key(),
        "status:masoudghanbarii/spiral:0123456789abcdef:spiral/verify:pending"
    );
}

#[test]
fn the_key_changes_with_every_field_that_changes_the_effect() {
    let action = set_status();
    let Action::SetStatus {
        repo,
        sha,
        context,
        state,
        ..
    } = &action
    else {
        unreachable!("set_status builds a SetStatus")
    };
    let key_of = |repo: &str, sha: &str, context: &str, state: StatusState| {
        Action::SetStatus {
            item: item(1),
            repo: repo.into(),
            sha: sha.into(),
            context: context.into(),
            state,
            description: "x".into(),
        }
        .key()
    };
    let key = action.key();
    // Stability first: the same fields hash to the same key.
    assert_eq!(key_of(repo, sha, context, *state), key);
    assert_ne!(key_of("octo/other", sha, context, *state), key);
    assert_ne!(key_of(repo, "fedcba9876543210", context, *state), key);
    assert_ne!(key_of(repo, sha, "spiral/other", *state), key);
    assert_ne!(key_of(repo, sha, context, StatusState::Success), key);
}

#[test]
fn status_states_carry_ghs_lowercase_vocabulary() {
    let names: Vec<&str> = [
        StatusState::Pending,
        StatusState::Success,
        StatusState::Failure,
        StatusState::Error,
    ]
    .iter()
    .map(|state| state.name())
    .collect();
    assert_eq!(names, vec!["pending", "success", "failure", "error"]);
}

#[test]
fn is_settled_kinds() {
    assert!(is_settled_kind("action_done"));
    assert!(is_settled_kind("action_shadow"));
    assert!(is_settled_kind("action_abandoned"));
    assert!(!is_settled_kind("action_failed"));
    assert!(!is_settled_kind("pr_opened"));
}

// ------------------------------------------------------------------- decide

#[test]
fn a_verifying_item_with_a_head_sha_decides_one_pending_status() {
    let views = vec![verifying(26, "0123456789abcdef")];
    let actions = decide(&views, &done_keys(&[]), &[], &empty_factory());
    assert_eq!(actions.len(), 1);
    assert_eq!(
        actions[0],
        Action::SetStatus {
            item: item(26),
            repo: "masoudghanbarii/spiral".into(),
            sha: "0123456789abcdef".into(),
            context: "spiral/verify".into(),
            state: StatusState::Pending,
            description: "waiting for verification".into(),
        }
    );
}

#[test]
fn every_verifying_item_gets_its_own_action() {
    let views = vec![verifying(1, "aaaa"), verifying(2, "bbbb")];
    let actions = decide(&views, &done_keys(&[]), &[], &empty_factory());
    assert_eq!(actions.len(), 2);
    let keys: Vec<String> = actions.iter().map(Action::key).collect();
    assert!(keys.windows(2).all(|pair| pair[0] != pair[1]));
}

#[test]
fn an_item_in_any_other_state_decides_nothing() {
    let no_head = ItemView::default();
    for state in [
        ItemState::Queued,
        ItemState::Seen,
        ItemState::Merged,
        ItemState::Released,
        ItemState::Live,
        ItemState::Closed,
        ItemState::Answered,
        ItemState::Failed,
        ItemState::Parked,
        ItemState::RolledBack,
    ] {
        let mut view = verifying(1, "0123456789abcdef").1;
        view.state = Some(state);
        let actions = decide(&[(item(1), view)], &done_keys(&[]), &[], &empty_factory());
        assert!(actions.is_empty(), "{state:?} decided an action");
    }
    // A Building item with no evidence at all — no green CI, no verdict —
    // decides nothing either (issue #29: Building answers the same rules,
    // but the rules need a span to fire).
    let mut building = verifying(1, "0123456789abcdef").1;
    building.state = Some(ItemState::Building);
    let actions = decide(
        &[(item(1), building)],
        &done_keys(&[]),
        &[],
        &empty_factory(),
    );
    assert!(actions.is_empty(), "the span-less Building fold decided");
    let actions = decide(
        &[(item(1), no_head)],
        &done_keys(&[]),
        &[],
        &empty_factory(),
    );
    assert!(actions.is_empty(), "the no-state fold decided an action");
}

#[test]
fn no_head_sha_decides_nothing() {
    let mut view = verifying(26, "0123456789abcdef").1;
    view.head_sha = None;
    let actions = decide(
        &[(item(26), view.clone())],
        &done_keys(&[]),
        &[],
        &empty_factory(),
    );
    assert!(actions.is_empty());
    view.head_sha = Some(String::new());
    let actions = decide(&[(item(26), view)], &done_keys(&[]), &[], &empty_factory());
    assert!(actions.is_empty(), "an empty sha is no sha");
}

#[test]
fn a_done_key_is_not_decided_again_but_a_different_key_is() {
    let views = vec![verifying(26, "0123456789abcdef")];
    let key = "status:masoudghanbarii/spiral:0123456789abcdef:spiral/verify:pending";
    assert!(decide(&views, &done_keys(&[key]), &[], &empty_factory()).is_empty());
    // A settled sha of another item (or another context/state) leaves
    // this one free to decide.
    let other = "status:masoudghanbarii/spiral:fedcba9876543210:spiral/verify:pending";
    assert_eq!(
        decide(&views, &done_keys(&[other]), &[], &empty_factory()).len(),
        1
    );
}

// ------------------------------------------------------------- V3 actions

const REPO: &str = "masoudghanbarii/spiral";
const SHA: &str = "0123456789abcdef";
const SHA2: &str = "fedcba9876543210";

fn criterion(text: &str) -> Criterion {
    Criterion {
        index: 1,
        text: text.into(),
        checked: false,
    }
}

/// A `verdict` span (issue #29) with one failed criterion result and
/// `criteria` riding along.
fn verdict_span_of(issue: u64, sha: &str, overall: Overall, ts: &str) -> Span {
    let results = if overall == Overall::Fail {
        vec![CriterionResult {
            index: 1,
            pass: false,
            evidence: "the diff does not show it".into(),
        }]
    } else {
        vec![]
    };
    let verdict = Verdict {
        item: item(issue),
        pr: Some(5),
        sha: sha.into(),
        model: "test/model".into(),
        overall,
        results,
        note: if overall == Overall::Error {
            "bad output".into()
        } else {
            String::new()
        },
    };
    let criteria = vec![criterion("the criteria are met")];
    verdict_span(&verdict, &criteria, 0, ts, FACTORY_VERSION)
}

/// A `ci_completed` span with `success` for the SHA (the GitHub ingest's
/// shape).
fn ci_success(issue: u64, sha: &str, ts: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("sha".into(), json!(sha));
    attrs.insert("conclusion".into(), json!("success"));
    Span::new(
        span_id("spiral", &format!("ci_completed:{issue}:{sha}:{ts}")),
        ts.into(),
        Some(item(issue)),
        None,
        Stage::Verify,
        "ci_completed",
        "spiral",
        FACTORY_VERSION,
        attrs,
    )
}

/// An `action_abandoned` span carrying `attrs.key` (the executor's
/// shape).
fn abandoned_span(key: &str, ts: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("key".into(), json!(key));
    Span::new(
        span_id("spiral", &format!("action_abandoned:{ts}")),
        ts.into(),
        None,
        None,
        Stage::Verify,
        "action_abandoned",
        "spiral",
        FACTORY_VERSION,
        attrs,
    )
}

/// A verifying view that also knows its PR number.
fn verifying_pr(issue: u64, sha: &str, pr: u64) -> (ItemRef, ItemView) {
    let mut view = verifying(issue, sha).1;
    view.pr = Some(pr);
    (item(issue), view)
}

#[test]
fn the_v3_actions_carry_their_keys_and_the_verify_capability() {
    let run = Action::RunVerifier {
        item: item(29),
        repo: REPO.into(),
        pr: 5,
        sha: SHA.into(),
    };
    assert_eq!(run.capability(), Capability::Verify);
    assert_eq!(run.key(), format!("verify:{REPO}:{SHA}"));

    let comment = Action::PostComment {
        item: item(29),
        repo: REPO.into(),
        issue: 29,
        sha: SHA.into(),
        body: "body".into(),
        purpose: CommentPurpose::Feedback,
    };
    assert_eq!(comment.capability(), Capability::Verify);
    assert_eq!(comment.key(), format!("comment:{REPO}:29:feedback:{SHA}"));
    let park_comment = Action::PostComment {
        item: item(29),
        repo: REPO.into(),
        issue: 29,
        sha: SHA.into(),
        body: "body".into(),
        purpose: CommentPurpose::Park,
    };
    assert_eq!(park_comment.key(), format!("comment:{REPO}:29:park:{SHA}"));

    let park = Action::Park {
        item: item(29),
        sha: SHA.into(),
        note: String::new(),
    };
    assert_eq!(park.capability(), Capability::Verify);
    assert_eq!(park.key(), "park:masoudghanbarii/spiral#29");
}

#[test]
fn green_ci_and_no_verdict_decides_the_verifier_run() {
    let view = verifying_pr(29, SHA, 5);
    let spans = vec![ci_success(29, SHA, "2026-12-11T00:00:01Z")];
    let actions = decide(&[view], &done_keys(&[]), &spans, &empty_factory());
    // Rule 1 first (a Verifying item's pending status), then rule 2.
    assert_eq!(actions.len(), 2, "{actions:?}");
    assert!(actions[0].key().starts_with("status:"));
    assert_eq!(
        actions[1],
        Action::RunVerifier {
            item: item(29),
            repo: REPO.into(),
            pr: 5,
            sha: SHA.into(),
        }
    );
}

#[test]
fn a_pass_verdict_completes_the_status_with_success() {
    for overall in [Overall::Pass, Overall::Skipped] {
        let view = verifying_pr(29, SHA, 5);
        let spans = vec![verdict_span_of(29, SHA, overall, "2026-12-11T00:00:01Z")];
        let actions = decide(&[view], &done_keys(&[]), &spans, &empty_factory());
        assert_eq!(actions.len(), 1, "{overall:?} → {actions:?}");
        assert_eq!(
            actions[0],
            Action::SetStatus {
                item: item(29),
                repo: REPO.into(),
                sha: SHA.into(),
                context: VERIFY_CONTEXT.into(),
                state: StatusState::Success,
                description: "verification passed".into(),
            }
        );
        // An unchanged SHA never gets a second verifier run: no
        // RunVerifier, and the settled success key decides nothing.
        let key = format!("status:{REPO}:{SHA}:spiral/verify:success");
        assert!(decide(
            &[verifying_pr(29, SHA, 5)],
            &done_keys(&[key.as_str()]),
            &spans,
            &empty_factory()
        )
        .is_empty());
    }
}

#[test]
fn a_pass_verdict_with_a_blocked_playbook_parks_with_the_gate_reason() {
    // Pitfall 1 of issue #231, at the decision layer: the factory
    // declares an independent-review step, no passing outcome for the
    // head SHA is on file, and the passing verdict the gate refuses
    // becomes the park instead of the merge-ready status. The item
    // stays in verification until its review step is recorded.
    let playbook = factory_with_delivery_playbook();
    let view = verifying_pr(29, SHA, 5);
    let spans = vec![verdict_span_of(
        29,
        SHA,
        Overall::Pass,
        "2026-12-11T00:00:01Z",
    )];
    let actions = decide(&[view], &done_keys(&[]), &spans, &playbook);
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert_eq!(
        actions[0],
        Action::Park {
            item: item(29),
            sha: SHA.into(),
            note: "step 0 (independent-review): no recorded outcome".into(),
        }
    );
    // Once the review step's passing outcome is on file for the head
    // SHA, the same pass releases the transition with the success
    // status as before.
    let outcomes = vec![verdict_span_of(
        29,
        SHA,
        Overall::Pass,
        "2026-12-11T00:00:01Z",
    )];
    let review = spiral_core::runbook::step_entry_span(
        &factory_with_delivery_playbook()
            .runbook
            .expect("a runbook")
            .delivery
            .expect("a playbook"),
        0,
        true,
        &item(29),
        Some(1),
        spiral_core::span::Stage::Verify,
        SHA,
        "2026-12-11T00:00:02Z",
        "factory 1.0.0",
    )
    .expect("a span");
    let mut spans = outcomes;
    spans.push(review);
    let actions = decide(
        &[verifying_pr(29, SHA, 5)],
        &done_keys(&[]),
        &spans,
        &factory_with_delivery_playbook(),
    );
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert!(actions[0].key().contains("success"));
}

/// The empty factory with a `[runbook.delivery]` playbook of one
/// blocking independent-review step (issue #231).
fn factory_with_delivery_playbook() -> Factory {
    let mut factory = empty_factory();
    factory.runbook = Some(spiral_core::runbook::Runbook {
        delivery: Some(spiral_core::runbook::DeliveryPlaybook {
            steps: vec![spiral_core::runbook::PlaybookStep {
                step_type: spiral_core::runbook::StepType::IndependentReview,
                context: spiral_core::runbook::StepContext::Fresh,
                gate: spiral_core::runbook::GatePolicy::Block,
                reviewer: None,
            }],
        }),
        rsi: None,
        scheduled: None,
    });
    factory
}

#[test]
fn a_fail_verdict_below_the_budget_sends_feedback_without_the_marker() {
    let mut view = verifying_pr(29, SHA, 5).1;
    view.retries = 1;
    view.state = Some(ItemState::Building);
    let spans = vec![verdict_span_of(
        29,
        SHA,
        Overall::Fail,
        "2026-12-11T00:00:01Z",
    )];
    let actions = decide(
        &[(item(29), view)],
        &done_keys(&[]),
        &spans,
        &empty_factory(),
    );
    assert_eq!(actions.len(), 2, "{actions:?}");
    // The failure status, then the feedback comment.
    assert_eq!(
        actions[0],
        Action::SetStatus {
            item: item(29),
            repo: REPO.into(),
            sha: SHA.into(),
            context: VERIFY_CONTEXT.into(),
            state: StatusState::Failure,
            description: "verification failed".into(),
        }
    );
    let Action::PostComment { body, purpose, .. } = &actions[1] else {
        unreachable!()
    };
    assert_eq!(*purpose, CommentPurpose::Feedback);
    assert!(!body.contains(DAEMON_MARKER), "feedback has no marker");
    assert!(
        body.contains("Criteria 1"),
        "the failed criterion is quoted"
    );
}

#[test]
fn a_fail_verdict_at_the_budget_parks() {
    let mut view = verifying_pr(29, SHA, 5).1;
    view.retries = 3;
    view.state = Some(ItemState::Building);
    let spans = vec![verdict_span_of(
        29,
        SHA,
        Overall::Fail,
        "2026-12-11T00:00:01Z",
    )];
    let actions = decide(
        &[(item(29), view)],
        &done_keys(&[]),
        &spans,
        &empty_factory(),
    );
    assert_eq!(actions.len(), 3, "{actions:?}");
    let failure = &actions
        .iter()
        .find(|a| a.key().starts_with("status:"))
        .cloned()
        .expect("the failure status");
    let Action::SetStatus { state, .. } = failure else {
        unreachable!()
    };
    assert_eq!(*state, StatusState::Failure);
    let comment = actions
        .iter()
        .find_map(|a| match a {
            Action::PostComment { body, purpose, .. } => Some((body, purpose)),
            _ => None,
        })
        .expect("the park comment");
    assert_eq!(*comment.1, CommentPurpose::Park);
    assert!(
        comment.0.ends_with(DAEMON_MARKER),
        "the park comment ends with the marker"
    );
    let park = actions
        .iter()
        .find_map(|a| match a {
            Action::Park { item, .. } => Some(item),
            _ => None,
        })
        .expect("the park action");
    assert_eq!(park, &item(29));
}

#[test]
fn an_error_verdict_repeats_the_verifier_until_the_budget() {
    // One error verdict: the error status and the verifier again.
    let spans = vec![verdict_span_of(
        29,
        SHA,
        Overall::Error,
        "2026-12-11T00:00:01Z",
    )];
    let actions = decide(
        &[verifying_pr(29, SHA, 5)],
        &done_keys(&[]),
        &spans,
        &empty_factory(),
    );
    assert_eq!(actions.len(), 2, "{actions:?}");
    let Action::SetStatus { state, .. } = &actions[0] else {
        unreachable!()
    };
    assert_eq!(*state, StatusState::Error);
    assert_eq!(
        actions[1],
        Action::RunVerifier {
            item: item(29),
            repo: REPO.into(),
            pr: 5,
            sha: SHA.into(),
        }
    );

    // Three error verdicts: the budget is reached, the item parks with
    // the unavailable note and no further verifier run.
    let spans = vec![
        verdict_span_of(29, SHA, Overall::Error, "2026-12-11T00:00:01Z"),
        verdict_span_of(29, SHA, Overall::Error, "2026-12-11T00:00:02Z"),
        verdict_span_of(29, SHA, Overall::Error, "2026-12-11T00:00:03Z"),
    ];
    let actions = decide(
        &[verifying_pr(29, SHA, 5)],
        &done_keys(&[]),
        &spans,
        &empty_factory(),
    );
    assert_eq!(actions.len(), 3, "{actions:?}");
    assert!(actions
        .iter()
        .all(|a| a.key() != format!("verify:{REPO}:{SHA}")));
    let comment = actions
        .iter()
        .find_map(|a| match a {
            Action::PostComment { body, purpose, .. } => Some((body, purpose)),
            _ => None,
        })
        .expect("the unavailable park comment");
    assert_eq!(*comment.1, CommentPurpose::Park);
    assert!(comment.0.contains("verifier unavailable"));
    assert!(comment.0.ends_with(DAEMON_MARKER));
    let park = actions
        .iter()
        .find_map(|a| match a {
            Action::Park { note, .. } => Some(note),
            _ => None,
        })
        .expect("the park action");
    assert_eq!(park, "verifier unavailable");
}

#[test]
fn an_abandoned_verifier_key_parks_with_the_unavailable_note() {
    let view = verifying_pr(29, SHA, 5);
    let spans = vec![
        ci_success(29, SHA, "2026-12-11T00:00:01Z"),
        abandoned_span(&format!("verify:{REPO}:{SHA}"), "2026-12-11T00:00:02Z"),
    ];
    let actions = decide(&[view], &done_keys(&[]), &spans, &empty_factory());
    // The pending status of the fresh verification, then the park.
    assert_eq!(actions.len(), 3, "{actions:?}");
    assert!(actions
        .iter()
        .all(|a| a.key() != format!("verify:{REPO}:{SHA}")));
    let comment = actions
        .iter()
        .find_map(|a| match a {
            Action::PostComment { body, purpose, .. } => Some((body, purpose)),
            _ => None,
        })
        .expect("the unavailable park comment");
    assert_eq!(*comment.1, CommentPurpose::Park);
    assert!(comment.0.contains("verifier unavailable"));
    let park = actions
        .iter()
        .find_map(|a| match a {
            Action::Park { note, .. } => Some(note),
            _ => None,
        })
        .expect("the park action");
    assert_eq!(park, "verifier unavailable");
}

#[test]
fn a_building_item_answers_the_same_verdict_rules() {
    // Green CI without a verdict runs the verifier for the Building item
    // too — the retry cycle's push goes through exactly this path.
    let mut view = verifying_pr(29, SHA, 5).1;
    view.state = Some(ItemState::Building);
    let spans = vec![ci_success(29, SHA, "2026-12-11T00:00:01Z")];
    let actions = decide(
        &[(item(29), view.clone())],
        &done_keys(&[]),
        &spans,
        &empty_factory(),
    );
    assert_eq!(
        actions
            .iter()
            .filter(|a| a.key().starts_with("verify:"))
            .count(),
        1,
        "{actions:?}"
    );
    // A fail verdict on the head SHA sends the feedback to the builder.
    let spans = vec![verdict_span_of(
        29,
        SHA,
        Overall::Fail,
        "2026-12-11T00:00:02Z",
    )];
    let actions = decide(
        &[(item(29), view)],
        &done_keys(&[]),
        &spans,
        &empty_factory(),
    );
    assert!(actions.iter().any(|a| matches!(
        a,
        Action::PostComment {
            purpose: CommentPurpose::Feedback,
            ..
        }
    )));
}

#[test]
fn a_new_head_sha_starts_a_new_cycle_and_old_verdicts_stay_behind() {
    // The verdict spans are all about the old SHA; the head has moved on.
    let view = verifying_pr(29, SHA2, 5);
    let spans = vec![
        verdict_span_of(29, SHA, Overall::Pass, "2026-12-11T00:00:01Z"),
        ci_success(29, SHA2, "2026-12-11T00:00:02Z"),
    ];
    let actions = decide(&[view], &done_keys(&[]), &spans, &empty_factory());
    // The old verdict decides nothing; the new SHA gets its pending
    // status and its own verifier run.
    assert_eq!(actions.len(), 2, "{actions:?}");
    let Action::SetStatus { sha, state, .. } = &actions[0] else {
        unreachable!()
    };
    assert_eq!(sha, SHA2);
    assert_eq!(*state, StatusState::Pending);
    assert!(actions
        .iter()
        .any(|a| a.key() == format!("verify:{REPO}:{SHA2}")));
    // No failure or success status of the old verdict on the new SHA —
    // only the pending one exists.
    assert!(actions
        .iter()
        .all(|a| !a.key().contains("failure") && !a.key().contains("success")));
}

#[test]
fn a_settled_verify_key_decides_no_verifier_run() {
    // In shadow mode the executor records the decision without running
    // it; the settled key keeps the decide step quiet — no verdict came
    // out of a rehearsal, but nothing runs either.
    let view = verifying_pr(29, SHA, 5);
    let spans = vec![ci_success(29, SHA, "2026-12-11T00:00:01Z")];
    let key = format!("verify:{REPO}:{SHA}");
    let actions = decide(
        &[view],
        &done_keys(&[key.as_str()]),
        &spans,
        &empty_factory(),
    );
    // Only the pending status remains; the verifier run is settled.
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert!(actions[0].key().starts_with("status:"));
}

// ------------------------------------------------------------ effective_mode

#[test]
fn off_and_on_return_unchanged() {
    let evidence_spans = vec![
        evidence("action_shadow", "verify", "2026-12-11T00:00:01Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:02Z"),
    ];
    assert_eq!(
        effective_mode(Mode::Off, Capability::Verify, &evidence_spans, 0),
        Mode::Off
    );
    assert_eq!(
        effective_mode(Mode::On, Capability::Verify, &evidence_spans, 0),
        Mode::On
    );
}

#[test]
fn shadow_stays_shadow_below_the_promotion_count() {
    for shadows in 0..5 {
        let mut spans = Vec::new();
        for n in 1..=shadows {
            spans.push(evidence(
                "action_shadow",
                "verify",
                &format!("2026-12-11T00:00:{n:02}Z"),
            ));
        }
        assert_eq!(
            effective_mode(Mode::Shadow, Capability::Verify, &spans, 5),
            Mode::Shadow,
            "{shadows} shadow decision(s) promoted early"
        );
    }
}

#[test]
fn shadow_is_promoted_after_promote_after_shadows() {
    let mut spans = Vec::new();
    for n in 1..=5 {
        spans.push(evidence(
            "action_shadow",
            "verify",
            &format!("2026-12-11T00:00:{n:02}Z"),
        ));
    }
    assert_eq!(
        effective_mode(Mode::Shadow, Capability::Verify, &spans, 5),
        Mode::On
    );
    // "at least": six also promotes, and so does a zero threshold with
    // nothing behind it.
    spans.push(evidence("action_shadow", "verify", "2026-12-11T00:00:06Z"));
    assert_eq!(
        effective_mode(Mode::Shadow, Capability::Verify, &spans, 5),
        Mode::On
    );
    assert_eq!(
        effective_mode(Mode::Shadow, Capability::Verify, &[], 0),
        Mode::On
    );
}

#[test]
fn a_contradiction_demotes_and_resets_the_count() {
    // Five shadows promote; a contradiction after them demotes again —
    // and nothing after it means the count is zero.
    let spans = vec![
        evidence("action_shadow", "verify", "2026-12-11T00:00:01Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:02Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:03Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:04Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:05Z"),
        evidence("contradiction", "verify", "2026-12-11T00:00:06Z"),
    ];
    assert_eq!(
        effective_mode(Mode::Shadow, Capability::Verify, &spans, 5),
        Mode::Shadow
    );
    // Shadows after the contradiction count toward a new promotion.
    let recovered = vec![
        evidence("action_shadow", "verify", "2026-12-11T00:00:01Z"),
        evidence("contradiction", "verify", "2026-12-11T00:00:02Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:03Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:04Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:05Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:06Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:07Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:08Z"),
    ];
    assert_eq!(
        effective_mode(Mode::Shadow, Capability::Verify, &recovered, 5),
        Mode::On
    );
    // One short of the threshold right after the contradiction.
    let almost = vec![
        evidence("action_shadow", "verify", "2026-12-11T00:00:01Z"),
        evidence("contradiction", "verify", "2026-12-11T00:00:02Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:03Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:04Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:05Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:06Z"),
    ];
    assert_eq!(
        effective_mode(Mode::Shadow, Capability::Verify, &almost, 5),
        Mode::Shadow
    );
}

#[test]
fn only_this_capability_evidence_counts() {
    let mut spans = Vec::new();
    for n in 1..=5 {
        spans.push(evidence(
            "action_shadow",
            "release",
            &format!("2026-12-11T00:00:{n:02}Z"),
        ));
    }
    // Another capability's promotion evidence does nothing for verify;
    // nor do action kinds that are not shadow decisions at all.
    spans.push(evidence("action_failed", "verify", "2026-12-11T00:00:10Z"));
    assert_eq!(
        effective_mode(Mode::Shadow, Capability::Verify, &spans, 5),
        Mode::Shadow
    );
}

#[test]
fn evidence_is_ordered_by_ts_whatever_the_input_order() {
    let spans = vec![
        evidence("contradiction", "verify", "2026-12-11T00:00:07Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:06Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:05Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:04Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:03Z"),
        evidence("action_shadow", "verify", "2026-12-11T00:00:02Z"),
    ];
    assert_eq!(
        effective_mode(Mode::Shadow, Capability::Verify, &spans, 5),
        Mode::Shadow,
        "the contradiction comes last in ts order and resets the count"
    );
    assert_eq!(spans[0].kind, "contradiction");
}

#[test]
fn base_mode_reads_the_factory_modes_table() {
    let factory = empty_factory();
    assert_eq!(base_mode(&factory, Capability::Verify), Mode::Shadow);
    assert_eq!(base_mode(&factory, Capability::Rollback), Mode::Off);
    assert_eq!(base_mode(&factory, Capability::Release), Mode::Shadow);
    assert_eq!(base_mode(&factory, Capability::Improve), Mode::Shadow);
}

// A compile-time guard: `effective_mode` must accept exactly the span
// vocabulary it reads, nothing more (keeps the module honest about the
// attrs key it reads).
#[test]
fn evidence_reads_attrs_capability_from_a_json_object() {
    let mut attrs: Map<String, Value> = Map::new();
    attrs.insert("capability".into(), json!(["verify"]));
    let span = Span::new(
        span_id("spiral", "no"),
        "2026-12-11T00:00:00Z".into(),
        None,
        None,
        Stage::Verify,
        "action_shadow",
        "spiral",
        FACTORY_VERSION,
        attrs,
    );
    assert_eq!(
        effective_mode(Mode::Shadow, Capability::Verify, &[span], 5),
        Mode::Shadow,
        "a non-string capability attribution is not evidence"
    );
}
