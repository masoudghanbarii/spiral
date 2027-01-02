//! spiral_exec::quota_hold - the runner's half of holding child results
//! for a parent paused on a usage limit (issue #4686).
//!
//! The rules are [`spiral_core::quota_hold`]'s; this module reads and
//! writes the two stores they live in - the retry record and the
//! parent's trace - and posts the comments a person reads. Every move
//! that must see the record and the holds agree runs under the retry
//! store's writer lock.

use crate::github::GitHub;
use spiral_core::quota::{self, Handover, RetryCheckpoint, RetryStatus};
use spiral_core::quota_hold::{self as hold, FinishedChild, HeldResult, HoldResume, Settlement};
use spiral_core::runner::{report_comment, Phase};
use spiral_core::span::{ItemRef, Span};
use spiral_store::retry_store::RetryStore;
use spiral_store::trace::TraceStore;

/// The most of a child's own report a held result carries.
const SUMMARY_MAX_CHARS: usize = 4_000;

/// How a wait ends without a resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Cancelled,
    Expired,
    /// This run of the same item started in the paused one's place.
    Superseded(u64),
}

impl Ending {
    fn status(self) -> RetryStatus {
        match self {
            Ending::Cancelled => RetryStatus::Cancelled,
            Ending::Expired => RetryStatus::Expired,
            Ending::Superseded(_) => RetryStatus::Superseded,
        }
    }

    /// The release's reason, and the status a paused grandparent reads.
    fn reason(self) -> &'static str {
        match self {
            Ending::Cancelled => "quota_cancelled",
            Ending::Expired => "quota_expired",
            Ending::Superseded(_) => "parent_run_replaced",
        }
    }
}

/// How the run a resume started ended, as the results it was handed see
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeEnd {
    /// A model read them.
    Consumed,
    /// The run paused on the quota again: the next wait holds them.
    PausedAgain,
    /// The run failed, or was lost: they go to their owner.
    Lost(&'static str),
}

/// The stores and the voice one hold operation needs.
pub struct Holds<'a> {
    pub github: &'a dyn GitHub,
    pub store: &'a TraceStore,
    pub marker: &'a str,
    pub factory_version: &'a str,
}

impl Holds<'_> {
    fn retries(&self) -> Option<RetryStore> {
        match RetryStore::open(self.store.home()) {
            Ok(retries) => Some(retries),
            Err(error) => {
                eprintln!("spiral runner: holds: the retry store did not open ({error})");
                None
            }
        }
    }

    fn append(&self, span: &Span) {
        if let Err(error) = self.store.append(span) {
            eprintln!(
                "spiral runner: holds: the {} span was not written ({error})",
                span.kind
            );
        }
    }

    fn save(&self, retries: &RetryStore, record: &RetryCheckpoint) {
        if let Err(error) = retries.save(record) {
            eprintln!(
                "spiral runner: holds: wait `{}` was not saved ({error})",
                record.token
            );
        }
    }

    fn comment(&self, item: &ItemRef, phase: Phase, run: u64, message: &str) {
        let repo = format!("{}/{}", item.owner, item.repo);
        let body = report_comment(phase, run, "none", message, self.marker);
        if let Err(error) = self.github.comment(&repo, item.issue, &body) {
            eprintln!("spiral runner: holds: the comment on {item} failed ({error})");
        }
    }

    // ---------------------------------------------------- the intercept

    /// A child run finished: when the run that created its item is paused
    /// on a usage limit, the result is held against that pause and the
    /// parent is left alone. Answers the pause's token when it held one.
    ///
    /// Nothing here enqueues: a paused parent's only way back to the
    /// queue is its own wait.
    pub fn intercept(&self, item: &ItemRef, run: u64, status: &str, ts: &str) -> Option<String> {
        let spans = self.store.read_item(item).spans;
        let (creator, created) = hold::creation(&spans)?;
        let retries = self.retries()?;
        let (parent, token) = self.paused_parent(&retries, item, creator, created)?;
        // Read before the lock: the network never holds up a writer.
        let started = spans
            .iter()
            .rev()
            .find(|span| span.kind == "run_started" && span.run == Some(run))
            .map_or(ts, |span| span.ts.as_str());
        let summary = self.report_of(item, run, started).unwrap_or_else(|| {
            format!("run {run} ended `{status}`; no summary comment of it was found")
        });
        let child = FinishedChild {
            item: item.clone(),
            run,
            status: status.to_string(),
            summary,
        };
        let _lock = self.lock(&retries)?;
        let record = open_record(&retries, &token)?;
        self.append(&hold::held_span(
            &parent,
            &record,
            &child,
            ts,
            self.factory_version,
        ));
        eprintln!(
            "spiral runner: run {run} of {item} finished `{status}` while its parent \
             {parent} is paused - the result is held under `{token}`"
        );
        Some(token)
    }

    fn lock(&self, retries: &RetryStore) -> Option<spiral_store::retry_store::RetryLock> {
        match retries.lock() {
            Ok(lock) => Some(lock),
            Err(error) => {
                eprintln!("spiral runner: holds: the retry store did not lock ({error})");
                None
            }
        }
    }

    /// The paused item whose run `creator` made the child, and its wait.
    fn paused_parent(
        &self,
        retries: &RetryStore,
        child: &ItemRef,
        creator: u64,
        created: &str,
    ) -> Option<(ItemRef, String)> {
        let records = match retries.list() {
            Ok(records) => records,
            Err(error) => {
                eprintln!("spiral runner: holds: the waits did not list ({error})");
                return None;
            }
        };
        records
            .into_iter()
            .filter(|record| record.status == RetryStatus::Open)
            .find_map(|record| {
                let parent = record.item.parse::<ItemRef>().ok()?;
                (parent != *child
                    && hold::owns_run(&self.store.read_item(&parent).spans, creator, created))
                .then_some((parent, record.token))
            })
    }

    /// The child's own summary comment for this run, bounded. Read from
    /// the run's start: run ids restart with the process, so an older
    /// comment can name the same one.
    fn report_of(&self, item: &ItemRef, run: u64, started: &str) -> Option<String> {
        let since = spiral_core::lifecycle::iso(spiral_core::stage_action::ts_epoch_s(started))?
            .replace("+00:00", "Z");
        let repo = format!("{}/{}", item.owner, item.repo);
        // One line names both: the runner's own closing note mentions the
        // summary comment too, and is not one.
        let needle = format!("· run {run} ·");
        let heading = |line: &str| line.contains(&needle) && line.contains("· summary");
        let body = self
            .github
            .trusted_comments_since(&repo, item.issue, &since)
            .ok()?
            .into_iter()
            .rev()
            .find(|body| body.lines().any(heading))?;
        // The heading line names the run; the report is what follows it.
        let report = body
            .replace(self.marker, "")
            .lines()
            .filter(|line| !line.contains(&needle))
            .collect::<Vec<_>>()
            .join("\n");
        let report: String = report.trim().chars().take(SUMMARY_MAX_CHARS).collect();
        (!report.is_empty()).then_some(report)
    }

    // --------------------------------------------------- the settlement

    /// Whether a due resume of `record` may run now. `current` is the
    /// `[holds] resume` setting, read once by the caller. `false` leaves
    /// the wait open for an operator, its new deadline recorded.
    pub fn may_resume(
        &self,
        item: &ItemRef,
        record: &RetryCheckpoint,
        current: HoldResume,
        now: f64,
        ts: &str,
    ) -> bool {
        let held = hold::outstanding(&self.store.read_item(item).spans, &record.token).len();
        let (decision, changed) = hold::settle(record, current, held);
        if changed {
            self.append(&hold::reevaluated_span(
                item,
                record,
                current,
                ts,
                self.factory_version,
            ));
        }
        let waits = decision == Settlement::AwaitConfirmation;
        let asks = waits && !record.awaiting_confirmation;
        if !changed && !asks {
            return !waits;
        }
        let deadline = now + hold::CONFIRM_WINDOW_SECONDS as f64;
        let updated = self.retries().and_then(|retries| {
            retries
                .update_open(&record.token, |open| {
                    open.hold_resume = current;
                    if asks {
                        open.awaiting_confirmation = true;
                        open.deadline_epoch = deadline;
                        open.deadline = spiral_core::lifecycle::iso(Some(deadline))
                            .unwrap_or_else(|| open.deadline.clone());
                    }
                })
                .map_err(|error| eprintln!("spiral runner: holds: {error}"))
                .ok()
                .flatten()
        });
        if let Some(open) = updated.filter(|_| asks) {
            self.append(&hold::awaiting_span(
                item,
                &open,
                held,
                ts,
                self.factory_version,
            ));
            self.comment(
                item,
                Phase::Checkpoint,
                record.run,
                &format!(
                    "The usage limit's window passed. {held} held child result(s) wait \
                     for a confirmation (`[holds] resume = \"confirm\"`).\n\n- Deliver \
                     them: `spiral holds confirm {token}`\n- End the wait: `spiral holds \
                     cancel {token}`\n- Without an answer by {deadline} the wait ends and \
                     the results go to their owner.",
                    token = open.token,
                    deadline = open.deadline,
                ),
            );
        }
        !waits
    }

    /// Whether an operator asked for the end of this open wait.
    pub fn cancel_requested(&self, token: &str) -> bool {
        self.retries()
            .and_then(|retries| open_record(&retries, token))
            .is_some_and(|open| open.cancel_requested_at.is_some())
    }

    /// The resume's settlement: the wait closes and every result it holds
    /// is delivered to `run` by one digest span. Answers what the run's
    /// one prompt must carry, or `None` when the wait is not this run's to
    /// resume: it ended, or an operator's cancel reached it since the
    /// caller looked. Nothing is written then, and the run must not start.
    pub fn deliver(
        &self,
        item: &ItemRef,
        token: &str,
        run: u64,
        ts: &str,
    ) -> Option<(RetryCheckpoint, Vec<HeldResult>)> {
        let retries = self.retries()?;
        let _lock = self.lock(&retries)?;
        let mut record =
            open_record(&retries, token).filter(|open| open.cancel_requested_at.is_none())?;
        self.append(&quota::resumed_span(
            item,
            run,
            token,
            record.attempt,
            ts,
            self.factory_version,
        ));
        let holds = hold::outstanding(&self.store.read_item(item).spans, token);
        // The record first: a crash before the digest leaves it in
        // flight, and the sweep hands the results to their owner.
        record.close(RetryStatus::Resumed, ts);
        record.handover = (!holds.is_empty()).then_some(Handover::InFlight);
        self.save(&retries, &record);
        if !holds.is_empty() {
            self.append(&hold::settled_span(
                item,
                &record,
                &holds,
                run,
                ts,
                self.factory_version,
            ));
        }
        Some((record, holds))
    }

    /// The resumed run ended: the results it was handed get their
    /// outcome. A no-op for a resume that carried none.
    pub fn finish_resume(&self, item: &ItemRef, token: &str, end: ResumeEnd, ts: &str) {
        let Some(retries) = self.retries() else {
            return;
        };
        let released = {
            let Some(_lock) = self.lock(&retries) else {
                return;
            };
            let Ok(Some(mut record)) = retries.load(token) else {
                return;
            };
            if record.handover != Some(Handover::InFlight) {
                return;
            }
            let released = match end {
                ResumeEnd::Lost(reason) => self.release(item, &record, reason, ts),
                ResumeEnd::Consumed | ResumeEnd::PausedAgain => None,
            };
            record.handover = Some(Handover::Settled);
            self.save(&retries, &record);
            released.map(|(owner, holds)| (record, owner, holds))
        };
        if let (Some((record, owner, holds)), ResumeEnd::Lost(reason)) = (released, end) {
            self.tell_owner(item, &record, &owner, &holds, reason);
        }
    }

    // ------------------------------------------------------- the endings

    /// Ends an open wait without a resume: its own span, the release of
    /// everything it holds, the closed record. When the paused item is
    /// itself the child of a paused parent, that parent is handed the
    /// ending as this item's result, so no level waits on a run that will
    /// never come back. Answers `false` when the wait was not open.
    pub fn end_wait(&self, item: &ItemRef, token: &str, ending: Ending, ts: &str) -> bool {
        let Some(retries) = self.retries() else {
            return false;
        };
        let (record, released) = {
            let Some(_lock) = self.lock(&retries) else {
                return false;
            };
            let Some(mut record) = open_record(&retries, token) else {
                return false;
            };
            let version = self.factory_version;
            self.append(&match ending {
                Ending::Cancelled => quota::cancelled_span(item, record.run, token, ts, version),
                Ending::Expired => quota::expired_span(item, record.run, token, ts, version),
                Ending::Superseded(by) => {
                    quota::superseded_span(item, record.run, token, by, ts, version)
                }
            });
            let released = self.release(item, &record, ending.reason(), ts);
            record.close(ending.status(), ts);
            self.save(&retries, &record);
            (record, released)
        };
        if let Some((owner, holds)) = released {
            self.tell_owner(item, &record, &owner, &holds, ending.reason());
        }
        match ending {
            Ending::Cancelled | Ending::Expired => {
                self.intercept(item, record.run, ending.reason(), ts);
            }
            // The item still has a run: that one reports when it ends.
            Ending::Superseded(by) => self.comment(
                item,
                Phase::Warn,
                by,
                &format!(
                    "Run {by} replaced run {run}, which was paused on a usage limit. The \
                     resume armed for it (`{token}`) is no longer valid and will not run.",
                    run = record.run,
                ),
            ),
        }
        true
    }

    /// Run `run` of `item` starts: every other wait armed for the item
    /// points at a run it replaces, and ends.
    pub fn supersede(
        &self,
        item: &ItemRef,
        run: u64,
        resumed: Option<&str>,
        now: &mut dyn FnMut() -> f64,
    ) {
        let Some(records) = self.retries().and_then(|retries| retries.list().ok()) else {
            return;
        };
        let name = item.to_string();
        for record in records {
            if record.status == RetryStatus::Open
                && record.item == name
                && Some(record.token.as_str()) != resumed
            {
                let ts = spiral_core::lifecycle::iso(Some(now())).unwrap_or_default();
                self.end_wait(item, &record.token, Ending::Superseded(run), &ts);
            }
        }
    }

    /// The release: one span for every result the wait has not resolved.
    /// Called under the lock.
    fn release(
        &self,
        item: &ItemRef,
        record: &RetryCheckpoint,
        reason: &str,
        ts: &str,
    ) -> Option<(String, Vec<HeldResult>)> {
        let spans = self.store.read_item(item).spans;
        let holds = hold::unresolved(&spans, &record.token);
        if holds.is_empty() {
            return None;
        }
        // The item's accountable owner, or the repository's: a release
        // always names someone.
        let owner = spiral_core::owners::first_in(&spans).unwrap_or_else(|| item.owner.to_string());
        self.append(&hold::released_span(
            item,
            record,
            &holds,
            &owner,
            reason,
            ts,
            self.factory_version,
        ));
        Some((owner, holds))
    }

    fn tell_owner(
        &self,
        item: &ItemRef,
        record: &RetryCheckpoint,
        owner: &str,
        holds: &[HeldResult],
        reason: &str,
    ) {
        let list: String = holds
            .iter()
            .map(|hold| {
                format!(
                    "\n- {} run {}: `{}`",
                    hold.child_item, hold.child_run, hold.status
                )
            })
            .collect();
        self.comment(
            item,
            Phase::Warn,
            record.run,
            &format!(
                "{} child result(s) were held for run {} and no run will read them \
                 (`{reason}`). Owner: {owner}. Each child's work is on its own issue; \
                 reopen this issue to start a fresh run.\n{list}",
                holds.len(),
                record.run,
            ),
        );
    }
}

fn open_record(retries: &RetryStore, token: &str) -> Option<RetryCheckpoint> {
    retries
        .load(token)
        .ok()
        .flatten()
        .filter(|record| record.status == RetryStatus::Open)
}
