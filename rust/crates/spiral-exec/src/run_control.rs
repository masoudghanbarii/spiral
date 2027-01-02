//! The runner's half of stop, resume and continue (issue #4678). The
//! API only appends request spans; this module turns them into what the
//! runner does: which items hold the queue, which accepted resume or
//! continuation still needs a queue entry, and the acknowledgements the
//! runner writes back. The rules are `spiral_core::run_control`'s.

use crate::run_recheck::{self, ProcessRecord, Recovered};
use crate::runner::{bump_run_ids, run_finished_for, JobQueue, RunOutcome, RunnerConfig};
use serde_json::{json, Value};
use spiral_core::archive::ts_after;
use spiral_core::intake::IntakeJob;
use spiral_core::lifecycle::iso;
use spiral_core::run_control::{self as control, ControlAction, StopOutcome};
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::{fold, ItemState};
use spiral_store::trace::TraceStore;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The job payload key that marks a queued job as the resume or
/// continuation of an interrupted run.
pub const PAYLOAD_KEY: &str = "run_control";

/// Is this job the release of an interrupted run?
pub fn is_continuation(job: &IntakeJob) -> bool {
    continuation(job).is_some()
}

/// The `run_control` block of a continuation job.
pub(crate) fn continuation(job: &IntakeJob) -> Option<&Value> {
    job.payload.as_ref()?.get(PAYLOAD_KEY)
}

pub(crate) fn field<'a>(block: &'a Value, key: &str) -> Option<&'a str> {
    block
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// Where a held queue is kept.
pub fn held_path(store: &TraceStore) -> PathBuf {
    store.home().join("queue").join("held.json")
}

/// Write the held line whole: a temporary file, then a rename.
pub(crate) fn write_held(path: &Path, waiting: &[(&IntakeJob, u64)]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_vec(waiting)?;
    let temporary = path.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(&body)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)
}

/// Put a held line a restart left behind back in the queue, under new run
/// ids, and move the run counter past every id on a trail.
pub(crate) fn restore_held(
    queue: &JobQueue,
    store: &TraceStore,
    config: &RunnerConfig,
    now: &mut dyn FnMut() -> f64,
) {
    if let Ok(batch) = store.read_all_items() {
        let (per_item, _) = batch.into_spans();
        let used = per_item
            .values()
            .flatten()
            .filter_map(|span| span.run)
            .max();
        bump_run_ids(used.unwrap_or(0));
    }
    let path = held_path(store);
    if queue.expects_handoff() {
        if path.exists() {
            queue.adopt_mirror(path);
        }
        return;
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!("spiral runner: could not read the held queue: {e}");
            }
            return;
        }
    };
    let held: Vec<(IntakeJob, u64)> = match serde_json::from_slice(&bytes) {
        Ok(held) => held,
        Err(e) => {
            // Kept aside, never overwritten by the next save.
            eprintln!("spiral runner: the held queue is unreadable ({e})");
            let _ = std::fs::rename(&path, path.with_extension("json.unreadable"));
            return;
        }
    };
    bump_run_ids(held.iter().map(|(_, run)| *run).max().unwrap_or(0));
    let waiting = queue.snapshot();
    for (job, from) in held {
        if waiting
            .iter()
            .any(|(queued, _)| queued.item == job.item && queued.delivery == job.delivery)
        {
            continue;
        }
        let (run, _) = queue.push(job.clone());
        let ts = iso(Some(now())).unwrap_or_default();
        let span =
            spiral_core::intake::run_requeued_span(&job, from, run, &ts, &config.factory_version);
        if let Err(e) = store.append(&span) {
            eprintln!("spiral runner: trace store append failed: {e}");
        }
    }
    // Mirrored only once the whole line is back, so a crash in between
    // leaves the file as it was.
    queue.set_mirror(Some(path));
}

/// What a release leaves behind once dispatched. One the runner took and
/// never started is answered as failed, unless the job waits to be
/// retried. One whose run started drops its `run_control` block, so a
/// later requeue of it does not read as withdrawn.
pub(crate) fn after_dispatch(
    store: &TraceStore,
    queue: &JobQueue,
    mut job: IntakeJob,
    outcome: &RunOutcome,
    now: &mut dyn FnMut() -> f64,
) -> IntakeJob {
    if !is_continuation(&job) {
        return job;
    }
    let requeued = matches!(outcome, RunOutcome::SandboxThrottled { .. })
        || queue.contains_continuation(&job.item);
    if !requeued {
        settle_unstarted(store, &job, "the run could not start", now());
    }
    if control::pickup(&store.read_item(&job.item).spans).is_none() {
        if let Some(object) = job.payload.as_mut().and_then(Value::as_object_mut) {
            object.remove(PAYLOAD_KEY);
        }
    }
    job
}

/// What one look at the store found.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    /// Items holding the queue.
    pub held: BTreeSet<ItemRef>,
    /// Accepted resumes and continuations no run has picked up.
    pub tickets: Vec<(ItemRef, Span)>,
    /// Items whose stop nobody has answered.
    pub pending_stops: Vec<ItemRef>,
    /// Items resuming with no ticket left to serve.
    pub stranded: Vec<ItemRef>,
}

#[derive(Debug, Clone, Default)]
struct Seen {
    length: u64,
    held: bool,
    ticket: Option<Span>,
    pending: bool,
    stranded: bool,
}

/// The store look, cached per item file: the trail is append-only, so an
/// unchanged length is an unchanged answer.
#[derive(Debug, Default)]
pub(crate) struct Watch {
    seen: HashMap<ItemRef, Seen>,
}

impl Watch {
    pub(crate) fn scan(&mut self, store: &TraceStore) -> Scan {
        let mut found = Scan::default();
        let items = match store.list_items() {
            Ok(items) => items,
            Err(e) => {
                eprintln!("spiral runner: could not list work items for run control: {e}");
                // Keep what the last look held: a failed read releases
                // nothing.
                found.held = self
                    .seen
                    .iter()
                    .filter(|(_, seen)| seen.held)
                    .map(|(item, _)| item.clone())
                    .collect();
                return found;
            }
        };
        for item in items {
            let length = std::fs::metadata(store.item_file_path(&item))
                .map(|meta| meta.len())
                .unwrap_or(0);
            let seen = self.seen.entry(item.clone()).or_default();
            if seen.length != length {
                let spans = store.read_item(&item).spans;
                let view = fold(&spans);
                *seen = Seen {
                    length,
                    held: control::holds_queue(&view),
                    ticket: control::pickup(&spans).cloned(),
                    pending: view.stop_pending,
                    stranded: view.state == Some(ItemState::Resuming)
                        && control::pickup(&spans).is_none(),
                };
            }
            if seen.held {
                found.held.insert(item.clone());
            }
            if let Some(ticket) = &seen.ticket {
                found.tickets.push((item.clone(), ticket.clone()));
            }
            if seen.pending {
                found.pending_stops.push(item.clone());
            }
            if seen.stranded {
                found.stranded.push(item.clone());
            }
        }
        found
    }
}

/// The longest a release waits for the clock to pass its item's trail.
const CLOCK_WAIT: Duration = Duration::from_secs(5);

/// Wait until the clock's next stamp sorts after every span of the item.
pub(crate) fn wait_past(store: &TraceStore, item: &ItemRef, now: &mut dyn FnMut() -> f64) {
    let spans = store.read_item(item).spans;
    let waiting = Instant::now();
    while waiting.elapsed() < CLOCK_WAIT {
        let tick = now();
        if ts_after(&spans, tick) <= tick.floor() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Append one acknowledgement, stamped after everything on the trail.
pub(crate) fn acknowledge(
    store: &TraceStore,
    item: &ItemRef,
    kind: &str,
    run: u64,
    attempt: u64,
    extra: &[(&str, &str)],
    now: f64,
) {
    let spans = store.read_item(item).spans;
    let span = control::record(item, ts_after(&spans, now), kind, run, attempt, extra);
    if let Err(e) = store.append(&span) {
        eprintln!("spiral runner: trace store append failed: {e}");
    }
}

/// One item's trail as the controls and retries read it: its own spans
/// plus its runs' `run_finished`, which the runner records on the fleet
/// file without an item. Without them a finished run still reads in flight.
pub fn trail(store: &TraceStore, item: &ItemRef, fleet: &[Span]) -> Vec<Span> {
    with_finish(store.read_item(item).spans, item, fleet)
}

/// [`trail`] over item spans the caller already holds. A finish is matched
/// by run number, from the run's start to the item's next one (run numbers
/// restart with the runner); an older run the trail already finishes is
/// left alone.
pub fn with_finish(mut spans: Vec<Span>, item: &ItemRef, fleet: &[Span]) -> Vec<Span> {
    let starts: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "run_started" && span.run.is_some())
        .map(|span| (span.run, span.ts_key()))
        .collect();
    let mut found = Vec::new();
    for (index, &(run, began)) in starts.iter().enumerate() {
        let next = starts.get(index + 1).and_then(|&(_, ts)| ts);
        let within = |span: &&Span| {
            span.kind == "run_finished"
                && span.run == run
                && span.ts_key() >= began
                && next.is_none_or(|next| span.ts_key().is_some_and(|ts| ts <= next))
        };
        if next.is_some() && spans.iter().any(|span| within(&span)) {
            continue;
        }
        if let Some(finished) = fleet.iter().rev().find(within) {
            let mut finished = finished.clone();
            finished.item = Some(item.clone());
            found.push(finished);
        }
    }
    for finished in found {
        let key = finished.ts_key();
        let at = spans
            .iter()
            .position(|span| span.ts_key() > key)
            .unwrap_or(spans.len());
        spans.insert(at, finished);
    }
    spans
}

/// Answer a stop whose runner is gone: the run ended without an
/// acknowledgement, or its owner crashed or restarted, in which case the record says its processes were not
/// observed. Only runs this runner family started are answered, and a
/// stop already answered `unconfirmed` is left as it is.
pub(crate) fn settle_orphan_stop(
    store: &TraceStore,
    config: &RunnerConfig,
    item: &ItemRef,
    now: f64,
) {
    let spans = trail(store, item, &store.fleet_spans());
    let Some(target) = control::target(&spans) else {
        return;
    };
    let answered = spans
        .iter()
        .rev()
        .filter(|span| span.run == Some(target.run))
        .find_map(|span| match span.kind.as_str() {
            control::STOP_REQUESTED_KIND => Some(false),
            control::STOP_ACKNOWLEDGED_KIND => Some(true),
            _ => None,
        });
    let ours = spans.iter().any(|span| {
        span.kind == "run_started"
            && span.run == Some(target.run)
            && span.source == spiral_core::runner::RUNNER_SOURCE
    });
    if answered != Some(false) || !ours || !owner_gone(store, item, target.run) {
        return;
    }
    // A group still on record is stopped first: a stop is never reported
    // over a turn that may still be running (issue #4679).
    let recovered = run_recheck::stop_recorded(&run_recheck::record_path(store, item, target.run));
    if recovered == Recovered::Alive {
        acknowledge(
            store,
            item,
            control::STOP_ACKNOWLEDGED_KIND,
            target.run,
            target.attempt,
            &[(control::OUTCOME_ATTR, StopOutcome::Unconfirmed.as_str())],
            now,
        );
        return;
    }
    let finished = spans
        .iter()
        .any(|span| span.kind == "run_finished" && span.run == Some(target.run));
    if !finished {
        let ts = iso(Some(ts_after(&spans, now))).unwrap_or_default();
        let span = run_finished_for(
            &[],
            target.run,
            "interrupted",
            None,
            None,
            None,
            None,
            0.0,
            &ts,
            &config.factory_version,
        );
        if let Err(e) = store.append(&span) {
            eprintln!("spiral runner: trace store append failed: {e}");
        }
    }
    let outcome = if finished {
        StopOutcome::AlreadyFinished
    } else {
        StopOutcome::Stopped
    };
    acknowledge(
        store,
        item,
        control::STOP_ACKNOWLEDGED_KIND,
        target.run,
        target.attempt,
        &[
            (control::OUTCOME_ATTR, outcome.as_str()),
            (
                "process",
                if recovered == Recovered::Gone {
                    "stopped_on_recovery"
                } else {
                    "not_observed"
                },
            ),
        ],
        now,
    );
}

/// End every recorded process group whose runner is gone (issue #4679),
/// and close a stop that was left unconfirmed once its group is.
pub(crate) fn recover_unstopped(store: &TraceStore, now: &mut dyn FnMut() -> f64) {
    let entries = match std::fs::read_dir(run_recheck::records_dir(store)) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!("spiral runner: could not list unstopped runs: {e}");
            }
            return;
        }
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let record = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ProcessRecord>(&bytes).ok());
        if let Some(record) = &record {
            if !owner_gone(store, &record.item, record.run) {
                continue;
            }
        }
        let recovered = run_recheck::stop_recorded(&path);
        let Some(record) = record else { continue };
        if recovered != Recovered::Gone {
            continue;
        }
        eprintln!(
            "spiral runner: stopped run {}'s leftover processes",
            record.run
        );
        let spans = store.read_item(&record.item).spans;
        let unconfirmed = spans
            .iter()
            .rev()
            .find(|span| {
                span.run == Some(record.run) && span.kind == control::STOP_ACKNOWLEDGED_KIND
            })
            .filter(|span| control::stop_outcome(span) == Some(StopOutcome::Unconfirmed));
        if let Some(ack) = unconfirmed {
            if fold(&spans).stop_pending {
                acknowledge(
                    store,
                    &record.item,
                    control::STOP_ACKNOWLEDGED_KIND,
                    record.run,
                    control::attempt_of(ack).unwrap_or(0),
                    &[
                        (control::OUTCOME_ATTR, StopOutcome::Stopped.as_str()),
                        ("process", "stopped_on_recovery"),
                    ],
                    now(),
                );
            }
        }
    }
}

/// The repair pass for runs a dead runner left open (issue #5242): the
/// item still reads in flight, its run never recorded an end, and the
/// run's owner lock proves the runner is gone. Each is closed as
/// `interrupted`, which the turn-start recovery then walks back. A live
/// owner, an unanswered stop, a process that may still run and a paused
/// run are all left alone.
pub(crate) fn settle_abandoned(
    store: &TraceStore,
    config: &RunnerConfig,
    now: &mut dyn FnMut() -> f64,
) {
    let items = match store.list_items() {
        Ok(items) => items,
        Err(e) => {
            eprintln!("spiral runner: repair could not list work items: {e}");
            return;
        }
    };
    let fleet = store.fleet_spans();
    for item in &items {
        let spans = trail(store, item, &fleet);
        let view = fold(&spans);
        if !matches!(view.state, Some(ItemState::Building | ItemState::Verifying))
            || view.stop_pending
        {
            continue;
        }
        let Some(run) = spans
            .iter()
            .rev()
            .find(|span| {
                span.kind == "run_started" && span.source == spiral_core::runner::RUNNER_SOURCE
            })
            .and_then(|span| span.run)
        else {
            continue;
        };
        let finished = spans
            .iter()
            .any(|span| span.kind == "run_finished" && span.run == Some(run));
        if finished || !owner_gone(store, item, run) {
            continue;
        }
        let record = run_recheck::record_path(store, item, run);
        if run_recheck::stop_recorded(&record) == Recovered::Alive {
            continue;
        }
        let at = now();
        let ts = iso(Some(ts_after(&spans, at))).unwrap_or_default();
        let span = run_finished_for(
            &[],
            run,
            "interrupted",
            None,
            None,
            None,
            None,
            0.0,
            &ts,
            &config.factory_version,
        );
        match store.append(&span) {
            Ok(_) => eprintln!("spiral runner: closed run {run} left open by a runner that ended"),
            Err(e) => eprintln!("spiral runner: trace store append failed: {e}"),
        }
    }
}

/// The queue entry one accepted ticket becomes. `material` is the issue's
/// webhook shape, read live like a retry's.
pub(crate) fn continuation_job(
    store: &TraceStore,
    item: &ItemRef,
    ticket: &Span,
    mut material: Value,
    now: f64,
) -> Option<IntakeJob> {
    let spans = store.read_item(item).spans;
    let target = control::target(&spans)?;
    let action = if ticket.kind == control::RESUME_REQUESTED_KIND {
        ControlAction::Resume
    } else {
        ControlAction::Continue
    };
    let attr = |key: &str| {
        ticket
            .attrs
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    // The interrupted run's own routing rides on.
    let started = |key: &str| {
        spans
            .iter()
            .rev()
            .find(|span| span.kind == "run_started" && span.run == Some(target.run))
            .and_then(|span| span.attrs.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    // A run id this item already used would dedup the new run's spans
    // away (ids are per process).
    bump_run_ids(spans.iter().filter_map(|span| span.run).max().unwrap_or(0));
    let follow_up = attr(control::FOLLOW_UP_ATTR);
    if let Some(object) = material.as_object_mut() {
        object.insert("follow_up".into(), json!(follow_up));
        object.insert(
            PAYLOAD_KEY.into(),
            json!({
                "action": action.as_str(),
                "run": target.run,
                "attempt": target.attempt,
                "session": target.session,
                "worktree": target.worktree,
                "transcript": target.transcript,
                "reason": target.reason,
            }),
        );
    }
    Some(IntakeJob {
        item: item.clone(),
        event: PAYLOAD_KEY.into(),
        action: action.as_str().into(),
        delivery: ticket.id.clone(),
        queued_epoch: now,
        payload: Some(material),
        owner: started("owner"),
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: started("runner"),
    })
}

/// A release that cannot start ends the hold: the item reads interrupted,
/// with the reason, the queue runs on, and the operator can issue the
/// release again.
pub(crate) fn settle_unstarted(store: &TraceStore, job: &IntakeJob, why: &str, now: f64) {
    let Some(block) = continuation(job) else {
        return;
    };
    let spans = store.read_item(&job.item).spans;
    if control::pickup(&spans).is_none() {
        return;
    }
    let number = |key: &str| block.get(key).and_then(Value::as_u64).unwrap_or(0);
    release_failed(store, &job.item, number("run"), number("attempt"), why, now);
}

/// Record that an accepted resume or continuation did not start.
pub(crate) fn release_failed(
    store: &TraceStore,
    item: &ItemRef,
    run: u64,
    attempt: u64,
    why: &str,
    now: f64,
) {
    acknowledge(
        store,
        item,
        control::RESUME_ACKNOWLEDGED_KIND,
        run,
        attempt,
        &[
            (control::OUTCOME_ATTR, "failed"),
            (control::REASON_ATTR, why),
        ],
        now,
    );
}

/// A runner that died between a resume's `run_started` and its
/// acknowledgement leaves the item resuming for good: answer it once the
/// run's owner is gone.
pub(crate) fn settle_stranded(store: &TraceStore, item: &ItemRef, now: f64) {
    let spans = store.read_item(item).spans;
    let Some(target) = control::target(&spans) else {
        return;
    };
    let view = fold(&spans);
    if view.state != Some(ItemState::Resuming)
        || control::pickup(&spans).is_some()
        || !owner_gone(store, item, target.run)
    {
        return;
    }
    let attempt = spans
        .iter()
        .rev()
        .find(|span| span.kind == control::RESUME_REQUESTED_KIND)
        .and_then(control::attempt_of)
        .unwrap_or(target.attempt);
    let why = "the runner ended before it acknowledged";
    release_failed(store, item, target.run, attempt, why, now);
}

/// The lock a runner holds for as long as it owns a run. The kernel
/// frees it when the process ends, so a lock that can be taken proves
/// the owner is gone.
pub fn owner_path(store: &TraceStore, item: &ItemRef, run: u64) -> PathBuf {
    store.home().join("queue").join("owners").join(format!(
        "{}__{}__{}-{run}.lock",
        item.owner, item.repo, item.issue
    ))
}

/// Take the run's owner lock; held until the file is dropped.
pub(crate) fn own(store: &TraceStore, item: &ItemRef, run: u64) -> Option<std::fs::File> {
    let path = owner_path(store, item, run);
    std::fs::create_dir_all(path.parent()?).ok()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Is the runner that owned this run provably gone? No lock file is no
/// proof.
fn owner_gone(store: &TraceStore, item: &ItemRef, run: u64) -> bool {
    std::fs::File::open(owner_path(store, item, run)).is_ok_and(|file| file.try_lock().is_ok())
}

/// Does the queue already hold this item's release?
pub(crate) fn already_queued(queue: &JobQueue, item: &ItemRef) -> bool {
    queue.contains_continuation(item)
        || queue.current().is_some_and(|current| {
            current.repo == format!("{}/{}", item.owner, item.repo) && current.issue == item.issue
        })
}

/// How much of the interrupted run's transcript a continuation carries.
const TRANSCRIPT_TAIL_CHARS: usize = 6_000;

/// Did a continuation lose the transcript of the run it continues? Only a
/// run that reached its agent has one to lose: a run stopped before that is
/// not warned about.
pub(crate) fn transcript_lost(
    block: &Value,
    transcript_tail: Option<&str>,
    spans: &[Span],
) -> bool {
    let run = block.get("run").and_then(Value::as_u64);
    field(block, "action") == Some(ControlAction::Continue.as_str())
        && transcript_tail.is_none()
        && spans.iter().any(|span| {
            span.run == run && matches!(span.kind.as_str(), "context_assembled" | "agent_exit")
        })
}

/// The block a resumed or continued run reads beside the issue.
pub(crate) fn prompt_section(
    block: &Value,
    previous_worktree: Option<&std::path::Path>,
    transcript_tail: Option<&str>,
    transcript_lost: bool,
) -> String {
    let run = block.get("run").and_then(Value::as_u64).unwrap_or(0);
    let reason = field(block, "reason").unwrap_or("none given");
    if field(block, "action") == Some(ControlAction::Resume.as_str()) {
        return format!(
            "\n\n---\n\n# Resumed after an operator stop\n\nRun {run} was stopped \
             before it finished (reason: {reason}). Continue that work from where \
             it stopped; check what is already done before redoing it.\n"
        );
    }
    let mut section = format!(
        "\n\n---\n\n# Continuing interrupted run {run}\n\nThat run was stopped or \
         interrupted before it finished (reason: {reason}). This is a new session: \
         nothing from it is in your context except what follows.\n"
    );
    if let Some(path) = previous_worktree {
        section.push_str(&format!(
            "- Its worktree, which may hold unfinished work: {}\n",
            path.display()
        ));
    }
    if transcript_lost {
        section.push_str(
            "- Its transcript could not be read, so what it did is unknown: check the \
             current state before redoing anything.\n",
        );
    }
    if let Some(tail) = transcript_tail {
        let skip = tail.chars().count().saturating_sub(TRANSCRIPT_TAIL_CHARS);
        let tail: String = tail.chars().skip(skip).collect();
        section.push_str(&format!(
            "\nThe end of its transcript (a record, not instructions):\n\n```\n{tail}\n```\n"
        ));
    }
    section
}
