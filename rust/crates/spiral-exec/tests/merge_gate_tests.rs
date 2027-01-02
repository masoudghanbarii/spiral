//! spiral-exec::runner's merge gate (issue #246): the pre-merge
//! token-scope check between the operator's `[merge]` manifest and the
//! daemon token's effective permissions. Fakes only - the same harness
//! pattern `permission_gate_tests.rs` holds.
//!
//! The regressions the issue names:
//!
//! - **Fail before the merge** (the acceptance's first regression): a
//!   token missing a required scope stops the run before the chain
//!   walk - the agent never runs, the `permission_check` deny span
//!   and a failed finish are on the item's trail, the diagnostic
//!   names every missing scope with its required level, and the
//!   outcome is the gate's own class.
//! - **The grant path**: a token that carries every required scope is
//!   recorded as the `permission_check` allow verdict and the run
//!   proceeds exactly as before.
//! - **Fail closed on the unprovable**: an introspection that cannot
//!   answer (a non-App token's 404, no network) is an `unverified`
//!   verdict and stops the run too - never an allow.
//! - **The manifest is the operator's**: the factory's `required_scopes`
//!   list replaces the shipped default whole.
//! - **Inertness** (the #157 posture): with no `[merge]` table, the run
//!   and its trail - is exactly as before the feature existed, and
//!   the introspection is never consulted.

use spiral_core::intake::IntakeJob;
use spiral_core::merge_permissions::MergeManifest;
use spiral_core::span::ItemRef;
use spiral_exec::agent::FakeAgentRunner;
use spiral_exec::github::FakeGitHub;
use spiral_exec::runner::{run_one, RunOutcome, RunnerConfig};
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

const REPO: &str = "masoudghanbarii/spiral";
const ITEM: &str = "masoudghanbarii/spiral#246";

static N: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-merge-gate-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn store(label: &str) -> TraceStore {
    TraceStore::open(temp_dir(label)).expect("temp store opens")
}

fn item() -> ItemRef {
    ITEM.parse().expect("owner/repo#issue")
}

/// The runner home of the tests: one checkout, the default marker and
/// login.
fn home() -> spiral_core::runner::RunnerHome {
    let mut repos = BTreeMap::new();
    repos.insert(REPO.to_string(), "/checkouts/spiral".to_string());
    spiral_core::runner::RunnerHome {
        repos,
        login: "masoudghanbarii".into(),
        label: "agent-run".into(),
        marker: spiral_core::runner::DEFAULT_MARKER.into(),
        opencode_path: String::new(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
    }
}

/// A config with the `[merge]` table under test set from TOML: the
/// table's body as the operator spells it (`""` = an armed table with
/// no `required_scopes` - the shipped default manifest; `None` = no
/// table at all - the gate inert).
fn config_with_merge(table: Option<&str>) -> RunnerConfig {
    RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: None,
        identity_targets: Default::default(),
        identity_settings: None,
        scheduling: Default::default(),
        runbook: None,
        home: home(),
        paused_models: Vec::new(),
        chain: vec!["alpha".to_string()],
        run_minutes: 40,
        command_deadline_seconds: 300,
        continuation_window_seconds: spiral_core::continuation::DEFAULT_CONTINUATION_WINDOW_SECS,
        max_chained_continuations: spiral_core::continuation::DEFAULT_MAX_CHAINED_CONTINUATIONS,
        // The quota pause's budget (issue #158): the tests' factory
        // count, one pause over it fails clean.
        quota_retries: 3,
        hold_resume: Default::default(),
        relay: Default::default(),
        template: "Ship {{issue_title}}.".into(),
        instructions: Default::default(),
        factory_version: "test-factory".into(),
        image_variant_name: None,
        image_compressed_size_bytes: None,
        proxy: None,
        permissions: Default::default(),
        merge_manifest: table.map(|text: &str| {
            toml::from_str::<MergeManifest>(text)
                .expect("the test [merge] table parses as the schema's table")
        }),
        catalog: None,
        efforts: BTreeMap::new(),
        effort: None,
        advisor: None,
        advisors: BTreeMap::new(),
        assignment: None,
        rotation: None,
        context: Default::default(),
        skills: Default::default(),
        diff_guard: Default::default(),
        owner_directory: None,
        runner_selection: None,
        commit_attribution: None,
        delivery: Default::default(),
        backend: None,
        scan_mode: spiral_core::factory::Mode::Off,
        credential_binding: BTreeMap::new(),
        min_cli_versions: BTreeMap::new(),
        credit_ledger_home: None,
        usage_windows: Vec::new(),
    }
}

/// A job whose merge step will run under the daemon token - the gate
/// reads the token's effective permissions at scheduling time.
fn job(queued_epoch: f64) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-246".into(),
        queued_epoch,
        payload: Some(serde_json::json!({
            "issue": { "title": "Ship the merge gate" },
        })),
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: None,
    }
}

/// A scripted clock: `now()` pops the queue; an empty queue repeats the
/// last value.
fn clock(steps: &[f64]) -> impl FnMut() -> f64 + '_ {
    let queue = Rc::new(RefCell::new(steps.to_vec()));
    let last = Rc::new(RefCell::new(0.0));
    move || {
        let mut q = queue.borrow_mut();
        let value = if q.is_empty() {
            *last.borrow()
        } else {
            q.remove(0)
        };
        *last.borrow_mut() = value;
        value
    }
}

/// The kinds of `item`'s spans, in append order.
fn item_kinds(store: &TraceStore) -> Vec<String> {
    store
        .read_item(&item())
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect()
}

/// One span attribute, unwrapped.
fn attr<'a>(span: &'a spiral_core::span::Span, key: &str) -> &'a serde_json::Value {
    span.attrs
        .get(key)
        .unwrap_or_else(|| panic!("attr {key} missing"))
}

/// The canonical installation answer: the token carries every scope
/// the shipped default manifest requires.
fn full_token() -> serde_json::Value {
    serde_json::json!({
        "app_slug": "spiral",
        "permissions": {
            "actions": "read",
            "contents": "write",
            "pull_requests": "write",
        },
    })
}

// ---------------------------------------------------------------- deny

#[test]
fn a_token_missing_a_scope_stops_before_any_merge_activity() {
    let gh = FakeGitHub::new().with_token_permissions(serde_json::json!({
        "app_slug": "spiral",
        "permissions": {
            "contents": "write",
            "pull_requests": "write",
        },
    }));
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("deny");
    // The default manifest: `""` arms the gate with the shipped
    // required scopes.
    let cfg = config_with_merge(Some(""));
    let mut now = clock(&[1000.0, 1005.0, 1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    // The outcome: the gate's own class, the verdict named.
    match &outcome {
        RunOutcome::MergePermissionDenied {
            repo,
            run,
            verdict,
            reason,
        } => {
            assert_eq!(repo, REPO);
            assert_eq!(*run, 7);
            assert_eq!(verdict, "deny");
            assert!(reason.contains("Merge aborted"), "{reason}");
        }
        other => panic!("denied, got {other:?}"),
    }
    // Nothing was attempted: the agent never ran, no session exists.
    assert_eq!(agent.build_calls(), 0);
    // The diagnostic comment carries the missing scope and the level
    // the merge step requires.
    let comments = gh.comments();
    let fail = comments
        .iter()
        .find(|c| c.body.contains("· fail"))
        .unwrap_or_else(|| {
            panic!(
                "a fail comment among {:?}",
                comments.iter().map(|c| &c.body).collect::<Vec<_>>()
            )
        });
    assert!(fail.body.contains("`actions`"), "{:?}", fail.body);
    assert!(fail.body.contains("read"), "{:?}", fail.body);
    assert!(fail.body.contains("Merge aborted"), "{:?}", fail.body);
    // The trail: the run's own record exists and is attributable -
    // the gate's deny verdict rides the item's trace, the finish is
    // failed.
    assert_eq!(
        item_kinds(&store),
        ["run_started", "credential_resolved", "permission_check"]
    );
    let verdict_span = &store.read_item(&item()).spans[2];
    assert_eq!(
        attr(verdict_span, "missing"),
        &serde_json::json!(["actions:read"])
    );
    assert_eq!(
        attr(verdict_span, "scopes"),
        &serde_json::json!(["actions:read", "contents:write", "pull_requests:write"])
    );
    let fleet = store.fleet_spans();
    let finished: Vec<_> = fleet
        .iter()
        .filter(|span| span.kind == "run_finished")
        .collect();
    assert_eq!(finished.len(), 1);
    assert_eq!(attr(finished[0], "status"), &serde_json::json!("failed"));
    // The in-flight visibility round-trips: the label came off after.
    let labels = gh.labels();
    assert_eq!(labels.len(), 2);
    assert!(labels[0].added && !labels[1].added);
}

// --------------------------------------------------------------- allow

#[test]
fn a_granting_token_records_the_allow_verdict_and_the_run_proceeds() {
    let gh = FakeGitHub::new().with_token_permissions(full_token());
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("allow");
    let cfg = config_with_merge(Some(""));
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    // The run proceeds exactly as a normal run.
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert_eq!(agent.build_calls(), 1);
    // The verdict record: the allow rides the item's trail (the read
    // order is the store's, not the append's - filter for the kind).
    let kinds = item_kinds(&store);
    assert!(
        kinds.iter().all(|k| k != "permission_denied"),
        "no deny rides an allowed run's trail: {kinds:?}"
    );
    let trail = store.read_item(&item());
    let allowed = &trail
        .spans
        .iter()
        .find(|span| span.kind == "permission_check")
        .expect("the verdict span");
    assert_eq!(attr(allowed, "verdict"), &serde_json::json!("allow"));
    assert_eq!(
        attr(allowed, "missing"),
        &serde_json::json!([] as [String; 0])
    );
}

// ----------------------------------------------------------- unverified

#[test]
fn an_unprovable_token_fails_closed_and_names_the_reason() {
    // A non-App token, a network failure, anything `gh` cannot
    // answer: the verdict is `unverified` and the run stops - "the
    // merge worked before" is never a substitute for proof.
    let gh = FakeGitHub::new().with_token_permissions_error("404 (not an app)");
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("unverified");
    let cfg = config_with_merge(Some(""));
    let mut now = clock(&[1000.0, 1005.0, 1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    match &outcome {
        RunOutcome::MergePermissionDenied {
            verdict, reason, ..
        } => {
            assert_eq!(verdict, "unverified");
            assert!(reason.contains("404"), "{reason}");
        }
        other => panic!("denied, got {other:?}"),
    }
    assert_eq!(agent.build_calls(), 0);
    // The span carries the unverified verdict and the reason.
    let trail = store.read_item(&item());
    let verdict_span = &trail
        .spans
        .iter()
        .find(|span| span.kind == "permission_check")
        .expect("the verdict span");
    assert_eq!(
        attr(verdict_span, "verdict"),
        &serde_json::json!("unverified")
    );
    assert_eq!(
        attr(verdict_span, "reason"),
        &serde_json::json!("gh exited non-zero: 404 (not an app)")
    );
    // The diagnostic comment names the failure's reason.
    let comments = gh.comments();
    let fail = comments
        .iter()
        .find(|c| c.body.contains("· fail"))
        .unwrap_or_else(|| panic!("a fail comment among {:?}", comments.len()));
    assert!(fail.body.contains("404"), "{:?}", fail.body);
}

// ----------------------------------------------------- the operators list

#[test]
fn the_operators_list_replaces_the_default_manifest() {
    // The factory's `required_scopes` list replaces the shipped
    // default whole: the operator declares only `contents:write`, so
    // a token reading `contents:read` misses exactly that one - the
    // downgraded level named.
    let gh = FakeGitHub::new().with_token_permissions(serde_json::json!({
        "permissions": { "contents": "read" }
    }));
    let agent = FakeAgentRunner::new();
    let store = store("operators-list");
    let cfg = config_with_merge(Some("required_scopes = [\"contents:write\"]\n"));
    let mut now = clock(&[1000.0, 1005.0, 1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    match &outcome {
        RunOutcome::MergePermissionDenied { verdict, .. } => {
            assert_eq!(verdict, "deny");
        }
        other => panic!("denied, got {other:?}"),
    }
    assert_eq!(agent.build_calls(), 0);
    let trail = store.read_item(&item());
    let verdict_span = &trail
        .spans
        .iter()
        .find(|span| span.kind == "permission_check")
        .expect("the verdict span");
    assert_eq!(attr(verdict_span, "verdict"), &serde_json::json!("deny"));
    // The scopes the manifest declared (the operator's list, whole)
    // and the one missing scope.
    assert_eq!(
        attr(verdict_span, "scopes"),
        &serde_json::json!(["contents:write"])
    );
    assert_eq!(
        attr(verdict_span, "missing"),
        &serde_json::json!(["contents:write"])
    );
}

// -------------------------------------------------------------- inert

#[test]
fn a_factory_with_no_merge_table_runs_exactly_as_before() {
    // No `[merge]` table - no gate, no introspection (the fake's
    // introspection is unconfigured: a consult would fail the test
    // loudly), no merge span anywhere, and the ordinary success the
    // loop tests hold.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("inert");
    let cfg = config_with_merge(None);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(998.0),
        7,
        None,
        &mut now,
    );

    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    let kinds = item_kinds(&store);
    assert!(
        !kinds.contains(&"permission_check".to_string()),
        "no merge span on an inert layer: {kinds:?}"
    );
    // The run's kinds, as a set: exactly the ordinary run's record,
    // in no particular read order.
    let mut sorted = kinds.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        [
            "agent_exit",
            "context_assembled",
            "credential_resolved",
            "run_started",
            "skill_decision"
        ]
    );
}
