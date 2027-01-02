//! spiral_core::recover — the turn-start checkpoint recovery (issue
//! #4683). A run interrupted mid-turn leaves the item at
//! [`ItemState::Interrupted`]: the work's own record stops with a status
//! the fold maps there (the harness kill and the budget refusal both
//! spell `interrupted`). Nothing walked it back, so the next job waited
//! behind a run that was never making progress, and the wait survived
//! every clock advance and queue resume.
//!
//! The recovery is the protocol that walks the interrupted work back to
//! a consistent state before the queue admits the next job:
//!
//!   - every interrupted run still sitting in interruption on the fresh
//!     projection is one pending run — the batch, not just the first
//!     run touched;
//!   - one recovery pass re-queues the item and leaves the settled cut
//!     ([`SETTLED_CUT`], kind `recovery_cut`) naming the run — the
//!     marker a pass must leave behind;
//!   - after every pass the projection is read again, never carried
//!     over: an absent or undefined cut marks an incomplete pass, and a
//!     projection that still names interruption keeps the run pending
//!     however the earlier effect looked;
//!   - the passes are bounded: past [`MAX_PASSES`] the run parks with
//!     its reason ([`PARK_REASON`]) instead of sitting in interruption
//!     forever.
//!
//! The projection is the state fold over the trace store's spans; every
//! read here is a fresh call, so a projection that another writer moved
//! between passes re-rules the next decision. Pure: takes data and
//! returns data — no I/O, no clock, no spawning (ADR-0001 D2); the
//! append, the queue push and the store read are the executor's edge
//! (`spiral_exec::runner` owns the stage's edge calls).

use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::{fold, ItemState};
use serde_json::Value;

/// The open kind of one recovery pass: the re-queue the fold reads
/// (kind `recovery_pass`).
pub const PASS_KIND: &str = "recovery_pass";
/// The settled cut a pass leaves: the marker whose absence means the
/// pass never completed (issue #4683's pitfall).
pub const SETTLED_CUT: &str = "recovery_cut";
/// The park the spent budget leaves: a reason on the record, never a
/// silent state that looks busy and is not.
pub const PARKED_KIND: &str = "recovery_parked";
/// The recovery passes one run may take before it parks.
pub const MAX_PASSES: u64 = 3;
/// Why a run parked: the budget spent and the projection never
/// confirmed the run settled.
pub const PARK_REASON: &str = "turn-start recovery: the run did not settle after 3 recovery passes";

/// The `attrs` key the recovery spans carry their run under — the run
/// whose interruption the pass or the cut names (the same spelling the
/// retry's records keep).
pub const OF_RUN_ATTR: &str = "of_run";
/// The `attrs` key the pass counts itself under — the durable attempt
/// count the budget reads back from the projection.
const ATTEMPTS_ATTR: &str = "attempts";

/// One run interrupted mid-turn whose recovery is still pending: the
/// interruption stands on the fresh projection and no marker answered
/// it yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRun {
    /// The interrupted run.
    pub run: u64,
    /// The work item the run carried.
    pub item: ItemRef,
    /// Where in `spans` the interruption stands (the scan order).
    pub at: usize,
}

/// Which state the projection names for the run's item right now. The
/// fold is the projection; only states where the run's work still needs
/// walking back keep the run pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Projection {
    /// The item still names interruption: the pass has no effect yet.
    Interrupted,
    /// The item left interruption — queued (the pass's re-queue), or
    /// anywhere else an operator moved it (parked, archived, in build).
    Settled,
}

/// The stage's choice for one pending run, on the spans as they stand
/// at this read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Directive {
    /// Perform (or repeat) a recovery pass: re-queue the item, leave
    /// the cut.
    Pass { run: u64 },
    /// The fresh projection confirms the run settled: the cut stands
    /// and the item no longer names interruption.
    Settled { run: u64 },
    /// The pass budget spent and the projection never confirmed: park
    /// the run with the reason.
    Park { run: u64, reason: &'static str },
}

/// The interruption status spells a run the harness or the dispatch
/// budget stopped (issue #217): `interrupted` from here on, the legacy
/// `timeout` spelling kept readable.
fn interrupted_finish(span: &Span) -> bool {
    span.kind == "run_finished"
        && matches!(
            span.attrs.get("status").and_then(Value::as_str),
            Some("interrupted") | Some("timeout")
        )
}

/// Every run interrupted mid-turn whose recovery is still pending, in
/// trace order — the batch. Pending means the interruption stands or
/// the pass's cut never landed, and no park answered: a run the
/// projection already settled (cut and fold agreed) or one that parked
/// is not pending. The read is the scan's own: whatever lands in the
/// store after this call is the next call's truth.
pub fn pending_runs(spans: &[Span]) -> Vec<PendingRun> {
    let mut pending = Vec::new();
    for (at, span) in spans.iter().enumerate() {
        if !interrupted_finish(span) {
            continue;
        }
        let Some(run) = span.run else {
            continue;
        };
        let Some(item) = &span.item else {
            continue;
        };
        // A parked run is answered; the others stay pending until a cut
        // stands AND the projection confirms the two agree.
        if !no_park_after(spans, run, at) || settled(spans, run, item) {
            continue;
        }
        if pending.iter().any(|one: &PendingRun| one.run == run) {
            continue;
        }
        pending.push(PendingRun {
            run,
            item: item.clone(),
            at,
        });
    }
    pending
}

/// Whether the fresh projection confirms the run settled: the settled
/// cut stands and the item's fold no longer names interruption.
fn settled(spans: &[Span], run: u64, item: &ItemRef) -> bool {
    settled_cut(spans, run).is_some() && projection_of(spans, item) == Projection::Settled
}

/// Whether no `recovery_parked` span answered this interruption later
/// than `from` — a parked run never returns to pending (the fold names
/// the state that rule keeps, this gate keeps the marker's truth).
fn no_park_after(spans: &[Span], run: u64, from: usize) -> bool {
    !spans[from..]
        .iter()
        .any(|span| span.kind == PARKED_KIND && span.run == Some(run))
}

/// The projection of one item, read from the spans as they stand:
/// interruption or settled — the stage's compare target, consulted
/// fresh at every pass (issue #4683: never the first effect trusted).
pub fn projection_of(spans: &[Span], item: &ItemRef) -> Projection {
    let own: Vec<Span> = spans
        .iter()
        .filter(|span| span.item.as_ref() == Some(item))
        .cloned()
        .collect();
    projected_state_of(&own)
}

fn projected_state_of(own: &[Span]) -> Projection {
    let view = fold(own);
    if view.state == Some(ItemState::Interrupted) {
        Projection::Interrupted
    } else {
        Projection::Settled
    }
}

/// The settled cut of one run, as the fresh spans carry it: `None` is
/// an INCOMPLETE pass — the marker is missing or undefined, and an
/// undefined marker is never read as a successful pass (issue #4683).
/// A cut that stands before the run's own interruption is not this
/// recovery's (an old round's marker behind a new interruption).
pub fn settled_cut(spans: &[Span], run: u64) -> Option<usize> {
    let finish = spans
        .iter()
        .position(|span| span.run == Some(run) && interrupted_finish(span))?;
    let cut = spans
        .iter()
        .position(|span| span.kind == SETTLED_CUT && span.run == Some(run))?;
    (cut > finish).then_some(cut)
}

/// How many recovery passes the projection says this run already took —
/// the durable attempt count, read fresh with everything else (the
/// budget is the projection's own memory, so an executor restart
/// inherits it).
pub fn attempted_passes(spans: &[Span], run: u64) -> u64 {
    spans
        .iter()
        .filter(|span| span.kind == PASS_KIND && span.run == Some(run))
        .count() as u64
}

/// The stage's choice for one pending run, on the spans as they stand
/// at this read:
///
/// - no settled cut ([`settled_cut`] = `None`) — the pass is
///   incomplete, never success: pass again while [`MAX_PASSES`] allows;
/// - a settled cut that stands, but the projection still names
///   interruption — the pass's effect did not hold: pass again;
/// - a settled cut and the projection out of interruption —
///   [`Directive::Settled`]; the queue may advance;
/// - otherwise the budget spent — [`Directive::Park`] with the reason.
pub fn decide(spans: &[Span], pending: &PendingRun) -> Directive {
    let cut = settled_cut(spans, pending.run);
    let settled = cut.is_some() && projection_of(spans, &pending.item) == Projection::Settled;
    if settled {
        return Directive::Settled { run: pending.run };
    }
    if attempted_passes(spans, pending.run) >= MAX_PASSES {
        return Directive::Park {
            run: pending.run,
            reason: PARK_REASON,
        };
    }
    Directive::Pass { run: pending.run }
}

/// The two spans one recovery pass appends: the pass itself first (the
/// fold's re-queue), then the settled cut naming it — stamped strictly
/// after the pass, so any reader's canonical order sees the marker
/// behind the work it settled.
pub fn pass_spans(run: u64, item: &ItemRef, epoch: f64, attempts: u64, factory: &str) -> [Span; 2] {
    let mut pass = run_span(
        run,
        item,
        epoch,
        PASS_KIND,
        format!("recovery-pass|{factory}|{run}|{epoch}"),
        factory,
    );
    pass.attrs.insert(OF_RUN_ATTR.to_string(), Value::from(run));
    pass.attrs
        .insert(ATTEMPTS_ATTR.to_string(), Value::from(attempts));
    let mut cut = run_span(
        run,
        item,
        epoch + 1.0,
        SETTLED_CUT,
        format!("recovery-cut|{factory}|{run}|{epoch}"),
        factory,
    );
    cut.attrs.insert(OF_RUN_ATTR.to_string(), Value::from(run));
    [pass, cut]
}

/// The park one exhausted run receives: the reason on the record — the
/// fold reads it as the park's status note, and the fleet view shows a
/// parked run instead of one stuck in interruption.
pub fn parked_span(run: u64, item: &ItemRef, epoch: f64, reason: &str, factory: &str) -> Span {
    let mut span = run_span(
        run,
        item,
        epoch,
        PARKED_KIND,
        format!("recovery-park|{factory}|{run}|{epoch}"),
        factory,
    );
    span.attrs.insert(OF_RUN_ATTR.to_string(), Value::from(run));
    span.attrs.insert("reason".to_string(), Value::from(reason));
    span
}

fn run_span(
    run: u64,
    item: &ItemRef,
    epoch: f64,
    kind: &str,
    signature: String,
    factory: &str,
) -> Span {
    Span::new(
        span_id("spiral", &signature),
        crate::lifecycle::iso(Some(epoch)).unwrap_or_else(|| format!("{epoch}")),
        Some(item.clone()),
        Some(run),
        Stage::Run,
        kind,
        "spiral",
        factory,
        serde_json::Map::new(),
    )
}

/// The re-queue job one pass re-queues — the shape the force-start and
/// retry jobs keep (the queue's own intake record), so the item
/// re-enters the line exactly as the intake's events do.
pub fn job(item: &ItemRef, pass_span: &Span, epoch: f64) -> crate::intake::IntakeJob {
    crate::intake::IntakeJob {
        item: item.clone(),
        event: "recovery".into(),
        action: "recovery_pass".into(),
        delivery: pass_span.id.clone(),
        queued_epoch: epoch,
        payload: None,
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: Option::None,
    }
}

/// The fail-closed read of a span's own epoch: the stamp floor the
/// recovery's appends must clear, so a pass always lands strictly after
/// the interruption it settles — the canonical order every fresh read
/// relies on. `None` when the trail does not say (the caller stamps
/// with its clock and hopes for the best, as the other appenders do).
pub fn stamp_floor(spans: &[Span], pending: &PendingRun) -> Option<f64> {
    let span = spans.get(pending.at)?;
    let epoch = crate::lifecycle::to_epoch_scalar(Some(&Value::from(span.ts.clone())))?;
    epoch.is_finite().then_some(epoch + 1.0)
}

/// The marker a span must carry for the protocol's reads: its run is
/// `span.run`, falling back to the attrs' `of_run` — the fail-closed
/// kind the store's other readers keep (an unreadable marker is
/// undefined, and an undefined marker is never a settled one).
pub fn of_run(span: &Span) -> Option<u64> {
    span.run
        .or_else(|| span.attrs.get(OF_RUN_ATTR).and_then(Value::as_u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FACTORY: &str = "test-factory";

    fn item(name: &str) -> ItemRef {
        format!("masoudghanbarii/{name}#7")
            .parse()
            .expect("owner/repo#issue")
    }

    /// One interrupted run: a start, then the finish whose status the
    /// fold reads as interruption (the harness kill's own spelling).
    fn interrupted_spans(name: &str, run: u64, at: f64) -> Vec<Span> {
        [
            started(&item(name), run, at),
            finished(&item(name), run, "interrupted", at + 1.0),
        ]
        .into_iter()
        .collect()
    }

    /// A successful run: the projection left interruption long ago, so
    /// the run never asks recovery for anything.
    fn completed(name: &str, run: u64, at: f64) -> Vec<Span> {
        [
            started(&item(name), run, at),
            finished(&item(name), run, "success", at + 1.0),
        ]
        .into_iter()
        .collect()
    }

    fn started(item: &ItemRef, run: u64, at: f64) -> Span {
        let mut span = run_span(
            run,
            item,
            at,
            "run_started",
            format!("start|{run}|{at}"),
            FACTORY,
        );
        span.attrs.insert("status".into(), json!("in_flight"));
        span
    }

    fn finished(item: &ItemRef, run: u64, status: &str, at: f64) -> Span {
        let mut span = run_span(
            run,
            item,
            at,
            "run_finished",
            format!("finish|{run}|{status}|{at}"),
            FACTORY,
        );
        span.attrs.insert("status".into(), json!(status));
        span
    }

    fn joined(all: Vec<Vec<Span>>) -> Vec<Span> {
        all.into_iter().flatten().collect()
    }

    fn landed(spans: &mut Vec<Span>, pass: [Span; 2]) {
        spans.extend(pass);
    }

    /// The batch: every interrupted run is pending, and only those — a
    /// successful run and an unfinished start are not (acceptance 3,
    /// #4683).
    #[test]
    fn a_batch_names_every_interrupted_run() {
        let spans = joined(vec![
            // Run 7's interruption stands later in the trace than run
            // 11's — the trace order never rules what is pending, the
            // interruption does.
            interrupted_spans("a", 7, 5.0),
            interrupted_spans("b", 11, 2.0),
            interrupted_spans("c", 13, 9.0),
            completed("d", 15, 1.0),
            vec![started(&item("e"), 17, 1.0)],
        ]);
        let runs: Vec<u64> = pending_runs(&spans).iter().map(|one| one.run).collect();
        assert_eq!(runs, [7, 11, 13], "the batch, in trace order");
    }

    /// The single and the pair read the same batch logic one run at a
    /// time: each pending run decides on its own, the batch path is
    /// what serves them, and the trivial path is the batch path at
    /// length one (acceptance 8).
    #[test]
    fn one_and_two_interruptions_take_the_batch_path() {
        let single = joined(vec![interrupted_spans("a", 7, 1.0)]);
        assert_eq!(pending_runs(&single).len(), 1);
        assert_eq!(
            decide(&single, &pending_runs(&single)[0]),
            Directive::Pass { run: 7 }
        );

        let pair = joined(vec![
            interrupted_spans("a", 7, 1.0),
            interrupted_spans("b", 11, 2.0),
        ]);
        let pending = pending_runs(&pair);
        assert_eq!(pending.len(), 2);
        for one in &pending {
            assert_eq!(decide(&pair, one), Directive::Pass { run: one.run });
        }
    }

    /// The settled cut: present after its own interruption, missing for
    /// a run that never took a pass, and never borrowed from another
    /// run's marker (issue #4683: an undefined cut is an unfinished
    /// pass, never a success).
    #[test]
    fn an_undefined_cut_is_an_incomplete_pass() {
        let mut first = joined(vec![interrupted_spans("a", 7, 1.0)]);
        landed(&mut first, pass_spans(7, &item("a"), 10.0, 1, FACTORY));
        assert!(settled_cut(&first, 7).is_some(), "the cut stands");

        let mut second = joined(vec![interrupted_spans("b", 9, 1.0)]);
        let [their_pass, _their_cut] = pass_spans(9, &item("b"), 10.0, 1, FACTORY);
        second.push(their_pass);
        assert!(
            settled_cut(&second, 9).is_none(),
            "another run's pass is not this run's cut"
        );
        assert_eq!(
            decide(&second, &pending_runs(&second)[0]),
            Directive::Pass { run: 9 },
            "success is never reported from an undefined marker"
        );
    }

    /// One pass re-queues the item, and the read that follows it
    /// settles the run: the compare target is the projection the fold
    /// holds right now (issue #4683: never the first effect trusted).
    #[test]
    fn a_pass_is_followed_by_a_fresh_read() {
        let mut spans = joined(vec![interrupted_spans("a", 7, 1.0)]);
        landed(&mut spans, pass_spans(7, &item("a"), 10.0, 1, FACTORY));
        assert_eq!(
            projection_of(&spans, &item("a")),
            Projection::Settled,
            "the pass's own span folds the item out of interruption"
        );
        let pending = PendingRun {
            run: 7,
            item: item("a"),
            at: 1,
        };
        assert_eq!(decide(&spans, &pending), Directive::Settled { run: 7 });
    }

    /// The projection mutated between passes: a writer pushed the item
    /// back into interruption after the pass landed. The cut stands,
    /// the fresh read still names interruption, so the stage re-passes
    /// until the budget spends, then parks - one budget per run, and
    /// the batch carries every interruption (acceptance 9 and #4683's
    /// no-cache rule).
    #[test]
    fn a_mutated_projection_re_passes_until_the_budget_parks() {
        let mut spans = joined(vec![interrupted_spans("a", 7, 1.0)]);
        // Round 1: the pass lands and the projection settles.
        landed(&mut spans, pass_spans(7, &item("a"), 10.0, 1, FACTORY));
        assert_eq!(projection_of(&spans, &item("a")), Projection::Settled);
        // The mutation: a new run interrupted mid-turn pushes the item
        // back — the cut stands, the projection does not confirm.
        spans.extend(interrupted_spans("a", 8, 14.0));
        let pending = pending_runs(&spans);
        let runs: Vec<u64> = pending.iter().map(|one| one.run).collect();
        assert_eq!(runs, [7, 8], "the fresh read re-rules: both runs pending");
        assert_eq!(decide(&spans, &pending[0]), Directive::Pass { run: 7 });

        // Rounds 2 and 3 re-pass run 7; every round's fresh mutation
        // keeps naming interruption.
        for (round, other) in [(2_u64, 9_u64), (3_u64, 10_u64)] {
            let at = 10.0 + round as f64 * 10.0;
            landed(&mut spans, pass_spans(7, &item("a"), at, round, FACTORY));
            spans.extend(interrupted_spans("a", other, at + 4.0));
        }
        let pending = pending_runs(&spans);
        let runs: Vec<u64> = pending.iter().map(|one| one.run).collect();
        assert_eq!(runs, [7, 8, 9, 10], "the whole batch, on fresh reads");
        assert_eq!(
            decide(&spans, &pending[0]),
            Directive::Park {
                run: 7,
                reason: PARK_REASON,
            },
            "run 7's budget spent; the park is the honest state"
        );
        assert_eq!(
            decide(&spans, &pending[1]),
            Directive::Pass { run: 8 },
            "the budget is each run's own, read from the spans"
        );
        // The park lands for run 7 only: it leaves pending, and the
        // batch still carries its own interruptions.
        spans.push(parked_span(7, &item("a"), 50.0, PARK_REASON, FACTORY));
        let pending = pending_runs(&spans);
        let runs: Vec<u64> = pending.iter().map(|one| one.run).collect();
        assert_eq!(runs, [8, 9, 10], "a parked run never returns pending");
        // Those passes run on their own budgets, and the queue advances
        // when none of them is pending.
        landed(&mut spans, pass_spans(8, &item("a"), 60.0, 1, FACTORY));
        landed(&mut spans, pass_spans(9, &item("a"), 61.0, 1, FACTORY));
        landed(&mut spans, pass_spans(10, &item("a"), 62.0, 1, FACTORY));
        assert!(
            pending_runs(&spans).is_empty(),
            "the queue advances: no run stuck in interruption"
        );
    }

    /// The stall reads pending at any clock: the stage's truth is the
    /// projection's spans, never the clock, so the wait behind an
    /// interrupted run survives every advance until the stage clears
    /// it (acceptance 7).
    #[test]
    fn a_stall_reads_pending_at_any_clock() {
        let spans = joined(vec![
            interrupted_spans("a", 7, 1.0),
            vec![started(&item("b"), 9, 2.0)],
        ]);
        for now in [1.0, 3_600.0, 1_000_000.0] {
            let pending = pending_runs(&spans);
            assert!(
                pending.iter().any(|one| one.run == 7),
                "the stalled run reads pending at {now}"
            );
        }
    }
}
