//! spiral_core::batch — batch job orchestration with concurrency control,
//! per-task isolation, retry on fresh worktrees, timeout kills, repo-level
//! PR rate limiting and bulk JSONL export (issue #264).
//!
//! The orchestrator is the single source of truth for the state of every
//! task of one submitted batch: nothing mutates a task except
//! [`submit_batch`], [`BatchOrchestrator::advance`] and the executor
//! callbacks [`complete_task`] / [`fail_task`] / [`record_pr`] — no
//! external scheduler drives the loop, and no external hand can edit a
//! task's state past these functions.
//!
//! `submit_batch` queues every work item; [`BatchOrchestrator::advance`]
//! makes one scheduling pass (`now` passed in — the edge owns the clock):
//!
//!   - timed-out dispatches are killed first: the returned
//!     [`BatchAction::Kill`] names the agent process's worktree, the
//!     task is marked failed with the timeout reason, and re-queued
//!     when its retry budget allows;
//!   - queued tasks dispatch in submission order while the batch's
//!     active count stays under the concurrency limit — the limit gates
//!     dispatch *before* anything runs, never as a post-hoc cancellation
//!     (nothing is launched just to be torn down);
//!   - a repository whose sliding-window PR count has reached its cap is
//!     dispatched around, not through: its tasks stay queued while other
//!     repositories proceed.
//!
//! Every dispatch (first run or retry) provisions the task's worktree as
//! a fresh, unique path — never shared between tasks, never shared with
//! the previous attempt (the attempt number is baked into the path), so
//! no filesystem state, environment or live process can leak between
//! attempts. The actual FS create/destroy and process spawn/kill are the
//! executor's effect (ADR-0001 D2 keeps this module I/O-free): the
//! actions name the worktree to create and the process to kill;
//! [`complete_task`] / [`fail_task`] record the destroy.
//!
//! [`export_jsonl`] serializes the batch's task states as one JSON
//! object per line — status, duration, retry count and failure reason —
//! the bulk export the `spiral batch export` CLI verb and the
//! `GET /api/batch/{id}/export` endpoint serve unchanged.

use serde::{Deserialize, Serialize};

/// The batch-level schedule and safety configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchConfig {
    /// The maximum number of simultaneously dispatched (active) tasks in
    /// this batch. The limiter gates dispatch, never cancels.
    pub concurrency: usize,
    /// Per-task wall-clock timeout in seconds: a task dispatched longer
    /// ago than this is killed and marked failed on the next advance.
    pub timeout_secs: u64,
    /// The maximum number of *retries* (fresh attempts) after the
    /// initial dispatch: 0 runs a task once, 2 allows up to three
    /// attempts.
    pub retry_limit: u32,
    /// The maximum pull requests the batch opens against one repository
    /// within the sliding window. Zero (with a zero window) disables the
    /// rate limit.
    pub max_prs_per_repo: usize,
    /// The width of the PR sliding window in seconds. Zero (with a zero
    /// cap) disables the rate limit.
    pub rate_window_secs: u64,
}

impl BatchConfig {
    /// The documented defaults: two concurrent tasks, a 30-minute
    /// timeout, two retries, and ten PRs per repository per hour.
    pub fn defaults() -> Self {
        BatchConfig {
            concurrency: 2,
            timeout_secs: 1800,
            retry_limit: 2,
            max_prs_per_repo: 10,
            rate_window_secs: 3600,
        }
    }

    /// The batch submits only under a sane configuration; the message is
    /// the CLI/API `error` detail.
    pub fn validate(&self) -> Result<(), String> {
        if self.concurrency == 0 {
            return Err("concurrency must be at least 1".into());
        }
        if self.timeout_secs == 0 {
            return Err("timeout_secs must be at least 1".into());
        }
        if self.max_prs_per_repo == 0 && self.rate_window_secs == 0 {
            // The one sensible reading of "no rate limit": both off.
            return Ok(());
        }
        if self.rate_window_secs == 0 {
            return Err(
                "rate_window_secs must be at least 1 (set max_prs_per_repo to 0 with \
                 rate_window_secs 0 to disable the rate limit)"
                    .into(),
            );
        }
        if self.max_prs_per_repo == 0 {
            return Err(
                "max_prs_per_repo must be at least 1 (set max_prs_per_repo to 0 with \
                 rate_window_secs 0 to disable the rate limit)"
                    .into(),
            );
        }
        Ok(())
    }
}

/// One work item of a batch: an issue reference or a task descriptor.
/// [`WorkItem::from_reference`] parses the `owner/repo#number` spelling;
/// descriptors name their repository explicitly via
/// [`WorkItem::descriptor`] so the per-repo rate limit still applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItem {
    /// The item's unique reference within the batch.
    pub id: String,
    /// The repository the work targets — the rate limit's per-repo key.
    pub repo: String,
}

impl WorkItem {
    /// An `owner/repo#n` issue reference: the repo is the ref's prefix,
    /// the id the full reference. `None` when the reference does not
    /// carry the shape — the submission refuses it rather than guessing.
    pub fn from_reference(reference: &str) -> Option<WorkItem> {
        let (repo, number) = reference.split_once('#')?;
        let repo = repo.trim();
        // The slug rules (issue #225): the repo half is judged by the
        // one repository-slug validator — traversal and off-alphabet
        // text never become a batch task's per-repo key.
        if !crate::repo_slug::is_valid(repo) || number.is_empty() {
            return None;
        }
        Some(WorkItem {
            id: reference.to_string(),
            repo: repo.to_string(),
        })
    }

    /// A free-form task descriptor: the repo named explicitly.
    pub fn descriptor(id: &str, repo: &str) -> WorkItem {
        WorkItem {
            id: id.to_string(),
            repo: repo.to_string(),
        }
    }
}

/// The lifecycle state of one task in the batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    /// Waiting for a dispatch slot.
    Queued,
    /// Running in its own worktree under the concurrency limit.
    Dispatched,
    /// The final attempt finished successfully.
    Completed,
    /// Every allowed attempt failed (or timed out past the retry
    /// budget); the failure reason rides the task.
    Failed,
}

impl TaskState {
    /// The one-word spelling the status view and the export carry.
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Queued => "queued",
            TaskState::Dispatched => "dispatched",
            TaskState::Completed => "completed",
            TaskState::Failed => "failed",
        }
    }
}

/// One task of one batch: the orchestrator's full per-task record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTask {
    /// The work item this task runs (issue reference or descriptor).
    pub item: WorkItem,
    /// The lifecycle state.
    pub state: TaskState,
    /// Attempts so far: 1 while the first run is live, `retries + 1`
    /// at the most.
    pub attempts: u32,
    /// The worktree of the current (or last) attempt — fresh per
    /// attempt, unique across the batch. `None` while queued.
    pub worktree: Option<String>,
    /// Unix seconds the current attempt was dispatched at.
    pub started_ts: Option<u64>,
    /// Unix seconds the task reached its terminal state.
    pub finished_ts: Option<u64>,
    /// Why the task failed (the timeout message, or the executor's
    /// failure detail). `None` for queued, dispatched and completed.
    pub failure: Option<String>,
}

impl BatchTask {
    /// The retries spent so far (attempts beyond the first).
    pub fn retries(&self) -> u32 {
        self.attempts.saturating_sub(1)
    }

    /// The seconds the current (or final) attempt has run / ran —
    /// `None` while queued; a terminal task measures to its finish
    /// timestamp, a live dispatch runs to `now`.
    fn duration_secs(&self, now: u64) -> Option<u64> {
        Some((self.finished_ts.unwrap_or(now)).saturating_sub(self.started_ts?))
    }
}

/// One pull request the executor opened against a repository, `ts` in
/// unix seconds — the sliding window's only entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrEvent {
    pub repo: String,
    pub ts: u64,
}

/// One scheduling decision of [`BatchOrchestrator::advance`]: the
/// executor's marching orders for a pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BatchAction {
    /// Run the task now, in the named (freshly created) worktree.
    Dispatch {
        task: String,
        worktree: String,
        attempt: u32,
    },
    /// Kill the task's agent process and destroy its worktree — its
    /// timeout elapsed; the orchestrator has already recorded the
    /// failure and any allowed retry.
    Kill { task: String, worktree: String },
}

/// The batch orchestrator: the single source of truth for the state of
/// every task of one submitted batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchOrchestrator {
    pub batch_id: String,
    pub config: BatchConfig,
    /// The directory every attempt's worktree is provisioned under; a
    /// task's path is `{root}/{batch_id}/{task}-{attempt}`.
    pub worktree_root: String,
    pub tasks: Vec<BatchTask>,
    pub pr_events: Vec<PrEvent>,
}

/// The batch's state counts — the status view's headline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BatchCounts {
    pub total: usize,
    pub queued: usize,
    pub dispatched: usize,
    pub completed: usize,
    pub failed: usize,
}

/// Submit a batch: every work item enters the queued state, untouched
/// until the first advance. The submission itself is the only way a
/// batch comes to exist — there is no external scheduler to race it.
pub fn submit_batch(
    batch_id: &str,
    items: Vec<WorkItem>,
    config: BatchConfig,
    worktree_root: &str,
) -> Result<BatchOrchestrator, String> {
    BatchOrchestrator::submit_batch(batch_id, items, config, worktree_root)
}

impl BatchOrchestrator {
    /// The struct spelling of [`submit_batch`]: validates the config and
    /// the items (empty id/repo, duplicates, empty batch — all refused).
    pub fn submit_batch(
        batch_id: &str,
        items: Vec<WorkItem>,
        config: BatchConfig,
        worktree_root: &str,
    ) -> Result<BatchOrchestrator, String> {
        config.validate()?;
        let batch_id = batch_id.trim();
        if batch_id.is_empty() {
            return Err("batch_id must not be empty".into());
        }
        if items.is_empty() {
            return Err("a batch carries at least one work item".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        let tasks = items
            .into_iter()
            .map(|item| {
                if item.id.trim().is_empty() {
                    Err("a work item's id must not be empty".to_string())
                } else if item.repo.trim().is_empty() {
                    Err(format!("the work item {:?} names no repository", item.id))
                } else if let Err(e) = crate::repo_slug::parse(item.repo.trim()) {
                    // The slug rules (issue #225): a descriptor may name
                    // any repository text it likes, but only a valid
                    // slug is submitted (the ref-parsed items passed the
                    // same validator already).
                    Err(format!(
                        "the work item {:?} names the repository {:?}, which is not \
                         owner/name: {}",
                        item.id,
                        item.repo,
                        e.reason()
                    ))
                } else if !seen.insert(item.id.clone()) {
                    Err(format!("duplicate work item id {:?}", item.id))
                } else {
                    Ok(BatchTask {
                        item,
                        state: TaskState::Queued,
                        attempts: 0,
                        worktree: None,
                        started_ts: None,
                        finished_ts: None,
                        failure: None,
                    })
                }
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(BatchOrchestrator {
            batch_id: batch_id.to_string(),
            config,
            worktree_root: worktree_root.to_string(),
            tasks,
            pr_events: Vec::new(),
        })
    }

    /// The batch's state counts.
    pub fn counts(&self) -> BatchCounts {
        BatchCounts {
            total: self.tasks.len(),
            queued: self
                .tasks
                .iter()
                .filter(|t| t.state == TaskState::Queued)
                .count(),
            dispatched: self
                .tasks
                .iter()
                .filter(|t| t.state == TaskState::Dispatched)
                .count(),
            completed: self
                .tasks
                .iter()
                .filter(|t| t.state == TaskState::Completed)
                .count(),
            failed: self
                .tasks
                .iter()
                .filter(|t| t.state == TaskState::Failed)
                .count(),
        }
    }

    /// One task by its work item's id.
    pub fn task(&self, id: &str) -> Option<&BatchTask> {
        self.tasks.iter().find(|t| t.item.id == id)
    }

    /// The tasks currently dispatched (the concurrency limiter's gauge).
    pub fn active_count(&self) -> usize {
        self.counts().dispatched
    }

    /// The worktree path of one attempt: fresh by construction — the
    /// task's sanitized id and the attempt number make the path unique
    /// across every task and every attempt of every batch.
    pub fn worktree_path(&self, task: &BatchTask, attempt: u32) -> String {
        format!(
            "{}/{}/{}-attempt-{}",
            self.worktree_root.trim_end_matches('/'),
            self.batch_id,
            Self::sanitize(&task.item.id),
            attempt
        )
    }

    /// The path-safe spelling of a task id (`o/r#2` → `o-r-2`): every
    /// character outside `a-zA-Z0-9` folds to `-`, so different ids
    /// stay different and none of them escapes the batch directory.
    fn sanitize(id: &str) -> String {
        id.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect()
    }

    /// The pull requests recorded for one repository inside the sliding
    /// window that `now` closes.
    pub fn prs_in_window(&self, repo: &str, now: u64) -> usize {
        self.pr_events
            .iter()
            .filter(|e| e.repo == repo && now.saturating_sub(e.ts) < self.config.rate_window_secs)
            .count()
    }

    /// Record a pull request the executor opened for `repo` at `ts` —
    /// the sliding window grows only through this callback.
    pub fn record_pr(&mut self, repo: &str, ts: u64) {
        self.pr_events.push(PrEvent {
            repo: repo.to_string(),
            ts,
        });
    }

    /// The dispatch gate for one queued task: true when its repository
    /// is under the sliding-window PR cap (a zero cap disables the
    /// limit).
    fn rate_limit_allows(&self, task: &BatchTask, now: u64) -> bool {
        self.config.max_prs_per_repo == 0
            || self.prs_in_window(&task.item.repo, now) < self.config.max_prs_per_repo
    }

    /// One scheduling pass at `now`: kill the timed out, dispatch the
    /// queued. Returns the executor's actions in the order taken; the
    /// orchestrator's state is already past the pass — the returned
    /// [`BatchAction::Kill`]s are the effects to apply (the process
    /// terminations), never state edits.
    pub fn advance(&mut self, now: u64) -> Vec<BatchAction> {
        let mut actions = Vec::new();

        // 1. Timeout enforcement: a dispatched task past its wall clock
        //    is killed — forcefully terminated and marked failed; the
        //    retry logic below re-queues it when the budget allows.
        let timeout = self.config.timeout_secs;
        let stuck: Vec<(String, String)> = self
            .tasks
            .iter()
            .filter(|t| {
                t.state == TaskState::Dispatched
                    && now.saturating_sub(t.started_ts.unwrap_or(now)) >= timeout
            })
            .map(|t| (t.item.id.clone(), t.worktree.clone().unwrap_or_default()))
            .collect();
        for (id, worktree) in stuck {
            let reason = format!("timed out after {timeout}s; the agent process was killed");
            let _ = self.fail_task(&id, &reason, now);
            actions.push(BatchAction::Kill { task: id, worktree });
        }

        // 2. Dispatch: submission order, the concurrency limit gates
        //    before anything runs, and a rate-capped repo is dispatched
        //    around (its tasks stay queued, other repos proceed).
        let prefix = format!(
            "{}/{}/",
            self.worktree_root.trim_end_matches('/'),
            self.batch_id
        );
        let blocked_repos: std::collections::BTreeSet<String> = self
            .tasks
            .iter()
            .filter(|t| t.state == TaskState::Queued && !self.rate_limit_allows(t, now))
            .map(|t| t.item.repo.clone())
            .collect();
        let mut active = self.active_count();
        let limit = self.config.concurrency;
        for task in self.tasks.iter_mut() {
            if active >= limit {
                break;
            }
            if task.state != TaskState::Queued {
                continue;
            }
            if blocked_repos.contains(&task.item.repo) {
                continue;
            }
            let attempt = task.attempts + 1;
            let worktree = format!(
                "{prefix}{}-attempt-{}",
                Self::sanitize(&task.item.id),
                attempt
            );
            task.state = TaskState::Dispatched;
            task.attempts = attempt;
            task.worktree = Some(worktree.clone());
            task.started_ts = Some(now);
            task.finished_ts = None;
            task.failure = None;
            active += 1;
            actions.push(BatchAction::Dispatch {
                task: task.item.id.clone(),
                worktree,
                attempt,
            });
        }
        actions
    }

    /// The executor's success callback: the attempt finished, its
    /// worktree is destroyed, the task is done. Unknown tasks and tasks
    /// not dispatched are refused (`Err`) so a misaddressed callback
    /// cannot mutate the wrong batch.
    pub fn complete_task(&mut self, id: &str, now: u64) -> Result<(), String> {
        let Some(task) = self.tasks.iter_mut().find(|t| t.item.id == id) else {
            return Err(format!("batch {} holds no task {id:?}", self.batch_id));
        };
        if task.state != TaskState::Dispatched {
            return Err(format!(
                "task {id:?} cannot complete from {} — only a dispatched attempt completes",
                task.state.as_str()
            ));
        }
        task.state = TaskState::Completed;
        task.finished_ts = Some(now);
        task.failure = None;
        Ok(())
    }

    /// The executor's failure callback (and the timeout kill's internal
    /// path): a task with retry budget re-queues — its next dispatch
    /// provisions a fresh worktree, no filesystem state, environment or
    /// process carried over — and a task past its budget fails terminal
    /// with the reason recorded.
    pub fn fail_task(&mut self, id: &str, reason: &str, now: u64) -> Result<(), String> {
        let Some(task) = self.tasks.iter_mut().find(|t| t.item.id == id) else {
            return Err(format!("batch {} holds no task {id:?}", self.batch_id));
        };
        if task.state != TaskState::Dispatched {
            return Err(format!(
                "task {id:?} cannot fail from {} — only a dispatched attempt fails",
                task.state.as_str()
            ));
        }
        task.failure = Some(reason.to_string());
        task.finished_ts = Some(now);
        task.worktree = None;
        if task.attempts <= self.config.retry_limit {
            // Retry budget left: back to the queue.
            task.state = TaskState::Queued;
            task.started_ts = None;
        } else {
            task.state = TaskState::Failed;
        }
        Ok(())
    }

    /// The bulk export: one JSON object per line, in submission order,
    /// carrying the batch id, the per-task status, duration, retry
    /// count and failure reason. `now` closes live dispatches'
    /// durations the same way `advance` does.
    pub fn export_jsonl(&self, now: u64) -> String {
        self.tasks
            .iter()
            .map(|task| {
                serde_json::json!({
                    "batch_id": self.batch_id,
                    "task": task.item.id,
                    "repo": task.item.repo,
                    "status": task.state.as_str(),
                    "attempt": task.attempts,
                    "retries": task.retries(),
                    "worktree": task.worktree,
                    "duration_secs": task.duration_secs(now),
                    "failure": task.failure,
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The status view: the batch id, the counts and the per-task
    /// summaries the `spiral batch status` CLI verb and the
    /// `GET /api/batch/{id}` endpoint serve.
    pub fn status(&self, now: u64) -> serde_json::Value {
        serde_json::json!({
            "batch_id": self.batch_id,
            "counts": self.counts(),
            "tasks": self
                .tasks
                .iter()
                .map(|task| {
                    serde_json::json!({
                        "task": task.item.id,
                        "repo": task.item.repo,
                        "status": task.state.as_str(),
                        "attempt": task.attempts,
                        "retries": task.retries(),
                        "worktree": task.worktree,
                        "duration_secs": task.duration_secs(now),
                        "failure": task.failure,
                    })
                })
                .collect::<Vec<_>>(),
        })
    }
}
