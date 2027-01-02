//! cleanup tests (issue #3916): one regression per acceptance row - a
//! throwing stream step cannot stop later steps, the transport release
//! survives failing stream and cache steps, the runner never panics and
//! logs exactly one record per failed step, and the canonical order is
//! code (the phases), never array position.
//!
//! The tests inject every step, record the order the steps actually ran
//! in, and read the module's one-log-record-per-failure contract through
//! the injected sink. The default panic hook may still print its own
//! crash line for a caught panic: those lines are Rust's, not the
//! module's records, and no assertion reads stderr.

use spiral_core::cleanup::{CleanupPhase, CleanupRunner, StepOutcome};
use std::cell::RefCell;
use std::rc::Rc;

/// The order the steps actually ran in; one fixture's closures share
/// this anchor.
type Record = Rc<RefCell<Vec<String>>>;

/// The failed steps' log records, as the sink saw them.
type Log = Rc<RefCell<Vec<(String, String)>>>;

fn record_step(record: &Record, name: &str) {
    record.borrow_mut().push(name.to_string());
}

/// The fixture sink the tests hand to `run` (the caller's log record).
fn sink(log: &Log) -> impl FnMut(&str, &str) {
    let log = log.clone();
    move |name: &str, text: &str| {
        log.borrow_mut().push((name.to_string(), text.to_string()));
    }
}

#[test]
fn a_throwing_stream_step_does_not_stop_later_steps() {
    let record: Record = Rc::new(RefCell::new(Vec::new()));
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let mut runner = CleanupRunner::new();
    // The stream step that throws synchronously: the walk catches the
    // failure here, never letting it into the caller's control flow.
    runner.named(
        CleanupPhase::Stream,
        "stream key",
        || -> Result<(), String> { std::panic::panic_any("stream delete failed") },
    );
    {
        let record = record.clone();
        runner.named(CleanupPhase::Cache, "cache entry", move || {
            record_step(&record, "cache entry");
            Ok(())
        });
    }
    {
        let record = record.clone();
        runner.named(CleanupPhase::Transport, "transport release", move || {
            record_step(&record, "transport release");
            Ok(())
        });
    }
    let mut log_sink = sink(&log);
    let results = runner.run(&mut log_sink);

    // The steps after the broken one still ran.
    let ran = record.borrow().clone();
    assert_eq!(ran, vec!["cache entry", "transport release"]);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].name, "stream key");
    assert_eq!(results[0].phase, CleanupPhase::Stream);
    assert_eq!(
        results[0].outcome,
        StepOutcome::Failed("stream delete failed".to_string())
    );
    assert_eq!(results[1].outcome, StepOutcome::Succeeded);
    assert_eq!(results[2].outcome, StepOutcome::Succeeded);
    // One log record for exactly the failure, with name and error text.
    let logged = log.borrow().clone();
    assert_eq!(
        logged,
        vec![("stream key".to_string(), "stream delete failed".to_string())]
    );
}

#[test]
fn transport_release_runs_when_stream_and_cache_steps_fail() {
    let record: Record = Rc::new(RefCell::new(Vec::new()));
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let mut runner = CleanupRunner::new();
    runner.named(
        CleanupPhase::Stream,
        "stream key",
        || -> Result<(), String> { Err("stream delete failed".to_string()) },
    );
    runner.named(
        CleanupPhase::Cache,
        "cache entry",
        || -> Result<(), String> { std::panic::panic_any("cache delete failed") },
    );
    {
        let record = record.clone();
        runner.named(CleanupPhase::Transport, "transport release", move || {
            record_step(&record, "transport release");
            Ok(())
        });
    }
    let mut log_sink = sink(&log);
    let results = runner.run(&mut log_sink);

    // The transport release was attempted and observed, with both steps
    // before it failing.
    let ran = record.borrow().clone();
    assert_eq!(ran, vec!["transport release"]);
    match results.len() {
        3 => {
            let transport = &results[2];
            assert_eq!(transport.name, "transport release");
            assert_eq!(transport.phase, CleanupPhase::Transport);
            assert_eq!(transport.outcome, StepOutcome::Succeeded);
        }
        _ => panic!("expected three step results"),
    }
    // Exactly one record for each of the two failed steps before it.
    let logged = log.borrow().clone();
    assert_eq!(logged.len(), 2);
    assert_eq!(
        logged[0],
        ("stream key".to_string(), "stream delete failed".to_string())
    );
    assert_eq!(
        logged[1],
        ("cache entry".to_string(), "cache delete failed".to_string())
    );
}

#[test]
fn the_runner_never_panics_and_logs_exactly_one_record_per_failed_step() {
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let mut runner = CleanupRunner::new();
    runner.named(
        CleanupPhase::Stream,
        "stream key",
        || -> Result<(), String> { Ok(()) },
    );
    runner.named(
        CleanupPhase::Cache,
        "cache entry",
        || -> Result<(), String> { Err("cache delete failed".to_string()) },
    );
    runner.named(
        CleanupPhase::Transport,
        "transport release",
        || -> Result<(), String> { std::panic::panic_any("lease reclamation failed") },
    );
    let mut log_sink = sink(&log);
    // The walk itself returning normally is the no-panic assertion.
    let results = runner.run(&mut log_sink);

    assert_eq!(results.len(), 3);
    let failed: Vec<&str> = results
        .iter()
        .filter(|result| result.outcome.failed())
        .map(|result| result.name.as_str())
        .collect();
    assert_eq!(failed, vec!["cache entry", "transport release"]);
    // Exactly one record per failed step: step name plus error text.
    let logged = log.borrow().clone();
    assert_eq!(logged.len(), 2);
    assert_eq!(
        logged[0],
        ("cache entry".to_string(), "cache delete failed".to_string())
    );
    assert_eq!(
        logged[1],
        (
            "transport release".to_string(),
            "lease reclamation failed".to_string()
        )
    );
}

#[test]
fn the_canonical_order_is_code_not_array_position() {
    let record: Record = Rc::new(RefCell::new(Vec::new()));
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let mut runner = CleanupRunner::new();
    // The transport release registered first, the stream key last -
    // exactly the reversed shape the acceptance names: the order must
    // come from the phases, never from the array position.
    for (phase, name) in [
        (CleanupPhase::Transport, "transport release"),
        (CleanupPhase::Cache, "cache entry"),
        (CleanupPhase::Stream, "stream key"),
    ] {
        let record = record.clone();
        runner.named(phase, name, move || {
            record_step(&record, name);
            Ok(())
        });
    }
    let mut log_sink = sink(&log);
    let results = runner.run(&mut log_sink);

    let ran = record.borrow().clone();
    assert_eq!(ran, vec!["stream key", "cache entry", "transport release"]);
    let phases: Vec<CleanupPhase> = results.iter().map(|result| result.phase).collect();
    assert_eq!(
        phases,
        vec![
            CleanupPhase::Stream,
            CleanupPhase::Cache,
            CleanupPhase::Transport
        ]
    );
}

#[test]
fn a_clean_run_reports_every_step_succeeded_and_logs_nothing() {
    let record: Record = Rc::new(RefCell::new(Vec::new()));
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let mut runner = CleanupRunner::new();
    {
        let record = record.clone();
        runner.named(CleanupPhase::Stream, "stream key", move || {
            record_step(&record, "stream key");
            Ok(())
        });
    }
    runner.named(CleanupPhase::Cache, "cache entry", {
        let record = record.clone();
        move || {
            record_step(&record, "cache entry");
            Ok(())
        }
    });
    runner.named(CleanupPhase::Transport, "transport release", {
        let record = record.clone();
        move || {
            record_step(&record, "transport release");
            Ok(())
        }
    });
    let mut log_sink = sink(&log);
    let results = runner.run(&mut log_sink);

    assert_eq!(results.len(), 3);
    assert!(results
        .iter()
        .all(|result| result.outcome == StepOutcome::Succeeded));
    let ran = record.borrow().clone();
    assert_eq!(ran, vec!["stream key", "cache entry", "transport release"]);
    assert!(log.borrow().is_empty());
}

#[test]
fn ties_inside_one_phase_keep_registration_order() {
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let mut runner = CleanupRunner::new();
    runner.named(
        CleanupPhase::Stream,
        "second stream key",
        || -> Result<(), String> { Ok(()) },
    );
    runner.named(
        CleanupPhase::Stream,
        "first stream key",
        || -> Result<(), String> { Ok(()) },
    );
    let mut log_sink = sink(&log);
    let results = runner.run(&mut log_sink);

    let names: Vec<&str> = results.iter().map(|result| result.name.as_str()).collect();
    assert_eq!(names, vec!["first stream key", "second stream key"]);
}
