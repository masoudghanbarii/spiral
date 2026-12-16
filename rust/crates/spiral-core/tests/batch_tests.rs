//! Batch orchestration tests (issue #264) — the regression suite for the
//! `BatchOrchestrator` state machine:
//!
//!   - `submit_batch` queues every work item, and nothing dispatches
//!     until `advance` is called;
//!   - the concurrency limiter gates dispatch *before* a task runs —
//!     with limit 2 no third task is ever dispatched simultaneously;
//!   - every task and every retry attempt provisions a fresh, unique
//!     worktree path (no cross-task sharing, no reuse across attempts);
//!   - a failed task re-queues under its retry budget and its next
//!     attempt gets a different worktree than the failed one;
//!   - a task past its wall-clock timeout is killed (the action names
//!     the process) and marked failed with the timeout reason;
//!   - a repository whose sliding-window PR cap is reached is
//!     dispatched around — its tasks stay queued;
//!   - the JSONL export carries one line per task with status,
//!     duration, retries and failure reason.

use spiral_core::batch::{
    submit_batch, BatchAction, BatchConfig, BatchOrchestrator, TaskState, WorkItem,
};

fn config(concurrency: usize, timeout: u64, retry_limit: u32) -> BatchConfig {
    BatchConfig {
        concurrency,
        timeout_secs: timeout,
        retry_limit,
        // The rate limit disabled: both knobs zero together.
        max_prs_per_repo: 0,
        rate_window_secs: 0,
    }
}

/// The same schedule with a real sliding-window rate limit.
fn config_capped(concurrency: usize, timeout: u64, retry_limit: u32, cap: usize) -> BatchConfig {
    BatchConfig {
        max_prs_per_repo: cap,
        rate_window_secs: 3600,
        ..config(concurrency, timeout, retry_limit)
    }
}

fn refs(items: &[&str]) -> Vec<WorkItem> {
    items
        .iter()
        .map(|s| WorkItem::from_reference(s).expect("a valid reference"))
        .collect()
}

/// A batch of one work item per reference, unlimited rate, submitted at
/// `t0` against `/wt`.
fn batch(items: &[&str], cfg: BatchConfig) -> BatchOrchestrator {
    submit_batch("b1", refs(items), cfg, "/wt").expect("a valid batch")
}

/// The state of the `index`-th task.
fn state_at(orch: &BatchOrchestrator, index: usize) -> TaskState {
    orch.tasks[index].state
}

/// The live task ids after an advance — the callers' complete/fail
/// callbacks address these.
fn dispatched_ids(orch: &BatchOrchestrator) -> Vec<String> {
    orch.tasks
        .iter()
        .filter(|t| t.state == TaskState::Dispatched)
        .map(|t| t.item.id.clone())
        .collect()
}

/// The ids an advance dispatched, as `Vec<&str>`.
fn dispatched_of(actions: &[BatchAction]) -> Vec<&str> {
    actions
        .iter()
        .filter_map(|a| match a {
            BatchAction::Dispatch { task, .. } => Some(task.as_str()),
            _ => None,
        })
        .collect()
}

// ----------------------------------------------------------- submission

/// Regression (issue #264, handoff 2): a submitted batch has every task
/// queued — no hidden dispatch at submit time.
#[test]
fn a_submitted_batch_starts_all_tasks_queued() {
    let orch = batch(&["o/r#1", "o/r#2", "o/r#3"], config(2, 600, 2));
    let counts = orch.counts();
    assert_eq!(counts.total, 3);
    assert_eq!(counts.queued, 3);
    assert_eq!(counts.dispatched, 0);
    assert_eq!(counts.completed, 0);
    assert_eq!(counts.failed, 0);
    for task in &orch.tasks {
        assert_eq!(task.state, TaskState::Queued);
        assert_eq!(task.attempts, 0);
        assert_eq!(
            task.worktree, None,
            "nothing is provisioned before dispatch"
        );
    }
}

/// Validation: an empty batch, a blank id, duplicate item ids and a
/// broken reference are refused at submit time.
#[test]
fn submit_refuses_unusable_batches() {
    let cfg = config(1, 60, 0);
    assert!(submit_batch("b", Vec::new(), cfg.clone(), "/wt").is_err());
    assert!(submit_batch("  ", refs(&["o/r#1"]), cfg.clone(), "/wt").is_err());
    let duplicate = vec![
        WorkItem::from_reference("o/r#9").expect("valid"),
        WorkItem::from_reference("o/r#9").expect("valid"),
    ];
    assert!(submit_batch("b", duplicate, cfg.clone(), "/wt").is_err());
    // The reference shapes the orchestrator accepts — and the ones it
    // refuses rather than guessing a repository.
    assert_eq!(
        WorkItem::from_reference("o/r#9").expect("valid").repo,
        "o/r",
        "the repo is the ref's prefix"
    );
    assert_eq!(
        WorkItem::from_reference("o/r#9").expect("valid").id,
        "o/r#9"
    );
    assert!(WorkItem::from_reference("no-hash-here").is_none());
    assert!(WorkItem::from_reference("norepo#9").is_none());
    assert!(WorkItem::from_reference("o/r#").is_none());
    // Config sanity, and the rate-limit knobs reject one-sided zeros.
    assert!(BatchConfig {
        concurrency: 0,
        ..cfg.clone()
    }
    .validate()
    .is_err());
    assert!(BatchConfig {
        timeout_secs: 0,
        ..cfg.clone()
    }
    .validate()
    .is_err());
    // A zero window next to a real cap is refused (one-sided zero).
    assert!(BatchConfig {
        max_prs_per_repo: 10,
        rate_window_secs: 0,
        ..cfg.clone()
    }
    .validate()
    .is_err(),);
    // Both zeros together disable the rate limit outright.
    assert!(BatchConfig {
        max_prs_per_repo: 0,
        rate_window_secs: 0,
        ..cfg
    }
    .validate()
    .is_ok());
}

// ------------------------------------------------------------ dispatch

/// Regression (issue #264, handoff 3): with concurrency limit 2, no
/// more than 2 tasks are dispatched simultaneously — the others stay
/// queued until a slot frees.
#[test]
fn the_concurrency_limiter_gates_dispatch_before_tasks_run() {
    let mut orch = batch(&["o/r#1", "o/r#2", "o/r#3", "o/r#4"], config(2, 600, 0));
    // First pass: exactly limit-many dispatches, the rest stay queued.
    let actions = orch.advance(100);
    assert_eq!(
        actions.len(),
        2,
        "the limiter dispatches the limit, never past it"
    );
    assert_eq!(orch.counts().dispatched, 2);
    assert_eq!(orch.counts().queued, 2);
    assert_eq!(state_at(&orch, 2), TaskState::Queued);
    assert_eq!(state_at(&orch, 3), TaskState::Queued);

    // A second advance with nothing finished dispatches nothing more.
    assert!(orch.advance(110).is_empty(), "no dispatch past the limit");

    // One task completes; its slot frees and the third task dispatches.
    let live = dispatched_ids(&orch);
    let finished = live.first().expect("two tasks are live").clone();
    orch.complete_task(&finished, 120)
        .expect("a live task completes");
    let actions = orch.advance(130);
    assert_eq!(actions.len(), 1, "one freed slot, one dispatch");
    assert_eq!(orch.counts().dispatched, 2);
    assert_eq!(orch.counts().completed, 1);
    assert_eq!(orch.counts().queued, 1);
}

/// The gauge is the *active* count, not the "tasks ever started" count:
/// with limit 1 exactly one attempt is live at any time.
#[test]
fn the_limiter_gauge_is_the_active_count() {
    let mut orch = batch(&["o/r#1", "o/r#2", "o/r#3"], config(1, 600, 1));
    orch.advance(10);
    let live = dispatched_ids(&orch)
        .first()
        .expect("one live task")
        .clone();
    orch.fail_task(&live, "boom", 20)
        .expect("a live task fails");
    // The retry re-queued (the budget allows one); two tasks never ran.
    assert_eq!(orch.counts().queued, 3);
    let actions = orch.advance(30);
    assert_eq!(actions.len(), 1, "limit 1 dispatches one attempt");
    let task = orch.task(&live).expect("task exists");
    assert_eq!(task.attempts, 2, "the retry is the same task, next attempt");
    assert_eq!(orch.counts().dispatched, 1);
    assert_eq!(orch.counts().queued, 2);
}

/// Only dispatched tasks mutate: the callbacks refuse unknown ids and
/// queued/completed/failed states, so no external hand can edit the
/// orchestrator's state past them.
#[test]
fn the_callbacks_only_speak_to_dispatched_tasks() {
    let mut orch = batch(&["o/r#1", "o/r#2"], config(1, 600, 0));
    assert!(
        orch.complete_task("o/r#1", 10).is_err(),
        "queued refuses complete"
    );
    assert!(
        orch.fail_task("o/r#1", "boom", 10).is_err(),
        "queued refuses fail"
    );
    assert!(
        orch.complete_task("ghost", 10).is_err(),
        "unknown id refuses"
    );
    orch.advance(20);
    let live = dispatched_ids(&orch)
        .first()
        .expect("one live task")
        .clone();
    // The other task's slot: completing the live one is the only way in.
    orch.complete_task(&live, 30)
        .expect("a live task completes");
    assert!(
        orch.complete_task(&live, 40).is_err(),
        "completed refuses a repeat"
    );
    assert!(
        orch.fail_task(&live, "boom", 40).is_err(),
        "completed refuses fail"
    );
}

// ------------------------------------------------------------ worktrees

/// Regression (issue #264, handoff 4): worktree paths are unique across
/// tasks and each attempt gets its own fresh path.
#[test]
fn worktree_paths_are_unique_across_tasks_and_attempts() {
    let mut orch = batch(&["o/r#1", "o/r#2"], config(2, 600, 1));
    orch.advance(100);
    let paths: Vec<&String> = orch
        .tasks
        .iter()
        .map(|t| t.worktree.as_ref().expect("dispatched"))
        .collect();
    assert_ne!(paths[0], paths[1], "tasks never share a worktree");
    for path in &paths {
        assert!(
            path.starts_with("/wt/b1/"),
            "fresh provisioning per batch: {path}"
        );
        assert!(
            path.contains("attempt-1"),
            "the first attempt is numbered: {path}"
        );
    }
}

/// Regression (issue #264, handoff 5): a retried task gets a different
/// worktree path than its previous attempt — and no filesystem state,
/// environment or process carries over (the fresh path guarantees the
/// fresh attempt).
#[test]
fn a_retry_provisions_a_fresh_worktree() {
    let mut orch = batch(&["o/r#1"], config(4, 600, 2));
    orch.advance(100);
    let first = orch
        .task("o/r#1")
        .expect("task exists")
        .worktree
        .clone()
        .expect("dispatched");
    orch.fail_task("o/r#1", "flaky", 120)
        .expect("a live task fails");
    let task = orch.task("o/r#1").expect("task exists");
    assert_eq!(task.state, TaskState::Queued, "retry budget remains");
    assert_eq!(task.worktree, None, "the failed attempt's tree is gone");
    assert_eq!(task.started_ts, None, "the attempt's clock restarts");
    orch.advance(130);
    let second = orch
        .task("o/r#1")
        .expect("task exists")
        .worktree
        .clone()
        .expect("re-dispatched");
    assert_ne!(
        first, second,
        "retries never reuse the previous attempt's tree"
    );
    assert!(
        second == "/wt/b1/o-r-1-attempt-2",
        "the retry is a numbered fresh attempt: {second}"
    );
    // Terminal failure: no re-queue once the budget is spent.
    orch.fail_task("o/r#1", "flaky again", 140).expect("fails");
    assert_eq!(state_at(&orch, 0), TaskState::Queued);
    orch.advance(150);
    orch.fail_task("o/r#1", "flaky thrice", 160).expect("fails");
    let task = orch.task("o/r#1").expect("task exists");
    assert_eq!(task.state, TaskState::Failed, "the retry budget is spent");
    assert_eq!(task.retries(), 2, "two retries of the initial run");
    assert_eq!(task.failure.as_deref(), Some("flaky thrice"));
    // A spent task refuses both callbacks — no external mutation.
    assert!(orch.complete_task("o/r#1", 170).is_err());
    assert!(orch.fail_task("o/r#1", "again", 170).is_err());
}

// -------------------------------------------------------------- timeout

/// Regression (issue #264, handoff 6): dispatched tasks that exceed
/// their wall-clock timeout are killed (the action names the process's
/// worktree) and marked failed after the timeout elapses.
#[test]
fn a_timed_out_task_is_killed_and_marked_failed() {
    let mut orch = batch(&["o/r#1", "o/r#2"], config(2, 30, 0));
    let dispatched = orch.advance(100);
    assert_eq!(dispatched.len(), 2, "both tasks dispatched");
    // Inside the window: no kill.
    assert!(
        orch.advance(125).is_empty(),
        "a live task inside its timeout is not killed"
    );
    // The expiry pass: both tasks are killed, both fail.
    let actions = orch.advance(131);
    assert_eq!(actions.len(), 2, "the expired tasks are killed");
    for action in &actions {
        match action {
            BatchAction::Kill { task, worktree } => {
                assert!(
                    task == "o/r#1" || task == "o/r#2",
                    "the expiry pass kills exactly the dispatched tasks: {task}"
                );
                assert!(
                    worktree.contains("attempt-1"),
                    "the kill names the process's worktree: {worktree}"
                );
            }
            other => panic!("expected a Kill action, got {other:?}"),
        }
    }
    assert_eq!(state_at(&orch, 0), TaskState::Failed, "killed means failed");
    assert_eq!(state_at(&orch, 1), TaskState::Failed);
    let task = orch.task("o/r#1").expect("task exists");
    assert_eq!(
        task.failure.as_deref(),
        Some("timed out after 30s; the agent process was killed")
    );
    assert_eq!(task.worktree, None, "the worktree is destroyed");
}

/// With retry budget, the timeout kill re-queues the task — and the
/// retry's attempt is a fresh worktree, not the killed one.
#[test]
fn a_timed_out_task_retries_on_a_fresh_worktree() {
    let mut orch = batch(&["o/r#1"], config(2, 30, 1));
    orch.advance(100);
    let first = orch
        .task("o/r#1")
        .expect("task exists")
        .worktree
        .clone()
        .expect("dispatched");
    // The kill and the retry ride the same pass: the expired attempt
    // dies, the re-queued task immediately re-dispatches fresh.
    let actions = orch.advance(140);
    assert_eq!(actions.len(), 2, "kill, then the retry's dispatch");
    match &actions[0] {
        BatchAction::Kill { task, worktree, .. } => {
            assert_eq!(task, "o/r#1");
            assert_eq!(
                *worktree, first,
                "the kill carries the killed attempt's tree"
            );
        }
        other => panic!("expected a Kill action, got {other:?}"),
    }
    match &actions[1] {
        BatchAction::Dispatch {
            task,
            worktree,
            attempt,
        } => {
            assert_eq!(task, "o/r#1");
            assert_eq!(*attempt, 2);
            assert_ne!(worktree, &first, "the retry's tree is fresh");
        }
        other => panic!("expected a Dispatch action, got {other:?}"),
    }
    let task = orch.task("o/r#1").expect("task exists");
    assert_eq!(task.state, TaskState::Dispatched, "the retry went back out");
    assert_eq!(task.retries(), 1);
}

// -------------------------------------------------------- rate limiting

/// Regression (issue #264, handoff 7): when a repository has hit its
/// sliding-window PR cap, dispatch of its tasks is blocked — tasks for
/// other repositories proceed, and the window reopens as events slide
/// out.
#[test]
fn the_repo_rate_limit_blocks_dispatch_at_the_cap() {
    let mut orch = batch(
        &["o/r#1", "o/r#2", "other/repo#3"],
        config_capped(3, 600, 0, 2),
    );
    // Two PRs against o/r inside the window: the cap is reached.
    orch.record_pr("o/r", 100);
    orch.record_pr("o/r", 110);
    let actions = orch.advance(120);
    let tasks_now = dispatched_of(&actions);
    assert!(
        tasks_now.contains(&"other/repo#3"),
        "an uncapped repo dispatches through: {tasks_now:?}"
    );
    assert!(
        !tasks_now.contains(&"o/r#1") && !tasks_now.contains(&"o/r#2"),
        "the capped repo's tasks stay queued: {tasks_now:?}"
    );
    let counts = orch.counts();
    assert_eq!(
        counts.queued, 2,
        "blocked, not cancelled — they stay queued"
    );
    assert_eq!(counts.dispatched, 1);

    // The cap is per repo: the other repo is under *its* cap.
    assert_eq!(orch.prs_in_window("other/repo", 120), 0);

    // The window slides: past both entries' 3600s horizon, dispatch
    // resumes for o/r's two queued tasks.
    let actions = orch.advance(3710);
    let tasks_now = dispatched_of(&actions);
    assert!(
        tasks_now.contains(&"o/r#1") && tasks_now.contains(&"o/r#2"),
        "with the window expired, dispatch resumes: {tasks_now:?}"
    );
    assert_eq!(
        orch.prs_in_window("o/r", 3710),
        0,
        "the events left the window"
    );
}

/// The zero cap with a zero window disables the rate limit, and the
/// window counts only what `record_pr` was told.
#[test]
fn the_rate_limit_knobs_behave() {
    let mut unlimited = batch(&["o/r#1", "o/r#2", "o/r#3"], config(2, 600, 0));
    for ts in [1, 2, 3] {
        unlimited.record_pr("o/r", ts);
    }
    let actions = unlimited.advance(10);
    assert_eq!(actions.len(), 2, "cap 0 disables the rate limit");

    let mut capped = batch(&["o/r#1"], config_capped(2, 600, 0, 1));
    capped.record_pr("o/r", 5);
    assert_eq!(capped.prs_in_window("o/r", 10), 1);
    assert_eq!(
        capped.prs_in_window("o/r", 10 + 3600),
        0,
        "the window slides by ts"
    );
    assert_eq!(capped.prs_in_window("unknown/repo", 10), 0);
    // At the cap of 1 the one task stays queued.
    assert!(
        capped.advance(10).is_empty(),
        "at the cap, nothing dispatches"
    );
    assert_eq!(capped.counts().queued, 1, "blocked stays queued");
}

// -------------------------------------------------------------- export

/// Regression (issue #264, handoff 8): the bulk export serializes one
/// JSON line per task with status, duration, retries and failure.
#[test]
fn the_bulk_export_is_one_json_line_per_task() {
    let mut orch = batch(&["o/r#1", "o/r#2", "o/r#3"], config(1, 600, 1));
    // Attempt 1 of #1 completes (100 → 150, 50s, no retry).
    orch.advance(100);
    orch.complete_task("o/r#1", 150).expect("a live task");
    // Attempt 1 of #2 fails and its retry completes (180 → 190).
    orch.advance(160);
    orch.fail_task("o/r#2", "the verifier refused", 170)
        .expect("a live task");
    orch.advance(180);
    orch.complete_task("o/r#2", 190).expect("a live task");
    // #3 was never reached: it is still queued at export time.

    let exported = orch.export_jsonl(200);
    let lines: Vec<serde_json::Value> = exported
        .lines()
        .map(|l| serde_json::from_str(l).expect("every line is a JSON object"))
        .collect();
    assert_eq!(lines.len(), 3, "one line per task, no more, no fewer");

    let by_task: std::collections::BTreeMap<&str, &serde_json::Value> = lines
        .iter()
        .map(|l| (l["task"].as_str().expect("a task id"), l))
        .collect();
    assert_eq!(by_task.len(), 3, "unique task ids in the export");

    let done = by_task["o/r#1"];
    assert_eq!(done["batch_id"], "b1");
    assert_eq!(done["repo"], "o/r");
    assert_eq!(done["status"], "completed");
    assert_eq!(done["attempt"], 1);
    assert_eq!(done["retries"], 0);
    assert_eq!(done["duration_secs"], 50, "finish minus dispatch");
    assert_eq!(done["failure"], serde_json::Value::Null);

    let retried = by_task["o/r#2"];
    assert_eq!(retried["status"], "completed");
    assert_eq!(retried["attempt"], 2);
    assert_eq!(retried["retries"], 1);
    assert_eq!(retried["duration_secs"], 10, "the last attempt's duration");
    assert_eq!(
        retried["worktree"], "/wt/b1/o-r-2-attempt-2",
        "the fresh retry tree rides the line"
    );
    assert_eq!(
        retried["failure"],
        serde_json::Value::Null,
        "a completed task carries no failure"
    );

    let queued = by_task["o/r#3"];
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["attempt"], 0);
    assert_eq!(queued["retries"], 0);
    assert_eq!(queued["duration_secs"], serde_json::Value::Null);
    assert_eq!(queued["worktree"], serde_json::Value::Null);

    // The terminal-failure spelling: the reason rides the line.
    let mut orch = batch(&["o/r#1"], config(2, 600, 0));
    orch.advance(10);
    orch.fail_task("o/r#1", "build errors", 20).expect("fails");
    let line = orch.export_jsonl(20);
    let value: serde_json::Value = serde_json::from_str(line.trim()).expect("one line");
    assert_eq!(value["status"], "failed");
    assert_eq!(value["retries"], 0);
    assert_eq!(value["failure"], "build errors");
    assert_eq!(value["duration_secs"], 10);
}

/// The status view is the numbers behind `spiral batch status` and
/// `GET /api/batch/{id}`: counts and per-task shapes, live durations
/// closed against `now`.
#[test]
fn the_status_view_carries_counts_and_tasks() {
    let mut orch = batch(&["o/r#1", "o/r#2"], config(2, 600, 0));
    orch.advance(100);
    orch.complete_task("o/r#1", 110).expect("a live task");
    let status = orch.status(110);
    assert_eq!(status["batch_id"], "b1");
    assert_eq!(status["counts"]["total"], 2);
    assert_eq!(status["counts"]["completed"], 1);
    assert_eq!(status["counts"]["dispatched"], 1);
    assert_eq!(status["counts"]["failed"], 0);
    let tasks = status["tasks"].as_array().expect("a task list");
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0]["status"], "completed");
    assert_eq!(tasks[1]["status"], "dispatched");
    assert_eq!(
        tasks[1]["duration_secs"], 10,
        "a live task's running duration"
    );
}
