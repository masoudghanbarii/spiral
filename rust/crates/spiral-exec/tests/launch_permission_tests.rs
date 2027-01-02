//! Issue #2200 — launch-permission supervision, restart on mode switch,
//! kept-process handshake verification and runner end-to-end grant tests.

use serde_json::json;
use spiral_core::factory::{Mode, Mode as FactoryMode, PermissionMode};
use spiral_core::intake::IntakeJob;
use spiral_core::permission::{
    apply_grant_to_command, build_grant_with_nonce, lookup_env_ci, stamp_span_attestation,
    verify_kept_process_grant, GrantStyle, GRANT_ENV_FULL_ACCESS, GRANT_ENV_MODE, GRANT_ENV_TOKEN,
};
use spiral_core::runner::RunnerHome;
use spiral_core::span::ItemRef;
use spiral_exec::agent::{
    AgentError, AgentRunner, BuilderContext, FakeAgentRunner, OpenCodeRunner,
};
use spiral_exec::github::FakeGitHub;
use spiral_exec::launch::{
    AgentChild, LaunchStartError, LiveAgentSession, ModeSwitchOutcome, StdAgentChild,
};
use spiral_exec::runner::{run_one, RunOutcome, RunnerConfig};
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const REPO: &str = "masoudghanbarii/spiral";
const ITEM: &str = "masoudghanbarii/spiral#2200";
const VERSION: &str = "v2027.01.02-test";

static N: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-launch-perm-{}-{label}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).ok();
    dir
}

fn item() -> ItemRef {
    ITEM.parse().expect("owner/repo#issue")
}

fn runner_home() -> RunnerHome {
    let mut repos = BTreeMap::new();
    repos.insert(REPO.to_string(), "/checkouts/spiral".to_string());
    RunnerHome {
        repos,
        login: "masoudghanbarii".into(),
        label: "agent-run".into(),
        marker: spiral_core::runner::DEFAULT_MARKER.into(),
        opencode_path: String::new(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
    }
}

fn runner_config(intake: &str) -> RunnerConfig {
    let mut capability_modes = BTreeMap::new();
    capability_modes.insert("intake".to_string(), intake.to_string());
    RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: None,
        identity_targets: Default::default(),
        identity_settings: None,
        scheduling: Default::default(),
        runbook: None,
        home: runner_home(),
        paused_models: Vec::new(),
        chain: vec!["alpha".into()],
        run_minutes: 40,
        command_deadline_seconds: 300,
        quota_retries: 3,
        hold_resume: Default::default(),
        relay: Default::default(),
        template: "Ship {{issue_title}}.".into(),
        instructions: Default::default(),
        factory_version: VERSION.into(),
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
        context: spiral_core::context::ContextPropagationConfig {
            capability_modes,
            ..Default::default()
        },
        image_variant_name: None,
        image_compressed_size_bytes: None,
        skills: Default::default(),
        diff_guard: Default::default(),
        owner_directory: None,
        runner_selection: None,
        commit_attribution: None,
        delivery: Default::default(),
        backend: None,
        scan_mode: FactoryMode::Off,
        credential_binding: BTreeMap::new(),
        min_cli_versions: BTreeMap::new(),
        credit_ledger_home: None,
        usage_windows: Vec::new(),
    }
}

fn job_with_payload(payload: serde_json::Value) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-2200".into(),
        queued_epoch: 1000.0,
        payload: Some(payload),
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: None,
    }
}

fn clock() -> impl FnMut() -> f64 {
    let mut t = 1000.0;
    move || {
        t += 1.0;
        t
    }
}

fn attr<'a>(span: &'a spiral_core::span::Span, key: &str) -> &'a serde_json::Value {
    span.attrs
        .get(key)
        .unwrap_or_else(|| panic!("span {} missing attr {key}", span.kind))
}

// ------------------------------------------------ mock live sessions

#[derive(Debug)]
struct MockChild {
    pid: u32,
    terminated: Rc<RefCell<Vec<u32>>>,
}

impl AgentChild for MockChild {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn terminate(&mut self) {
        self.terminated.borrow_mut().push(self.pid);
    }
}

fn mock_spawner(
    next_pid: Rc<std::cell::Cell<u32>>,
    terminated: Rc<RefCell<Vec<u32>>>,
) -> impl FnMut(PermissionMode, &[(String, String)], &[String]) -> Result<Box<dyn AgentChild>, AgentError>
{
    move |_mode, _env, _args| {
        let pid = next_pid.get() + 1;
        next_pid.set(pid);
        Ok(Box::new(MockChild {
            pid,
            terminated: terminated.clone(),
        }))
    }
}

#[test]
fn env_grant_mode_switch_produces_a_new_process_arg_grant_continues() {
    let terminated = Rc::new(RefCell::new(Vec::new()));
    let next_pid = Rc::new(std::cell::Cell::new(100u32));

    // Env-only grants (the daemon's grant style): mode switch restarts.
    let mut env_session = {
        let mut spawner = mock_spawner(next_pid.clone(), terminated.clone());
        LiveAgentSession::start(7, VERSION, Mode::On, None, &[], &[], &[], &mut spawner)
            .expect("env launch succeeds")
    };
    assert_eq!(env_session.grant_style, GrantStyle::Env);
    let first = env_session.current().expect("live process");
    let first_pid = first.child.pid();
    let first_token = first.grant.as_ref().unwrap().handshake_token.clone();
    assert_eq!(first_pid, 101);
    assert!(first.attestation.verified && first.attestation.escalated);

    let old_relay = first.relay.clone();
    let old_env = first.child_env.clone();
    let outcome = {
        let mut spawner = mock_spawner(next_pid.clone(), terminated.clone());
        env_session
            .switch_mode(PermissionMode::Ask, &[], &[], &mut spawner)
            .expect("switch succeeds")
    };
    let ModeSwitchOutcome::Restarted {
        old_pid,
        new_pid,
        generation,
        mode,
    } = outcome
    else {
        panic!("env mode switch must restart the process, got {outcome:?}");
    };
    assert_eq!(old_pid, 101);
    assert_eq!(new_pid, 102);
    assert_ne!(old_pid, new_pid, "env switch spawns a new process");
    assert_eq!(generation, 2);
    assert_eq!(mode, PermissionMode::Ask);
    assert_eq!(
        &*terminated.borrow(),
        &vec![101],
        "old process was terminated"
    );

    // Restricted new process has no grant overlay; old handshake token is gone.
    let cur = env_session.current().unwrap();
    assert!(cur.grant.is_none());
    assert!(!cur.attestation.escalated);
    assert_eq!(cur.attestation.grant_id, None);
    assert_eq!(lookup_env_ci(&cur.child_env, GRANT_ENV_MODE), None);
    assert_eq!(lookup_env_ci(&cur.child_env, GRANT_ENV_TOKEN), None);
    assert!(!verify_kept_process_grant(Some(&old_relay), &cur.child_env).escalated);
    assert!(!verify_kept_process_grant(None, &old_env).escalated);

    // Switch back to full access: another new process with a fresh overlay
    // and a fresh handshake token.
    let outcome = {
        let mut spawner = mock_spawner(next_pid.clone(), terminated.clone());
        env_session
            .switch_mode(PermissionMode::FullAccess, &[], &[], &mut spawner)
            .expect("switch back succeeds")
    };
    let ModeSwitchOutcome::Restarted {
        new_pid,
        generation,
        ..
    } = outcome
    else {
        panic!("switch back to full access must restart");
    };
    assert_eq!(new_pid, 103);
    assert_eq!(generation, 3);
    let third = env_session.current().unwrap();
    let third_token = third.grant.as_ref().unwrap().handshake_token.clone();
    assert_ne!(
        third_token, first_token,
        "restart mints a fresh handshake token"
    );
    assert!(third.attestation.restarted && third.attestation.verified);

    // Arg-style grants may continue on the same live process.
    let mut arg_session = {
        let mut spawner = mock_spawner(next_pid.clone(), terminated.clone());
        LiveAgentSession::start(
            9,
            VERSION,
            Mode::On,
            None,
            &["grant-style=arg".to_string()],
            &[],
            &[],
            &mut spawner,
        )
        .expect("arg launch succeeds")
    };
    assert_eq!(arg_session.grant_style, GrantStyle::Arg);
    let arg_pid = arg_session.current().unwrap().child.pid();
    assert!(arg_session.current().unwrap().attestation.verified);
    let outcome = {
        let mut spawner = mock_spawner(next_pid.clone(), terminated.clone());
        arg_session
            .switch_mode(PermissionMode::ReadOnly, &[], &[], &mut spawner)
            .expect("arg switch succeeds")
    };
    assert_eq!(
        outcome,
        ModeSwitchOutcome::ContinuedLive {
            pid: arg_pid,
            generation: 1,
            mode: PermissionMode::ReadOnly,
        }
    );
    assert_eq!(arg_session.current().unwrap().child.pid(), arg_pid);
}

#[test]
fn unknown_launch_note_aborts_live_session_before_any_spawn() {
    let terminated: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
    let next_pid = Rc::new(std::cell::Cell::new(500u32));
    let mut spawn_calls = 0usize;
    let mut spawner = |_mode: PermissionMode,
                       _env: &[(String, String)],
                       _args: &[String]|
     -> Result<Box<dyn AgentChild>, AgentError> {
        spawn_calls += 1;
        Err(AgentError::Spawn("must never spawn".into()))
    };
    let result = LiveAgentSession::start(
        3,
        VERSION,
        Mode::On,
        None,
        &["unknown-launch-note".to_string()],
        &[],
        &[],
        &mut spawner,
    );
    assert!(matches!(result, Err(LaunchStartError::Notes(_))));
    drop(spawner);
    assert_eq!(spawn_calls, 0, "no process spawned on unknown launch note");
    assert_eq!(next_pid.get(), 500);
    assert!(terminated.borrow().is_empty());

    // Direct OpenCodeRunner with bad launch notes also refuses to spawn.
    let dir = temp_dir("runner-bad-note");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let script = dir.join("fake-opencode.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ntouch '{}/SHOULD_NOT_EXIST'\nexit 0\n",
            dir.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        home.join("local.toml"),
        format!("opencode_path = \"{}\"\n", script.display()),
    )
    .unwrap();
    let runner = OpenCodeRunner::from_home(&home);
    runner.set_builder_context(BuilderContext {
        run: 1,
        repo: REPO.into(),
        issue: 2200,
        event: "issues".into(),
        action: "labeled".into(),
        log: "bad-note.log".into(),
        marker: "m".into(),
        permission_mode: PermissionMode::FullAccess,
        factory_version: VERSION.into(),
        launch_notes: vec!["surprise-note".to_string()],
        ..Default::default()
    });
    let outcome = runner.run_build(
        &dir,
        "wt",
        "model",
        "prompt",
        5,
        spiral_exec::agent::StepTuning::default(),
    );
    assert!(outcome.is_err(), "unknown launch note must fail closed");
    assert!(runner.last_launch_attestation().is_none());
    assert!(!dir.join("SHOULD_NOT_EXIST").exists());
    std::fs::remove_dir_all(&dir).ok();
}

// ----------------------------------------- runner + span recording

#[test]
fn run_one_records_grant_and_relay_on_spans_and_gates_restricted_modes() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let dir = temp_dir("run-one-full");
    let store = TraceStore::open(dir.clone()).expect("store opens");

    // Full-access factory mode -> grant recorded on spans with factory version.
    let cfg = runner_config("on");
    let mut now = clock();
    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(json!({})),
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
    let spans = store.read_item(&item()).spans;
    let started = spans
        .iter()
        .find(|s| s.kind == "run_started")
        .expect("run_started span");
    let exited = spans
        .iter()
        .find(|s| s.kind == "agent_exit")
        .expect("agent_exit span");
    assert_eq!(started.factory, VERSION);
    assert_eq!(exited.factory, VERSION);
    assert_eq!(attr(started, "permission_mode"), &json!("full-access"));
    assert_eq!(attr(exited, "permission_mode"), &json!("full-access"));
    let grant_id = attr(exited, "grant_id").as_str().expect("grant id present");
    assert!(!grant_id.is_empty());
    assert_eq!(attr(started, "grant_id").as_str(), Some(grant_id));
    let relay_tag = attr(exited, "relay_tag").as_str().unwrap();
    assert!(relay_tag.starts_with("relay/fa/"), "relay tag: {relay_tag}");
    assert_eq!(attr(exited, "relay_tag").as_str(), Some(relay_tag));
    assert_eq!(attr(exited, "escalated"), &json!(true));
    assert_eq!(attr(exited, "grant_verified"), &json!(true));
    std::fs::remove_dir_all(&dir).ok();

    // Restricted override on an `on` factory: no grant applied or claimed.
    for (label, expected) in [
        ("permission:ask", "ask"),
        ("permission:read-only", "read-only"),
        ("permission:tool-free", "tool-free"),
        ("permission:model-discovery", "model-discovery"),
    ] {
        let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
        let dir = temp_dir(expected);
        let store = TraceStore::open(dir.clone()).unwrap();
        let cfg = runner_config("on");
        let mut now = clock();
        let payload = json!({"issue": {"labels": [{"name": label}]}});
        run_one(
            &gh,
            &agent,
            &store,
            &cfg,
            None,
            None,
            &job_with_payload(payload),
            8,
            None,
            &mut now,
        );
        let spans = store.read_item(&item()).spans;
        let started = spans.iter().find(|s| s.kind == "run_started").unwrap();
        let exited = spans.iter().find(|s| s.kind == "agent_exit").unwrap();
        assert_eq!(attr(started, "permission_mode"), &json!(expected));
        assert_eq!(attr(exited, "permission_mode"), &json!(expected));
        assert!(attr(exited, "grant_id").is_null());
        assert_eq!(attr(exited, "escalated"), &json!(false));
        assert!(attr(exited, "relay_tag")
            .as_str()
            .unwrap()
            .starts_with(&format!("relay/{expected}/")));
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[test]
fn run_one_aborts_closed_on_unknown_launch_note() {
    let gh = FakeGitHub::new();
    let agent = FakeAgentRunner::new().with_build_exit("alpha", 0);
    let dir = temp_dir("run-one-abort");
    let store = TraceStore::open(dir.clone()).unwrap();
    // Factory is full-access (`on`), but an unknown launch note must win:
    // launch aborts with NO grant and NO agent process.
    let cfg = runner_config("on");
    let mut now = clock();
    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &job_with_payload(json!({"launch_notes": ["not-a-real-note"]})),
        11,
        None,
        &mut now,
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 11,
            status: "failed".into()
        }
    );
    assert_eq!(
        agent.build_calls(),
        0,
        "agent never invoked on bad launch note"
    );
    assert!(
        gh.labels().is_empty(),
        "no labels applied on aborted launch"
    );
    let spans = store.read_item(&item()).spans;
    let started = spans.iter().find(|s| s.kind == "run_started").unwrap();
    assert_eq!(started.factory, VERSION);
    assert_eq!(attr(started, "launch_aborted"), &json!(true));
    assert!(attr(started, "grant_id").is_null());
    assert_eq!(attr(started, "escalated"), &json!(false));
    std::fs::remove_dir_all(&dir).ok();
}

// -------------------------------------- real child process tests (unix)

#[cfg(unix)]
fn wait_for_env_file(path: &Path) -> Vec<(String, String)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.trim().is_empty() {
                return text
                    .lines()
                    .filter_map(|line| {
                        line.split_once('=')
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                    })
                    .collect();
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn end_to_end_real_process_grant_restart_and_span_attestation() {
    let dir = temp_dir("e2e-real");
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("runs")).unwrap();
    // Fake opencode binary: writes its actual env to a file named by a
    // non-permission env var, prints one JSON text line and exits 0.
    let script = home.join("fake-opencode.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\n/usr/bin/env > \"$SPIRAL_TEST_ENV_DUMP\"\nexit 0\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        home.join("local.toml"),
        format!("opencode_path = \"{}\"\n", script.display()),
    )
    .unwrap();
    let runner = OpenCodeRunner::from_home(&home);

    // 1. Full-access mode through OpenCodeRunner: grant survives scrub on
    // the REAL child's env, and attestation verifies it.
    let grant = build_grant_with_nonce(
        PermissionMode::FullAccess,
        VERSION,
        77,
        GrantStyle::Env,
        1234,
    )
    .unwrap();
    let dump1 = dir.join("child-1.env");
    runner.set_builder_context(BuilderContext {
        run: 77,
        repo: REPO.into(),
        issue: 2200,
        event: "issues".into(),
        action: "labeled".into(),
        log: "real-1.log".into(),
        marker: "m".into(),
        permission_mode: PermissionMode::FullAccess,
        factory_version: VERSION.into(),
        launch_grant: Some(grant.clone()),
        grant_style: GrantStyle::Env,
        ..Default::default()
    });
    // `SPIRAL_TEST_ENV_DUMP` is not a permission key, so it survives scrub.
    std::env::set_var("SPIRAL_TEST_ENV_DUMP", &dump1);
    // Ambient differently-cased permission leak to scrub out:
    std::env::set_var("Spiral_Full_Access", "0");
    let exit = runner
        .run_build(
            &dir,
            "wt",
            "",
            "prompt",
            30,
            spiral_exec::agent::StepTuning::default(),
        )
        .expect("spawn ok");
    std::env::remove_var("Spiral_Full_Access");
    assert_eq!(exit.code, 0);
    let child_env1 = std::fs::read_to_string(&dump1)
        .unwrap()
        .lines()
        .filter_map(|l| {
            l.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        lookup_env_ci(&child_env1, GRANT_ENV_MODE),
        Some("full-access")
    );
    assert_eq!(lookup_env_ci(&child_env1, GRANT_ENV_FULL_ACCESS), Some("1"));
    let att1 = runner.last_launch_attestation().expect("attestation");
    assert!(att1.verified && att1.escalated);
    assert_eq!(att1.grant_id.as_deref(), Some(grant.grant_id.as_str()));

    // Stamp a span with that real attestation and verify recorded fields.
    let item = item();
    let mut span = spiral_core::runner::agent_exit_span(
        &item,
        0,
        "model",
        0,
        0.1,
        None,
        None,
        None,
        None,
        None,
        "2027-01-02T00:00:00Z",
        VERSION,
    );
    stamp_span_attestation(&mut span, &att1);
    assert_eq!(span.factory, VERSION);
    assert_eq!(attr(&span, "permission_mode"), &json!("full-access"));
    assert_eq!(
        attr(&span, "grant_id").as_str(),
        Some(grant.grant_id.as_str())
    );
    assert_eq!(
        attr(&span, "relay_tag").as_str(),
        Some(att1.relay_tag.as_str())
    );

    // 2. Supervised live run on REAL processes: mode switch kills pid A
    // and spawns pid B with the new overlay; restricted run scrubs ambient
    // full-access env so nothing leaks.
    std::env::remove_var("SPIRAL_TEST_ENV_DUMP");
    let live_dir = dir.join("live");
    std::fs::create_dir_all(&live_dir).unwrap();
    let mut spawn_index = 0usize;
    let mut spawner = |mode: PermissionMode,
                       env: &[(String, String)],
                       _args: &[String]|
     -> Result<Box<dyn AgentChild>, AgentError> {
        spawn_index += 1;
        let out = live_dir.join(format!("env-{spawn_index}.txt"));
        let script = format!("/usr/bin/env > '{}'\nexec sleep 30\n", out.display());
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(script);
        apply_grant_to_command(&mut cmd, None);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().map_err(|e| AgentError::Spawn(e.to_string()))?;
        let _ = mode;
        Ok(Box::new(StdAgentChild(child)))
    };
    let mut session =
        LiveAgentSession::start(88, VERSION, Mode::On, None, &[], &[], &[], &mut spawner)
            .expect("live full-access launch");
    let p1 = session.current().unwrap().child.pid();
    let relay1 = session.current().unwrap().relay.clone();
    let actual1 = wait_for_env_file(&live_dir.join("env-1.txt"));
    let kept1 = LiveAgentSession::verify_kept(Some(&relay1), &actual1);
    assert!(
        kept1.escalated && kept1.verified,
        "live child verified by handshake"
    );

    let switch = session
        .switch_mode(PermissionMode::Ask, &[], &[], &mut spawner)
        .expect("switch to Ask restarts");
    let ModeSwitchOutcome::Restarted {
        old_pid, new_pid, ..
    } = switch
    else {
        panic!("env switch on live process must restart, got {switch:?}");
    };
    assert_eq!(old_pid, p1);
    assert_ne!(old_pid, new_pid, "mode switch produced a new OS process");
    let p2 = session.current().unwrap().child.pid();
    assert_eq!(p2, new_pid);
    let relay2 = session.current().unwrap().relay.clone();
    let actual2 = wait_for_env_file(&live_dir.join("env-2.txt"));
    assert_eq!(lookup_env_ci(&actual2, GRANT_ENV_MODE), None);
    assert_eq!(lookup_env_ci(&actual2, GRANT_ENV_TOKEN), None);
    assert_eq!(lookup_env_ci(&actual2, GRANT_ENV_FULL_ACCESS), None);
    assert!(!LiveAgentSession::verify_kept(Some(&relay2), &actual2).escalated);
    assert!(!LiveAgentSession::verify_kept(Some(&relay1), &actual2).escalated);

    drop(session); // Drop terminates the remaining live child.
    std::fs::remove_dir_all(&dir).ok();
}
