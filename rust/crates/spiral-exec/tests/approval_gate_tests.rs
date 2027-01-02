//! Issue #3370 pitfall regression tests in `spiral-exec`: slot claim before
//! spawn/async, stale-run blocking + confirm-stop, notification outage
//! retries, and `"approval-file-lost"` bounded failure on a deleted or
//! unreadable answers file.

use spiral_core::approval::{ACTION_GATE_PAUSE, ACTION_GATE_RESUME};
use spiral_core::factory::ApprovalRule;
use spiral_core::serde_json::Value;
use spiral_core::span::ItemRef;
use spiral_core::state::{fold, ItemState};
use spiral_exec::approval_gate::GateTarget;
use spiral_exec::approval_gate::{
    epoch_now, GateConfig, GateDecision, GateManager, GateOutcome, GatePrompt,
    REASON_APPROVAL_FILE_LOST,
};
use spiral_exec::dispatcher::{DispatchStart, RunDispatcher};
use spiral_store::run_registry::{RunRegistry, RunState};
use spiral_store::trace::TraceStore;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn fast_manager(home: &Path) -> GateManager {
    GateManager::with_config(
        home,
        GateConfig {
            poll_interval: Duration::from_millis(5),
            notify_initial_backoff: Duration::from_millis(4),
            notify_max_backoff: Duration::from_millis(20),
        },
    )
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    cond()
}

#[test]
fn two_concurrent_dispatch_calls_spawn_exactly_one_run() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let dispatcher = Arc::new(RunDispatcher::for_home(tmp.path())?);
    let barrier = Arc::new(Barrier::new(2));
    let running_now = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));

    let mut joins = Vec::new();
    for i in 0..2 {
        let d = Arc::clone(&dispatcher);
        let bar = Arc::clone(&barrier);
        let live = Arc::clone(&running_now);
        let peak = Arc::clone(&max_concurrent);
        joins.push(std::thread::spawn(move || {
            bar.wait();
            d.dispatch("acme/app#100", &format!("run-{i}"), move || {
                let n = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(n, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(80));
                live.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap_or_else(|e| panic!("dispatch failed: {e}"))
        }));
    }
    let starts: Vec<DispatchStart> = joins
        .into_iter()
        .map(|j| j.join().unwrap_or_else(|_| panic!("thread join failed")))
        .collect();
    assert_eq!(starts.iter().filter(|s| s.started()).count(), 1);
    assert_eq!(
        starts
            .iter()
            .filter(|s| s.existing_status().is_some())
            .count(),
        1
    );
    for s in starts {
        let _ = s.join();
    }
    assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);

    Ok(())
}

#[test]
fn stale_run_blocks_new_dispatch_until_confirm_stop() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    // Prior daemon wrote a slot with pid 999999 (dead) to disk.
    {
        let reg = RunRegistry::open(tmp.path())?;
        reg.claim("acme/app#101", "old-1", Some(999_999), epoch_now())
            .map_err(|e| std::io::Error::other(format!("io: {e}")))?
            .map_err(|e| format!("blocked: {e:?}"))?;
    }
    let dispatcher = RunDispatcher::for_home(tmp.path())?;
    let stale = dispatcher.recover_stale_with(|_| false);
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].state, RunState::Stale);

    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&calls);
    let c3 = Arc::clone(&calls);
    let first = dispatcher.dispatch("acme/app#101", "new-1", move || {
        c2.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })?;
    assert!(!first.started(), "stale run must block new dispatch");
    assert_eq!(
        first.existing_status().ok_or("expected existing status")?["status"],
        "stale"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    assert!(dispatcher.confirm_stop("acme/app#101")?);
    let second = dispatcher.dispatch("acme/app#101", "new-2", move || {
        c3.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })?;
    assert!(second.started());
    second.join().ok_or("expected run summary")?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    Ok(())
}

#[test]
fn notification_failure_retries_and_never_fails_or_times_out_the_run(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let mgr = fast_manager(tmp.path());
    let store = TraceStore::open(tmp.path())?;
    let registry = RunRegistry::open(tmp.path())?;
    registry
        .claim("acme/app#102", "run-102", Some(1), epoch_now())
        .map_err(|e| std::io::Error::other(format!("io: {e}")))?
        .map_err(|e| format!("blocked: {e:?}"))?;

    // Drive the full lifecycle in a background thread with a 100%-down
    // notifier: transport outage retries for hundreds of ms, then operator
    // approves via the answers file. The run must succeed and never fail.
    let mgr_bg = mgr.clone();
    let store_bg = store.clone();
    let reg_bg = RunRegistry::open(tmp.path())?;
    let item = ItemRef::parse("acme/app#102")?;
    let notify_attempts = Arc::new(AtomicUsize::new(0));
    let na_bg = Arc::clone(&notify_attempts);

    let prompt = GatePrompt::new("acme/app#102", "external API call");
    let handle = std::thread::spawn(move || {
        mgr_bg.pause_and_wait(&store_bg, &reg_bg, &prompt, move |_req: &Value| {
            na_bg.fetch_add(1, Ordering::SeqCst);
            Err("dashboard websocket transport down".to_string())
        })
    });

    assert!(
        wait_until(Duration::from_secs(2), || mgr
            .find_gate("acme/app#102")
            .ok()
            .flatten()
            .is_some()),
        "gate was not announced"
    );
    // Let notification backoff loop run several retries before answering.
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        !handle.is_finished(),
        "run must still be awaiting approval, not failed"
    );
    assert!(
        matches!(
            fold(&store.read_item(&item).spans).state,
            Some(ItemState::AwaitingApproval)
        ),
        "item must stay awaiting-approval during notification outage"
    );
    assert!(mgr.submit_decision("acme/app#102", GateDecision::Approve, None)?);
    assert_eq!(
        handle.join().map_err(|_| "thread join failed")?,
        GateOutcome::Approved
    );
    assert!(notify_attempts.load(Ordering::SeqCst) >= 3);
    assert_eq!(
        fold(&store.read_item(&item).spans).state,
        Some(ItemState::Building)
    );

    Ok(())
}

#[test]
fn approval_file_deleted_or_replaced_fails_cleanly_with_bounded_time(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let mgr = fast_manager(tmp.path());

    // Case 1: answers file deleted while run is waiting.
    let gate = mgr.open_gate(&GatePrompt::new("acme/app#103", "db migration"))?;
    let victim = gate.answers_file.clone();
    let deleter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        if let Err(e) = fs::remove_file(&victim) {
            panic!("remove failed: {e}");
        }
    });
    let start = Instant::now();
    let outcome = mgr.wait_for_decision(&gate, |_: &Value| -> Result<(), String> { Ok(()) });
    let elapsed = start.elapsed();
    deleter.join().map_err(|_| "thread join failed")?;
    assert_eq!(outcome.reason(), Some(REASON_APPROVAL_FILE_LOST));
    assert!(
        elapsed < Duration::from_secs(2),
        "took too long: {elapsed:?}"
    );

    // Case 2: answers path replaced by a directory (unreadable as a file).
    let gate2 = mgr.open_gate(&GatePrompt::new("acme/app#104", "config mutation"))?;
    fs::remove_file(&gate2.answers_file)?;
    fs::create_dir(&gate2.answers_file)?;
    let start2 = Instant::now();
    let outcome2 = mgr.wait_for_decision(&gate2, |_: &Value| -> Result<(), String> { Ok(()) });
    assert_eq!(outcome2.reason(), Some(REASON_APPROVAL_FILE_LOST));
    assert!(start2.elapsed() < Duration::from_secs(1));

    Ok(())
}

#[test]
fn pause_and_wait_file_loss_fails_fold_with_structured_reason(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let mgr = fast_manager(tmp.path());
    let store = TraceStore::open(tmp.path())?;
    let registry = RunRegistry::open(tmp.path())?;
    let item = ItemRef::parse("acme/app#106")?;

    let stop = Arc::new(AtomicUsize::new(0));
    let stop2 = Arc::clone(&stop);
    let root2 = mgr.root().to_path_buf();
    let w = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && stop2.load(Ordering::SeqCst) == 0 {
            if let Ok(Some(p)) = find_first_answers(&root2) {
                let _ = fs::remove_file(p);
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let out = mgr.pause_and_wait(
        &store,
        &registry,
        &GatePrompt::new("acme/app#106", "risky op"),
        |_: &Value| -> Result<(), String> { Ok(()) },
    );
    stop.store(1, Ordering::SeqCst);
    let _ = w.join();
    assert_eq!(out.reason(), Some(REASON_APPROVAL_FILE_LOST));
    let spans = store.read_item(&item).spans;
    assert_eq!(fold(&spans).state, Some(ItemState::Failed));
    assert!(spans.iter().any(|s| {
        s.kind == "gate-failed"
            && s.attrs.get("reason").and_then(Value::as_str) == Some(REASON_APPROVAL_FILE_LOST)
    }));
    assert_eq!(fold(&spans).state, Some(ItemState::Failed));

    Ok(())
}

fn find_first_answers(root: &Path) -> std::io::Result<Option<PathBuf>> {
    if !root.exists() {
        return Ok(None);
    }
    for item in fs::read_dir(root)? {
        let item = item?;
        for g in fs::read_dir(item.path())? {
            let g = g?;
            if let Ok(files) = fs::read_dir(g.path()) {
                for f in files.flatten() {
                    let name = f.file_name().to_string_lossy().into_owned();
                    if name.starts_with("answers-") && name.ends_with(".json") {
                        return Ok(Some(f.path()));
                    }
                }
            }
        }
    }
    Ok(None)
}

#[test]
fn block_rule_pauses_to_awaiting_approval_and_waits_for_operator(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let mgr = fast_manager(tmp.path());
    let store = TraceStore::open(tmp.path())?;
    let registry = RunRegistry::open(tmp.path())?;
    let item = ItemRef::parse("acme/app#109")?;
    let rules = vec![ApprovalRule {
        pattern: "(?i)DROP\\s+TABLE".into(),
        action: spiral_core::factory::ApprovalAction::Block,
        timeout_seconds: None,
        timeout: None,
    }];
    let line = r#"{"type":"tool_use","tool":"bash","input":{"command":"DROP TABLE accounts"}}"#;

    let mgr2 = mgr.clone();
    let store2 = store.clone();
    let reg2 = RunRegistry::open(tmp.path())?;
    let rules2 = rules.clone();
    let handle = std::thread::spawn(move || {
        mgr2.gate_output_line(
            &rules2,
            GateTarget {
                store: &store2,
                registry: &reg2,
                work_item: "acme/app#109",
                run: Some(109),
            },
            line,
            |_: &Value| -> Result<(), String> { Ok(()) },
        )
    });

    // Before operator answers, the run has transitioned to awaiting-approval
    // and has not resumed (no gate-resume span yet).
    assert!(
        wait_until(Duration::from_secs(2), || store
            .read_item(&item)
            .spans
            .iter()
            .any(|s| s.kind == ACTION_GATE_PAUSE)),
        "block rule did not emit gate-pause"
    );
    assert_eq!(
        fold(&store.read_item(&item).spans).state,
        Some(ItemState::AwaitingApproval)
    );
    assert!(
        !handle.is_finished(),
        "run must block until operator responds"
    );
    assert!(!store
        .read_item(&item)
        .spans
        .iter()
        .any(|s| s.kind == ACTION_GATE_RESUME));

    assert!(mgr.submit_decision("acme/app#109", GateDecision::Approve, None)?);
    assert_eq!(
        handle.join().map_err(|_| "thread join failed")?,
        GateOutcome::Approved
    );
    assert_eq!(
        fold(&store.read_item(&item).spans).state,
        Some(ItemState::Building)
    );
    assert!(store
        .read_item(&item)
        .spans
        .iter()
        .any(|s| s.kind == ACTION_GATE_RESUME));

    // A non-matching line does not open a gate.
    let mgr_idle = fast_manager(tmp.path());
    let out_idle = mgr_idle.gate_output_line(
        &rules,
        GateTarget {
            store: &store,
            registry: &registry,
            work_item: "acme/app#110",
            run: None,
        },
        "ordinary build output",
        |_: &Value| -> Result<(), String> { Ok(()) },
    );
    assert_eq!(out_idle, GateOutcome::Approved);

    Ok(())
}

#[test]
fn gate_lifecycle_scrubs_secrets_and_deny_fails_with_reason(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let mgr = fast_manager(tmp.path());
    let store = TraceStore::open(tmp.path())?;
    let item = ItemRef::parse("acme/app#111")?;

    // Deny flow with a secret embedded in the prompt reason.
    let mgr_b = mgr.clone();
    let store_b = store.clone();
    let reg_b = RunRegistry::open(tmp.path())?;
    let secret = format!("ghp_{}", "1234567890abcdef1234567890abcdef");
    let prompt_b = GatePrompt {
        work_item: "acme/app#111".into(),
        run: Some(111),
        reason: format!("about to echo {secret}"),
        pattern: Some("rm -rf".into()),
        timeout: None,
    };
    let handle_b = std::thread::spawn(move || {
        mgr_b.pause_and_wait(
            &store_b,
            &reg_b,
            &prompt_b,
            |_: &Value| -> Result<(), String> { Ok(()) },
        )
    });
    assert!(wait_until(Duration::from_secs(2), || mgr
        .find_gate("acme/app#111")
        .ok()
        .flatten()
        .is_some()));
    assert!(mgr.submit_decision(
        "acme/app#111",
        GateDecision::Deny,
        Some("destructive migration rejected")
    )?);
    let outcome_b = handle_b.join().map_err(|_| "thread join failed")?;
    assert!(
        matches!(outcome_b, GateOutcome::Denied { ref reason, .. } if reason == "approval-denied")
    );
    let spans_after = store.read_item(&item).spans;
    assert_eq!(fold(&spans_after).state, Some(ItemState::Failed));
    assert!(spans_after.iter().any(|s| {
        s.kind == "gate-deny"
            && s.attrs.get("reason").and_then(Value::as_str) == Some("approval-denied")
    }));
    let raw = fs::read_to_string(store.item_file_path(&item))?;
    assert!(!raw.contains(&secret), "secret reached JSONL: {raw}");
    assert!(raw.contains("[REDACTED]"));

    Ok(())
}
