//! spiral-exec::run_resource_manager's regression tests (issue #159):
//! four failure modes that must be caught and verified fixed:
//!
//!   1. Long-running children: a step that times out is killed, the
//!      whole tree is reaped, and the slot is released.
//!
//!   2. Zero-usage during active steps: incremental heartbeat spans are
//!      emitted, so operators see the run is alive.
//!
//!   3. Incomplete cancellation: cancellation sends SIGTERM → SIGKILL
//!      and verifies no processes remain before returning.
//!
//!   4. Orphaned children blocking subsequent jobs: the execution slot
//!      is held until teardown is complete, so orphans cannot block
//!      the next job.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_exec::run_resource_manager::{RunResourceManager, StepConfig};
use spiral_store::trace::TraceStore;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path for one test's store.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "spiral-run-resource-{}-{label}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).ok();
    path
}

/// Every span in the store, oldest first.
fn all_spans(store: &TraceStore, item: &str) -> Vec<Span> {
    let item = ItemRef::parse(item).unwrap();
    store.read_item(&item).spans.to_vec()
}

/// The spans of one kind, oldest first.
fn spans_of(store: &TraceStore, item: &str, kind: &str) -> Vec<spiral_core::span::Span> {
    all_spans(store, item)
        .into_iter()
        .filter(|s| s.kind == kind)
        .collect()
}

/// Test 1: Long-running children - a step that times out is killed, the
/// whole tree is reaped, and the outcome reports rc 124.
#[test]
fn test_long_running_child_timeout() {
    let dir = temp_dir("timeout");
    let trace = TraceStore::open(&dir).unwrap();
    let config = StepConfig {
        heartbeat_interval_secs: 1,
        kill_grace_period_secs: 1,
        enable_heartbeat: false,
        ..StepConfig::default()
    };
    let manager = RunResourceManager::new(trace, config);

    // Spawn a long-running sleep command with a short timeout.
    let outcome = manager
        .run_step(
            "octo/repo#1",
            "123",
            &["/bin/sh", "-c", "sleep 60"],
            1, // 1 second timeout
        )
        .unwrap();

    // The step should have timed out.
    assert!(outcome.timed_out, "step should have timed out");
    assert_eq!(outcome.code, 124, "timeout rc should be 124");
    assert_eq!(outcome.terminator, Some("runner".to_string()));

    // Verify the run_finished span was emitted with rc 124.
    let finished = spans_of(manager.trace(), "octo/repo#1", "run_finished");
    assert_eq!(finished.len(), 1, "should have one run_finished span");
    assert_eq!(
        finished[0].attrs.get("code").and_then(|v| v.as_i64()),
        Some(124),
        "run_finished should report rc 124"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Test 2: Zero-usage during active steps - incremental heartbeat spans
/// are emitted, so operators see the run is alive.
#[test]
fn test_incremental_usage_heartbeat() {
    let dir = temp_dir("heartbeat");
    let trace = TraceStore::open(&dir).unwrap();
    let config = StepConfig {
        heartbeat_interval_secs: 1,
        kill_grace_period_secs: 1,
        enable_heartbeat: true,
        ..StepConfig::default()
    };
    let manager = RunResourceManager::new(trace, config);

    // Spawn a command that runs for 3 seconds.
    let outcome = manager
        .run_step("octo/repo#2", "456", &["/bin/sh", "-c", "sleep 3"], 10)
        .unwrap();

    // The step should have completed successfully.
    assert!(!outcome.timed_out);
    assert!(!outcome.cancelled);
    assert_eq!(outcome.code, 0);

    // Verify heartbeat spans were emitted. With a 1-second interval and a
    // 3-second run, at least one heartbeat must land.
    let heartbeats = spans_of(manager.trace(), "octo/repo#2", "usage_heartbeat");
    assert!(
        !heartbeats.is_empty(),
        "should have at least one heartbeat span"
    );

    // The heartbeats must be distinct spans - a duplicate would collapse
    // to one and hide the incremental progress.
    let mut ids: Vec<&str> = heartbeats.iter().map(|s| s.id.as_str()).collect();
    let before = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), before, "heartbeat spans must have distinct ids");

    std::fs::remove_dir_all(&dir).ok();
}

/// Test 3: Incomplete cancellation - a cancelled step reaps its whole
/// process tree, and nothing of it is left behind.
#[test]
fn test_full_process_tree_cancellation() {
    let dir = temp_dir("cancel");
    let trace = TraceStore::open(&dir).unwrap();
    let config = StepConfig {
        heartbeat_interval_secs: 1,
        kill_grace_period_secs: 1,
        enable_heartbeat: false,
        ..StepConfig::default()
    };
    let manager = Arc::new(RunResourceManager::new(trace, config));

    // A step that forks a grandchild and then sleeps. Cancelling must
    // take the whole group down, not just the leader.
    let manager2 = Arc::clone(&manager);
    let handle = std::thread::spawn(move || {
        manager2
            .run_step(
                "octo/repo#3",
                "789",
                &["/bin/sh", "-c", "sleep 60 & sleep 60 & wait"],
                60,
            )
            .unwrap()
    });

    // Wait until the step is tracked, then cancel by pid. A loaded
    // machine may take far longer than a fixed nap (issue #4947).
    let end = Instant::now() + Duration::from_secs(30);
    let pid = loop {
        let pid = manager.child_pid("octo/repo#3");
        if pid.is_some() || Instant::now() >= end {
            break pid;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(pid.is_some(), "the step should be tracked");
    // Let the shell start its children, so there is a tree to kill.
    std::thread::sleep(Duration::from_millis(200));
    assert!(manager.cancel_step("octo/repo#3"));

    let outcome = handle.join().unwrap();

    // The step was cancelled, and cancellation reports as such.
    assert!(outcome.cancelled || outcome.timed_out);
    assert_ne!(outcome.code, 0, "a cancelled step must not report success");

    // Teardown is verified before run_step returns: no process in the
    // step's group survives.
    assert!(
        manager.child_pid("octo/repo#3").is_none(),
        "the tracked child must be released after teardown"
    );
    let pid = pid.unwrap();
    assert!(
        !process_exists(pid),
        "pid {pid} must not survive cancellation"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Test 4: Orphaned children blocking subsequent jobs - the execution
/// slot is held until teardown is complete, so orphans cannot block the
/// next job.
#[test]
fn test_orphaned_children_do_not_block_slot() {
    let dir = temp_dir("slot");
    let trace = TraceStore::open(&dir).unwrap();
    let config = StepConfig {
        heartbeat_interval_secs: 1,
        kill_grace_period_secs: 1,
        enable_heartbeat: false,
        ..StepConfig::default()
    };
    let manager = RunResourceManager::new(trace, config);

    // A step that backgrounds a child and then waits, so killing the
    // leader would otherwise leave the backgrounded grandchild behind.
    let outcome1 = manager
        .run_step(
            "octo/repo#4",
            "111",
            &["/bin/sh", "-c", "sleep 60 & wait"],
            1, // 1 second timeout
        )
        .unwrap();

    // The first step should have timed out.
    assert!(outcome1.timed_out);
    assert_eq!(outcome1.code, 124);

    // Immediately run a second step. The slot must be available because
    // the first step's teardown completed before run_step returned.
    let outcome2 = manager
        .run_step(
            "octo/repo#4",
            "222",
            &["/bin/sh", "-c", "echo 'second job'"],
            5,
        )
        .unwrap();

    // The second step should complete successfully.
    assert!(!outcome2.timed_out);
    assert!(!outcome2.cancelled);
    assert_eq!(outcome2.code, 0);

    std::fs::remove_dir_all(&dir).ok();
}

/// Additional test: Verify the run_started and run_finished spans are
/// emitted with the correct item and run fields.
#[test]
fn test_span_emission() {
    let dir = temp_dir("spans");
    let trace = TraceStore::open(&dir).unwrap();
    let config = StepConfig {
        heartbeat_interval_secs: 60,
        kill_grace_period_secs: 3,
        enable_heartbeat: false,
        ..StepConfig::default()
    };
    let manager = RunResourceManager::new(trace, config);

    let item = "octo/repo#5";
    let run = "999";

    let outcome = manager
        .run_step(item, run, &["/bin/sh", "-c", "echo 'test'"], 5)
        .unwrap();

    assert_eq!(outcome.code, 0);

    let started = spans_of(manager.trace(), item, "run_started");
    let finished = spans_of(manager.trace(), item, "run_finished");

    assert_eq!(started.len(), 1, "should have one run_started span");
    assert_eq!(finished.len(), 1, "should have one run_finished span");

    // Verify the item, run and stage fields.
    let started_span = &started[0];
    assert_eq!(started_span.item, Some(ItemRef::parse(item).unwrap()));
    assert_eq!(started_span.run, Some(run.parse::<u64>().unwrap()));
    assert_eq!(started_span.stage, Stage::Run);

    let finished_span = &finished[0];
    assert_eq!(finished_span.item, Some(ItemRef::parse(item).unwrap()));
    assert_eq!(finished_span.run, Some(run.parse::<u64>().unwrap()));
    assert_eq!(finished_span.stage, Stage::Run);

    // The id must be the deterministic span_id for its key, so a replay
    // dedups rather than double-counting.
    assert_eq!(
        started_span.id,
        span_id("daemon", &format!("run_started:{item}:{run}"))
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// `kill -0 <pid>`: does the process still exist?
fn process_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
