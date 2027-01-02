//! Issue #145 — the runner's signal forensics: how each attempt ended is
//! captured in the outcome (the terminating signal, and whether the
//! runner itself ended the attempt or something external did) and rides
//! the `agent_exit` span for the trace store.

use spiral_core::runner::agent_exit_span;
use spiral_core::span::{span_id, ItemRef, Stage};
use spiral_exec::agent::{AgentRunner, BuilderContext, OpenCodeRunner};
use std::path::PathBuf;

/// The per-file env lock: the three spawners share one process env, and
/// cargo may run them in parallel threads — every env mutation here goes
/// through this lock so two fixtures cannot race `SPIRAL_HOME`.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const ITEM: &str = "masoudghanbarii/spiral#145";
const VERSION: &str = "v2026.12.42-fake";

/// A fake builder binary: `script` becomes an executable shell script at
/// `path`. The fixture pins `SPIRAL_HOME` for the scope so the builder
/// transcripts land inside it — never the operator's real store.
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
    runner.set_builder_context(BuilderContext {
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
        ..Default::default()
    });
    runner
        .run_build(
            std::path::Path::new("/"),
            "wt",
            "fake-model",
            "the prompt",
            timeout_s,
        )
        .expect("the fake spawns")
}

/// An external SIGKILL to the child: the outcome records signal 9 and
/// marks the termination `external` — the runner did not send it. The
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
/// the runner's — the run ended because the limit closed in, not because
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

/// A normal exit: no signal, no terminator — the fields stay absent so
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
        "2026-12-10T21:00:00Z",
        VERSION,
    );
    assert!(plain.attrs.get("terminating_signal").is_none());
    assert!(plain.attrs.get("terminator").is_none());
    let spanned = span_id("daemon", "test");
    assert_eq!(spanned.len(), 16, "the span id helper stays the contract's");
    let _ = Stage::Run;
}
