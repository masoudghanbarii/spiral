//! Declared factory secret scope vs actual run environment at dispatch
//! (issue #470). Drives `run_one` with `FakeAgentRunner` and `FakeGitHub`
//! and inspects both the environment handed to the agent runner and the
//! emitted `run_started` span + trace-store `secret_scope` index.

trait TestMust {
    type Out;
    fn tmust(self) -> Self::Out;
}

impl<T, E: std::fmt::Debug> TestMust for Result<T, E> {
    type Out = T;
    fn tmust(self) -> Self::Out {
        match self {
            Ok(value) => value,
            Err(err) => panic!("expected Ok, got Err: {err:?}"),
        }
    }
}

impl<T> TestMust for Option<T> {
    type Out = T;
    fn tmust(self) -> Self::Out {
        match self {
            Some(value) => value,
            None => panic!("expected Some, got None"),
        }
    }
}

use spiral_core::intake::IntakeJob;
use spiral_core::span::ItemRef;
use spiral_exec::agent::FakeAgentRunner;
use spiral_exec::github::FakeGitHub;
use spiral_exec::run_secrets::{apply_scoped_secret_env_to_command, scoped_secret_env_map};
use spiral_exec::runner::{run_one, RunOutcome, RunnerConfig};
use spiral_store::secrets::SecretsDir;
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

const REPO: &str = "masoudghanbarii/spiral";

fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-secret-scope-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ))
}

fn item() -> ItemRef {
    "masoudghanbarii/spiral#41".parse().tmust()
}

fn job() -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-470".into(),
        queued_epoch: 998.0,
        payload: Some(serde_json::json!({
            "action": "opened",
            "sender": {"login": "masoudghanbarii"},
            "issue": {
                "number": 41,
                "title": "Scoped secrets",
                "state": "open",
                "html_url": "https://github.com/masoudghanbarii/spiral/issues/41",
                "labels": [],
                "body": "secret scope test",
            },
        })),
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: None,
    }
}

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

fn config(secret_scopes: BTreeMap<String, Vec<String>>) -> RunnerConfig {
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
        quota_retries: 3,
        hold_resume: Default::default(),
        relay: Default::default(),
        template: "Ship {{issue_title}}.".into(),
        instructions: Default::default(),
        factory_version: "test-factory".into(),
        proxy: None,
        permissions: Default::default(),
        merge_manifest: None,
        catalog: None,
        efforts: BTreeMap::new(),
        effort: None,
        advisor: None,
        advisors: BTreeMap::new(),
        assignment: None,
        rotation: None,
        context: Default::default(),
        image_variant_name: None,
        image_compressed_size_bytes: None,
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
        secret_scopes,
        credit_ledger_home: None,
        usage_windows: Vec::new(),
    }
}

fn clock() -> impl FnMut() -> f64 {
    let queue = Rc::new(RefCell::new(vec![1000.0, 1005.0, 1000.0, 1100.0, 1105.0]));
    let last = Rc::new(RefCell::new(1000.0));
    move || {
        let mut q = queue.borrow_mut();
        let v = if q.is_empty() {
            *last.borrow()
        } else {
            q.remove(0)
        };
        *last.borrow_mut() = v;
        v
    }
}

fn seed_store_secrets(store: &TraceStore, names: &[&str]) -> SecretsDir {
    let dir = SecretsDir::open(store.home()).tmust();
    for name in names {
        let value = format!("super-secret-value-for-{name}\n");
        dir.write_secret(name, value.as_bytes()).tmust();
    }
    dir
}

#[test]
fn declared_factory_scope_matches_run_environment_and_span_exactly() {
    // Factory definition declares exactly two of five stored secrets on
    // the target's profile; resolution flows through the factory schema
    // into RunnerConfig the same way `intake.rs` wires it.
    let factory: spiral_core::factory::Factory = toml::from_str(&format!(
        "{}\n[agent]\nsecrets = [\"extra.one\", \"extra.two\", \"extra.three\"]\n\
         [[target]]\nrepo = \"{REPO}\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
         agent = {{ secrets = [\"deploy.key\", \"ci.token\"] }}\n",
        include_str!("../../../../factory/factory.toml")
    ))
    .tmust();
    let mut scopes = BTreeMap::new();
    scopes.insert(REPO.to_string(), factory.secret_scope(REPO));

    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = TraceStore::open(temp_dir("match")).tmust();
    seed_store_secrets(
        &store,
        &[
            "ci.token",
            "deploy.key",
            "extra.one",
            "extra.two",
            "extra.three",
        ],
    );
    let cfg = config(scopes);
    let mut now = clock();

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(),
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

    // Runtime environment given to the agent runner has exactly the two
    // declared secrets — no more, no less — and not the other three.
    let env = agent.scoped_secret_env();
    let expected_keys: std::collections::BTreeSet<String> = [
        "SPIRAL_SECRET_CI_TOKEN".to_string(),
        "SPIRAL_SECRET_DEPLOY_KEY".to_string(),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        env.keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        expected_keys
    );
    assert_eq!(env.len(), 2);

    // Span carries `secret_scope` identifiers and never secret values.
    let spans = store.read_item(&item()).spans;
    let started = spans.iter().find(|s| s.kind == "run_started").tmust();
    assert_eq!(
        started.secret_scope(),
        Some(vec!["ci.token".to_string(), "deploy.key".to_string()])
    );
    let line = spiral_core::span::to_line(started);
    assert!(line.contains("\"secret_scope\""));
    for n in [
        "ci.token",
        "deploy.key",
        "extra.one",
        "extra.two",
        "extra.three",
    ] {
        assert!(!line.contains(&format!("super-secret-value-for-{n}")));
    }

    let index = store.secret_scope_index().tmust();
    assert_eq!(index.get("ci.token"), Some(&vec![7]));
    assert_eq!(index.get("deploy.key"), Some(&vec![7]));
    assert!(!index.contains_key("extra.one"));
}

#[test]
fn omitted_scope_injects_no_secrets_and_missing_store_secret_fails_closed() {
    // Default policy (omitted scope on target) -> no secrets injected.
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store = TraceStore::open(temp_dir("default-none")).tmust();
    seed_store_secrets(&store, &["ci.token"]);
    let cfg = config(BTreeMap::new());
    let mut now = clock();
    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job(),
        8,
        None,
        &mut now,
    );
    assert!(matches!(outcome, RunOutcome::Finished { .. }));
    assert!(agent.scoped_secret_env().is_empty());
    let started = store
        .read_item(&item())
        .spans
        .into_iter()
        .find(|s| s.kind == "run_started")
        .tmust();
    assert_eq!(started.secret_scope(), Some(Vec::new()));

    // Declared secret missing from the store -> refuse to start rather
    // than run with an environment that disagrees with the definition.
    let gh2 = FakeGitHub::new();
    let agent2 = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let store2 = TraceStore::open(temp_dir("fail-closed")).tmust();
    let mut scopes = BTreeMap::new();
    scopes.insert(REPO.to_string(), vec!["absent.secret".to_string()]);
    let cfg2 = config(scopes);
    let mut now2 = clock();
    let outcome2 = run_one(
        &gh2,
        &agent2,
        &store2,
        &cfg2,
        None,
        None,
        &job(),
        9,
        None,
        &mut now2,
    );
    match outcome2 {
        RunOutcome::LeaseRefused { reason, .. } => {
            assert!(reason.contains("secret scope"), "{reason}");
        }
        other => panic!("expected secret scope refusal, got {other:?}"),
    }
    assert!(agent2.builder_calls().is_empty(), "agent never spawned");
    assert!(
        store2
            .read_item(&item())
            .spans
            .iter()
            .all(|s| s.kind != "run_started"),
        "no run_started span claiming a scope that never ran"
    );
}

#[test]
fn command_environment_strips_every_unscoped_secret_variable() {
    let mut cmd = Command::new("sh");
    cmd.env("SPIRAL_SECRET_UNDECLARED", "leak")
        .env("SPIRAL_SECRET_ALSO_UNDECLARED", "leak2")
        .env("PATH", "/usr/bin");

    let mut allowed = BTreeMap::new();
    allowed.insert("SPIRAL_SECRET_ALPHA".to_string(), "a-value".to_string());
    apply_scoped_secret_env_to_command(&mut cmd, &allowed);

    let mut secret_env = BTreeMap::new();
    for (k, v) in cmd.get_envs() {
        if let (Some(ks), Some(vs)) = (k.to_str(), v.and_then(|v| v.to_str())) {
            if ks.starts_with("SPIRAL_SECRET_") {
                secret_env.insert(ks.to_string(), vs.to_string());
            }
        }
    }
    assert_eq!(secret_env, allowed);

    let base = BTreeMap::from([
        ("SPIRAL_SECRET_OLD".to_string(), "old".to_string()),
        ("HOME".to_string(), "/home/u".to_string()),
    ]);
    let merged = scoped_secret_env_map(&base, &allowed);
    assert_eq!(merged.get("HOME").map(String::as_str), Some("/home/u"));
    assert!(!merged.contains_key("SPIRAL_SECRET_OLD"));
    assert_eq!(
        merged.get("SPIRAL_SECRET_ALPHA").map(String::as_str),
        Some("a-value")
    );
}
