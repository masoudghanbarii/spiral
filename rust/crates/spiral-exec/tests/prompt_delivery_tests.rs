//! Process-level regression tests for every pitfall of the custom CLI
//! prompt delivery gate (issue #6119). Tests spawn real local shell
//! scripts (`/bin/sh`) in isolated temp directories and persist real
//! `TraceStore` spans and `PromptHoldingStore` files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use spiral_core::factory::Mode;
use spiral_core::harness::{Agent, May, Program};
use spiral_core::prompt_delivery::{
    HoldingStore, PromptGate, PromptState, RestoreReason, PROMPT_DELIVERED, PROMPT_HELD,
    PROMPT_RESTORED,
};
use spiral_core::span::ItemRef;
use spiral_core::state;
use spiral_exec::prompt_delivery::{
    launch_custom_confirmed, liveness_confirmed, run_gated, scoped_marks_for_root, CustomLaunch,
    GateTiming, LaunchOutcome, RunGateContext, ShellFinishMark,
};
use spiral_store::prompt_delivery::PromptHoldingStore;
use spiral_store::trace::TraceStore;
use tempfile::TempDir;

const FACTORY: &str = "0123456789ab";

fn item(issue: u64) -> ItemRef {
    ItemRef {
        owner: "masoudghanbarii".into(),
        repo: "spiral".into(),
        issue,
    }
}

fn custom_agent(argv: &[&str]) -> Agent {
    Agent {
        program: Program::Custom,
        command: argv.iter().map(|s| s.to_string()).collect(),
        read_only: true,
        ..Agent::of(Program::Custom)
    }
}

fn script_agent(dir: &Path, name: &str, body: &str) -> std::io::Result<(Agent, PathBuf)> {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    }
    let text = path.to_string_lossy().into_owned();
    Ok((custom_agent(&[text.as_str()]), path))
}

fn fast_timing() -> GateTiming {
    GateTiming {
        startup_window: Duration::from_millis(500),
        poll_interval: Duration::from_millis(10),
    }
}

fn spec<'a>(
    item: &'a ItemRef,
    attempt: u64,
    agent: &'a Agent,
    dir: &'a Path,
    note: &'a str,
) -> CustomLaunch<'a> {
    CustomLaunch {
        item,
        attempt,
        agent,
        may: May::Write,
        dir,
        note,
        session: None,
        key: None,
        mcp: None,
        run: Some(11),
        factory_version: FACTORY,
    }
}

fn span_kinds(trace: &TraceStore, item: &ItemRef) -> Vec<String> {
    trace
        .read_item(item)
        .spans
        .into_iter()
        .map(|span| span.kind)
        .collect()
}

/// Pitfall 1: delivery is never reported before process start / observed
/// liveness past the startup window.
#[test]
fn delivery_not_reported_before_process_start() -> Result<(), Box<dyn std::error::Error>> {
    assert!(liveness_confirmed(true, true, &[], 10));
    assert!(
        !liveness_confirmed(false, true, &[], 10),
        "dead process never confirms"
    );
    assert!(
        !liveness_confirmed(true, false, &[], 10),
        "alive but inside window not yet"
    );
    assert!(!liveness_confirmed(false, false, &[], 10));

    let tmp = TempDir::new()?;
    let trace = TraceStore::open(tmp.path())?;
    let holding = PromptHoldingStore::open(tmp.path())?;
    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;
    let (agent, _path) = script_agent(&work, "reader.sh", "cat > note.txt\necho got-it")?;
    let who = item(6119);
    let note = "IMPORTANT REVIEW NOTE — keep this until confirmed alive";
    let spec = spec(&who, 1, &agent, &work, note);
    let timing = GateTiming {
        startup_window: Duration::from_millis(900),
        poll_interval: Duration::from_millis(10),
    };

    let mut gate = PromptGate::new(Mode::On, HoldingStore::default());
    std::thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
        let worker = scope.spawn(|| -> std::io::Result<_> {
            launch_custom_confirmed(&spec, &mut gate, &holding, Some(&trace), &[], timing)
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while holding.load()?.held(&who, 1).is_none() {
            assert!(Instant::now() < deadline, "holding store never persisted");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        let on_disk = holding.load()?;
        let held = on_disk
            .held(&who, 1)
            .ok_or("still held during startup window")?;
        assert_eq!(held.state, PromptState::Pending);
        assert_eq!(held.note, note);
        let kinds = span_kinds(&trace, &who);
        assert!(kinds.contains(&PROMPT_HELD.to_string()));
        assert!(
            !kinds.contains(&PROMPT_DELIVERED.to_string()),
            "premature delivered span: {kinds:?}"
        );
        assert!(
            fs::read_to_string(work.join("note.txt"))
                .unwrap_or_default()
                .is_empty(),
            "note text must not be released to stdin before liveness confirmation"
        );

        let joined = worker
            .join()
            .map_err(|_| std::io::Error::other("worker thread panicked"))?;
        let mut result = joined?;
        let child_pid = result
            .child
            .as_ref()
            .map(|child| child.pid())
            .ok_or("delivered launch keeps child handle")?;
        assert_eq!(result.outcome, LaunchOutcome::Delivered { pid: child_pid });
        assert_eq!(
            span_kinds(&trace, &who),
            vec![PROMPT_HELD, PROMPT_DELIVERED]
        );

        let mut child = result.child.take().ok_or("child handle present")?;
        let end = Instant::now() + Duration::from_secs(3);
        while child.is_alive() {
            assert!(Instant::now() < end, "reader agent did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fs::read_to_string(work.join("note.txt"))?, note);
        drop(child);
        let live_after = holding.load()?;
        assert!(
            live_after.held(&who, 1).is_none(),
            "removed from holding area after delivery"
        );
        let record = live_after.record(&who, 1).ok_or("receipt present")?;
        assert_eq!(record.state, PromptState::Delivered);
        let folded = state::fold(&trace.read_item(&who).spans);
        assert_eq!(
            folded.prompt_delivery.as_ref().map(|pv| pv.state),
            Some(PromptState::Delivered)
        );
        Ok(())
    })?;
    Ok(())
}

/// Pitfall 2a: fast exit (including fast exit 0!) restores with `early_exit`.
#[test]
fn early_exit_restores_with_reason_even_when_exit_code_is_zero(
) -> Result<(), Box<dyn std::error::Error>> {
    for (script, expected_code) in [("exit 0", 0i64), ("exit 7", 7i64)] {
        let tmp = TempDir::new()?;
        let trace = TraceStore::open(tmp.path())?;
        let holding = PromptHoldingStore::open(tmp.path())?;
        let (agent, _) = script_agent(tmp.path(), "fast.sh", script)?;
        let who = item(6119);
        let note = "my only copy of the review note";
        let mut gate = PromptGate::new(Mode::On, HoldingStore::default());

        let result = launch_custom_confirmed(
            &spec(&who, 1, &agent, tmp.path(), note),
            &mut gate,
            &holding,
            Some(&trace),
            &[],
            fast_timing(),
        )?;

        assert!(
            matches!(
                result.outcome,
                LaunchOutcome::Restored {
                    reason: RestoreReason::EarlyExit,
                    exit_code: Some(code),
                    ..
                } if code == expected_code
            ),
            "unexpected outcome for {script}: {:?}",
            result.outcome
        );
        assert!(result.child.is_none());
        let on_disk = holding.load()?;
        let held = on_disk
            .held(&who, 1)
            .ok_or("note restored to holding store")?;
        assert_eq!(held.state, PromptState::Restored);
        assert_eq!(held.reason, Some(RestoreReason::EarlyExit));
        assert_eq!(held.note, note);
        assert!(held.attempt_failed);
        assert_eq!(span_kinds(&trace, &who), vec![PROMPT_HELD, PROMPT_RESTORED]);
        let spans = trace.read_item(&who).spans;
        assert_eq!(spans[1].attrs["reason"], "early_exit");
        assert_eq!(spans[1].attrs["exit_code"], expected_code);
        let folded = state::fold(&spans);
        let pv = folded.prompt_delivery.ok_or("expected value")?;
        assert_eq!(pv.state, PromptState::Restored);
        assert_eq!(pv.reason, Some(RestoreReason::EarlyExit));
    }
    Ok(())
}

/// Pitfall 2b: missing binary restores with `missing_binary`.
#[test]
fn missing_binary_restores_with_reason() -> Result<(), Box<dyn std::error::Error>> {
    for argv in [
        vec!["/nonexistent-6119-dir/missing-agent-binary"],
        vec!["missing-agent-binary-6119-not-on-path"],
    ] {
        let tmp = TempDir::new()?;
        let trace = TraceStore::open(tmp.path())?;
        let holding = PromptHoldingStore::open(tmp.path())?;
        let agent = custom_agent(&argv);
        let who = item(6119);
        let mut gate = PromptGate::new(Mode::On, HoldingStore::default());

        let result = launch_custom_confirmed(
            &spec(&who, 1, &agent, tmp.path(), "keep me"),
            &mut gate,
            &holding,
            Some(&trace),
            &[],
            fast_timing(),
        )?;

        assert!(
            matches!(
                result.outcome,
                LaunchOutcome::Restored {
                    reason: RestoreReason::MissingBinary,
                    exit_code: None,
                    ..
                }
            ),
            "unexpected outcome: {:?}",
            result.outcome
        );
        let on_disk = holding.load()?;
        assert_eq!(
            on_disk.held(&who, 1).ok_or("expected value")?.reason,
            Some(RestoreReason::MissingBinary)
        );
        assert_eq!(
            on_disk.held(&who, 1).ok_or("expected value")?.note,
            "keep me"
        );
        let spans = trace.read_item(&who).spans;
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[1].attrs["reason"], "missing_binary");
        let folded = state::fold(&spans);
        assert_eq!(
            folded.prompt_delivery.ok_or("expected value")?.reason,
            Some(RestoreReason::MissingBinary)
        );
    }
    Ok(())
}

/// Pitfall 2c: bad configuration restores with `bad_config`, both before
/// spawn (empty command) and on config-error early exit.
#[test]
fn bad_config_restores_with_reason_distinct_from_early_exit(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let trace = TraceStore::open(tmp.path())?;
    let holding = PromptHoldingStore::open(tmp.path())?;
    let who = item(6119);

    // Empty command configuration: rejected before any process starts.
    let empty = custom_agent(&[]);
    let mut gate = PromptGate::new(Mode::On, HoldingStore::default());
    let r1 = launch_custom_confirmed(
        &spec(&who, 1, &empty, tmp.path(), "note one"),
        &mut gate,
        &holding,
        Some(&trace),
        &[],
        fast_timing(),
    )?;
    assert!(matches!(
        r1.outcome,
        LaunchOutcome::Restored {
            reason: RestoreReason::BadConfig,
            exit_code: None,
            ..
        }
    ));

    // Config error text on stderr from a failing binary.
    let (agent, _) = script_agent(
        tmp.path(),
        "badcfg.sh",
        "echo 'fatal: invalid configuration in agents.toml' >&2\nexit 2",
    )?;
    let r2 = launch_custom_confirmed(
        &spec(&who, 2, &agent, tmp.path(), "note two"),
        &mut gate,
        &holding,
        Some(&trace),
        &[],
        fast_timing(),
    )?;
    assert!(matches!(
        r2.outcome,
        LaunchOutcome::Restored {
            reason: RestoreReason::BadConfig,
            exit_code: Some(2),
            ..
        }
    ));

    let on_disk = holding.load()?;
    assert_eq!(
        on_disk.held(&who, 1).ok_or("expected value")?.reason,
        Some(RestoreReason::BadConfig)
    );
    assert_eq!(
        on_disk.held(&who, 2).ok_or("expected value")?.reason,
        Some(RestoreReason::BadConfig)
    );
    assert_ne!(
        RestoreReason::BadConfig.as_str(),
        RestoreReason::EarlyExit.as_str()
    );
    let folded = state::fold(&trace.read_item(&who).spans);
    let pv2 = folded.prompt_delivery.ok_or("expected value")?;
    assert_eq!(pv2.attempt, 2);
    assert_eq!(pv2.reason, Some(RestoreReason::BadConfig));
    Ok(())
}

/// Pitfall 2d: sign-in failure restores with `sign_in_failure`.
#[test]
fn sign_in_failure_restores_with_reason() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let trace = TraceStore::open(tmp.path())?;
    let holding = PromptHoldingStore::open(tmp.path())?;
    let (agent, _) = script_agent(
        tmp.path(),
        "auth.sh",
        "echo 'Error: not logged in. Please sign in before running.' >&2\nexit 1",
    )?;
    let who = item(6119);
    let mut gate = PromptGate::new(Mode::On, HoldingStore::default());

    let result = launch_custom_confirmed(
        &spec(&who, 1, &agent, tmp.path(), "operator prompt"),
        &mut gate,
        &holding,
        Some(&trace),
        &[],
        fast_timing(),
    )?;

    assert!(matches!(
        result.outcome,
        LaunchOutcome::Restored { reason: RestoreReason::SignInFailure, exit_code: Some(1), ref stderr }
            if stderr.contains("not logged in")
    ));
    let on_disk = holding.load()?;
    let held = on_disk.held(&who, 1).ok_or("expected value")?;
    assert_eq!(held.reason, Some(RestoreReason::SignInFailure));
    assert_eq!(held.note, "operator prompt");
    let spans = trace.read_item(&who).spans;
    assert_eq!(spans[1].attrs["reason"], "sign_in_failure");
    assert_eq!(
        state::fold(&spans)
            .prompt_delivery
            .ok_or("expected value")?
            .reason,
        Some(RestoreReason::SignInFailure)
    );
    Ok(())
}

/// Pitfall 3: self-deleting launch script still yields exit status and
/// captured stderr before anything is cleaned up.
#[cfg(unix)]
#[test]
fn self_deleting_script_still_captures_exit_status_and_stderr(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let trace = TraceStore::open(tmp.path())?;
    let holding = PromptHoldingStore::open(tmp.path())?;
    let (agent, script_path) = script_agent(
        tmp.path(),
        "self-delete.sh",
        "rm -f \"$0\"\necho 'self-deleted stderr sentinel 6119' >&2\nexit 42",
    )?;
    assert!(script_path.exists());
    let who = item(6119);
    let mut gate = PromptGate::new(Mode::On, HoldingStore::default());

    let result = launch_custom_confirmed(
        &spec(&who, 1, &agent, tmp.path(), "survive self-delete"),
        &mut gate,
        &holding,
        Some(&trace),
        &[],
        fast_timing(),
    )?;

    assert!(!script_path.exists(), "script actually deleted itself");
    assert!(matches!(
        result.outcome,
        LaunchOutcome::Restored { reason: RestoreReason::EarlyExit, exit_code: Some(42), ref stderr }
            if stderr.contains("self-deleted stderr sentinel 6119")
    ));
    let spans = trace.read_item(&who).spans;
    assert_eq!(spans[1].kind, PROMPT_RESTORED);
    assert_eq!(spans[1].attrs["exit_code"], 42);
    assert!(spans[1].attrs["detail"]
        .as_str()
        .ok_or("expected value")?
        .contains("self-deleted stderr sentinel 6119"));
    assert_eq!(
        holding.load()?.held(&who, 1).ok_or("expected value")?.note,
        "survive self-delete"
    );
    Ok(())
}

/// Pitfall 4: a finish mark arriving before attach never counts as
/// confirmation.
#[test]
fn finish_mark_before_attach_does_not_confirm() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let trace = TraceStore::open(tmp.path())?;
    let holding = PromptHoldingStore::open(tmp.path())?;
    let (agent, _) = script_agent(tmp.path(), "fastfail.sh", "exit 9")?;
    let who = item(6119);
    let mut gate = PromptGate::new(Mode::On, HoldingStore::default());
    let marks = [
        ShellFinishMark {
            process_id: 0,
            attach_complete: false,
        },
        ShellFinishMark {
            process_id: std::process::id(),
            attach_complete: false,
        },
    ];

    let result = launch_custom_confirmed(
        &spec(&who, 1, &agent, tmp.path(), "hold despite early mark"),
        &mut gate,
        &holding,
        Some(&trace),
        &marks,
        fast_timing(),
    )?;

    assert!(matches!(
        result.outcome,
        LaunchOutcome::Restored {
            reason: RestoreReason::EarlyExit,
            exit_code: Some(9),
            ..
        }
    ));
    assert!(!result.spans.iter().any(|s| s.kind == PROMPT_DELIVERED));
    assert!(!span_kinds(&trace, &who).contains(&PROMPT_DELIVERED.to_string()));
    assert_eq!(
        holding.load()?.held(&who, 1).ok_or("expected value")?.state,
        PromptState::Restored
    );
    Ok(())
}

/// Pitfall 5: a finish mark leaked from a nested shell never confirms the
/// root launch; marks are scoped to the root PID and never decide alone.
#[test]
fn nested_shell_finish_mark_does_not_confirm() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let trace = TraceStore::open(tmp.path())?;
    let holding = PromptHoldingStore::open(tmp.path())?;

    // A live separate process standing in for an inner shell PID.
    let mut inner = Command::new("sleep").arg("5").spawn()?;
    let inner_pid = inner.id();

    // Root script starts an inner shell in its group and exits fast.
    let (agent, _) = script_agent(
        tmp.path(),
        "nested.sh",
        "( sleep 0.2 & ) \necho 'root shell died' >&2\nexit 4",
    )?;
    let who = item(6119);
    let mut gate = PromptGate::new(Mode::On, HoldingStore::default());
    let marks = [ShellFinishMark {
        process_id: inner_pid,
        attach_complete: true,
    }];

    let result = launch_custom_confirmed(
        &spec(&who, 1, &agent, tmp.path(), "root prompt"),
        &mut gate,
        &holding,
        Some(&trace),
        &marks,
        fast_timing(),
    )?;

    let _ = inner.kill();
    let _ = inner.wait();

    assert!(matches!(
        result.outcome,
        LaunchOutcome::Restored {
            reason: RestoreReason::EarlyExit,
            exit_code: Some(4),
            ..
        }
    ));
    assert!(result.spans.iter().all(|s| s.kind != PROMPT_DELIVERED));
    // Pure scoping: inner PID is never scoped to the root, and no mark
    // confirms when liveness is false — or for any PID at all.
    let root_pid = 987_654;
    assert!(scoped_marks_for_root(&marks, root_pid).is_empty());
    assert!(!liveness_confirmed(false, true, &marks, inner_pid));
    assert_eq!(
        holding.load()?.held(&who, 1).ok_or("expected value")?.state,
        PromptState::Restored
    );
    Ok(())
}

/// Pitfall 6: a restore never causes a duplicate send of the same note
/// while the first attempt might still be alive — dedupe by item+attempt.
#[test]
fn restore_never_causes_duplicate_send_for_same_item_and_attempt(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let trace = TraceStore::open(tmp.path())?;
    let holding = PromptHoldingStore::open(tmp.path())?;
    let (agent, _) = script_agent(
        tmp.path(),
        "count.sh",
        "printf 'ran\\n' >> count.log\nexit 5",
    )?;
    let count_path = tmp.path().join("count.log");
    let who = item(6119);
    let note = "send me at most once per attempt";
    let mut gate = PromptGate::new(Mode::On, HoldingStore::default());

    // Attempt 1 fails and restores.
    let first = launch_custom_confirmed(
        &spec(&who, 1, &agent, tmp.path(), note),
        &mut gate,
        &holding,
        Some(&trace),
        &[],
        fast_timing(),
    )?;
    assert!(matches!(first.outcome, LaunchOutcome::Restored { .. }));
    assert_eq!(fs::read_to_string(&count_path)?, "ran\n");
    let spans_after_first = trace.read_item(&who).spans.len();
    assert_eq!(spans_after_first, 2);

    // Retrying the same `(item, attempt)` after restore is suppressed
    // before spawning: script never runs again, no duplicate spans.
    for _ in 0..3 {
        let retry = launch_custom_confirmed(
            &spec(&who, 1, &agent, tmp.path(), note),
            &mut gate,
            &holding,
            Some(&trace),
            &[],
            fast_timing(),
        )?;
        assert_eq!(
            retry.outcome,
            LaunchOutcome::DuplicateSuppressed {
                state: PromptState::Restored
            }
        );
        assert!(retry.spans.is_empty());
        assert!(retry.child.is_none());
    }
    assert_eq!(fs::read_to_string(&count_path)?, "ran\n");
    assert_eq!(trace.read_item(&who).spans.len(), spans_after_first);
    assert_eq!(holding.load()?.held_notes().len(), 1);

    // A brand-new attempt number IS a distinct attempt and runs once.
    let next_attempt = holding.load()?.next_attempt(&who);
    assert_eq!(next_attempt, 2);
    let second = launch_custom_confirmed(
        &spec(&who, next_attempt, &agent, tmp.path(), note),
        &mut gate,
        &holding,
        Some(&trace),
        &[],
        fast_timing(),
    )?;
    assert!(matches!(second.outcome, LaunchOutcome::Restored { .. }));
    assert_eq!(fs::read_to_string(&count_path)?, "ran\nran\n");
    assert_eq!(holding.load()?.held_notes().len(), 2);
    Ok(())
}

/// Capability rollout: `shadow` records held/restored/delivered spans
/// without changing delivery or touching the live holding store; `off`
/// behaves exactly as legacy `harness::run`.
#[test]
fn shadow_and_off_modes_record_without_changing_delivery() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = TempDir::new()?;
    let trace = TraceStore::open(tmp.path())?;
    let holding = PromptHoldingStore::open(tmp.path())?;
    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;

    // Shadow with an early-exit sign-in failure: prompt still sent at once.
    let (agent, _) = script_agent(
        &work,
        "shadow-cat.sh",
        "cat > got.txt\necho 'not logged in: please sign in' >&2\nexit 1",
    )?;
    let who = item(6119);
    let note = "shadow note — delivered normally";
    let mut shadow_gate = PromptGate::new(Mode::Shadow, HoldingStore::default());

    let result = launch_custom_confirmed(
        &spec(&who, 1, &agent, &work, note),
        &mut shadow_gate,
        &holding,
        Some(&trace),
        &[],
        fast_timing(),
    )?;

    assert_eq!(
        result.outcome,
        LaunchOutcome::Shadow {
            note_sent_immediately: true,
            would_restore: Some(RestoreReason::SignInFailure),
        }
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while fs::read_to_string(work.join("got.txt")).unwrap_or_default() != note {
        assert!(
            Instant::now() < deadline,
            "shadow did not write prompt immediately"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        shadow_gate.live.records.is_empty(),
        "live store untouched in shadow"
    );
    assert!(
        !holding.path().exists(),
        "durable live holding file never written in shadow"
    );
    let shadow_rec = shadow_gate.shadow.record(&who, 1).ok_or("expected value")?;
    assert_eq!(shadow_rec.state, PromptState::Restored);
    assert_eq!(shadow_rec.reason, Some(RestoreReason::SignInFailure));
    let spans = trace.read_item(&who).spans;
    assert_eq!(spans.len(), 2);
    assert!(spans
        .iter()
        .all(|s| s.attrs["mode"] == "shadow" && s.attrs["shadow"] == true));
    let folded = state::fold(&spans);
    assert!(folded.prompt_delivery.is_none());
    assert_eq!(
        folded
            .prompt_delivery_shadow
            .ok_or("expected value")?
            .reason,
        Some(RestoreReason::SignInFailure)
    );

    // Off vs On on the SAME fast-exit stdin reader: Off delivers via legacy
    // `run_gated`, On restores with `early_exit` without losing the note.
    let fast_cat = custom_agent(&["/bin/sh", "-c", "exit 3"]);
    let off_prompt = "immediate prompt for off mode";
    let mut off_gate = PromptGate::new(Mode::Off, HoldingStore::default());
    let job_off = spiral_exec::harness::Job {
        agent: &fast_cat,
        may: May::Write,
        dir: &work,
        prompt: off_prompt,
        session: None,
        key: None,
        mcp: None,
        run_id: None,
        limit: Duration::from_secs(10),
        log: &mut Vec::new(),
        stop: &|| false,
    };
    let who_off = item(6330);
    let mut ctx_off = RunGateContext::new(&who_off, 50, FACTORY, &mut off_gate, &holding)
        .with_trace(&trace)
        .with_timing(fast_timing());
    let err_off = run_gated(job_off, &mut ctx_off).expect_err("legacy run reports non-zero exit");
    assert!(
        !err_off.contains("early_exit"),
        "off mode does not classify via gate: {err_off}"
    );
    assert!(off_gate.live.records.is_empty());
    assert!(
        span_kinds(&trace, &who_off).is_empty(),
        "off mode emits no gate spans"
    );

    let mut on_gate = PromptGate::new(Mode::On, HoldingStore::default());
    let who2 = item(6220);
    let job_on = spiral_exec::harness::Job {
        agent: &fast_cat,
        may: May::Write,
        dir: &work,
        prompt: off_prompt,
        session: None,
        key: None,
        mcp: None,
        run_id: None,
        limit: Duration::from_secs(10),
        log: &mut Vec::new(),
        stop: &|| false,
    };
    let mut ctx_on = RunGateContext::new(&who2, 1, FACTORY, &mut on_gate, &holding)
        .with_trace(&trace)
        .with_timing(fast_timing());
    let err_on = run_gated(job_on, &mut ctx_on).expect_err("fast exit fails in on mode");
    assert!(err_on.contains("early_exit"), "error: {err_on}");
    assert_eq!(
        holding.load()?.held(&who2, 1).ok_or("expected value")?.note,
        off_prompt,
        "note recovered from durable store after run_gated failure"
    );
    Ok(())
}

/// Final end-to-end verification: real custom launch commands write held,
/// delivered and restored spans into `TraceStore`, persist transitions in
/// the durable holding store and fold visibly per work item.
#[test]
fn end_to_end_real_custom_launch_trace_and_run_view() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("spiral-home");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;
    let trace = TraceStore::open(&home)?;
    let holding = PromptHoldingStore::open(&home)?;

    // Persisted live state reloaded from disk across separate handles.
    let mut gate = PromptGate::new(Mode::On, holding.load()?);

    // 1. A healthy custom agent that survives the window and reads stdin.
    let (good, _) = script_agent(
        &work,
        "good.sh",
        "cat > received.txt\nprintf 'done:%s\\n' ok",
    )?;
    let who_ok = item(7001);
    let note_ok = "Review note: make the retry budget explicit in factory.toml.";
    let res_ok = launch_custom_confirmed(
        &spec(&who_ok, 1, &good, &work, note_ok),
        &mut gate,
        &holding,
        Some(&trace),
        &[],
        fast_timing(),
    )?;
    assert!(matches!(res_ok.outcome, LaunchOutcome::Delivered { .. }));
    let mut child = res_ok.child.ok_or("expected value")?;
    let end = Instant::now() + Duration::from_secs(3);
    while child.is_alive() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read_to_string(work.join("received.txt"))?, note_ok);

    // 2. A failing custom agent restores with a distinct reason.
    let (bad, _) = script_agent(
        &work,
        "bad.sh",
        "echo 'authentication failed: bad token' >&2\nexit 3",
    )?;
    let who_bad = item(7002);
    let note_bad = "Review note that must survive a failed launch.";
    let res_bad = launch_custom_confirmed(
        &spec(&who_bad, 1, &bad, &work, note_bad),
        &mut gate,
        &holding,
        Some(&trace),
        &[],
        fast_timing(),
    )?;
    assert!(matches!(
        res_bad.outcome,
        LaunchOutcome::Restored {
            reason: RestoreReason::SignInFailure,
            exit_code: Some(3),
            ..
        }
    ));

    // Trace store and fold / run-view data match both items.
    let ok_spans = trace.read_item(&who_ok).spans;
    let bad_spans = trace.read_item(&who_bad).spans;
    assert_eq!(
        ok_spans.iter().map(|s| s.kind.as_str()).collect::<Vec<_>>(),
        vec![PROMPT_HELD, PROMPT_DELIVERED]
    );
    assert_eq!(
        bad_spans
            .iter()
            .map(|s| s.kind.as_str())
            .collect::<Vec<_>>(),
        vec![PROMPT_HELD, PROMPT_RESTORED]
    );

    let detail_ok = spiral_core::app::detail(&who_ok, &ok_spans);
    assert_eq!(
        detail_ok
            .view
            .prompt_delivery
            .ok_or("expected value")?
            .state,
        PromptState::Delivered
    );
    assert!(detail_ok.groups.iter().any(|g| g.run == Some(11)));

    let detail_bad = spiral_core::app::detail(&who_bad, &bad_spans);
    let pv_bad = detail_bad.view.prompt_delivery.ok_or("expected value")?;
    assert_eq!(pv_bad.state, PromptState::Restored);
    assert_eq!(pv_bad.reason, Some(RestoreReason::SignInFailure));
    assert!(detail_bad
        .view
        .preview
        .contains("prompt restored: sign_in_failure"));
    assert!(spiral_core::app::failure(&bad_spans[1]));

    let persisted = PromptHoldingStore::new(&home).load()?;
    assert!(persisted.held(&who_ok, 1).is_none());
    assert_eq!(
        persisted.held(&who_bad, 1).ok_or("expected value")?.note,
        note_bad
    );
    Ok(())
}
