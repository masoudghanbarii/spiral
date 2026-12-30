//! CI failure feedback loop tests (issue #212): one regression per
//! decision the spec names - the newest failing fact, the per-SHA round
//! chain, the in-flight lock, the exhausted line, the bounded tails and
//! the id-dedup spans. Pure fakes only: hand-stamped timestamps.

use serde_json::{json, Value};
use spiral_core::ci_feedback::{
    evaluate, exhausted_span, failing_ci, join_tail, retried_span, retries_used, retry_in_flight,
    tail_lines, CiFeedbackConfig, Decision, FeedbackLog, FeedbackPlan, DEFAULT_MAX_ROUNDS,
    DEFAULT_TAIL_LINES, KIND_EXHAUSTED, KIND_RETRIED, MAX_LOG_RUNS, MAX_TAIL_CHARS,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};

const ITEM: &str = "masoudghanbarii/spiral#212";

fn item_ref() -> ItemRef {
    ITEM.parse().expect("item ref")
}

/// One span of the test item with a timestamp + kind + attrs.
fn sp(ts: &str, kind: &str, attrs: Value) -> Span {
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}")),
        ts.into(),
        Some(ITEM.parse::<ItemRef>().expect("item ref")),
        Some(11),
        Stage::Verify,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().expect("object attrs"),
    )
}

/// A failing `ci_completed` fact, the decision's subject.
fn red(ts: &str) -> Span {
    sp(
        ts,
        "ci_completed",
        json!({"pr": 71, "sha": "abc123", "conclusion": "failure"}),
    )
}

/// One feedback-round span for a SHA, as the flow would have appended it.
fn round_span(ts: &str, sha: &str, round: u64) -> Span {
    retried_span(&item_ref(), &plan(sha, round), "3fa9c1e2b7d0", ts)
}

fn plan(sha: &str, round: u64) -> FeedbackPlan {
    FeedbackPlan {
        pr: 71,
        sha: sha.to_string(),
        conclusion: "failure".into(),
        retries_used: round - 1,
        round,
        max_rounds: DEFAULT_MAX_ROUNDS,
        tail_lines: DEFAULT_TAIL_LINES,
        logs: Vec::new(),
        exhausted: false,
        retry_in_flight: false,
    }
}

// ── the newest failing fact ─────────────────────────────────────────────

/// `failing_ci` reads the NEWEST red fact (a re-run that went green and
/// red again reads the later red), and a green-only trace has none.
#[test]
fn failing_ci_reads_the_newest_red_fact_only() {
    let empty = vec![sp("2026-12-14T09:00:00Z", "pr_opened", json!({"pr": 71}))];
    assert!(failing_ci(&empty).is_none(), "no fact, no failure");

    let green_then_red = vec![
        red("2026-12-14T09:00:00Z"),
        sp(
            "2026-12-14T09:05:00Z",
            "ci_completed",
            json!({"pr": 71, "sha": "abc123", "conclusion": "success"}),
        ),
        red("2026-12-14T09:10:00Z"),
    ];
    assert_eq!(
        failing_ci(&green_then_red)
            .map(|span| span.ts.clone())
            .as_deref(),
        Some("2026-12-14T09:10:00Z"),
        "the newest red fact wins",
    );
}

// ── the per-PR budget ───────────────────────────────────────────────────

/// Rounds count per pull request (issue #4975): a new push, a rebase or
/// a force push does not refill the budget, and another PR has its own.
#[test]
fn rounds_count_per_pr_and_survive_a_rewritten_head() -> Result<(), &'static str> {
    let mut spans = vec![
        red("2026-12-14T09:00:00Z"),
        round_span("2026-12-14T09:01:00Z", "abc123", 1),
        round_span("2026-12-14T09:02:00Z", "abc123", 2),
        round_span("2026-12-14T09:03:00Z", "def456", 3),
        sp(
            "2026-12-14T09:04:00Z",
            "ci_completed",
            json!({"pr": 71, "sha": "rewritten", "conclusion": "failure"}),
        ),
    ];
    assert_eq!(retries_used(&spans, 71), 3);
    assert_eq!(retries_used(&spans, 72), 0);
    let (decision, plan) =
        evaluate(&spans, &CiFeedbackConfig::default(), None).ok_or("no decision")?;
    assert_eq!(decision, Decision::Exhausted, "no fresh chain");
    assert_eq!(plan.sha, "rewritten");

    spans.push(sp(
        "2026-12-14T09:05:00Z",
        "ci_completed",
        json!({"pr": 72, "sha": "other", "conclusion": "failure"}),
    ));
    let (decision, plan) =
        evaluate(&spans, &CiFeedbackConfig::default(), None).ok_or("no decision")?;
    assert_eq!(decision, Decision::Retried);
    assert_eq!((plan.pr, plan.round), (72, 1));
    Ok(())
}

// ── the in-flight lock ──────────────────────────────────────────────────

/// A queued-and-unanswered round is the lock: `in_flight`, and never a
/// second concurrent round on the same SHA.
#[test]
fn an_unanswered_round_is_in_flight_not_a_second_retry() {
    let spans = vec![
        red("2026-12-14T09:00:00Z"),
        round_span("2026-12-14T09:01:00Z", "abc123", 1),
    ];
    assert!(retry_in_flight(&spans, "abc123"));
    let (decision, plan) =
        evaluate(&spans, &CiFeedbackConfig::default(), None).expect("a decision");
    assert_eq!(decision, Decision::InFlight);
    assert!(plan.retry_in_flight);
    assert_eq!(plan.round, 2, "the plan still names the next round");
}

/// An answered round - the trace carried a newer run after it (a second
/// red fact after the round) - is not a lock: the chain advances.
#[test]
fn an_answered_round_advances_the_chain() {
    // The round span, then a NEWER red fact: the round was answered by a
    // re-run that still failed, so the next evaluate may queue round 2.
    let spans = vec![
        red("2026-12-14T09:00:00Z"),
        round_span("2026-12-14T09:01:00Z", "abc123", 1),
        red("2026-12-14T09:02:00Z"),
    ];
    assert!(
        !retry_in_flight(&spans, "abc123"),
        "a newer red fact answers the round",
    );
}

// ── exhaustion ──────────────────────────────────────────────────────────

/// A SHA at the round limit is exhausted: the decision says so, the
/// plan's round is the spent sum, and a smaller configured limit moves
/// the line earlier.
#[test]
fn the_round_limit_exhausts_the_chain() {
    let spans = vec![
        red("2026-12-14T09:00:00Z"),
        round_span("2026-12-14T09:01:00Z", "abc123", 1),
        red("2026-12-14T09:02:00Z"),
        round_span("2026-12-14T09:03:00Z", "abc123", 2),
        red("2026-12-14T09:04:00Z"),
        round_span("2026-12-14T09:05:00Z", "abc123", 3),
        red("2026-12-14T09:06:00Z"),
    ];
    let (decision, plan) =
        evaluate(&spans, &CiFeedbackConfig::default(), None).expect("a decision");
    assert_eq!(decision, Decision::Exhausted);
    assert!(plan.exhausted);
    assert_eq!(plan.retries_used, 3);
    assert_eq!(plan.round, 3, "an exhausted plan's round is the spent sum");
    assert_eq!(plan.max_rounds, DEFAULT_MAX_ROUNDS);

    // A tighter config: the same chain exhausts after one round.
    let cfg = CiFeedbackConfig {
        max_rounds: Some(1),
        tail_lines: None,
    };
    let (decision, tight_plan) = evaluate(&spans, &cfg, None).expect("a decision");
    assert_eq!(decision, Decision::Exhausted);
    assert_eq!(tight_plan.max_rounds, 1);
}

// ── the bounded tail ────────────────────────────────────────────────────

/// The tail keeps the most recent lines and (joined) respects the
/// character ceiling: most recent kept, never an unbounded plan.
#[test]
fn tails_are_line_and_character_bounded() {
    let lines: Vec<String> = (0..400).map(|n| format!("line {n}")).collect();
    let joined = lines.join("\n");
    let tail = tail_lines(&joined, 10);
    assert_eq!(tail.len(), 10);
    assert_eq!(tail[0], "line 390");
    assert_eq!(tail[9], "line 399");

    let long_line: String = "x".repeat(MAX_TAIL_CHARS + 1_000);
    // The cap cuts from the FRONT: a joined tail over the cap loses its
    // oldest lines, the most recent whole lines are the ones that stay.
    let joined_tail = join_tail(&[long_line.clone(), "b".repeat(50)], MAX_TAIL_CHARS);
    assert!(
        joined_tail.chars().count() <= MAX_TAIL_CHARS,
        "the joined tail never exceeds the character cap",
    );
    assert!(
        joined_tail.ends_with(&"b".repeat(50)),
        "the most recent lines win",
    );
    // One line longer than the whole cap: it gives way entirely - the
    // tail joins whole lines, never truncates mid-line.
    let over_cap = join_tail(&[long_line], MAX_TAIL_CHARS);
    assert!(over_cap.is_empty(), "no partial line ever rides the plan");
}

/// The plan caps the logs the edge passed in: at most
/// [`MAX_LOG_RUNS`] entries - the edge passes them newest-first, the
/// cap keeps the head - each tail re-cut to the budget.
#[test]
fn the_plan_caps_the_log_runs() {
    let logs: Vec<FeedbackLog> = (0..MAX_LOG_RUNS + 2)
        .map(|n| FeedbackLog {
            run_id: n as u64,
            name: format!("run-{n}"),
            log_tail: Some(
                (0..50)
                    .map(|n| format!("l {n}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            error: None,
        })
        .collect();
    let cfg = CiFeedbackConfig {
        max_rounds: None,
        tail_lines: Some(5),
    };
    let (_, plan) = evaluate(&[red("2026-12-14T09:00:00Z")], &cfg, Some(logs)).expect("a decision");
    assert_eq!(plan.logs.len(), MAX_LOG_RUNS);
    assert_eq!(
        plan.logs[0].name, "run-0",
        "the head of the edge's list stays"
    );
    for log in &plan.logs {
        assert_eq!(
            log.log_tail
                .as_ref()
                .map(|tail| tail.lines().count())
                .unwrap_or(0),
            5,
            "every tail re-cut to the budget",
        );
    }
}

// ── the evaluate shape ──────────────────────────────────────────────────

/// No failing fact (nothing, or only green checks) evaluates to nothing
/// the caller sees `None` and prints `no_failure`.
#[test]
fn no_failing_fact_is_a_none_evaluation() {
    let only_green = vec![sp(
        "2026-12-14T09:00:00Z",
        "ci_completed",
        json!({"pr": 71, "sha": "abc123", "conclusion": "success"}),
    )];
    assert!(evaluate(&only_green, &CiFeedbackConfig::default(), None).is_none());

    let empty_trace: Vec<Span> = Vec::new();
    assert!(evaluate(&empty_trace, &CiFeedbackConfig::default(), None).is_none());

    // A PR-less fact (a push trigger's own branch) plans nothing.
    let pr_less = vec![sp(
        "2026-12-14T09:00:00Z",
        "ci_completed",
        json!({"sha": "abc123", "conclusion": "failure"}),
    )];
    assert!(evaluate(&pr_less, &CiFeedbackConfig::default(), None).is_none());
}

/// Non-success conclusions ride the feedback too: a `timed_out` fact
/// evaluates exactly like a `failure` one.
#[test]
fn the_other_conclusions_ride_the_feedback() {
    let spans = vec![sp(
        "2026-12-14T09:00:00Z",
        "ci_completed",
        json!({"pr": 71, "sha": "abc123", "conclusion": "timed_out"}),
    )];
    let (decision, plan) =
        evaluate(&spans, &CiFeedbackConfig::default(), None).expect("a decision");
    assert_eq!(decision, Decision::Retried);
    assert_eq!(plan.conclusion, "timed_out");
}

// ── the dedup ids ───────────────────────────────────────────────────────

/// The retried span's id is the per-(SHA, round) lock: two evaluations
/// of the same PR+SHA+round build the identical id, so the store's
/// dedup collapses concurrent requeues; a new round (or a new SHA)
/// makes a new id.
#[test]
fn retried_span_ids_dedup_per_sha_and_round() {
    let first = round_span("2026-12-14T09:01:00Z", "abc123", 1);
    let again = round_span("2026-12-14T09:09:00Z", "abc123", 1);
    assert_eq!(first.id, again.id, "same PR+SHA+round → same id");
    assert_eq!(first.kind, KIND_RETRIED);
    assert_eq!(
        first.attrs.get("round"),
        Some(&json!(1)),
        "the round rides the attrs",
    );

    let second = round_span("2026-12-14T09:02:00Z", "abc123", 2);
    assert_ne!(first.id, second.id, "a new round → a new id");

    let other_sha = round_span("2026-12-14T09:03:00Z", "def456", 1);
    assert_ne!(first.id, other_sha.id, "a new SHA → a new id");
}

/// A second PR from the same head has its own round ids, so the store
/// keeps its rounds and its budget advances.
#[test]
fn a_second_pr_on_the_same_head_records_its_own_rounds() {
    let first = round_span("2026-12-14T09:01:00Z", "abc123", 1);
    let mut other = plan("abc123", 1);
    other.pr = 72;
    let second = retried_span(&item_ref(), &other, "3fa9c1e2b7d0", "2026-12-14T09:02:00Z");
    assert_ne!(first.id, second.id);
    assert_eq!(retries_used(&[first, second], 72), 1);
}

/// The exhausted line is once per item and PR - no round or SHA in the id.
#[test]
fn exhausted_span_ids_are_once_per_pr() {
    let spans = vec![
        red("2026-12-14T09:00:00Z"),
        round_span("2026-12-14T09:01:00Z", "abc123", 1),
        round_span("2026-12-14T09:02:00Z", "abc123", 2),
        round_span("2026-12-14T09:03:00Z", "abc123", 3),
        red("2026-12-14T09:04:00Z"),
    ];
    let (_, plan) = evaluate(&spans, &CiFeedbackConfig::default(), None).expect("a decision");
    let first = exhausted_span(&item_ref(), &plan, "3fa9c1e2b7d0", "2026-12-14T09:10:00Z");
    let second = exhausted_span(&item_ref(), &plan, "3fa9c1e2b7d0", "2026-12-14T09:20:00Z");
    assert_eq!(first.id, second.id, "the store keeps the first line");
    let mut rewritten = plan.clone();
    rewritten.sha = "rewritten".into();
    let third = exhausted_span(
        &item_ref(),
        &rewritten,
        "3fa9c1e2b7d0",
        "2026-12-14T09:30:00Z",
    );
    assert_eq!(first.id, third.id, "a rewritten head adds no second line");
    assert_eq!(first.kind, KIND_EXHAUSTED);
    assert_eq!(first.ts, "2026-12-14T09:10:00Z");
    assert_eq!(first.stage, Stage::Verify);
    assert_eq!(first.source, "spiral");
}
