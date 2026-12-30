//! spiral_core::ci_poll - the CI check poller with dependency-aware
//! grace periods (issue #233). The pure half of the CI-wait step the
//! daemon calls every interval between opening a pull request and its
//! merge decision; the edge is `spiral ci poll`, which reads the
//! status rollup through `gh` and feeds this module the result.
//!
//! The poll names every check's status (`pending`, `in_progress`,
//! `success`, `failure`, `neutral`) and whether it carries a
//! dependency relationship: it is one of the *expected*
//! aggregator / dependent checks the run must see before it may merge.
//! The evaluator then applies the grace rule the pull request's merge
//! waits under:
//!
//!   - A check that concluded `failure` fails the poll immediately -
//!     the run is marked failed with the check and the reason, and no
//!     grace window is spent on it.
//!   - A check that has not yet registered because its prerequisite
//!     jobs are still running never expires the grace clock: while any
//!     registered check is `pending` or `in_progress` the clock is
//!     reset to zero (issue #233 pitfalls 1 and 2) - the system does
//!     not give up on a PR that is perfectly healthy.
//!   - The clock only advances once every registered prerequisite is
//!     terminal. A genuinely absent check (nothing running, nothing
//!     registered) burns its grace window and expires (pitfall 3), and
//!     the run is marked failed with the reason
//!     [`GRACE_EXPIRED_REASON`] - "grace period expired while waiting
//!     for dependent check registration."
//!
//! The clock the caller carries between polls is pure state: this
//! module never reads the wall clock (ADR-0001 D2); the edge passes
//! the interval it waited and carries the returned elapsed back in on
//! the next call.
//!
//! Every poll is a D4 span ([`poll_span`]), and a grace expiry its
//! own kind ([`expired_span`]), so the dashboard and the factory's
//! later decisions can read the CI-wait trail (ADR-0001 D4).
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::{span_id, ItemRef, Span, Stage};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

// ------------------------------------------------------------- the rollup

/// gh's `statusCheckRollup` without the cancelled runs that a newer run of
/// the same check replaced (issue #5042). A check is a check run of one
/// workflow and name, or a commit status of one context. The newest run is
/// the one that started last; a run that has not ended and has no start yet
/// beats every other, and a tie goes to the later entry. Every other entry
/// stays, in the rollup's order: two events can run jobs of one name, and a
/// later skip must not hide a failure.
pub fn newest_checks(rollup: &[Value]) -> Vec<&Value> {
    fn word<'a>(entry: &'a Value, key: &str) -> &'a str {
        entry.get(key).and_then(Value::as_str).unwrap_or("")
    }
    fn key(entry: &Value) -> (bool, &str, &str) {
        match word(entry, "name") {
            "" => (true, "", word(entry, "context")),
            name => (false, word(entry, "workflowName"), name),
        }
    }
    fn age(entry: &Value) -> (bool, &str) {
        // gh writes a missing time as year 1.
        let started = word(entry, "startedAt");
        let unstarted = started.is_empty() || started.starts_with("0001-");
        let running = word(entry, "conclusion").is_empty()
            && matches!(word(entry, "state"), "" | "PENDING" | "EXPECTED");
        (unstarted && running, started)
    }
    let mut newest = HashMap::new();
    for (at, entry) in rollup.iter().enumerate() {
        let held = newest.entry(key(entry)).or_insert((at, entry));
        if age(entry) >= age(held.1) {
            *held = (at, entry);
        }
    }
    let kept = |&(at, entry): &(usize, &Value)| {
        word(entry, "conclusion") != "CANCELLED"
            || key(entry).2.is_empty()
            || newest.get(&key(entry)).is_some_and(|held| held.0 == at)
    };
    let entries = rollup.iter().enumerate().filter(kept);
    entries.map(|(_, entry)| entry).collect()
}

// ---------------------------------------------------------------- endings

/// What one word of a check's status, conclusion or state means (issue
/// #5012). [`ending`] is the one list of these words: the waits, the reruns
/// and the views all ask it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Passed,
    /// Ended without a pass or a fail: holds no gate.
    Neutral,
    Failed,
    /// Has not ended.
    Running,
}

/// Read a provider's word, in either case: a check run's conclusion, a
/// commit status's state or a GitLab pipeline's status. A word this does not
/// know is a failure (`failure`, `error`, `timed_out`, `cancelled`,
/// `startup_failure`, `stale`, `action_required`, ...): nothing unknown is
/// green.
pub fn ending(word: &str) -> Ending {
    match word.to_ascii_lowercase().as_str() {
        "success" => Ending::Passed,
        "neutral" | "skipped" => Ending::Neutral,
        ""
        | "pending"
        | "expected"
        | "queued"
        | "requested"
        | "waiting"
        | "in_progress"
        | "created"
        | "preparing"
        | "waiting_for_resource"
        | "running"
        | "canceling"
        | "scheduled"
        | "manual" => Ending::Running,
        _ => Ending::Failed,
    }
}

// --------------------------------------------------------------- statuses

/// The poller's check-status vocabulary (issue #233), derived from gh's
/// lowercase `status`/`conclusion` pair. `Pending` and `InProgress` keep
/// the grace clock held; the three terminal states do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    /// Not yet started (`queued`, `pending`, …) - non-terminal.
    Pending,
    /// Running (`in_progress`) - non-terminal.
    InProgress,
    /// Concluded a pass (`completed` + `success`).
    Success,
    /// Concluded no pass (`failure`, `timed_out`, `cancelled`, `error`,
    /// `startup_failure`, …).
    Failure,
    /// Terminal without a pass or a fail (`skipped`, `neutral`): it
    /// holds no gate, so it neither fails the poll nor keeps the clock.
    Neutral,
}

impl CheckStatus {
    /// The lowercase string form the poll result carries.
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::Pending => "pending",
            CheckStatus::InProgress => "in_progress",
            CheckStatus::Success => "success",
            CheckStatus::Failure => "failure",
            CheckStatus::Neutral => "neutral",
        }
    }

    /// Whether the check has reached a terminal state - the gate the
    /// grace clock waits behind (issue #233 handoff 2).
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            CheckStatus::Success | CheckStatus::Failure | CheckStatus::Neutral
        )
    }

    /// gh's lowercase `status` (`completed`, `in_progress`, `queued`,
    /// `expected`, …) and its terminal `conclusion`, folded to one
    /// [`CheckStatus`]. An unknown status reads as [`CheckStatus::Pending`]
    /// (fail safe: non-terminal never expires a healthy PR's clock), and
    /// a terminal conclusion this module cannot read as a pass folds to
    /// [`CheckStatus::Failure`] - only `success`, `skipped` and `neutral`
    /// are terminal without being failures.
    pub fn from_gh(status: &str, conclusion: Option<&str>) -> CheckStatus {
        match status {
            "completed" => match conclusion.map(ending) {
                Some(Ending::Passed) => CheckStatus::Success,
                Some(Ending::Neutral) => CheckStatus::Neutral,
                // Completed with no readable conclusion is no pass.
                _ => CheckStatus::Failure,
            },
            "in_progress" => CheckStatus::InProgress,
            _ => CheckStatus::Pending,
        }
    }
}

// ------------------------------------------------------------------ poll

/// One registered check of the poll result (issue #233 handoff 1): the
/// check's `name`, its folded `status`, and `dependent` - whether it is
/// one of the expected aggregator / dependent checks the merge waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    /// The check's name as the rollup carried it.
    pub name: String,
    /// The folded status.
    pub status: CheckStatus,
    /// `true` when the name is one of the expected dependent checks.
    pub dependent: bool,
}

/// The structured poll result (issue #233 handoff 1): every registered
/// check, and the two derived lists the evaluator reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Poll {
    /// Every check the rollup named, in rollup order.
    pub checks: Vec<CheckReport>,
    /// The names of the expected dependent / aggregator checks the
    /// caller configured - empty when the caller expects no specific
    /// check and the poll waits on the rollup itself.
    pub expected: Vec<String>,
    /// Expected checks that have not yet registered: either a
    /// prerequisite is still running under them, or the check is
    /// genuinely absent and burning its grace window.
    pub missing: Vec<String>,
    /// Registered prerequisite checks still pending or in progress -
    /// non-empty holds the grace clock (issue #233).
    pub running: Vec<String>,
}

/// Fold the rollup of one poll into the structured result: the checks
/// with their dependency flags, the missing expected checks and the
/// running prerequisites (issue #233 pitfalls 1–3: the distinction between
/// "not yet registered because its dependency is still executing" and
/// "genuinely missing" lives right here).
pub fn poll(checks: &[CheckReport], expected: &[String]) -> Poll {
    let checks: Vec<CheckReport> = checks
        .iter()
        .map(|check| CheckReport {
            name: check.name.clone(),
            status: check.status,
            dependent: expected.iter().any(|name| name == &check.name),
        })
        .collect();
    let missing = expected
        .iter()
        .filter(|name| !checks.iter().any(|check| &check.name == *name))
        .cloned()
        .collect();
    let running = checks
        .iter()
        .filter(|check| !check.status.is_terminal())
        .map(|check| check.name.clone())
        .collect();
    Poll {
        checks,
        expected: expected.to_vec(),
        missing,
        running,
    }
}

// ----------------------------------------------------------------- grace

/// The grace window one poll evaluates against (issue #233 handoff 2):
/// the budget the dependent check's registration has once its
/// prerequisites are all terminal. The clock itself is the caller's -
/// carried in, advanced here, never the wall clock (ADR-0001 D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grace {
    /// How long the poller may wait for a dependent check's
    /// registration once everything registered is terminal.
    pub budget_s: u64,
}

impl Grace {
    pub fn new(budget_s: u64) -> Grace {
        Grace { budget_s }
    }
}

impl Default for Grace {
    /// `[ci]`'s default grace window: five minutes after the last
    /// prerequisite went terminal.
    fn default() -> Grace {
        Grace::new(300)
    }
}

/// The reason a grace expiry carries (issue #233 handoff 3): the poll
/// verdict's `reason`, the `ci_poll` span's expiration detail and the
/// `ci_grace_expired` span's `reason` attr all carry this exact string.
pub const GRACE_EXPIRED_REASON: &str =
    "grace period expired while waiting for dependent check registration.";

/// The reason when the window closes with no check reported and none
/// expected (issue #5244): there is no CI to wait for, and nothing was
/// verified. It rides the `ci_absent` span.
pub const NO_CHECKS_REASON: &str =
    "no CI check was reported or expected within the grace window; nothing was verified.";

/// The verdict one poll step returns (issue #233): what the daemon's
/// CI-wait state does next. `ready` merges, `failed` and `expired` mark
/// the run failed with their reason, the remaining three keep polling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every expected check registered and every check terminal without
    /// a failure: the PR is ready for its merge decision.
    Ready,
    /// A registered check concluded a failure: the run is marked failed
    /// with the check's name and reason, before any grace is spent.
    Failed {
        /// The check that failed.
        check: String,
        /// Why: `check <name> concluded <conclusion>`.
        reason: String,
    },
    /// Expected checks are unregistered while prerequisite checks are
    /// pending or in progress: the grace clock was reset to zero
    /// (issue #233 pitfalls 1 and 2).
    Held {
        /// The prerequisite checks still in flight.
        running: Vec<String>,
        /// The clock after the step: always zero - it was reset.
        grace_elapsed_s: u64,
    },
    /// Every expected check registered, but registered checks are still
    /// running: the clock is untouched - the check, not the grace
    /// window, is what is pending.
    Waiting {
        /// The checks still running.
        running: Vec<String>,
        /// The clock the caller carried in, unchanged.
        grace_elapsed_s: u64,
    },
    /// Expected checks unregistered, nothing running, the window not
    /// yet exhausted: keep polling.
    InGrace {
        /// The expected checks still unregistered.
        missing: Vec<String>,
        /// The clock after this step's interval.
        grace_elapsed_s: u64,
    },
    /// The window expired while an expected check never registered:
    /// the run is marked failed with [`GRACE_EXPIRED_REASON`] (issue
    /// #233 pitfall 3).
    Expired {
        /// The expected checks that never registered.
        missing: Vec<String>,
        /// [`GRACE_EXPIRED_REASON`], the names travelling in `missing`, or
        /// [`NO_CHECKS_REASON`] when `missing` is empty.
        reason: String,
    },
}

impl Verdict {
    /// The lowercase verdict name the JSON line, the spans and the exit
    /// mapping read.
    pub fn name(&self) -> &'static str {
        match self {
            Verdict::Ready => "ready",
            Verdict::Failed { .. } => "failed",
            Verdict::Held { .. } => "held",
            Verdict::Waiting { .. } => "waiting",
            Verdict::InGrace { .. } => "in_grace",
            Verdict::Expired { .. } => "expired",
        }
    }

    /// The clock this verdict leaves behind: `Held` resets it to zero,
    /// `InGrace` advanced it, `Waiting` carries it, and a terminal
    /// verdict (`ready`/`failed`/`expired`) spends no clock at all -
    /// `None`.
    pub fn grace_elapsed_s(&self) -> Option<u64> {
        match self {
            Verdict::Held {
                grace_elapsed_s, ..
            }
            | Verdict::Waiting {
                grace_elapsed_s, ..
            }
            | Verdict::InGrace {
                grace_elapsed_s, ..
            } => Some(*grace_elapsed_s),
            Verdict::Ready | Verdict::Failed { .. } | Verdict::Expired { .. } => None,
        }
    }

    /// Whether the verdict marks the run failed (`failed` and
    /// `expired`): the two the daemon acts on with a failed run
    /// (issue #233 handoff 3).
    pub fn is_failed(&self) -> bool {
        matches!(self, Verdict::Failed { .. } | Verdict::Expired { .. })
    }

    /// The free-text reason terminal failure verdicts carry; the
    /// `ci_poll` span's `reason` attr is `null` while waiting.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Verdict::Failed { reason, .. } | Verdict::Expired { reason, .. } => Some(reason),
            _ => None,
        }
    }
}

/// Evaluate one poll step under the grace rule (issue #233 handoff 2):
/// a concluded failure fails first; waiting behind an in-flight
/// prerequisite holds the clock; only an all-terminal poll with an
/// unregistered dependent check burns grace.
pub fn evaluate(grace: &Grace, carried_s: u64, interval_s: u64, poll: &Poll) -> Verdict {
    for report in &poll.checks {
        if report.status == CheckStatus::Failure {
            return Verdict::Failed {
                check: report.name.clone(),
                reason: format!("check {} concluded failure", report.name),
            };
        }
    }
    if poll.missing.is_empty() {
        return if poll.running.is_empty() {
            if poll.checks.is_empty() && poll.expected.is_empty() {
                // No expected check configured and the rollup named no
                // check at all: the PR's checks may still be appearing.
                // A bounded grace wait, never a silent merge (issue
                // #233: no signal yet is the same absent check the
                // grace window governs).
                absent_step(grace, carried_s, interval_s, Vec::new())
            } else {
                Verdict::Ready
            }
        } else {
            Verdict::Waiting {
                running: poll.running.clone(),
                grace_elapsed_s: carried_s,
            }
        };
    }
    if !poll.running.is_empty() {
        return Verdict::Held {
            running: poll.running.clone(),
            grace_elapsed_s: 0,
        };
    }
    // Nothing running and an expected check unregistered: the check is
    // genuinely absent (issue #233: the distinction the poller makes).
    // The clock advances only here - the countdown starts once every
    // prerequisite is terminal.
    absent_step(grace, carried_s, interval_s, poll.missing.clone())
}

/// The clock's step when the check the merge waits on is genuinely
/// absent (nothing registered, nothing running): the interval is spent
/// and the window either still runs or expires with the reason (issue
/// #233 pitfall 3).
fn absent_step(grace: &Grace, carried_s: u64, interval_s: u64, missing: Vec<String>) -> Verdict {
    let elapsed = carried_s.saturating_add(interval_s);
    if elapsed >= grace.budget_s {
        return Verdict::Expired {
            reason: expiry(&missing).1.to_string(),
            missing,
        };
    }
    Verdict::InGrace {
        missing,
        grace_elapsed_s: elapsed,
    }
}

/// The span kind and reason of an expiry: nothing missing means no check
/// was ever there to wait for (issue #5244).
fn expiry(missing: &[String]) -> (&'static str, &'static str) {
    if missing.is_empty() {
        ("ci_absent", NO_CHECKS_REASON)
    } else {
        ("ci_grace_expired", GRACE_EXPIRED_REASON)
    }
}

// ------------------------------------------------------------------ JSON

/// The verdict as the JSON value the CLI line and the spans share:
/// `{verdict, check, reason, missing, running, grace_elapsed_s}` with
/// the fields the verdict does not carry left `null`/empty.
pub fn verdict_json(verdict: &Verdict) -> serde_json::Value {
    let (check, missing, running) = match verdict {
        Verdict::Failed { check, .. } => (Some(json!(check)), Vec::new(), Vec::new()),
        Verdict::Held { running, .. } | Verdict::Waiting { running, .. } => {
            (None, Vec::new(), running.clone())
        }
        Verdict::InGrace { missing, .. } | Verdict::Expired { missing, .. } => {
            (None, missing.clone(), Vec::new())
        }
        Verdict::Ready => (None, Vec::new(), Vec::new()),
    };
    json!({
        "verdict": verdict.name(),
        "check": check,
        "reason": verdict.reason(),
        "missing": missing,
        "running": running,
        "grace_elapsed_s": verdict.grace_elapsed_s(),
    })
}

fn attrs(pairs: &[(&str, serde_json::Value)]) -> Map<String, serde_json::Value> {
    let mut map = Map::new();
    for (key, value) in pairs {
        map.insert((*key).to_string(), value.clone());
    }
    map
}

// ----------------------------------------------------------------- spans

/// `ci_poll` - one poll step's verdict (issue #233 handoff 4): the
/// poll's shape and the verdict's detail ride the `attrs`, so the trail
/// records why the daemon kept waiting or why it stopped. Stage
/// `verify`, source `spiral` - the decision the merge waits behind.
pub fn poll_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    grace: &Grace,
    poll: &Poll,
    verdict: &Verdict,
) -> Span {
    let raw = match item {
        Some(ref item) => format!("{item}|ci_poll|{ts}|{}", verdict.name()),
        None => format!("ci_poll|{ts}|{}", verdict.name()),
    };
    let mut pairs = vec![
        ("verdict", json!(verdict.name())),
        ("expected", json!(poll.expected)),
        (
            "checks",
            json!(poll
                .checks
                .iter()
                .map(|check| json!({
                    "name": check.name,
                    "status": check.status.as_str(),
                    "dependent": check.dependent,
                }))
                .collect::<Vec<_>>()),
        ),
        ("grace_budget_s", json!(grace.budget_s)),
        ("verdict_detail", verdict_json(verdict)),
    ];
    if let Some(elapsed) = verdict.grace_elapsed_s() {
        pairs.push(("grace_elapsed_s", json!(elapsed)));
    }
    Span::new(
        span_id("spiral", &raw),
        ts.to_string(),
        item,
        run,
        Stage::Verify,
        "ci_poll",
        "spiral",
        factory_version,
        attrs(&pairs),
    )
}

/// `ci_grace_expired` - the failed run's record (issue #233 handoff 3):
/// the window closed while the dependent check never registered, the
/// names in `missing` and the [`GRACE_EXPIRED_REASON`] text in `reason`.
/// With nothing missing the record is `ci_absent` and its reason
/// [`NO_CHECKS_REASON`] (issue #5244).
pub fn expired_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    missing: &[String],
) -> Span {
    let (kind, reason) = expiry(missing);
    let raw = match item {
        Some(ref item) => format!("{item}|{kind}|{ts}"),
        None => format!("{kind}|{ts}"),
    };
    Span::new(
        span_id("spiral", &raw),
        ts.to_string(),
        item,
        run,
        Stage::Verify,
        kind,
        "spiral",
        factory_version,
        attrs(&[("reason", json!(reason)), ("missing", json!(missing))]),
    )
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use Verdict::*;

    fn run(name: &str, status: CheckStatus) -> CheckReport {
        CheckReport {
            name: name.to_string(),
            status,
            dependent: false,
        }
    }

    fn names(list: &[String]) -> Vec<&str> {
        list.iter().map(String::as_str).collect()
    }

    #[test]
    fn pitfall_1_running_prerequisite_holds_the_clock_never_expires() {
        // The aggregator `ci/verify` has not registered: its build
        // prerequisite is still in progress. The clock the caller has
        // already carried (240s of a 300s window) must not expire
        // underneath the PR (issue #233 pitfall 1).
        let expected = vec![String::from("ci/verify")];
        let reports = vec![
            run("build", CheckStatus::InProgress),
            run("lint", CheckStatus::Success),
        ];
        let rolled = poll(&reports, &expected);
        assert!(names(&rolled.missing) == vec!["ci/verify"]);
        assert!(names(&rolled.running) == vec!["build"]);
        let verdict = evaluate(&Grace::new(300), 240, 30, &rolled);
        assert!(verdict.name() == "held", "got {}", verdict.name());
        let elapsed = match verdict {
            Held {
                grace_elapsed_s, ..
            } => grace_elapsed_s,
            other => panic!("never expired, got {}", other.name()),
        };
        assert!(elapsed == 0);
    }

    #[test]
    fn pitfall_2_long_prerequisite_keeps_the_clock_held_at_zero() {
        // The prerequisite keeps running poll after poll: every step
        // resets the clock, so a run_minutes-long prerequisite can never
        // expire a 300s window (issue #233 pitfall 2).
        let expected = vec![String::from("ci/verify")];
        let reports = vec![
            run("build", CheckStatus::InProgress),
            run("integration", CheckStatus::Pending),
        ];
        let mut clock = 0u64;
        for step in 0..100 {
            let rolled = poll(&reports, &expected);
            let verdict = evaluate(&Grace::new(300), clock, 30, &rolled);
            assert!(
                verdict.name() == "held",
                "step {} was {}",
                step,
                verdict.name()
            );
            clock = match verdict {
                Held {
                    grace_elapsed_s, ..
                } => grace_elapsed_s,
                other => panic!("step {} held no clock, was {}", step, other.name()),
            };
            assert!(clock == 0);
        }
    }

    #[test]
    fn pitfall_3_genuinely_missing_check_fails_after_grace() {
        // The check is genuinely missing: no dependency running, never
        // registered. The clock burns its window and the run is marked
        // failed with the reason (issue #233 pitfall 3).
        let expected = vec![String::from("ci/verify")];
        let reports = vec![run("build", CheckStatus::Success)];
        let grace = Grace::new(120);
        let first = evaluate(&grace, 0, 60, &poll(&reports, &expected));
        assert!(first.name() == "in_grace", "got {}", first.name());
        let carried = match first {
            InGrace {
                grace_elapsed_s, ..
            } => grace_elapsed_s,
            other => panic!("in grace, got {}", other.name()),
        };
        assert!(carried == 60);
        let second = evaluate(&grace, carried, 60, &poll(&reports, &expected));
        assert!(second.name() == "expired", "got {}", second.name());
        assert!(second.is_failed());
        assert_eq!(second.reason(), Some(GRACE_EXPIRED_REASON));
    }

    #[test]
    fn the_empty_rollup_waits_in_grace_instead_of_merging_silently() {
        // No expected check configured and no check has registered: a
        // bounded wait, and only the window expiring decides the run.
        let rolled = poll(&[], &[]);
        let grace = Grace::new(60);
        let first = evaluate(&grace, 0, 30, &rolled);
        assert!(first.name() == "in_grace", "got {}", first.name());
        let second = evaluate(&grace, 30, 30, &rolled);
        assert!(second.name() == "expired", "got {}", second.name());
    }

    #[test]
    fn all_expected_registered_and_terminal_is_ready_to_merge() {
        let expected = vec![String::from("ci/verify")];
        let reports = vec![
            run("build", CheckStatus::Success),
            CheckReport {
                name: String::from("ci/verify"),
                status: CheckStatus::Success,
                dependent: false,
            },
        ];
        let rolled = poll(&reports, &expected);
        assert!(rolled.missing.is_empty());
        assert!(rolled.running.is_empty());
        assert!(rolled.checks[0].name == "build" && !rolled.checks[0].dependent);
        assert!(rolled.checks[1].name == "ci/verify" && rolled.checks[1].dependent);
        assert_eq!(evaluate(&Grace::new(300), 120, 30, &rolled), Verdict::Ready);
    }

    #[test]
    fn a_registered_expected_check_still_running_waits_without_burning_grace() {
        let expected = vec![String::from("ci/verify")];
        let reports = vec![CheckReport {
            name: String::from("ci/verify"),
            status: CheckStatus::InProgress,
            dependent: false,
        }];
        let verdict = evaluate(&Grace::new(300), 200, 30, &poll(&reports, &expected));
        assert!(verdict.name() == "waiting", "got {}", verdict.name());
        assert_eq!(verdict.grace_elapsed_s(), Some(200));
        assert!(!verdict.is_failed());
    }

    #[test]
    fn a_concluded_failure_fails_the_poll_without_spending_grace() {
        let expected = vec![String::from("ci/verify")];
        let reports = vec![
            run("build", CheckStatus::Failure),
            run("lint", CheckStatus::InProgress),
        ];
        let verdict = evaluate(&Grace::new(300), 240, 30, &poll(&reports, &expected));
        assert!(verdict.name() == "failed", "got {}", verdict.name());
        assert!(verdict.is_failed());
        assert_eq!(verdict.reason(), Some("check build concluded failure"));
        assert_eq!(verdict.grace_elapsed_s(), None);
    }

    #[test]
    fn a_terminal_check_without_a_pass_or_a_fail_holds_no_gate() {
        // A skipped / neutral check is terminal without a pass or a
        // fail: it does not fail the poll, and once everything else is
        // registered and terminal the merge is ready (issue #233).
        let expected = vec![String::from("skipped-scan")];
        let reports = vec![
            CheckReport {
                name: String::from("skipped-scan"),
                status: CheckStatus::Neutral,
                dependent: false,
            },
            run("build", CheckStatus::Success),
        ];
        let rolled = poll(&reports, &expected);
        assert!(rolled.missing.is_empty());
        assert!(rolled.running.is_empty());
        assert!(rolled.checks[0].dependent && rolled.checks[0].status.is_terminal());
        assert_eq!(evaluate(&Grace::new(300), 120, 30, &rolled), Verdict::Ready);
    }

    /// Issue #5012: the providers' own words, as they send them.
    #[test]
    fn every_raw_word_reads_one_way() {
        for word in [
            "FAILURE",
            "failure",
            "ERROR",
            "TIMED_OUT",
            "CANCELLED",
            "canceled",
            "failed",
            "STARTUP_FAILURE",
            "STALE",
            "ACTION_REQUIRED",
            "something_new",
        ] {
            assert_eq!(ending(word), Ending::Failed, "{word}");
        }
        assert_eq!(ending("SUCCESS"), Ending::Passed);
        assert_eq!(ending("SKIPPED"), Ending::Neutral);
        assert_eq!(ending("NEUTRAL"), Ending::Neutral);
        for word in ["", "PENDING", "EXPECTED", "queued", "in_progress", "manual"] {
            assert_eq!(ending(word), Ending::Running, "{word}");
        }
    }

    #[test]
    fn from_gh_folds_the_rollup_vocabulary_fail_safe() {
        assert_eq!(
            CheckStatus::from_gh("completed", Some("success")),
            CheckStatus::Success
        );
        assert_eq!(
            CheckStatus::from_gh("completed", Some("failure")),
            CheckStatus::Failure
        );
        assert_eq!(
            CheckStatus::from_gh("completed", Some("timed_out")),
            CheckStatus::Failure
        );
        assert_eq!(
            CheckStatus::from_gh("completed", Some("neutral")),
            CheckStatus::Neutral
        );
        assert_eq!(
            CheckStatus::from_gh("completed", Some("skipped")),
            CheckStatus::Neutral
        );
        assert_eq!(
            CheckStatus::from_gh("completed", None),
            CheckStatus::Failure
        );
        assert_eq!(
            CheckStatus::from_gh("in_progress", None),
            CheckStatus::InProgress
        );
        assert_eq!(CheckStatus::from_gh("queued", None), CheckStatus::Pending);
        assert_eq!(CheckStatus::from_gh("expected", None), CheckStatus::Pending);
        assert_eq!(CheckStatus::from_gh("whatever", None), CheckStatus::Pending);
    }

    #[test]
    fn from_gh_vocabulary_covers_the_status_words_the_poller_states() {
        assert_eq!(CheckStatus::Pending.as_str(), "pending");
        assert_eq!(CheckStatus::InProgress.as_str(), "in_progress");
        assert_eq!(CheckStatus::Success.as_str(), "success");
        assert_eq!(CheckStatus::Failure.as_str(), "failure");
        assert_eq!(CheckStatus::Neutral.as_str(), "neutral");
        assert!(!CheckStatus::Pending.is_terminal());
        assert!(!CheckStatus::InProgress.is_terminal());
        assert!(CheckStatus::Success.is_terminal());
        assert!(CheckStatus::Failure.is_terminal());
        assert!(CheckStatus::Neutral.is_terminal());
    }

    #[test]
    fn the_poll_distinguishes_missing_from_running_prerequisites() {
        let expected = vec![String::from("ci/verify"), String::from("ci/aggregate")];
        let reports = vec![
            run("build", CheckStatus::InProgress),
            run("lint", CheckStatus::Success),
            run("skipped-docs", CheckStatus::Neutral),
        ];
        let rolled = poll(&reports, &expected);
        // The dependency relationship rides the report (issue #233
        // handoff 1): only registered expected checks are dependent.
        assert!(rolled.checks.iter().all(|check| !check.dependent));
        assert!(names(&rolled.missing) == vec!["ci/verify", "ci/aggregate"]);
        assert!(names(&rolled.running) == vec!["build"]);
        assert_eq!(rolled.expected.len(), 2);
    }

    #[test]
    fn the_zero_budget_expires_immediately_when_the_check_is_absent() {
        let expected = vec![String::from("ci/verify")];
        let reports = vec![run("build", CheckStatus::Success)];
        let verdict = evaluate(&Grace::new(0), 0, 30, &poll(&reports, &expected));
        assert!(verdict.name() == "expired", "got {}", verdict.name());
        let Expired { missing, .. } = verdict else {
            panic!()
        };
        assert!(names(&missing) == vec!["ci/verify"]);
    }

    #[test]
    fn the_poll_span_records_the_verdict_and_the_poll_shape() {
        let expected = vec![String::from("ci/verify")];
        let reports = vec![
            run("build", CheckStatus::InProgress),
            run("lint", CheckStatus::Success),
        ];
        let rolled = poll(&reports, &expected);
        let verdict = evaluate(&Grace::new(300), 240, 30, &rolled);
        let span = poll_span(
            None,
            Some(7),
            "2026-12-15T10:00:00Z",
            "abc123def456",
            &Grace::new(300),
            &rolled,
            &verdict,
        );
        assert_eq!(span.kind, "ci_poll");
        assert_eq!(span.ts, "2026-12-15T10:00:00Z");
        assert_eq!(span.run, Some(7));
        assert_eq!(span.attrs.get("verdict"), Some(&json!("held")));
        assert_eq!(span.attrs.get("grace_budget_s"), Some(&json!(300)));
        assert_eq!(span.attrs.get("grace_elapsed_s"), Some(&json!(0)));
        let detail = span.attrs.get("verdict_detail");
        assert!(detail.is_some());
        let checks = span.attrs.get("checks");
        assert!(checks.is_some());
    }

    #[test]
    fn the_expired_span_carries_the_reason_and_the_missing_names() {
        let expected = vec![String::from("ci/verify")];
        let reports = vec![run("build", CheckStatus::Success)];
        let last = evaluate(&Grace::new(120), 60, 60, &poll(&reports, &expected));
        let Expired { missing, .. } = last else {
            panic!()
        };
        let item = ItemRef::parse("masoudghanbarii/spiral#233").ok();
        let span = expired_span(item, None, "2026-12-15T10:05:00Z", "abc123def456", &missing);
        assert_eq!(span.kind, "ci_grace_expired");
        assert_eq!(span.attrs.get("reason"), Some(&json!(GRACE_EXPIRED_REASON)));
        assert_eq!(span.attrs.get("missing"), Some(&json!(["ci/verify"])));
    }

    #[test]
    fn an_empty_rollup_expires_as_no_ci_and_never_as_ready() {
        let rolled = poll(&[], &[]);
        let first = evaluate(&Grace::new(60), 0, 30, &rolled);
        assert_eq!(first.name(), "in_grace");
        let last = evaluate(&Grace::new(60), 30, 30, &rolled);
        assert!(last.is_failed());
        assert_eq!(last.reason(), Some(NO_CHECKS_REASON));
        let span = expired_span(None, Some(7), "2026-12-15T10:05:00Z", "abc", &[]);
        assert_eq!(span.kind, "ci_absent");
        assert_eq!(span.attrs.get("reason"), Some(&json!(NO_CHECKS_REASON)));
    }

    #[test]
    fn only_a_replaced_cancelled_run_is_dropped() {
        let run = |workflow: &str, conclusion: &str, started: &str| {
            json!({"name": "test", "workflowName": workflow,
                "conclusion": conclusion, "startedAt": started})
        };
        let old = run("ci", "CANCELLED", "2026-12-01T10:00:00Z");
        let new = run("ci", "SUCCESS", "2026-12-01T11:00:00Z");
        // In either order, and another workflow's job of the same name stays.
        let other = run("docs", "CANCELLED", "2026-12-01T09:00:00Z");
        for rollup in [
            [old.clone(), new.clone(), other.clone()],
            [new.clone(), old.clone(), other.clone()],
        ] {
            assert_eq!(newest_checks(&rollup), [&new, &other]);
        }
        // A later skip, or a later pass, of the same name hides no failure.
        for later in ["SKIPPED", "SUCCESS"] {
            let rollup = [
                run("ci", "FAILURE", "2026-12-01T10:00:00Z"),
                run("ci", later, "2026-12-01T11:00:00Z"),
            ];
            assert_eq!(newest_checks(&rollup).len(), 2, "{later}");
        }
        // A re-run that is only queued replaces the cancelled run.
        let queued = run("ci", "", "0001-01-01T00:00:00Z");
        let rollup = [queued.clone(), old.clone()];
        assert_eq!(newest_checks(&rollup), [&queued]);
        // A cancelled run that is the newest stays.
        let last = run("ci", "CANCELLED", "2026-12-01T12:00:00Z");
        let rollup = [new.clone(), last.clone()];
        assert_eq!(newest_checks(&rollup), [&new, &last]);
        // A check run with no workflow and a commit status are two checks.
        let rollup = [
            json!({"name": "guard", "conclusion": "CANCELLED"}),
            json!({"context": "guard", "state": "SUCCESS"}),
        ];
        assert_eq!(newest_checks(&rollup).len(), 2);
    }

    #[test]
    fn the_verdict_json_names_the_fields_the_cli_line_shares() {
        let expected = vec![String::from("ci/verify")];
        let reports = vec![run("build", CheckStatus::Success)];
        let verdict = evaluate(&Grace::new(120), 0, 60, &poll(&reports, &expected));
        assert_eq!(verdict.name(), "in_grace");
        let detail = verdict_json(&verdict);
        assert_eq!(detail.get("verdict"), Some(&json!("in_grace")));
        assert_eq!(detail.get("missing"), Some(&json!(["ci/verify"])));
        assert_eq!(detail.get("grace_elapsed_s"), Some(&json!(60)));
        let expired = evaluate(&Grace::new(120), 60, 60, &poll(&reports, &expected));
        let detail = verdict_json(&expired);
        assert_eq!(detail.get("reason"), Some(&json!(GRACE_EXPIRED_REASON)));
    }
}
