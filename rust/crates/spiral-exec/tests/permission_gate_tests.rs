//! spiral-exec::runner's permission gate (issue #157): the
//! scheduling-time check between the operator's `[permissions]`
//! manifest and the work item's declared scope. Fakes only - the same
//! harness pattern `runner_loop_tests.rs` holds.
//!
//! The regressions the issue's handoff names:
//!
//! - **Deny without opt-in** (item 8): the run stops before anything
//!   is attempted - the agent never runs, the verdict span and a
//!   failed finish are on the item's trail, and the outcome is the
//!   gate's own class.
//! - **Grant with opt-in** (item 9): the run proceeds and the token is
//!   provisioned with exactly the union of the authorized scopes, as
//!   the `permission_granted` span records.
//! - **No auto-expansion** (item 10): an authorized capability the run
//!   does not require rides nowhere.
//! - **Diagnostic content** (item 11): the fail comment carries the
//!   capability, the scope and the configuration path to enable.
//! - **Inertness** (item 13): with no `[permissions]` table, the run -
//!   and its trail - is exactly as before the feature existed.

use spiral_core::intake::IntakeJob;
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
const ITEM: &str = "masoudghanbarii/spiral#157";

static N: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-permission-gate-{}-{label}-{id}",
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

/// A config with the manifest under test set from TOML (the entries'
/// keys are the capability ids, as `[permissions.<id>]` spells -
/// `Permissions` is the `[permissions]` table itself).
fn config_with_manifest(manifest_toml: &str) -> RunnerConfig {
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
        permissions: toml::from_str(manifest_toml)
            .expect("the test manifest parses as the schema's table"),
        merge_manifest: None,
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

/// A config with no manifest: the layer's inert default.
fn config_inert() -> RunnerConfig {
    config_with_manifest("")
}

/// The authorized capability from `factory.toml`'s spelling, for the
/// manifest-bearing configs.
const WORKFLOW_EDIT_AUTHORIZED: &str = "
[workflow-edit]
scopes = [\"write:workflows\"]
opt_in = true
";

/// The workflow capability named but not opted in.
const WORKFLOW_EDIT_REFUSED: &str = "
[workflow-edit]
scopes = [\"write:workflows\"]
opt_in = false
";

/// A job whose queued payload declares the CI workflow change - the
/// scope the gate reads at scheduling time.
fn workflow_job(queued_epoch: f64) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-157".into(),
        queued_epoch,
        payload: Some(serde_json::json!({
            "issue": { "title": "Re-run the CI gate" },
            "changed_paths": [".github/workflows/ci.yml"],
        })),
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: None,
    }
}

/// An inert job: an ordinary issue, ordinary paths.
fn plain_job(queued_epoch: f64) -> IntakeJob {
    IntakeJob {
        payload: Some(serde_json::json!({
            "issue": { "title": "A doc request" },
            "changed_paths": ["README.md"],
        })),
        ..workflow_job(queued_epoch)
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

// ---------------------------------------------------------------- deny

#[test]
fn a_denied_run_attempts_nothing_and_names_the_path_to_enable() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("deny");
    let cfg = config_with_manifest(WORKFLOW_EDIT_REFUSED);
    let mut now = clock(&[1000.0, 1005.0, 1000.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &workflow_job(998.0),
        7,
        None,
        &mut now,
    );

    // The outcome: the gate's own class, the capability named.
    match &outcome {
        RunOutcome::PermissionDenied {
            repo,
            run,
            capability,
            reason,
        } => {
            assert_eq!(repo, REPO);
            assert_eq!(*run, 7);
            assert_eq!(capability, "workflow-edit");
            assert!(reason.contains("`workflow-edit`"));
            assert!(reason.contains("`write:workflows`"));
        }
        other => panic!("denied, got {other:?}"),
    }
    // Nothing was attempted: the agent never ran, no session exists.
    assert_eq!(agent.build_calls(), 0);
    // The diagnostic comment carries the three fields (issue #157,
    // item 11): the capability, the scope, the configuration path.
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
    assert!(fail.body.contains("`workflow-edit`"));
    assert!(fail.body.contains("`write:workflows`"));
    assert!(fail.body.contains("permissions.workflow-edit.opt_in"));
    // The trail: the run's own record exists and is attributable -
    // the gate verdict rides the item's trace, the finish is failed.
    assert_eq!(
        item_kinds(&store),
        ["run_started", "credential_resolved", "permission_denied"]
    );
    let spans = store.read_item(&item()).spans;
    let denied = spans
        .iter()
        .find(|span| span.kind == "permission_denied")
        .expect("the gate verdict span");
    assert_eq!(
        attr(denied, "capability"),
        &serde_json::json!("workflow-edit")
    );
    assert_eq!(attr(denied, "scope"), &serde_json::json!("write:workflows"));
    assert_eq!(
        attr(denied, "config_path"),
        &serde_json::json!("permissions.workflow-edit.opt_in")
    );
    assert_eq!(
        attr(denied, "reason"),
        &serde_json::json!("permission-denied")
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

#[test]
fn an_undeclared_capability_denies_with_the_canonical_scope() {
    // The manifest arms one capability; the run asks for the other
    // one - its entry does not exist, so the denial names the
    // canonical scope and the missing declaration.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("deny-undeclared");
    let cfg = config_with_manifest(WORKFLOW_EDIT_REFUSED);
    let mut now = clock(&[1000.0, 1005.0, 1000.0]);
    let mut undeclared = workflow_job(998.0);
    undeclared.payload = Some(serde_json::json!({
        "issue": { "title": "Bump" },
        "changed_paths": ["security/vault/keys.sh"],
    }));

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &undeclared,
        9,
        None,
        &mut now,
    );

    match &outcome {
        RunOutcome::PermissionDenied {
            capability, reason, ..
        } => {
            assert_eq!(capability, "secret-read");
            assert!(reason.contains("`read:secrets`"));
        }
        other => panic!("denied, got {other:?}"),
    }
    assert_eq!(agent.build_calls(), 0);
}

// --------------------------------------------------------------- grant

#[test]
fn an_authorized_run_is_provisioned_with_exactly_the_union() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("grant");
    // The manifest authorizes two capabilities; the payload declares
    // only the workflow one - the token carries the one scope, no
    // more (issue #157, items 9 and 10).
    let cfg = config_with_manifest(&format!(
        "{WORKFLOW_EDIT_AUTHORIZED}\n[secret-read]\nscopes = [\"read:secrets\"]\nopt_in = true\n"
    ));
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &workflow_job(998.0),
        7,
        None,
        &mut now,
    );

    // The run proceeds exactly as a normal run: it finishes.
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 7,
            status: "success".into()
        }
    );
    assert_eq!(agent.build_calls(), 1);
    // The grant record: the capabilities and the exact scopes.
    let kinds = item_kinds(&store);
    assert!(kinds.contains(&"permission_granted".to_string()));
    let trail = store.read_item(&item());
    let granted = &trail
        .spans
        .iter()
        .find(|span| span.kind == "permission_granted")
        .expect("the grant span");
    assert_eq!(
        attr(granted, "capabilities"),
        &serde_json::json!(["workflow-edit"])
    );
    assert_eq!(
        attr(granted, "scopes"),
        &serde_json::json!(["write:workflows"])
    );
    // The unauthorized capability's scope rides nowhere (item 10).
    let scopes = attr(granted, "scopes").as_array().unwrap();
    assert!(scopes.iter().all(|s| s != "read:secrets"));
    // A denied run's span never rides an authorized one's trail.
    assert!(!kinds.contains(&"permission_denied".to_string()));
}

// -------------------------------------------------------------- inert

#[test]
fn a_factory_with_no_manifest_runs_exactly_as_before() {
    // Acceptance #13 (issue #157): no `[permissions]` table - no
    // permission span exists anywhere, and the run is the ordinary
    // success the loop tests hold.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("inert");
    let cfg = config_inert();
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &workflow_job(998.0),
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
    assert!(!kinds.contains(&"permission_denied".to_string()));
    assert!(!kinds.contains(&"permission_granted".to_string()));
    assert_eq!(
        kinds,
        [
            "run_started",
            "credential_resolved",
            "context_assembled",
            "skill_decision",
            "agent_exit"
        ]
    );
}

#[test]
fn an_ordinary_item_under_an_armed_manifest_asks_for_nothing() {
    // The layer is armed (a manifest exists) but the item declares no
    // elevated path: no span, no gate, the run as before.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = store("armed-inert");
    let cfg = config_with_manifest(WORKFLOW_EDIT_AUTHORIZED);
    let mut now = clock(&[1000.0, 1005.0, 1000.0, 1100.0, 1105.0]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &plain_job(998.0),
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
    assert!(!kinds.contains(&"permission_denied".to_string()));
    assert!(!kinds.contains(&"permission_granted".to_string()));
}

// ------------------------------------------------- label ask, label gated

#[test]
fn a_label_declared_ask_denies_the_same_as_a_path_declared_one() {
    // The capability can be asked for by label too: `workflow-edit` on
    // the issue's labels is the same ask to the gate.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new();
    let store = store("deny-label");
    let cfg = config_with_manifest(WORKFLOW_EDIT_REFUSED);
    let mut now = clock(&[1000.0, 1005.0, 1000.0]);
    let labeled = IntakeJob {
        payload: Some(serde_json::json!({
            "issue": {
                "title": "Fix the workflow",
                "labels": [{ "name": "workflow-edit" }],
            },
        })),
        ..workflow_job(998.0)
    };

    let outcome = run_one(
        &gh, &agent, &store, &cfg, None, None, &labeled, 11, None, &mut now,
    );

    match outcome {
        RunOutcome::PermissionDenied { capability, .. } => {
            assert_eq!(capability, "workflow-edit");
        }
        other => panic!("denied, got {other:?}"),
    }
    assert_eq!(agent.build_calls(), 0);
}
