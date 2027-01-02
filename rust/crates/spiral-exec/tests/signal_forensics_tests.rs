//! Issue #145 - the runner's signal forensics: how each attempt ended is
//! captured in the outcome (the terminating signal, and whether the
//! runner itself ended the attempt or something external did) and rides
//! the `agent_exit` span for the trace store.

use spiral_core::runner::agent_exit_span;
use spiral_core::span::{span_id, ItemRef, Stage};
use spiral_exec::agent::{AgentRunner, BuilderContext, OpenCodeRunner, StepTuning};
use std::path::PathBuf;

/// The per-file env lock: the three spawners share one process env, and
/// cargo may run them in parallel threads - every env mutation here goes
/// through this lock so two fixtures cannot race `SPIRAL_HOME`.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const ITEM: &str = "masoudghanbarii/spiral#145";
const VERSION: &str = "v2026.12.42-fake";

/// A fake builder binary: `script` becomes an executable shell script at
/// `path`. The fixture pins `SPIRAL_HOME` for the scope so the builder
/// transcripts land inside it - never the operator's real store.
///
/// Returns the scope object: dropping it restores the prior env and
/// removes the home.
struct PathGuard {
    home: PathBuf,
    prior: String,
    // Holding the TempDir keeps the directory alive until the fixture's
    // own Drop runs (tempfile removes it when its guard drops).
    _temp: tempfile::TempDir,
}
impl PathGuard {
    fn new() -> PathGuard {
        let prior = std::env::var("SPIRAL_HOME").unwrap_or_else(|_| "__unset__".into());
        let temp = tempfile::tempdir().expect("fixture tempdir");
        let home = temp.path().to_path_buf();
        std::env::set_var("SPIRAL_HOME", &home);
        std::fs::create_dir_all(home.join("runs")).ok();
        PathGuard {
            home,
            prior,
            _temp: temp,
        }
    }
}
impl Drop for PathGuard {
    fn drop(&mut self) {
        if self.prior == "__unset__" {
            std::env::remove_var("SPIRAL_HOME");
        } else {
            std::env::set_var("SPIRAL_HOME", &self.prior);
        }
    }
}

fn runner_with_script(home: &std::path::Path, script: &str) -> OpenCodeRunner {
    let bin = home.join("fake-opencode");
    std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).ok();
    }
    // Point the runner at the fake through the same `opencode_path`
    // indirection production uses (issue #29).
    std::fs::write(
        home.join("local.toml"),
        format!("opencode_path = \"{}\"\n", bin.display()),
    )
    .expect("local.toml writes");
    OpenCodeRunner::from_home(home)
}

/// One builder call with a standard fake context.
fn call(runner: &OpenCodeRunner, timeout_s: u64) -> spiral_exec::agent::AgentExit {
    call_tuned(runner, timeout_s, None, None)
}

/// One tuned builder call: the standard context, with the invocation's
/// resolved effort and advisor named up front (issue #213) so a test
/// states the parameters it proves.
fn call_tuned(
    runner: &OpenCodeRunner,
    timeout_s: u64,
    effort: Option<&str>,
    advisor: Option<&str>,
) -> spiral_exec::agent::AgentExit {
    runner.set_builder_context(BuilderContext {
        mock_keychain_rule: false,
        identity_committer: None,
        run: 1,
        repo: "masoudghanbarii/spiral".into(),
        issue: 145,
        event: "issues".into(),
        action: "opened".into(),
        log: "signal-fake.log".into(),
        marker: "<!-- x -->".into(),
        issue_url: Some("https://github.com/masoudghanbarii/spiral/issues/145".into()),
        labels: vec![],
        context_file: Some(String::new()),
        attribution: None,
        command_deadline_seconds: 300,
        stop: None,
        resume_session: None,
        process_record: None,
        ..Default::default()
    });
    runner
        .run_build(
            std::path::Path::new("/"),
            "wt",
            "fake-model",
            "the prompt",
            timeout_s,
            StepTuning { effort, advisor },
        )
        .expect("the fake spawns")
}

/// An external SIGKILL to the child: the outcome records signal 9 and
/// marks the termination `external` - the runner did not send it. The
/// exit code stays `-1` (a signal status carries no code), exactly as
/// before.
#[test]
fn an_external_kill_is_captured_with_its_signal() {
    let _scope = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = PathGuard::new();
    let runner = runner_with_script(&home.home, "kill -9 $$");
    let exit = call(&runner, 30);
    assert_eq!(exit.terminator.as_deref(), Some("external"));
    assert_eq!(exit.terminating_signal, Some(9));
    assert_eq!(exit.code, -1);
}

/// The runner's own timeout kill: code 124 and the termination marked as
/// the runner's - the run ended because the limit closed in, not because
/// something outside sent a signal.
#[test]
fn the_timeout_kill_is_marked_as_the_runner_terminating() {
    let _scope = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = PathGuard::new();
    let runner = runner_with_script(&home.home, "sleep 60");
    let exit = call(&runner, 1);
    assert_eq!(exit.code, 124);
    assert_eq!(exit.terminator.as_deref(), Some("runner"));
    // The TERM stage lands SIGTERM on the sleeping shell; the KILL stage
    // is the follow-up (only reported if the TERM stage did not take).
    assert_eq!(exit.terminating_signal, Some(15));
}

/// A normal exit: no signal, no terminator - the fields stay absent so
/// the span contract keeps its daemon omission convention.
#[test]
fn a_normal_exit_carries_no_signal_forensics() {
    let _scope = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = PathGuard::new();
    let toml_text = std::fs::read_to_string(home.home.join("local.toml")).unwrap_or_default();
    eprintln!("TESTTOML: {:?}", toml_text);
    let runner = runner_with_script(&home.home, "exit 0");
    let exit = call(&runner, 30);
    assert_eq!(exit.code, 0);
    assert_eq!(exit.terminating_signal, None);
    assert_eq!(exit.terminator, None);
}

/// The forensics ride the `agent_exit` span for the trace store: present
/// when captured, absent when not (the daemon's omission convention).
#[test]
fn the_span_carries_the_signal_forensics() {
    let item = ITEM.parse::<ItemRef>().expect("owner/repo#issue");
    let captured = agent_exit_span(
        &item,
        0,
        "fake",
        -1,
        12.0,
        None,
        None,
        None,
        Some(9),
        Some("external"),
        "2026-12-10T21:00:00Z",
        VERSION,
    );
    assert_eq!(
        captured
            .attrs
            .get("terminating_signal")
            .and_then(|v| v.as_i64()),
        Some(9)
    );
    assert_eq!(
        captured.attrs.get("terminator").and_then(|v| v.as_str()),
        Some("external")
    );
    assert_eq!(captured.kind, "agent_exit");
    let plain = agent_exit_span(
        &item,
        0,
        "fake",
        0,
        12.0,
        None,
        None,
        None,
        None,
        None,
        "2026-12-10T21:00:00Z",
        VERSION,
    );
    assert!(plain.attrs.get("terminating_signal").is_none());
    assert!(plain.attrs.get("terminator").is_none());
    let spanned = span_id("daemon", "test");
    assert_eq!(spanned.len(), 16, "the span id helper stays the contract's");
    let _ = Stage::Run;
}

/// Issue #213: the resolved step tuning rides the builder's explicit
/// invocation parameters - the `-m` selector names the effort level,
/// the prompt carries the advisor directive - and appears nowhere in
/// the child's environment nor in the run's private-home settings
/// file. The run log's header line records the resolved pair.
#[test]
fn the_invocation_params_ride_the_builder_argv_not_the_env_or_settings() {
    let _scope = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = PathGuard::new();
    let argv_dump = home.home.join("argv-dump");
    let env_dump = home.home.join("env-dump");
    let runner = runner_with_script(
        &home.home,
        &format!(
            "printf '%s\\n' \"$@\" > \"{}\"\nenv > \"{}\"\nexit 0",
            argv_dump.display(),
            env_dump.display(),
        ),
    );
    let exit = call_tuned(&runner, 30, Some("high"), Some("advisor/second"));
    assert_eq!(exit.code, 0, "the capture script exits cleanly");

    // The invocation line: the effort level rides the `-m` selector as
    // the documented `provider/model#variant` suffix.
    let argv = std::fs::read_to_string(&argv_dump).expect("argv dump");
    let lines: Vec<&str> = argv.lines().collect();
    let m = lines
        .iter()
        .position(|a| *a == "-m")
        .expect("a -m selector on the invocation line");
    assert_eq!(
        lines[m + 1],
        "fake-model#high",
        "the effort rides the model selector, not anything else"
    );
    // The advisor rides the invocation's last argument (the prompt) as
    // the explicit directive the runner spells.
    assert!(
        argv.contains(
            "Advisor model (the pipeline definition named it \
             for this step): `advisor/second`."
        ),
        "the advisor directive rides the invocation, got {argv:?}"
    );

    // Nothing rode the environment.
    let env = std::fs::read_to_string(&env_dump).expect("env dump");
    let env_shaped: Vec<&str> = env
        .lines()
        .filter(|line| {
            let upper = line.to_uppercase();
            upper.contains("EFFORT") || upper.contains("ADVISOR")
        })
        .collect();
    assert!(
        env_shaped.is_empty(),
        "no env var carries the tuning, got {env_shaped:?}"
    );
    assert!(
        !env.contains("fake-model#high"),
        "the env never carries the model suffix"
    );
    assert!(
        !env.contains("advisor/second"),
        "the env never carries the advisor id"
    );

    // Nor the run's private settings file: the ephemeral home keeps
    // only the opencode_path indirection (issue #29).
    let settings = std::fs::read_to_string(home.home.join("local.toml")).expect("local.toml");
    assert!(
        !settings.contains("effort") && !settings.contains("advisor"),
        "the tuning never lands in the settings file, got {settings:?}"
    );

    // The run log's header line records the resolved pair for forensics.
    let log_path = home.home.join("runs").join("signal-fake.log");
    let log = std::fs::read_to_string(&log_path).expect("the run log");
    assert!(
        log.contains(
            "# run 1 repo masoudghanbarii/spiral issue #145 event issues \
                      action opened model fake-model effort high advisor advisor/second"
        ),
        "the header records the resolved pair, got {log:?}"
    );
}

/// Issue #213, explicit-parameters acceptance: the resolved effort rides
/// the invocation as the `-m` variant suffix and the advisor as an
/// explicit prompt directive the same command line carries - never env
/// vars, and never a settings file in the run's private (ephemeral)
/// home. The fake builder dumps its argv and its environment, so the
/// test reads the invocation exactly as the harness received it.
#[test]
fn the_invocation_params_ride_the_builder_argv_never_the_env_or_settings() {
    let _scope = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = PathGuard::new();
    let argv_dump = home.home.join("fake-argv");
    let env_dump = home.home.join("fake-env");
    let runner = runner_with_script(
        &home.home,
        &format!(
            "printf '%s\\n' \"$@\" > \"{}\"\nenv > \"{}\"\nexit 0",
            argv_dump.display(),
            env_dump.display()
        ),
    );
    let exit = call_tuned(&runner, 30, Some("high"), Some("advisor/second"));
    assert_eq!(exit.code, 0);

    // The invocation line: the effort level rides `-m` as the model's
    // variant suffix, the advisor as the prompt directive.
    let argv = std::fs::read_to_string(&argv_dump).expect("the fake dumped its argv");
    assert!(
        argv.contains("-m\nfake-model#high"),
        "the effort rides the -m variant suffix: {argv}"
    );
    assert!(
        argv.contains("Advisor model (the pipeline definition")
            && argv.contains("`advisor/second`"),
        "the advisor rides the prompt as an explicit directive: {argv}"
    );
    assert!(
        argv.ends_with("change of direction.\n"),
        "the prompt stays the invocation's last argument: {argv}"
    );

    // No env var carries either value or a dedicated knob.
    let env = std::fs::read_to_string(&env_dump).expect("the fake dumped its environment");
    assert!(!env.contains("EFFORT="), "no effort env var: {env}");
    assert!(!env.contains("ADVISOR="), "no advisor env var: {env}");
    assert!(
        !env.contains("#high"),
        "the level rides argv, not env: {env}"
    );
    assert!(
        !env.contains("advisor/second"),
        "the advisor id rides argv, not env: {env}"
    );

    // The run log names the resolved pair in its header (the
    // dashboard's provenance), and the run's own home keeps no settings
    // record of either value - the pipeline definition is the only home
    // the settings have.
    let run_log = std::fs::read_to_string(home.home.join("runs").join("signal-fake.log"))
        .expect("the run log");
    assert!(
        run_log.contains("model fake-model effort high advisor advisor/second"),
        "the run-log header names the resolved pair: {run_log}"
    );
    let settings = std::fs::read_to_string(home.home.join("local.toml"))
        .expect("the ephemeral home's settings");
    assert!(
        !settings.contains("advisor") && !settings.contains("effort") && !settings.contains("high"),
        "no tuning reaches the settings file: {settings}"
    );
}

/// A builder that ends on its own takes the children it left in its
/// process group with it, one that ignores TERM included (issue #5156).
#[cfg(unix)]
#[test]
fn a_finished_run_leaves_no_child_in_its_group() {
    let _scope = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = PathGuard::new();
    let pids = home.home.join("pids");
    let script = format!(
        "sleep 60 >/dev/null 2>&1 &\necho $! >>'{0}'\n\
         (trap '' TERM; exec sleep 60) >/dev/null 2>&1 &\necho $! >>'{0}'",
        pids.display()
    );
    let runner = runner_with_script(&home.home, &script);
    let exit = call(&runner, 30);
    assert_eq!((exit.code, exit.terminator), (0, None));
    let pids = std::fs::read_to_string(pids).unwrap_or_default();
    assert_eq!(pids.lines().count(), 2, "{pids}");
    for pid in pids.lines() {
        // A killed orphan may wait a moment for init to reap it.
        let gone = (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let stat = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid])
                .output();
            stat.is_ok_and(|out| {
                let stat = String::from_utf8_lossy(&out.stdout);
                stat.trim().is_empty() || stat.trim().starts_with('Z')
            })
        });
        assert!(gone, "child {pid} survived");
    }
}
