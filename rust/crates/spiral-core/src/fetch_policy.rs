//! spiral_core::fetch_policy — the run-detail fetch's response policy
//! (issue #289). The run detail view reads the API with retries: a
//! transient fault (a dropped connection, a 500 that clears in a
//! second) is worth waiting for, a missing resource is not. The trap
//! the issue calls out: retrying a `404` with exponential backoff parks
//! the view for the full schedule — one, two, four seconds — before it
//! says the resource is gone. A `404` is an answer, not a fault: it is
//! terminal, returned immediately, with the not-found indication.
//!
//! The policy lives here (pure: statuses in, decisions out) so every
//! fetch loop — the dashboard's poll loop, any future API client — can
//! consult the same verdict, and the regression tests run against an
//! injected, never-real clock.
//!
//! Pure domain data — takes data, returns data (ADR-0001 D2).

/// The backoff the retriable responses wait on: the capped exponential
/// schedule the pull-request creation already uses (1, 2, 4, capped at
/// 8) — one schedule for the app, never a second one to disagree with.
pub use crate::workspace::backoff_secs;

/// Why a fetch ended without a body (issue #289). The not-found
/// indication the fetch loop carries back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Terminal {
    /// The resource does not exist (`404`): terminal, immediate — the
    /// backoff schedule is never entered.
    NotFound,
    /// Any other refused status (a `403`, a `410`): the server said no
    /// and will not say otherwise on retry 2, so the answer is
    /// terminal too.
    Refused {
        /// The status that refused the request.
        status: u16,
    },
}

/// What one response (or a transport failure, `None` status) tells the
/// fetch loop to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The read succeeded — render it.
    Complete,
    /// The read ended for good — surface it, retry nothing.
    Terminal(Terminal),
    /// A transient failure — wait `backoff_s` seconds and read again
    /// (`attempt` is the next attempt's 1-based number).
    Retry {
        /// The seconds to wait before the next read.
        backoff_s: u64,
        /// The 1-based number the next attempt carries.
        attempt: u32,
    },
}

/// How one fetch-with-retries ended (the driver's outcome).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The read succeeded.
    Complete,
    /// The read ended terminally — see [`Terminal`].
    Terminal(Terminal),
    /// Every attempt failed transiently; the loop gave up at the
    /// bound. `status` is the last retriable response's status (`None`
    /// when the last attempt was a transport failure), `attempts` the
    /// reads the loop spent.
    Exhausted {
        /// The last retriable response's status.
        status: Option<u16>,
        /// The reads the loop spent (1-based).
        attempts: u32,
    },
}

/// The policy's decision for one response (`Some(status)`) or one
/// transport failure (`None`, the connection never produced a status).
///
/// - 2xx readings are [`Verdict::Complete`];
/// - a `404` is [`Verdict::Terminal`] with [`Terminal::NotFound`] — the
///   issue's rule: never enter the backoff loop on a not-found;
/// - other 4xx are terminal refusals;
/// - `429`, the 5xx class and transport failures retry on the capped
///   exponential schedule.
pub fn retry_decision(status: Option<u16>, attempt: u32) -> Verdict {
    match status {
        Some(s) if (200..300).contains(&s) => Verdict::Complete,
        Some(404) => Verdict::Terminal(Terminal::NotFound),
        Some(429) | Some(500..=599) | None => Verdict::Retry {
            backoff_s: backoff_secs(attempt.max(1)) as u64,
            attempt: attempt.max(1) + 1,
        },
        Some(s) => Verdict::Terminal(Terminal::Refused { status: s }),
    }
}

/// The fetch loop the policy drives: at most `max_attempts` reads; each
/// verdict comes from [`retry_decision`], the wait from the schedule —
/// both injected (`sleep`), so no test ever waits a real second. The
/// `fetch` closure returns the response status, or `None` for a
/// transport failure; the body travels the closure's own receiver.
pub fn fetch_with_retry(
    fetch: &mut dyn FnMut() -> Option<u16>,
    sleep: &mut dyn FnMut(u64),
    max_attempts: u32,
) -> Outcome {
    let bound = max_attempts.max(1);
    let mut last_retriable = None;
    for attempt in 1..=bound {
        let status = fetch();
        match retry_decision(status, attempt) {
            Verdict::Complete => return Outcome::Complete,
            Verdict::Terminal(terminal) => return Outcome::Terminal(terminal),
            Verdict::Retry { backoff_s, .. } => {
                last_retriable = status;
                sleep(backoff_s);
            }
        }
    }
    Outcome::Exhausted {
        status: last_retriable,
        attempts: bound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression (issue #289, acceptance criterion 5): a 404 in the run
    // detail fetch path returns immediately — zero injected sleeps,
    // which is the "under one second" the criterion reads — with the
    // not-found indication. The bug this fails against: a retry loop
    // that treats the status like any failure and enters the backoff
    // schedule. The schedule this codebase shares (1, 2, 4, 8) would
    // hold the view for up to fifteen seconds before saying what a
    // one-shot answer already knew.
    #[test]
    fn a_not_found_response_returns_immediately_no_backoff_sleep_applied() {
        let mut fetch = || Some(404u16);
        let mut slept: Vec<u64> = Vec::new();
        let outcome = fetch_with_retry(
            &mut fetch,
            &mut |s| slept.push(s),
            4, // the bound a naive backoff loop would fully spend
        );
        assert_eq!(outcome, Outcome::Terminal(Terminal::NotFound));
        assert!(
            slept.is_empty(),
            "a 404 must not wait on the backoff schedule, slept {slept:?}"
        );
        // The one-shot shape too: the decision itself, no loop involved,
        // whatever attempt asked.
        assert_eq!(
            retry_decision(Some(404), 1),
            Verdict::Terminal(Terminal::NotFound)
        );
        assert_eq!(
            retry_decision(Some(404), 7),
            Verdict::Terminal(Terminal::NotFound)
        );
    }

    // The transient failures do use the schedule: a 500 retries with
    // the capped exponential wait (1, 2, 4, 8 over four attempts) and
    // the outcome carries the last retriable status. The 404 case's
    // "seven seconds" pitfall is this table minus the terminal exit.
    #[test]
    fn a_server_error_retries_on_the_backoff_schedule_then_exhausts() {
        let mut fetch = || Some(500u16);
        let mut slept: Vec<u64> = Vec::new();
        let outcome = fetch_with_retry(&mut fetch, &mut |s| slept.push(s), 4);
        assert_eq!(
            outcome,
            Outcome::Exhausted {
                status: Some(500),
                attempts: 4
            }
        );
        assert_eq!(slept, vec![1, 2, 4, 8], "the capped exponential schedule");
    }

    #[test]
    fn the_verdicts_cover_every_status_class() {
        assert_eq!(retry_decision(Some(200), 1), Verdict::Complete);
        assert_eq!(retry_decision(Some(299), 1), Verdict::Complete);
        // The pitfall's opposite: refusals that will not change on
        // retry are terminal, so no schedule is entered for them
        // either.
        assert_eq!(
            retry_decision(Some(403), 1),
            Verdict::Terminal(Terminal::Refused { status: 403 })
        );
        assert_eq!(
            retry_decision(Some(410), 1),
            Verdict::Terminal(Terminal::Refused { status: 410 })
        );
        // 429 and 5xx are the retriable classes.
        assert_eq!(
            retry_decision(Some(429), 1),
            Verdict::Retry {
                backoff_s: 1,
                attempt: 2
            }
        );
        assert_eq!(
            retry_decision(Some(503), 2),
            Verdict::Retry {
                backoff_s: 2,
                attempt: 3
            }
        );
        // A transport failure retries under the same schedule.
        assert_eq!(
            retry_decision(None, 1),
            Verdict::Retry {
                backoff_s: 1,
                attempt: 2
            }
        );
    }

    // The bound holds: a max_attempts of 0 (a caller bug) still reads
    // once — the loop never skips the only fetch it would run.
    #[test]
    fn the_attempt_bound_is_at_least_one_read() {
        let mut fetch = || Some(500u16);
        let outcome = fetch_with_retry(&mut fetch, &mut |_| {}, 0);
        assert_eq!(
            outcome,
            Outcome::Exhausted {
                status: Some(500),
                attempts: 1
            }
        );
    }
}
