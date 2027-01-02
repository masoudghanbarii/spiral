//! The runner's paired-fixture parity test (issue #41): one fixture of
//! daemon JSONL records, each record turned into a span twice - through
//! [`spiral_core::ingest_daemon`] (what the ingest folds today) and
//! through [`spiral_core::runner`]'s constructors (what the Rust runner
//! builds) - must fold to the same item states and score the same
//! scorecards. A run's trail reads the same whichever runner produced
//! it.
//!
//! The fixture covers the four shapes a run can take: a first-model
//! success, a fallback chain (two `model_retry`s with an `agent_exit`
//! between), a timeout that ends the chain, and a run still in flight
//! with its elapsed warning.

use spiral_core::ingest_daemon::daemon_line_to_span;
use spiral_core::runner::{
    agent_exit_span, model_retry_span, run_elapsed_warning_span, run_finished_span,
    run_started_span,
};
use spiral_core::scorecard::scorecards;
use spiral_core::span::ItemRef;
use spiral_core::state::fold;

// The factory version both sides stamp; fold and scorecards read it but
// only through equality - one shared value is what matters.
const VERSION: &str = "v0.2.0";
const TS: [&str; 10] = [
    "2026-12-10T20:56:55Z", // run 1 start
    "2026-12-10T20:57:10Z", // run 1 agent_exit (alpha, exit 1)
    "2026-12-10T20:57:40Z", // run 1 model_retry (alpha)
    "2026-12-10T20:58:05Z", // run 1 agent_exit (beta, exit 0)
    "2026-12-10T21:00:00Z", // run 1 run_finished (success)
    "2026-12-10T22:00:30Z", // run 2 start
    "2026-12-10T22:05:00Z", // run 2 elapsed warning
    "2026-12-10T23:00:30Z", // run 2 agent_exit (timeout kill)
    "2026-12-10T23:00:31Z", // run 2 model_retry (alpha, exit 124)
    "2026-12-10T23:00:32Z", // run 2 run_finished (timeout)
];

/// One run's trail, fixture form: the daemon's JSONL records (what
/// `agent_daemon.py` writes to `logs/daemon.jsonl`).
fn daemon_records() -> Vec<String> {
    let mut lines = Vec::new();
    // Run 1 (issue 7): chain alpha→beta; alpha failed (exit 1), beta
    // succeeded. run_started, agent_exit (alpha), model_retry,
    // agent_exit (beta), run_finished (success).
    lines.push(format!(
        r#"{{"ts":"{}","kind":"run_started","run_id":1,"repo":"octo/spiral","issue":7,"event":"issues","action":"opened","models":["alpha","beta"],"log":"20261210T205655Z-run1-spiral-i7.log"}}"#,
        TS[0]
    ));
    lines.push(format!(
        r#"{{"ts":"{}","kind":"agent_exit","repo":"octo/spiral","issue":7,"model":"alpha","exit_code":1,"duration_s":15.0,"session":"ses_a1"}}"#,
        TS[1]
    ));
    lines.push(format!(
        r#"{{"ts":"{}","kind":"model_retry","run_id":1,"repo":"octo/spiral","issue":7,"model":"alpha","exit_code":1}}"#,
        TS[2]
    ));
    lines.push(format!(
        r#"{{"ts":"{}","kind":"agent_exit","repo":"octo/spiral","issue":7,"model":"beta","exit_code":0,"duration_s":20.0,"session":"ses_b1"}}"#,
        TS[3]
    ));
    lines.push(format!(
        r#"{{"ts":"{}","kind":"run_finished","run_id":1,"status":"success","model":"beta","session":"ses_b1","duration_s":185.0}}"#,
        TS[4]
    ));
    // Run 2 (issue 7): the only model hit its limit - a timeout. Its
    // watchdog warned once at 10 minutes in flight.
    lines.push(format!(
        r#"{{"ts":"{}","kind":"run_started","run_id":2,"repo":"octo/spiral","issue":7,"event":"issue_comment","action":"created","models":["alpha"],"log":"20261210T220030Z-run2-spiral-i7.log"}}"#,
        TS[5]
    ));
    lines.push(format!(
        r#"{{"ts":"{}","kind":"run_elapsed_warning","run_id":2,"repo":"octo/spiral","issue":7,"minutes":10}}"#,
        TS[6]
    ));
    lines.push(format!(
        r#"{{"ts":"{}","kind":"agent_exit","repo":"octo/spiral","issue":7,"model":"alpha","exit_code":124,"duration_s":3600.0}}"#,
        TS[7]
    ));
    lines.push(format!(
        r#"{{"ts":"{}","kind":"model_retry","run_id":2,"repo":"octo/spiral","issue":7,"model":"alpha","exit_code":124}}"#,
        TS[8]
    ));
    lines.push(format!(
        r#"{{"ts":"{}","kind":"run_finished","run_id":2,"status":"timeout","model":null,"session":null,"duration_s":3600.5}}"#,
        TS[9]
    ));
    lines
}

/// The same trail, Rust-constructor form: the runner's spans for the
/// same runs, with the same routed keys and attrs.
fn runner_spans() -> Vec<spiral_core::span::Span> {
    let item = ItemRef::parse("octo/spiral#7").unwrap();
    let chain = vec!["alpha".to_string(), "beta".to_string()];
    vec![
        // Run 1.
        run_started_span(
            &item,
            1,
            "issues",
            "opened",
            &chain,
            "20261210T205655Z-run1-spiral-i7.log",
            TS[0],
            VERSION,
            None,
            None,
            None,
            None,
            None,
        ),
        agent_exit_span(
            &item,
            0,
            "alpha",
            1,
            15.0,
            Some("ses_a1"),
            None,
            None,
            None,
            None,
            TS[1],
            VERSION,
        ),
        model_retry_span(&item, 1, 0, "alpha", 1, TS[2], VERSION),
        agent_exit_span(
            &item,
            1,
            "beta",
            0,
            20.0,
            Some("ses_b1"),
            None,
            None,
            None,
            None,
            TS[3],
            VERSION,
        ),
        run_finished_span(
            1,
            "success",
            Some("beta"),
            Some("ses_b1"),
            None,
            None,
            185.0,
            TS[4],
            VERSION,
        ),
        // Run 2.
        run_started_span(
            &item,
            2,
            "issue_comment",
            "created",
            &["alpha".to_string()],
            "20261210T220030Z-run2-spiral-i7.log",
            TS[5],
            VERSION,
            None,
            None,
            None,
            None,
            None,
        ),
        run_elapsed_warning_span(&item, 2, 10, TS[6], VERSION),
        agent_exit_span(
            &item, 0, "alpha", 124, 3600.0, None, None, None, None, None, TS[7], VERSION,
        ),
        model_retry_span(&item, 2, 0, "alpha", 124, TS[8], VERSION),
        run_finished_span(2, "timeout", None, None, None, None, 3600.5, TS[9], VERSION),
    ]
}

#[test]
fn runner_spans_fold_and_score_like_the_daemons_records() {
    // Daemon side: every fixture line through the ingest conversion.
    let mut daemon_spans = Vec::new();
    for line in daemon_records() {
        let span = daemon_line_to_span(&line, VERSION, None)
            .expect("the fixture line parses")
            .expect("the fixture line is a record");
        daemon_spans.push(span);
    }
    let rust_spans = runner_spans();

    // Structural parity, span by span: same item, same run, same kind,
    // same attrs. The id and source differ by design (ingest hashes its
    // own key; the runner stamps `spiral`).
    for (daemon, rust) in daemon_spans.iter().zip(rust_spans.iter()) {
        assert_eq!(daemon.kind, rust.kind, "kind: {}", rust.kind);
        assert_eq!(daemon.ts, rust.ts, "ts of {}", rust.kind);
        assert_eq!(daemon.item, rust.item, "item of {}", rust.kind);
        assert_eq!(daemon.run, rust.run, "run of {}", rust.kind);
        assert_eq!(daemon.attrs, rust.attrs, "attrs of {}", rust.kind);
    }
    assert_eq!(daemon_spans.len(), rust_spans.len());

    // Fold parity: the item's spans (what lands in the item file on
    // both sides - neither runner's `run_finished` carries an item).
    let daemon_item: Vec<_> = daemon_spans
        .iter()
        .filter(|s| s.item.is_some())
        .cloned()
        .collect();
    let rust_item: Vec<_> = rust_spans
        .iter()
        .filter(|s| s.item.is_some())
        .cloned()
        .collect();
    let daemon_fold = fold(&daemon_item);
    let rust_fold = fold(&rust_item);
    // The children's `id` is the naming span's own id - and the id and
    // source differ by design between the two producers (ingest hashes
    // its own key; the runner stamps `spiral`), exactly as the
    // structural loop above notes. Every other child field is the
    // derivation's reading of the same trail and must match.
    assert_eq!(daemon_fold.children.len(), rust_fold.children.len());
    for (daemon_child, rust_child) in daemon_fold.children.iter().zip(&rust_fold.children) {
        assert_eq!(daemon_child.run, rust_child.run);
        assert_eq!(daemon_child.phase, rust_child.phase);
        assert_eq!(daemon_child.kind, rust_child.kind);
        assert_eq!(daemon_child.attempt, rust_child.attempt);
        assert_eq!(daemon_child.started_at, rust_child.started_at);
        assert_eq!(daemon_child.ended_at, rust_child.ended_at);
    }
    let mut daemon_fold = daemon_fold;
    let mut rust_fold = rust_fold;
    daemon_fold.children.clear();
    rust_fold.children.clear();
    assert_eq!(daemon_fold, rust_fold);

    // Scorecard parity: the whole trail (the item-less run_finished
    // rides the ts window into its run, whichever source built it).
    let daemon_scores = scorecards(&daemon_spans);
    let rust_scores = scorecards(&rust_spans);
    assert_eq!(daemon_scores, rust_scores);
}

/// The fold's own reading of the fixture - the item keeps `Building`
/// through a success (the `run_finished` is item-less by design, the
/// verifier's verdict is what closes) and still reads its retry count.
#[test]
fn the_fixture_folds_to_the_states_the_daemon_led() {
    let rust_spans = runner_spans();
    let item: Vec<_> = rust_spans
        .iter()
        .filter(|s| s.item.is_some())
        .cloned()
        .collect();
    let view = fold(&item);
    // The last fact the item file carries is run 2's agent_exit; the
    // fold stays Building (issue #41: the runner does not "improve" the
    // daemon's fold).
    assert_eq!(view.state, Some(spiral_core::state::ItemState::Building));
    // The retried runs are visible in the scorecards: run 1 fell back
    // once (its last `model_retry` names the model that died, `alpha`)
    // and succeeded; run 2 hit its timeout on the chain's only entry.
    let scores = scorecards(&rust_spans);
    assert_eq!(scores.len(), 2, "{scores:?}");
    let run1 = &scores[0];
    assert_eq!(run1.run, 1);
    assert_eq!(run1.fallbacks, 1);
    assert_eq!(run1.model.as_deref(), Some("alpha"));
    assert_eq!(run1.outcome, spiral_core::scorecard::Outcome::Answered);
    let run2 = &scores[1];
    assert_eq!(run2.run, 2);
    assert_eq!(run2.fallbacks, 1);
    assert_eq!(run2.model.as_deref(), Some("alpha"));
    // Issue #217: run 2 hit its timeout limit - the finish spells
    // `timeout`, and the classifier reads the kill as the interrupted
    // stop it is: a non-failure stop, never a build failure.
    assert_eq!(run2.outcome, spiral_core::scorecard::Outcome::Interrupted);
    assert!(!run2.classification.is_failure);
}
