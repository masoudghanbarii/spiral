//! Tests for `spiral_core::watch` (issue #34, ADR-0001 D7): the probe
//! window's verdict rules, the rollback target, and the pure
//! `watch_actions` over the span history — probes on the cadence,
//! confirmations on a healthy window, rollbacks and issues on a degraded
//! one. All data in, all data out — no I/O, no clock, no spawning
//! (ADR-0001 D2); the health URL rides in the actions, never in a span.

use serde_json::{json, Map, Value};
use spiral_core::decide::Action;
use spiral_core::factory::Factory;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::watch::{
    health_urls, previous_tag, ts_epoch, watch_actions, watch_decision, ProbeResult, WatchDecision,
    DEPLOY_COMPLETED, DEPLOY_HEALTHY, PROBE, PROBE_FAILURE, PROBE_SUCCESS, ROLLED_BACK,
};
use std::collections::HashSet;

const REPO: &str = "octo/sp";

/// The watched target's factory: one target, continuous deployment on,
/// the deploy workflow and rollback input set, the `[watch]` window of
/// ten minutes probing every thirty seconds.
fn watched_factory() -> Factory {
    Factory::parse(
        r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]
verify = "off"
release = "off"
rollback = "shadow"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10
interval_seconds = 30
fail_threshold = 3
min_success_rate = 0.8

[improve]
max_open = 5
trial_items = 2

[frozen]
paths = []

[[target]]
repo = "octo/sp"
default_branch = "master"
release = "tag"
cd = true
deploy_workflow = "deploy.yml"
rollback_input = "deploy_tag"
"#,
    )
    .expect("the watched factory parses")
}

/// The health URL the watch probes `octo/sp` with.
fn health() -> std::collections::HashMap<String, String> {
    health_urls("[health]\n\"octo/sp\" = \"http://sp:8080/healthz\"\n")
}

fn item(issue: u64) -> ItemRef {
    format!("octo/sp#{issue}").parse().expect("octo/sp#issue")
}

/// One span of `kind` at `ts` with `attrs`; item-less unless `item` is
/// given. The id's key keeps the spans of one test distinct.
fn span(
    kind: &str,
    ts: &str,
    item: Option<ItemRef>,
    key_suffix: &str,
    attrs: Map<String, Value>,
) -> Span {
    Span::new(
        span_id("spiral", &format!("{kind}:{key_suffix}")),
        ts.into(),
        item,
        None,
        Stage::Deploy,
        kind,
        "spiral",
        "ab12cd34ef56",
        attrs,
    )
}

fn attrs(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

/// The executor's `release_published` shape: `attrs.repo` set.
fn released(tag: &str, ts: &str, issue: u64) -> Span {
    span(
        "release_published",
        ts,
        Some(item(issue)),
        &format!("{tag}:{issue}"),
        attrs(&[("repo", json!(REPO)), ("tag", json!(tag))]),
    )
}

/// The ingest's `release_published` shape: `attrs.tag` only, the
/// repository read off the span's item.
fn released_ingest(tag: &str, ts: &str, issue: u64) -> Span {
    span(
        "release_published",
        ts,
        Some(item(issue)),
        &format!("{tag}:{issue}:ingest"),
        attrs(&[("tag", json!(tag))]),
    )
}

/// A finished deploy-workflow run, folded by the GitHub ingest.
fn deployed(tag: &str, ts: &str, conclusion: &str) -> Span {
    span(
        DEPLOY_COMPLETED,
        ts,
        None,
        &format!("{tag}:{conclusion}:{ts}"),
        attrs(&[
            ("repo", json!(REPO)),
            ("tag", json!(tag)),
            ("conclusion", json!(conclusion)),
        ]),
    )
}

/// One probe span the executor appended.
fn probe(ts: &str, slot: u64, ok: bool) -> Span {
    span(
        PROBE,
        ts,
        None,
        &format!("{ts}:{slot}"),
        attrs(&[
            ("repo", json!(REPO)),
            ("tag", json!("v1.0.1")),
            ("slot", json!(slot)),
            (
                "result",
                json!(if ok { PROBE_SUCCESS } else { PROBE_FAILURE }),
            ),
            ("status", json!(if ok { 200 } else { 503 })),
            ("latency_ms", json!(1.0)),
        ]),
    )
}

/// A `probe` result from the span reader's point of view.
fn probe_result(ts: &str, ok: bool) -> ProbeResult {
    ProbeResult {
        ts: ts.into(),
        ok,
        status: if ok { 200 } else { 503 },
        latency_ms: 1.0,
    }
}

fn keys(keys: &[&str]) -> HashSet<String> {
    keys.iter().map(|key| key.to_string()).collect()
}

const T0: &str = "2026-12-10T09:00:00Z"; // the deploy lands, the window opens
const T0_30: &str = "2026-12-10T09:00:30Z"; // one interval later
const T0_60: &str = "2026-12-10T09:01:00Z"; // two intervals in
const T_END: &str = "2026-12-10T09:10:00Z"; // the ten-minute window's end

// ----------------------------------------------------------------- decision

#[test]
fn the_last_fail_threshold_failures_degrade_immediately() {
    let watch = watched_factory().watch;
    // Two healthy probes, then three failing ones — the window is still
    // open, but the last three probes failing is degradation now.
    let probes = vec![
        probe_result(T0, true),
        probe_result(T0_30, true),
        probe_result(T0_60, false),
        probe_result("2026-12-10T09:01:30Z", false),
        probe_result("2026-12-10T09:02:00Z", false),
    ];
    let decision = watch_decision(&probes, T0, T0_60, &watch);
    let WatchDecision::Degraded { reason } = decision else {
        panic!("three failing probes in a row degrade an open window");
    };
    assert!(
        reason.contains("the last 3 probes failed"),
        "reason: {reason}"
    );
    assert!(reason.contains("503"), "the statuses are named: {reason}");
}

#[test]
fn a_healthy_window_ends_healthy() {
    let watch = watched_factory().watch;
    let probes = vec![probe_result(T0, true), probe_result(T0_30, true)];
    assert_eq!(
        watch_decision(&probes, T0, T_END, &watch),
        WatchDecision::Healthy
    );
    // A rate exactly at the minimum is healthy, too.
    let four_of_five = vec![
        probe_result(T0, true),
        probe_result(T0_30, true),
        probe_result(T0_60, true),
        probe_result("2026-12-10T09:01:30Z", true),
        probe_result("2026-12-10T09:02:00Z", false),
    ];
    assert_eq!(
        watch_decision(&four_of_five, T0, T_END, &watch),
        WatchDecision::Healthy
    );
}

#[test]
fn a_window_ending_below_the_rate_degrades() {
    let watch = watched_factory().watch;
    // One healthy probe of three: rate 0.33, below 0.8 — but only at the
    // window's end; the last three were not all failures.
    let probes = vec![
        probe_result(T0, true),
        probe_result(T0_30, false),
        probe_result(T0_60, false),
    ];
    let WatchDecision::Degraded { reason } = watch_decision(&probes, T0, T_END, &watch) else {
        panic!("a 0.33 window degrades at its end");
    };
    assert!(reason.contains("success rate 0.33"), "reason: {reason}");
    // A window that ends with no probe at all has no evidence of
    // health — degradation, not health.
    let WatchDecision::Degraded { reason } = watch_decision(&[], T0, T_END, &watch) else {
        panic!("an unprobed window degrades at its end");
    };
    assert!(reason.contains("0.00"), "the empty rate is named: {reason}");
    // While the window is open, the same probes are still `Watching`:
    // the window's rate is judged only at its end.
    assert_eq!(
        watch_decision(&probes, T0, T0_60, &watch),
        WatchDecision::Watching
    );
}

#[test]
fn an_unreadable_clock_stays_watching() {
    let watch = watched_factory().watch;
    // A clock the watch cannot read never orders a rollback — not even
    // three failing probes do.
    let probes = vec![
        probe_result("2026-12-10T09:00:00Z", false),
        probe_result("2026-12-10T09:00:30Z", false),
        probe_result("2026-12-10T09:01:00Z", false),
    ];
    assert_eq!(
        watch_decision(&probes, "not a timestamp", T_END, &watch),
        WatchDecision::Watching
    );
    assert_eq!(
        watch_decision(&probes, T0, "also not", &watch),
        WatchDecision::Watching
    );
}

#[test]
fn ts_epoch_reads_rfc3339_seconds() {
    // The epoch, and a timestamp whose arithmetic two watch rules count on.
    assert_eq!(ts_epoch("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        ts_epoch(T_END),
        Some(ts_epoch(T0).expect("T0 parses") + 600)
    );
}

// -------------------------------------------------------------- previous tag

#[test]
fn previous_tag_is_the_highest_published_tag_below_the_current() {
    let tags: Vec<String> = ["v1.0.0", "v0.1.1", "v1.1.0"]
        .iter()
        .map(|tag| tag.to_string())
        .collect();
    // Rolling v1.0.1 back goes to the highest tag below it: v1.0.0.
    // The issue's own example, verbatim: the highest tag below the
    // current one, skipping the current and the higher.
    assert_eq!(
        previous_tag(
            &["v1.0.0", "v1.0.1", "v1.1.0"]
                .iter()
                .map(|tag| tag.to_string())
                .collect::<Vec<_>>(),
            "v1.1.0"
        )
        .as_deref(),
        Some("v1.0.1")
    );
    assert_eq!(previous_tag(&tags, "v1.0.1").as_deref(), Some("v1.0.0"));
    // Rolling v0.1.2 back goes to v0.1.1, not across the minor boundary.
    assert_eq!(previous_tag(&tags, "v0.1.2").as_deref(), Some("v0.1.1"));
    // The very first release has nothing behind it.
    assert_eq!(previous_tag(&tags, "v0.1.1"), None);
    assert_eq!(previous_tag(&tags, "v0.1.0"), None);
    // Tags the release shape cannot read are ignored, not guessed.
    assert_eq!(previous_tag(&tags, "weird"), None);
}

// --------------------------------------------------------------- the actions

/// The release shipped v1.0.1 with two items and its deploy landed at T0.
fn active_release() -> Vec<Span> {
    vec![
        released("v1.0.1", "2026-12-10T08:55:00Z", 34),
        released_ingest("v1.0.1", "2026-12-10T08:55:05Z", 35),
        deployed("v1.0.1", T0, "success"),
    ]
}

#[test]
fn a_watched_release_probes_first_immediately_then_on_the_cadence() {
    let factory = watched_factory();
    let health = health();
    let done = HashSet::new();

    // The deploy just landed: the first probe is due immediately.
    let actions = watch_actions(&active_release(), &factory, &health, T0, &done);
    assert_eq!(actions.len(), 1, "one probe of a fresh window: {actions:?}");
    let Action::Probe {
        repo,
        tag,
        slot,
        url,
    } = &actions[0]
    else {
        panic!("the first watch action of a fresh window is a probe");
    };
    assert_eq!((repo.as_str(), tag.as_str()), (REPO, "v1.0.1"));
    assert_eq!(*slot, 0);
    assert_eq!(url, "http://sp:8080/healthz");

    // One probe recorded half the interval ago: none due inside the
    // interval (at exactly the interval, the next probe is due).
    let mut spans = active_release();
    spans.push(probe(T0, 0, true));
    let actions = watch_actions(&spans, &factory, &health, "2026-12-10T09:00:15Z", &done);
    assert!(
        actions.is_empty(),
        "no probe inside the interval: {actions:?}"
    );

    // Half a minute later, the second probe is due, in slot 1.
    let actions = watch_actions(&spans, &factory, &health, T0_60, &done);
    assert_eq!(actions.len(), 1, "the next probe is due: {actions:?}");
    let Action::Probe { slot, .. } = &actions[0] else {
        panic!("the due action is a probe");
    };
    assert_eq!(*slot, 1);
}

#[test]
fn no_probe_before_the_deploy_lands_or_after_a_failed_one() {
    let factory = watched_factory();
    let health = health();
    // The release is published but its deploy has not landed: no window,
    // no probe.
    let released_only = vec![released("v1.0.1", "2026-12-10T08:55:00Z", 34)];
    assert!(
        watch_actions(&released_only, &factory, &health, T_END, &HashSet::new()).is_empty(),
        "no deploy, no watch"
    );
    // The deploy landed and failed: a failed deploy starts no window.
    let failed_deploy = vec![
        released("v1.0.1", "2026-12-10T08:55:00Z", 34),
        deployed("v1.0.1", T0, "failure"),
    ];
    assert!(
        watch_actions(&failed_deploy, &factory, &health, T_END, &HashSet::new()).is_empty(),
        "a failed deploy starts no watch window"
    );
}

#[test]
fn a_target_without_cd_or_workflow_or_url_is_never_watched() {
    let health = health();
    let done = HashSet::new();
    // cd = false: the committed default — never probed.
    let no_cd = Factory::parse(
        watched_factory_text()
            .replace("cd = true", "cd = false")
            .as_str(),
    )
    .expect("the cd=false factory parses");
    // No deploy workflow: nothing to watch or re-run.
    let no_workflow = Factory::parse(
        &(watched_factory_text()
            .lines()
            .filter(|line| !line.starts_with("deploy_workflow"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"),
    )
    .expect("the workflow-less factory parses");
    // No health URL configured: nothing to probe.
    let no_health = health_urls("[health]\n\"octo/other\" = \"http://other:8080/healthz\"\n");

    for (name, actions) in [
        (
            "cd = false",
            watch_actions(&active_release(), &no_cd, &health, T_END, &done),
        ),
        (
            "no deploy_workflow",
            watch_actions(&active_release(), &no_workflow, &health, T_END, &done),
        ),
        (
            "no health URL",
            watch_actions(
                &active_release(),
                &watched_factory(),
                &no_health,
                T_END,
                &done,
            ),
        ),
    ] {
        assert!(actions.is_empty(), "{name} still proposed: {actions:?}");
    }
}

/// The watched factory's text, for the variants above.
fn watched_factory_text() -> String {
    // Re-parse to text is overkill; the watched_factory fixture is the
    // text below — keep one source of truth by re-deriving it.
    let factory = watched_factory();
    assert_eq!(factory.target.len(), 1);
    String::from(
        r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]
verify = "off"
release = "off"
rollback = "shadow"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10
interval_seconds = 30
fail_threshold = 3
min_success_rate = 0.8

[improve]
max_open = 5
trial_items = 2

[frozen]
paths = []

[[target]]
repo = "octo/sp"
default_branch = "master"
release = "tag"
cd = true
deploy_workflow = "deploy.yml"
rollback_input = "deploy_tag"
"#,
    )
}

#[test]
fn a_healthy_window_confirms_the_release_live() {
    let factory = watched_factory();
    let mut spans = active_release();
    spans.push(probe(T0, 0, true));
    spans.push(probe(T0_30, 1, true));
    let actions = watch_actions(&spans, &factory, &health(), T_END, &HashSet::new());
    assert_eq!(actions.len(), 1, "one confirmation: {actions:?}");
    let Action::ConfirmHealthy { repo, tag, items } = &actions[0] else {
        panic!("a healthy window ends in a ConfirmHealthy");
    };
    assert_eq!((repo.as_str(), tag.as_str()), (REPO, "v1.0.1"));
    // The items of both release spans — the executor's and the
    // ingest's — are confirmed together.
    assert_eq!(items, &vec![item(34), item(35)]);
}

#[test]
fn a_degraded_window_rolls_back_and_opens_the_issue() {
    let factory = watched_factory();
    let mut spans = active_release();
    // The previous release exists to roll back to; the last three probes
    // failed — degradation inside the open window.
    spans.push(released("v1.0.0", "2026-12-09T08:55:00Z", 30));
    spans.push(probe(T0, 0, true));
    spans.push(probe(T0_30, 1, false));
    spans.push(probe(T0_60, 2, false));
    spans.push(probe("2026-12-10T09:01:30Z", 3, false));
    let actions = watch_actions(&spans, &factory, &health(), T0_60, &HashSet::new());
    assert_eq!(actions.len(), 2, "a rollback and an issue: {actions:?}");

    let Action::Rollback {
        repo,
        from_tag,
        to_tag,
        workflow,
        input,
        items,
    } = &actions[0]
    else {
        panic!("the first degraded action is the rollback");
    };
    assert_eq!(repo.as_str(), REPO);
    assert_eq!(from_tag, "v1.0.1");
    assert_eq!(to_tag, "v1.0.0");
    assert_eq!(workflow.as_deref(), Some("deploy.yml"));
    assert_eq!(input.as_deref(), Some("deploy_tag"));
    assert_eq!(items, &vec![item(34), item(35)]);

    let Action::OpenIssue {
        repo,
        title,
        body,
        dedupe,
    } = &actions[1]
    else {
        panic!("the second degraded action is the issue");
    };
    assert_eq!(repo.as_str(), REPO);
    assert_eq!(title, "Rollback of v1.0.1: health degraded");
    assert_eq!(dedupe, "v1.0.1");
    // The body links the degradation and the release's items — and it
    // never carries the health URL (issue #34).
    assert!(
        body.contains("success rate 0.25") || body.contains("failed"),
        "{body}"
    );
    assert!(body.contains("octo/sp#34"), "{body}");
    assert!(body.contains("octo/sp#35"), "{body}");
    assert!(
        !body.contains("http"),
        "the URL stays out of the body: {body}"
    );
}

#[test]
fn a_degraded_window_without_a_previous_tag_opens_only_the_issue() {
    let factory = watched_factory();
    let mut spans = active_release();
    spans.push(probe(T0, 0, false));
    spans.push(probe(T0_30, 1, false));
    spans.push(probe(T0_60, 2, false));
    // v1.0.1 is the only tag ever released: nothing to roll back to.
    let actions = watch_actions(&spans, &factory, &health(), T0_60, &HashSet::new());
    assert_eq!(actions.len(), 1, "the issue only: {actions:?}");
    assert!(
        matches!(&actions[0], Action::OpenIssue { .. }),
        "{actions:?}"
    );
}

#[test]
fn a_closed_watch_decides_no_more() {
    let factory = watched_factory();
    // A healthy window's confirmation already landed: the watch closed.
    let mut healthy = active_release();
    healthy.push(span(
        DEPLOY_HEALTHY,
        T_END,
        Some(item(34)),
        "v1.0.1:34",
        attrs(&[("repo", json!(REPO)), ("tag", json!("v1.0.1"))]),
    ));
    assert!(
        watch_actions(&healthy, &factory, &health(), T_END, &HashSet::new()).is_empty(),
        "a confirmed-healthy release is not decided again"
    );
    // A rollback already landed (its item span carries the tags): closed.
    let mut rolled = active_release();
    rolled.push(span(
        ROLLED_BACK,
        T_END,
        Some(item(34)),
        "v1.0.1:34",
        attrs(&[
            ("repo", json!(REPO)),
            ("tag", json!("v1.0.1")),
            ("to_tag", json!("v1.0.0")),
        ]),
    ));
    assert!(
        watch_actions(&rolled, &factory, &health(), T_END, &HashSet::new()).is_empty(),
        "a rolled-back release is not decided again"
    );
    // Settled keys close the same actions: the probe key, the rollback
    // key and the issue key of this release propose nothing again.
    let settled = keys(&[
        "probe:octo/sp:v1.0.1:0",
        "rollback:octo/sp:v1.0.1",
        "issue:octo/sp:v1.0.1",
        "healthy:octo/sp:v1.0.1",
    ]);
    let mut degraded = active_release();
    degraded.push(released("v1.0.0", "2026-12-09T08:55:00Z", 30));
    degraded.push(probe(T0, 0, false));
    degraded.push(probe(T0_30, 1, false));
    degraded.push(probe(T0_60, 2, false));
    assert!(
        watch_actions(&degraded, &factory, &health(), T0_60, &settled).is_empty(),
        "settled keys propose nothing again"
    );
}

#[test]
fn a_shadowed_probe_does_not_pin_the_live_cadence() {
    let factory = watched_factory();
    // One probe is recorded in the window, but its next slot is already
    // taken by a settled key — a shadowed rehearsal's probe (the mode
    // shadows probes before promotion). The live cadence advances past
    // it; the first live probe lands in slot 1 while slot 0's evidence
    // still counts.
    let mut spans = active_release();
    spans.push(probe(T0, 0, true));
    let done = keys(&["probe:octo/sp:v1.0.1:1"]);
    let actions = watch_actions(&spans, &factory, &health(), T0_60, &done);
    assert_eq!(actions.len(), 1, "the next probe is still due: {actions:?}");
    let Action::Probe { slot, .. } = &actions[0] else {
        panic!("the due action is a probe");
    };
    assert_eq!(*slot, 2, "the taken slot is skipped, the cadence moves on");
}
