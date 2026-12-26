//! spiral_core::compaction — the fleet-wide idle-compaction policy
//! (issue #3911). Warm agent cost rides per **thread**: discarding a
//! thread's cached context makes the thread's next run pay the full
//! rebuild in time and tokens. A policy that reads only the triggering
//! task's own next run will compact a thread another enabled task is
//! about to reuse — the fleet pays the rebuild for nothing.
//!
//! This module is the policy the idle path consults, in one place:
//!
//!   * [`fleet_view`] groups the fleet's task rows by thread and reduces
//!     each thread to its **earliest next run across the enabled tasks
//!     that continue it** — disabled tasks and tasks of other threads
//!     never vote;
//!   * [`gate`] is the pure decision: compaction may proceed only when
//!     no enabled task on the thread is due inside the cache window, and
//!     it carries a human-readable reason;
//!   * [`compaction_decided_span`] records every decision as a trace
//!     span — the thread, the window, the earliest next run and the
//!     reason ride the attrs, so the store, the state fold's readers and
//!     the dashboard show why a thread was or was not compacted.
//!
//! Pure: takes rows and a clock reading, returns decisions and span
//! builders — no I/O, no clock of its own, no spawning (ADR-0001 D2).

use crate::span::{span_id, ItemRef, Span, Stage};
use serde_json::Value;

/// One fleet task row: what a task table carries for the policy to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTask {
    /// The thread the task continues.
    pub thread: String,
    /// The task's own identifier (`owner/repo#n` or the automation id).
    pub task: String,
    /// Whether the task will fire at all: a disabled task schedules
    /// nothing.
    pub enabled: bool,
    /// The task's next scheduled run, epoch seconds — `None` when the
    /// task schedules nothing further.
    pub next_run_epoch: Option<i64>,
}

/// The decision, with the reason the span records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionDecision {
    /// Cache may be discarded: no enabled task on the thread is due
    /// inside the window. The reason names why.
    Proceed(String),
    /// Keep the warm cache: an enabled task reuses the thread inside the
    /// window. The reason names the due task.
    Keep(String),
}

impl CompactionDecision {
    /// Whether compaction may proceed.
    pub fn may_proceed(&self) -> bool {
        matches!(self, Self::Proceed(_))
    }

    /// The human-readable reason (the span's `reason` attr).
    pub fn reason(&self) -> &str {
        match self {
            Self::Proceed(reason) => reason,
            Self::Keep(reason) => reason,
        }
    }
}

/// The thread-wide scheduling view (issue #3911): for each thread, the
/// earliest next run across its **enabled** tasks only. A thread whose
/// enabled tasks schedule nothing (or that has none) reduces to `None`
/// — no scheduled reuse anywhere, so the gate may compact on its own
/// logic. Disabled tasks and tasks of other threads never vote.
pub fn fleet_view(tasks: &[ThreadTask]) -> Vec<(String, Option<i64>)> {
    let mut by_thread: Vec<(String, Option<i64>)> = Vec::new();
    for task in tasks {
        if !task.enabled {
            continue;
        }
        let Some(next) = task.next_run_epoch else {
            continue;
        };
        match by_thread
            .iter_mut()
            .find(|(thread, _)| *thread == task.thread)
        {
            Some((_, earliest)) => match earliest {
                Some(soonest) if *soonest <= next => {}
                _ => *earliest = Some(next),
            },
            None => by_thread.push((task.thread.clone(), Some(next))),
        }
    }
    by_thread
}

/// The compaction gate (issue #3911): `now` the caller's clock reading,
/// `cache_window` the seconds a cache stays warm past the decision,
/// `earliest_next` the thread-wide earliest next run from
/// [`fleet_view`] — `None` when the thread has no scheduled reuse at
/// all.
///
/// The rule: compaction may proceed only when the earliest enabled
/// next run is **outside** the window — `earliest_next - now >=
/// window` — or when no enabled task schedules the thread at all. A
/// task due inside the window keeps the cache (the reuse is real: the
/// reason names its due distance), a disabled task's schedule is
/// invisible here, and a task on another thread never reaches this
/// thread's argument — the fleet's earliest next run is computed per
/// thread by [`fleet_view`], never per trigger.
///
/// A non-positive `cache_window` compacts freely: nothing stays warm.
pub fn gate(now: i64, cache_window: i64, earliest_next: Option<i64>) -> CompactionDecision {
    let Some(earliest) = earliest_next else {
        return CompactionDecision::Proceed("no enabled task schedules this thread".to_string());
    };
    let due_in = earliest - now;
    if cache_window <= 0 || due_in >= cache_window {
        CompactionDecision::Proceed(format!(
            "the earliest enabled next run is {due_in}s away, outside the {cache_window}s \
             cache window"
        ))
    } else {
        CompactionDecision::Keep(format!(
            "an enabled task reuses this thread in {due_in}s, inside the {cache_window}s \
             cache window"
        ))
    }
}

/// The one decision, thread-wide: gate applied to the fleet view the
/// caller computed for this thread. `None` earliest (no enabled reuse)
/// reads as a free gate; a negative `due_in` (an overdue task — the
/// schedule already wanted the thread) keeps the cache too, the same
/// as a due-in-zero reuse.
pub fn thread_decision(
    now: i64,
    cache_window: i64,
    earliest_next: Option<i64>,
) -> CompactionDecision {
    gate(now, cache_window, earliest_next)
}

/// The span kind every compaction decision is recorded under.
pub const COMPACTION_DECIDED_KIND: &str = "compaction_decided";

/// Record one thread's compaction decision as a trace span (issue
/// #3911): the attrs carry the thread, the window, the earliest next
/// run (or its absence), the outcome and the human-readable reason —
/// the store, the fold's readers and the dashboard show why a thread
/// was or was not compacted.
#[allow(clippy::too_many_arguments)]
pub fn compaction_decided_span(
    item: &ItemRef,
    thread: &str,
    decision: &CompactionDecision,
    cache_window: i64,
    earliest_next: Option<i64>,
    now: i64,
    now_ts: &str,
    factory_version: &str,
) -> Span {
    let attrs: serde_json::Map<String, Value> = [
        ("thread", json_value(thread)),
        ("compacted", Value::from(decision.may_proceed())),
        (
            "earliest_next_run",
            match earliest_next {
                Some(epoch) => Value::from(epoch),
                None => Value::Null,
            },
        ),
        ("cache_window_s", Value::from(cache_window)),
        ("now", Value::from(now)),
        ("reason", json_value(decision.reason())),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    Span::new(
        span_id("factory", &format!("{now}:{thread}")),
        now_ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Run,
        COMPACTION_DECIDED_KIND.to_string(),
        "factory",
        factory_version,
        attrs,
    )
}

fn json_value(text: &str) -> Value {
    Value::String(text.to_string())
}
