//! spiral_core::ci_feedback — the CI failure feedback loop (issue #212).
//! Until this subsystem existed a red run's evidence stopped at the
//! `ci_completed` fact: the PR stayed verifying-and-unmerged, the agent
//! never saw the failure, and the item either stalled forever or was
//! retried blind — an infinite fix-retry loop burning cost, or the same
//! failure repeated because the revise round had no context. This module
//! closes the gap as one pure decision:
//!
//!   - [`CiFeedbackConfig`], the factory's `[ci_feedback]` table: the
//!     per-PR round limit (default [`DEFAULT_MAX_ROUNDS`]) and how many
//!     tail lines of the failing log ride into the next round (default
//!     [`DEFAULT_TAIL_LINES`]);
//!   - [`evaluate`], the decision: the newest failing `ci_completed`
//!     fact, the feedback rounds that SHA already spent, the
//!     exhausted-or-revise answer, the bounded
//!     [`FeedbackLog::log_tail`] and the in-flight check — a retry
//!     already queued for the SHA whose run has not re-reported, the
//!     per-PR lock the issue asks for;
//!   - [`retried_span`] / [`exhausted_span`], the spans the edge appends.
//!     A retried span is identified per item, SHA and round: two
//!     concurrent requeues compute the same round from the same store
//!     state, produce the same span id, and the store's id-dedup drops
//!     the second — one append wins, so the retries serialize per PR
//!     without a lock file and without a lost update (ADR-0001 D4).
//!
//! Boundedness is the design: the log tail keeps the last
//! `tail_lines` lines (most recent last), then a
//! [`MAX_TAIL_CHARS`] ceiling over the whole tail — a 10 MB log
//! never becomes a 10 MB span attribute, and the tail always keeps the
//! failure lines that matter (an agent diagnosing from a stale
//! pre-push log is the failure mode the SHA equality guards: a
//! retry round counts per failing SHA, and a new push is a fresh
//! chain).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The GitHub log read and the store append live at the
//! edges (`spiral-exec`'s GitHub reader, the CLI's `spiral ci
//! feedback`).

use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The per-PR round limit (issue #212, handoff 2 "default 3"): a PR's
/// failing checks drive at most this many feedback rounds before the
/// pipeline declares it exhausted (the anti-infinite-loop ceiling — a
/// PR the loop cannot fix is a human's work after three tries).
pub const DEFAULT_MAX_ROUNDS: u64 = 3;

/// The log tail's default length in lines (issue #212: "last N lines of
/// failing check output").
pub const DEFAULT_TAIL_LINES: usize = 200;

/// The whole tail's ceiling in characters: over the line count, because
/// one minified line can be a megabyte — the tail keeps the ceiling
/// lines from the END, the most recent, when it has to cut.
pub const MAX_TAIL_CHARS: usize = 24_000;

/// The span kind a recorded revise round carries (issue #212). The kind
/// is open (ADR-0001 D4); the state fold maps it: a `verifying` PR
/// re-enters `building` — the fix loop is running again, the merge wait
/// stops until the new head reports.
pub const KIND_RETRIED: &str = "ci_feedback_retried";
/// The span kind the edge appends once a SHA's rounds are spent: the
/// audit line the operator (and the stall alert) read — the loop gave
/// up on this SHA, the PR needs a human.
pub const KIND_EXHAUSTED: &str = "ci_feedback_exhausted";

/// How many failing workflow runs one log read looks at, newest first:
/// the tail of the first reads rides the span (`tail_lines` lines each,
/// bounded); beyond that the loop keeps reading but the plan carries
/// the runs list truncated with a `runs_truncated` note.
pub const MAX_LOG_RUNS: usize = 5;

/// The `[ci_feedback]` table of `factory.toml` (issue #212): every value
/// optional — absent keeps the defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiFeedbackConfig {
    /// The per-PR round limit.
    #[serde(default)]
    pub max_rounds: Option<u64>,
    /// The tail length, in lines.
    #[serde(default)]
    pub tail_lines: Option<usize>,
}

impl CiFeedbackConfig {
    /// The round limit in force (the explicit value wins; absent falls
    /// to [`DEFAULT_MAX_ROUNDS`]).
    pub fn max_rounds(&self) -> u64 {
        self.max_rounds.unwrap_or(DEFAULT_MAX_ROUNDS)
    }

    /// The tail length in force (absent falls to
    /// [`DEFAULT_TAIL_LINES`]).
    pub fn tail_lines(&self) -> usize {
        self.tail_lines.unwrap_or(DEFAULT_TAIL_LINES)
    }
}

/// One failing workflow run's log as the plan carries it: the run id
/// (`gh run list`'s `databaseId`), the run's name, the bounded tail
/// (most recent last) and, when the run's log could not be read (a
/// deleted or expired run), why — per run, never failing the whole
/// read: a stale run's log must not erase another run's evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackLog {
    /// The failing run's id (`0` when the reader could not say).
    pub run_id: u64,
    /// The run's name (`gh run list`'s `name`).
    pub name: String,
    /// The last `tail_lines` lines of the run's failed-job log,
    /// `\n`-joined, character-capped from the end. `None` when the read
    /// carried an error instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
    /// Why the log could not be read (a per-run note: a stale or
    /// deleted run reads as its own error, never as a silently empty
    /// tail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One evaluated CI failure: everything the edge needs to decide, print
/// and record. `round` is the round a `retried` decision would record
/// (one past the rounds already spent); an `exhausted` plan's round is
/// the sum spent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackPlan {
    /// The PR the failing checks sit on (a PR-less failure — a push
    /// trigger's own branch — plans nothing).
    pub pr: u64,
    /// The failing head SHA: rounds and tails count per SHA.
    pub sha: String,
    /// The overall conclusion the fact recorded (gh's spelling —
    /// `failure` or the other non-success conclusions).
    pub conclusion: String,
    /// The rounds of feedback this PR+SHA already spent.
    pub retries_used: u64,
    /// The round this plan names: one past the spent rounds, or the
    /// spent sum for an exhausted plan.
    pub round: u64,
    /// The configured round limit.
    pub max_rounds: u64,
    /// The tail length the plan cut to.
    pub tail_lines: usize,
    /// The per-run tails (bounded). Empty when the edge had no log
    /// source: a plan without a tail still requeues (the round is the
    /// signal) — but an edge that COULD read logs and failed them
    /// carries the per-run `error`s instead of silence.
    pub logs: Vec<FeedbackLog>,
    /// Whether the plan exceeds the limit.
    pub exhausted: bool,
    /// Whether a round for this SHA is already queued and unanswered
    /// (the concurrent-retry lock: the edge must not queue another).
    pub retry_in_flight: bool,
}

/// The evaluated decision, in the edge's vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// The store holds no failing CI fact for the item: nothing to do.
    NoFailure,
    /// A failing fact exists but its SHA has already spent the round
    /// limit: record (once) the exhausted line, no more retries.
    Exhausted,
    /// A round for this SHA is already queued and unanswered: do not
    /// queue another — the lock is the in-flight round.
    InFlight,
    /// Queue a revise round with the plan's log context.
    Retried,
}

impl Decision {
    /// The JSON spelling the edges print.
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::NoFailure => "no_failure",
            Decision::Exhausted => "exhausted",
            Decision::InFlight => "in_flight",
            Decision::Retried => "retried",
        }
    }
}

/// An attribute as a trimmed, non-empty string.
fn attr_str(attrs: &Map<String, Value>, key: &str) -> Option<String> {
    attrs
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// An attribute as a run/PR number: a JSON number, or a numeric string.
fn attr_u64(attrs: &Map<String, Value>, key: &str) -> Option<u64> {
    match attrs.get(key) {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// The newest failing `ci_completed` fact of the item's spans, the
/// decision's subject. A `failure` conclusion is the red gate; the
/// other non-success spellings (`timed_out`, `cancelled`) ride the same
/// feedback: the checks did not pass, the revise round asks why.
pub fn failing_ci(spans: &[Span]) -> Option<&Span> {
    spans.iter().rev().find(|span| {
        span.kind == "ci_completed"
            && span
                .attrs
                .get("conclusion")
                .and_then(Value::as_str)
                .is_some_and(|conclusion| conclusion != "success" && !conclusion.is_empty())
    })
}

/// How many feedback rounds the item's spans already spent on `sha`: the
/// recorded retried spans carrying it. A new push (a different SHA) is a
/// fresh chain — the count is deliberately per SHA, so a fix attempt the
/// loop burned on an old head never starves the next round.
pub fn retries_used(spans: &[Span], sha: &str) -> u64 {
    spans
        .iter()
        .filter(|span| {
            span.kind == KIND_RETRIED && attr_str(&span.attrs, "sha").as_deref() == Some(sha)
        })
        .count() as u64
}

/// A round for `sha` is queued and unanswered: the newest retried span
/// for the SHA outranks both a newer CI fact and a newer push. This is
/// the in-flight lock the edge honors instead of queueing a duplicate
/// round on top of an unanswered one.
pub fn retry_in_flight(spans: &[Span], sha: &str) -> bool {
    let rank = |span: &Span| match span.kind.as_str() {
        k if k == KIND_RETRIED && attr_str(&span.attrs, "sha").as_deref() == Some(sha) => 2,
        "ci_completed" | "pr_opened" => 1,
        _ => 0,
    };
    spans
        .iter()
        .rev()
        .map(rank)
        .find(|rank| *rank > 0)
        .is_some_and(|rank| rank == 2)
}

/// The log tail helper the edges and the tests share: the last `lines`
/// lines of `log` (most recent last), each line trimmed of its `\r`.
/// A `0` asks for no tail; an empty log is an empty tail.
pub fn tail_lines(log: &str, lines: usize) -> Vec<String> {
    if lines == 0 {
        return Vec::new();
    }
    log.lines()
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .take(lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

/// Join a tail's lines and keep the whole string under `cap`
/// characters: over the cap the OLDEST lines give way (the cap is cut
/// from the front) — the most recent lines are the ones that name the
/// failure.
pub fn join_tail(lines: &[String], cap: usize) -> String {
    let mut joined: String = String::new();
    for line in lines.iter().rev() {
        let piece = if joined.is_empty() {
            line.as_str()
        } else {
            line
        };
        if joined.len() + piece.len() > cap {
            break;
        }
        if !joined.is_empty() {
            joined.insert(0, '\n');
        }
        joined.insert_str(0, piece);
    }
    joined
}

/// The evaluate (issue #212, handoff 2): the item's spans, the config
/// and the logs the edge already gathered (a CLI `--log-file`, the
/// fact's own `attrs.log` — `None` when the edge will fetch them
/// itself) in, the decision, plan and log tails out. Logs the edge
/// passes in are cut to the tail budget; an exhausted SHA keeps the
/// plan its once-an-issue record needs.
pub fn evaluate(
    spans: &[Span],
    cfg: &CiFeedbackConfig,
    logs: Option<Vec<FeedbackLog>>,
) -> Option<(Decision, FeedbackPlan)> {
    let failing = failing_ci(spans)?;
    let attrs = &failing.attrs;
    let sha = attr_str(attrs, "sha")?;
    let pr = attr_u64(attrs, "pr")?;
    let conclusion = attr_str(attrs, "conclusion").unwrap_or_else(|| "failure".into());
    let max_rounds = cfg.max_rounds();
    let tail_budget = cfg.tail_lines();
    let used = retries_used(spans, &sha);
    let in_flight = retry_in_flight(spans, &sha);
    if used >= max_rounds {
        return Some((
            Decision::Exhausted,
            FeedbackPlan {
                pr,
                sha,
                conclusion,
                retries_used: used,
                round: used,
                max_rounds,
                tail_lines: tail_budget,
                logs: cap_logs(logs.unwrap_or_default(), tail_budget),
                exhausted: true,
                retry_in_flight: in_flight,
            },
        ));
    }
    let decision = if in_flight {
        Decision::InFlight
    } else {
        Decision::Retried
    };
    Some((
        decision,
        FeedbackPlan {
            pr,
            sha,
            conclusion,
            retries_used: used,
            round: used + 1,
            max_rounds,
            tail_lines: tail_budget,
            logs: cap_logs(logs.unwrap_or_default(), tail_budget),
            exhausted: false,
            retry_in_flight: in_flight,
        },
    ))
}

/// Cut prepared logs to the tail budget (and the whole-tail ceiling).
/// A log entry that carries an error keeps it: surfaced, never silent.
fn cap_logs(logs: Vec<FeedbackLog>, tail_lines: usize) -> Vec<FeedbackLog> {
    logs.into_iter()
        .take(MAX_LOG_RUNS)
        .map(|log| FeedbackLog {
            run_id: log.run_id,
            name: log.name,
            log_tail: log
                .log_tail
                .map(|tail| join_tail(&tail_lines_of(&tail, tail_lines), MAX_TAIL_CHARS)),
            error: log.error,
        })
        .collect()
}

/// A tail string's last budget lines (the stored `attrs.log` path's
/// own cut).
fn tail_lines_of(tail: &str, lines: usize) -> Vec<String> {
    tail_lines(tail, lines)
}

/// The retried span (issue #212, handoff 2): one span per item, SHA and
/// round — the id two concurrent requeues both compute, so the store's
/// id-dedup serializes them. attrs carry the PR, the SHA, the round and
/// the bounded tail the edge gathered (never more than the plan's
/// own cut).
pub fn retried_span(item: &ItemRef, plan: &FeedbackPlan, factory_version: &str, ts: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("pr".into(), json!(plan.pr));
    attrs.insert("sha".into(), json!(plan.sha));
    attrs.insert("conclusion".into(), json!(plan.conclusion));
    attrs.insert("round".into(), json!(plan.round));
    attrs.insert("retries_used".into(), json!(plan.retries_used));
    attrs.insert("max_rounds".into(), json!(plan.max_rounds));
    attrs.insert("tail_lines".into(), json!(plan.tail_lines));
    if !plan.logs.is_empty() {
        attrs.insert("logs".into(), json!(&plan.logs));
    }
    Span::new(
        span_id(
            "ci_feedback",
            &format!("{item}:{}:round{}", plan.sha, plan.round),
        ),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Verify,
        KIND_RETRIED,
        "spiral",
        factory_version,
        attrs,
    )
}

/// The exhausted span: one per item and SHA (no round in the id — the
/// first exhausted answer is the one the store keeps, the id-dedup
/// drops later repeats).
pub fn exhausted_span(
    item: &ItemRef,
    plan: &FeedbackPlan,
    factory_version: &str,
    ts: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("pr".into(), json!(plan.pr));
    attrs.insert("sha".into(), json!(plan.sha));
    attrs.insert("round".into(), json!(plan.round));
    attrs.insert("max_rounds".into(), json!(plan.max_rounds));
    attrs.insert("logs_read".into(), json!(plan.logs.len()));
    Span::new(
        span_id("ci_feedback", &format!("{item}:{}:exhausted", plan.sha)),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Verify,
        KIND_EXHAUSTED,
        "spiral",
        factory_version,
        attrs,
    )
}
