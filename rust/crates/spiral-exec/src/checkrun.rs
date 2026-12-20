//! spiral-exec::checkrun — the check-run twin of the commit status
//! (issue #253). The verification flow (ADR-0001 D6.4, issue #26)
//! speaks GitHub's commit-status vocabulary; developers' merge
//! confidence, though, reads the PR's check runs — the same fact in
//! GitHub's richer shape, with a spinner while the assessment runs
//! and a terminal conclusion when it completes. This module publishes
//! that shape: [`GitHub::set_status`](crate::github::GitHub::set_status)
//! stays the source of truth, and every status write rides a matching
//! check run.
//!
//! The contracts, each one a regression test in
//! `tests/checkrun_tests.rs`:
//!
//! - the external id is stable — a deterministic pure function of the
//!   work item and the attempt ([`external_id`]), so a retry after an
//!   interrupted creation finds the half-created run by listing the
//!   commit's check runs ([`GitHub::check_runs`]) instead of
//!   duplicating it;
//! - a terminal run is never reopened — a delayed `in_progress`
//!   write ([`Phase::Started`]) onto a completed run is skipped, not
//!   written, so a slow pending can never turn a delivered result
//!   back into a spinner;
//! - a completed success is never downgraded — recovery replays of a
//!   `failure` write onto a run that already concluded `success` are
//!   skipped ([`SkipReason::DowngradeGuard`]); the current state is
//!   read before anything is written;
//! - superseded attempts do not leave stale spinners — a caller that
//!   knows the earlier cycles passes them as [`Request::stale`], and
//!   a still-running check run of a superseded cycle is completed as
//!   `cancelled` ("superseded"), while an already-terminal one is
//!   left untouched;
//! - permission failures retry with a bound — a `403`-shaped gh error
//!   ([`is_permission`]) makes the write retry ([`Request::attempts`])
//!   times before the typed [`PublishError::Permission`] carries it
//!   back; everything else — including a dead repository or
//!   organization (`404`-shaped) — surfaces immediately, never
//!   silently dropped;
//! - terminal results deliver to the commit they verify — the
//!   publish targets [`Request::sha`], the verified commit, never a
//!   branch's moved-forward head.
//!
//! The executor wires this into the verification flow: every
//! [`Action::SetStatus`](spiral_core::decide::Action::SetStatus) write
//! publishes its twin on the same commit — a pending status as
//! [`Phase::Started`], the verdict as [`Phase::Succeeded`] or
//! [`Phase::Failed`]. An action whose check run failed re-runs on a
//! later pass (`action_failed`), the next attempt recovering through
//! the stable external id. Test fakes only (ADR-0001 D2); every
//! effect goes through [`GitHub`].

use crate::github::{GhError, GitHub};
use std::fmt;

/// Why a requested write did not happen — the quiet outcomes that are
/// correct, not failures (issue #253). A skip is read off the state
/// that is already there, before anything was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// A terminal run stands and the request was an `in_progress`
    /// write ( [`Phase::Started`]): the delayed pending may not reopen
    /// a delivered result.
    TerminalStands,
    /// The run already concluded `success` and the request was a
    /// `failure` write: recovery never downgrades a success.
    DowngradeGuard,
    /// The run already carries the requested terminal conclusion:
    /// nothing to write, the replay is a no-op.
    AlreadyTerminal,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SkipReason::TerminalStands => {
                f.write_str("terminal stands; a delayed pending never reopens it")
            }
            SkipReason::DowngradeGuard => {
                f.write_str("success stands; recovery never downgrades it to failure")
            }
            SkipReason::AlreadyTerminal => f.write_str("already at the requested conclusion"),
        }
    }
}

/// What one publish did (issue #253). `id` is the run the request
/// governed — created, updated, found or superseded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// The check run's id on the repository (the one written, kept, or
    /// recovered).
    pub id: u64,
    /// The write, or why none happened.
    pub written: Result<(), SkipReason>,
    /// The ids of the superseded cycles' still-running runs this
    /// publish completed as `cancelled`.
    pub superseded: Vec<u64>,
}

/// The phase the check run moves to (issue #253): GitHub's spinner
/// during the assessment and the terminal conclusions at its end.
/// Maps from the commit-status vocabulary of the verification flow —
/// `pending`/`success`/`failure` — one-to-one. Issue #211 adds the
/// merge-confidence assessment's inconclusive verdict: a trace where
/// neither verifiable signal has spoken yet is a completed `neutral`
/// run, the honest middle between a spinner and a verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// The assessment is running: the run goes (or stays)
    /// `in_progress` — the spinner developers watch.
    Started,
    /// The assessment delivered a pass: `completed` + `success`.
    Succeeded,
    /// The assessment delivered a rejection: `completed` + `failure`.
    Failed,
    /// The assessment delivered nothing readable yet (issue #211):
    /// `completed` + `neutral` — no spinner held open, no fake red.
    Neutral,
}

impl Phase {
    /// The output title the phase lands with — the line under the
    /// check's name (issue #253).
    pub fn title(&self) -> &'static str {
        match self {
            Phase::Started => "Verification in progress",
            Phase::Succeeded => "Verification passed",
            Phase::Failed => "Verification failed",
            Phase::Neutral => "No signal to assess yet",
        }
    }

    /// The conclusion the phase completes with, `None` while the run
    /// stays `in_progress` (issue #253).
    pub fn conclusion(&self) -> Option<&'static str> {
        match self {
            Phase::Started => None,
            Phase::Succeeded => Some("success"),
            Phase::Failed => Some("failure"),
            Phase::Neutral => Some("neutral"),
        }
    }
}

/// Why one check-run publish could not happen (issue #253). Typed so
/// the executor records the `Display` form in `action_failed`'s
/// `attrs.error`, and so a permission problem is visible as such —
/// bounded, named, never silently dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishError {
    /// Every allowed attempt hit GitHub's permission wall (a
    /// `403`-shaped gh error): a token without `checks:write`, an
    /// integration without scopes. `attempts` is the written bound;
    /// `source` is the last error.
    Permission { attempts: u32, source: GhError },
    /// The gh call failed otherwise — a dead repository or
    /// organization (`404`), a timeout, a parse miss. Surface as-is,
    /// without retrying: only the permission shape retries, everything
    /// else is real, immediate news.
    Gh(GhError),
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PublishError::Permission { attempts, source } => {
                write!(f, "check run refused ({attempts} attempts): {source}")
            }
            PublishError::Gh(e) => write!(f, "check run: {e}"),
        }
    }
}

impl std::error::Error for PublishError {}

/// One earlier verification cycle the publish supersedes (issue
/// #253): the commit it was keyed to and the external id it wrote.
/// A still-running run under it is completed `cancelled`; a terminal
/// one is left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stale<'a> {
    /// The commit the earlier cycle's check run attached to.
    pub sha: &'a str,
    /// The earlier cycle's stable external id.
    pub external_id: &'a str,
}

/// One check-run publish's request (issue #253). Everything the
/// write needs to be deterministic — and everything recovery needs to
/// be idempotent — rides on the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request<'a> {
    /// The repository, `owner/name`.
    pub repo: &'a str,
    /// The check's display name — the status context (`spiral/verify`).
    pub name: &'a str,
    /// The stable external id this publisher's writes match on
    /// ([`external_id`] or [`verification_external_id`]).
    pub external_id: &'a str,
    /// The commit the run attaches to: the verified commit, whatever
    /// the branch does afterwards (the pitfall: terminal results are
    /// delivered to the commit they verified, never the moved head).
    pub sha: &'a str,
    /// The phase the run moves to.
    pub phase: Phase,
    /// The request's summary — the check's output body (the status's
    /// description line).
    pub summary: &'a str,
    /// The earlier cycles this publish supersedes (issue #253), when
    /// the caller tracks them.
    pub stale: &'a [Stale<'a>],
    /// How many attempts a permission-shaped failure may take: one
    /// try plus at most this-many-minus-one retries, per write. Set
    /// [`ATTEMPTS`] unless the caller knows better.
    pub attempts: u32,
}

/// The default write-attempt bound (issue #253): three — one try and
/// two bounded retries. More than that and the token genuinely has
/// no permission; the error goes up instead of looping.
pub const ATTEMPTS: u32 = 3;

/// The stable external id of one work item's attempt (issue #253):
/// `spiral:{work_item}:a{attempt}` — deterministic, so the same
/// attempt's retry and the recovery search land on the same id, and
/// a superseded attempt's id never collides with its successor's.
pub fn external_id(work_item: &str, attempt: u32) -> String {
    format!("spiral:{work_item}:a{attempt}")
}

/// The stable external id of one verification cycle (issue #253):
/// `spiral:{work_item}:verify:{sha}`. The verification flow keys to a
/// commit head — every push is a new cycle, each cycle's writes share
/// one id whatever the executor's action attempts did, and the
/// recovery after an interrupted publish finds the exact run.
pub fn verification_external_id(work_item: &str, sha: &str) -> String {
    format!("spiral:{work_item}:verify:{sha}")
}

/// The stable external id of one merge-confidence assessment (issue
/// #211): `spiral:{work_item}:merge:{sha}` — the same per-commit key
/// the verification cycle uses. One assessed commit owns exactly one
/// merge-confidence run on that commit: a re-assessment updates it by
/// the recovery search, a force-push starts a new id, and a replayed
/// event for an abandoned head can never touch the new head's run.
pub fn confidence_external_id(work_item: &str, sha: &str) -> String {
    format!("spiral:{work_item}:merge:{sha}")
}

/// Whether a gh failure is the permission shape (issue #253): a
/// `403`, an integration's "Resource not accessible", a plain
/// `Forbidden`. Only this shape retries — bounded — because it is
/// the one that can transiently ride a token refresh; the rest is
/// ground truth to carry back.
pub fn is_permission(error: &GhError) -> bool {
    let matches = |haystack: &str| {
        let hay = haystack.to_lowercase();
        hay.contains("403") || hay.contains("forbidden") || hay.contains("resource not accessible")
    };
    match error {
        GhError::Failed { stderr } => matches(stderr),
        _ => false,
    }
}

/// One bounded write or read (issue #253): call `op` up to `attempts`
/// times when the failure is the permission shape, hand the typed
/// [`PublishError`] back otherwise — immediately for a non-permission
/// error, after the bound for a persistent permission one.
fn bounded<T>(
    mut op: impl FnMut() -> Result<T, GhError>,
    attempts: u32,
) -> Result<T, PublishError> {
    if attempts == 0 {
        return Err(PublishError::Permission {
            attempts: 0,
            source: GhError::Json("zero attempts asked for the write".into()),
        });
    }
    let mut left = attempts;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            // Bounded: retry only within the budget, then surface.
            Err(source) if is_permission(&source) => {
                left -= 1;
                if left == 0 {
                    return Err(PublishError::Permission { attempts, source });
                }
            }
            Err(source) => return Err(PublishError::Gh(source)),
        }
    }
}

/// Publish the check run the request asks for (issue #253), and
/// supersede the request's stale cycles first.
///
/// The order matters: the stale cycles are cleaned before the write,
/// so a recovery that interrupts between the steps leaves at worst a
/// superseded-but-pending twin plus a fresh write, never the reverse
/// (a new spinner over an old one's replacement).
pub fn publish(gh: &dyn GitHub, request: &Request) -> Result<Published, PublishError> {
    // 1. The superseded cycles: a still-running run under an earlier
    //    external id is completed `cancelled`; an already-terminal one
    //    is left exactly as it stands (the pitfall: superseded
    //    attempts must not leave stale pending checks — and must not
    //    be rewritten either).
    let mut superseded = Vec::new();
    for stale in request.stale {
        // Defensive: a cycle keyed to the request's own commit is the
        // current one, never stale — the recovery below would find
        // both under the same head.
        if stale.sha == request.sha {
            continue;
        }
        let found = bounded(|| gh.check_runs(request.repo, stale.sha), request.attempts)?
            .into_iter()
            .find(|run| run.external_id.as_deref() == Some(stale.external_id));
        if let Some(run) = found {
            if run.is_completed() {
                continue;
            }
            let updated = bounded(
                || {
                    gh.update_check_run(
                        request.repo,
                        run.id,
                        "Superseded",
                        "superseded by a newer verification run",
                        Some("cancelled"),
                    )
                },
                request.attempts,
            )?;
            superseded.push(updated.id);
        }
    }

    // 2. The recovery read: the run under *this* external id, on this
    //    commit — found, kept, or created in one place.
    let existing = bounded(
        || gh.check_runs(request.repo, request.sha),
        request.attempts,
    )?
    .into_iter()
    .find(|run| run.external_id.as_deref() == Some(request.external_id));
    match existing {
        // 2a. A terminal run stands: respect it. A delayed pending
        //     never reopens it; a recovery never downgrades its
        //     success; the matching terminal replay is a no-op.
        Some(run) if run.is_completed() => {
            let keep = match request.phase {
                Phase::Started => Some(SkipReason::TerminalStands),
                Phase::Succeeded if run.conclusion.as_deref() == Some("success") => {
                    Some(SkipReason::AlreadyTerminal)
                }
                Phase::Failed if run.conclusion.as_deref() == Some("failure") => {
                    Some(SkipReason::AlreadyTerminal)
                }
                Phase::Neutral if run.conclusion.as_deref() == Some("neutral") => {
                    Some(SkipReason::AlreadyTerminal)
                }
                // The downgrade guard: the run already concluded
                // `success`; a recovered failure write may not clobber
                // it (issue #253's pitfall — a replay never downgrades
                // a delivered pass). Issue #211: neither may an
                // inconclusive one — `neutral` is weaker news than a
                // delivered pass, so it never rewrote one either.
                Phase::Failed if run.conclusion.as_deref() == Some("success") => {
                    Some(SkipReason::DowngradeGuard)
                }
                Phase::Neutral if run.conclusion.as_deref() == Some("success") => {
                    Some(SkipReason::DowngradeGuard)
                }
                // A success recovers any non-success conclusion (a
                // cancelled supersede, a timed-out run) — the pass is
                // the final fact for this id. A failure recovers every
                // other non-success state, and a neutral recovers
                // everything weaker than a pass.
                _ => None,
            };
            match keep {
                Some(reason) => Ok(Published {
                    id: run.id,
                    written: Err(reason),
                    superseded,
                }),
                None => write(gh, request, run.id, &mut superseded),
            }
        }
        // 2b. Found, still running: the interrupted create's half
        //     work. Update by id — never a second create for the same
        //     external id.
        Some(run) => write(gh, request, run.id, &mut superseded),
        // 2c. No run under the id: create it.
        None => {
            let run = bounded(
                || {
                    gh.create_check_run(
                        request.repo,
                        request.sha,
                        request.name,
                        request.external_id,
                        (request.phase.title(), request.summary),
                        request.phase.conclusion(),
                    )
                },
                request.attempts,
            )?;
            Ok(Published {
                id: run.id,
                written: Ok(()),
                superseded,
            })
        }
    }
}

/// The write of an existing (found or recovered) run to the phase
/// (issue #253): `in_progress` refreshes the spinner, a conclusion
/// completes the run.
fn write(
    gh: &dyn GitHub,
    request: &Request,
    id: u64,
    superseded: &mut Vec<u64>,
) -> Result<Published, PublishError> {
    let run = bounded(
        || {
            gh.update_check_run(
                request.repo,
                id,
                request.phase.title(),
                request.summary,
                request.phase.conclusion(),
            )
        },
        request.attempts,
    )?;
    Ok(Published {
        id: run.id,
        written: Ok(()),
        superseded: std::mem::take(superseded),
    })
}
