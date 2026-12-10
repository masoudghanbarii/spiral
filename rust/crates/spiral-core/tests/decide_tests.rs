//! Tests for `spiral_core::decide` (ADR-0001 D5/D10, issue #26): the
//! action types and their keys, the pure `decide` over folded views, and
//! the pure `effective_mode` promotion rule. All data in, all data out —
//! no I/O, no clock, no spawning (ADR-0001 D2).

use serde_json::{json, Map, Value};
use spiral_core::decide::{
    base_mode, decide, effective_mode, is_settled_kind, Action, Capability, StatusState,
    VERIFY_CONTEXT, VERIFY_DESCRIPTION,
};
use spiral_core::factory::{Factory, Mode, Watch};
use spiral_core::span::{span_id, Span, Stage};
use spiral_core::state::{ItemState, ItemView};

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
        schema: 1,
        trusted_authors: vec!["masoudghanbarii".into()],
        modes: spiral_core::factory::Modes {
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
        },
        models: spiral_core::factory::Models {
            chain: vec!["test/model".into()],
        },
        release: spiral_core::factory::Release { quiet_minutes: 5 },
        watch: Watch { minutes: 10 },
        improve: spiral_core::factory::Improve {
            max_open: 5,
            trial_items: 2,
        },
        frozen: spiral_core::factory::Frozen {
            paths: vec!["scripts/ci.sh".into()],
        },
        target: Vec::new(),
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
    } = &action;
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
    let actions = decide(&views, &done_keys(&[]), &empty_factory());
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
    let actions = decide(&views, &done_keys(&[]), &empty_factory());
    assert_eq!(actions.len(), 2);
    let keys: Vec<String> = actions.iter().map(Action::key).collect();
    assert!(keys.windows(2).all(|pair| pair[0] != pair[1]));
}

#[test]
fn an_item_in_any_other_state_decides_nothing() {
    let no_head = ItemView::default();
    for state in [
        ItemState::Queued,
        ItemState::Building,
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
        let actions = decide(&[(item(1), view)], &done_keys(&[]), &empty_factory());
        assert!(actions.is_empty(), "{state:?} decided an action");
    }
    let actions = decide(&[(item(1), no_head)], &done_keys(&[]), &empty_factory());
    assert!(actions.is_empty(), "the no-state fold decided an action");
}

#[test]
fn no_head_sha_decides_nothing() {
    let mut view = verifying(26, "0123456789abcdef").1;
    view.head_sha = None;
    let actions = decide(
        &[(item(26), view.clone())],
        &done_keys(&[]),
        &empty_factory(),
    );
    assert!(actions.is_empty());
    view.head_sha = Some(String::new());
    let actions = decide(&[(item(26), view)], &done_keys(&[]), &empty_factory());
    assert!(actions.is_empty(), "an empty sha is no sha");
}

#[test]
fn a_done_key_is_not_decided_again_but_a_different_key_is() {
    let views = vec![verifying(26, "0123456789abcdef")];
    let key = "status:masoudghanbarii/spiral:0123456789abcdef:spiral/verify:pending";
    assert!(decide(&views, &done_keys(&[key]), &empty_factory()).is_empty());
    // A settled sha of another item (or another context/state) leaves
    // this one free to decide.
    let other = "status:masoudghanbarii/spiral:fedcba9876543210:spiral/verify:pending";
    assert_eq!(
        decide(&views, &done_keys(&[other]), &empty_factory()).len(),
        1
    );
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
