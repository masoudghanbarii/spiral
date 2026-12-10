//! Tests for `spiral_exec::executor` (ADR-0001 D5, issue #26): the three
//! capability modes, the span each attempt writes, idempotency per action
//! key, and the three-failure abandonment. Everything runs against a temp
//! trace store and the in-memory [`FakeGitHub`] — no test spawns a process
//! or touches the network (ADR-0001 D2).

use serde_json::Value;
use spiral_core::decide::{Action, StatusState, VERIFY_CONTEXT, VERIFY_DESCRIPTION};
use spiral_core::factory::Mode;
use spiral_core::span::{span_id, Span};
use spiral_exec::executor::{execute, Outcome, RETRY_LIMIT};
use spiral_exec::github::FakeGitHub;
use spiral_store::trace::TraceStore;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path for one test's store.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-executor-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ))
}

const NOW: &str = "2026-12-11T00:00:00Z";
const FACTORY: &str = "ab12cd34ef56";
const SHA: &str = "0123456789abcdef";

/// The one action of V2: the pending `spiral/verify` status.
fn action() -> Action {
    let item = "masoudghanbarii/spiral#26"
        .parse()
        .expect("owner/repo#issue");
    Action::SetStatus {
        item,
        repo: "masoudghanbarii/spiral".into(),
        sha: SHA.into(),
        context: VERIFY_CONTEXT.into(),
        state: StatusState::Pending,
        description: VERIFY_DESCRIPTION.into(),
    }
}

fn store() -> TraceStore {
    TraceStore::open(temp_dir("home")).expect("temp store opens")
}

/// Every span the store holds for the action's item.
fn spans_of(store: &TraceStore, action: &Action) -> Vec<Span> {
    let item = match action {
        Action::SetStatus { item, .. } => item.clone(),
    };
    store.read_item(&item).spans
}

// --------------------------------------------------------------------- mode

#[test]
fn mode_off_decides_nothing_at_all() {
    let store = store();
    let gh = FakeGitHub::new();
    let action = action();
    let outcome = execute(&action, Mode::Off, &store, &gh, NOW, FACTORY);
    assert_eq!(outcome, Outcome::Skipped);
    assert_eq!(gh.calls(), 0, "off mode must not touch GitHub");
    assert!(
        spans_of(&store, &action).is_empty(),
        "off mode writes no span"
    );
}

#[test]
fn mode_shadow_records_the_decision_and_performs_no_effect() {
    let store = store();
    let gh = FakeGitHub::new();
    let action = action();
    let key = action.key();

    let outcome = execute(&action, Mode::Shadow, &store, &gh, NOW, FACTORY);
    assert_eq!(outcome, Outcome::Shadow);
    assert_eq!(gh.calls(), 0, "shadow mode makes no GitHub call");
    assert!(gh.statuses().is_empty(), "shadow mode sets no status");

    let spans = spans_of(&store, &action);
    assert_eq!(spans.len(), 1);
    let span = &spans[0];
    assert_eq!(span.kind, "action_shadow");
    assert_eq!(span.stage, spiral_core::span::Stage::Verify);
    assert_eq!(span.source, "spiral");
    assert_eq!(span.ts, NOW);
    assert_eq!(span.factory, FACTORY);
    assert_eq!(
        span.id,
        span_id("spiral", &format!("action_shadow:{key}:1"))
    );
    assert_eq!(
        span.attrs.get("key").and_then(Value::as_str),
        Some(key.as_str())
    );
    assert_eq!(
        span.attrs.get("capability").and_then(Value::as_str),
        Some("verify")
    );
    assert_eq!(span.attrs.get("sha").and_then(Value::as_str), Some(SHA));
    assert_eq!(
        span.attrs.get("context").and_then(Value::as_str),
        Some(VERIFY_CONTEXT)
    );
    assert_eq!(
        span.attrs.get("state").and_then(Value::as_str),
        Some("pending")
    );
    assert_eq!(
        span.attrs.get("description").and_then(Value::as_str),
        Some(VERIFY_DESCRIPTION)
    );

    // The same decision is not recorded twice: a settled key is closed.
    let again = execute(&action, Mode::Shadow, &store, &gh, NOW, FACTORY);
    assert_eq!(again, Outcome::Skipped);
    assert_eq!(spans_of(&store, &action).len(), 1);
}

#[test]
fn mode_on_calls_set_status_once_and_appends_action_done() {
    let store = store();
    let gh = FakeGitHub::new();
    let action = action();
    let key = action.key();

    let outcome = execute(&action, Mode::On, &store, &gh, NOW, FACTORY);
    assert_eq!(outcome, Outcome::Done);

    let statuses = gh.statuses();
    assert_eq!(statuses.len(), 1, "the effect happens exactly once");
    let call = &statuses[0];
    assert_eq!(call.repo, "masoudghanbarii/spiral");
    assert_eq!(call.sha, SHA);
    assert_eq!(call.context, VERIFY_CONTEXT);
    assert_eq!(call.state, "pending");
    assert_eq!(call.description, VERIFY_DESCRIPTION);

    let spans = spans_of(&store, &action);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].kind, "action_done");
    assert_eq!(
        spans[0].id,
        span_id("spiral", &format!("action_done:{key}:1"))
    );
    assert_eq!(spans[0].factory, FACTORY);
    assert_eq!(spans[0].ts, NOW);

    // Executing the same action twice performs the effect once.
    let again = execute(&action, Mode::On, &store, &gh, NOW, FACTORY);
    assert_eq!(again, Outcome::Skipped);
    assert_eq!(gh.statuses().len(), 1, "no second call");
    assert_eq!(spans_of(&store, &action).len(), 1, "no second done span");
}

// ------------------------------------------------------------------ failures

#[test]
fn a_failing_set_status_appends_action_failed() {
    let store = store();
    let gh = FakeGitHub::new().with_failing_repo("masoudghanbarii/spiral");
    let action = action();
    let key = action.key();

    let outcome = execute(&action, Mode::On, &store, &gh, NOW, FACTORY);
    assert_eq!(outcome, Outcome::Failed);
    assert!(gh.statuses().is_empty(), "a failing call sets no status");

    let spans = spans_of(&store, &action);
    assert_eq!(
        spans.len(),
        1,
        "only the failure span, not an abandoned one"
    );
    assert_eq!(spans[0].kind, "action_failed");
    assert_eq!(
        spans[0].id,
        span_id("spiral", &format!("action_failed:{key}:1"))
    );
    let error = spans[0].attrs.get("error").and_then(Value::as_str);
    assert!(error.is_some(), "attrs.error carries the typed error");
    assert!(error.unwrap().contains("gh exited non-zero"));

    // A failed key is not settled: the next pass decides and retries it.
    let outcome = execute(&action, Mode::On, &store, &gh, NOW, FACTORY);
    assert_eq!(outcome, Outcome::Failed);
    let spans = spans_of(&store, &action);
    let ids: Vec<String> = spans.iter().map(|span| span.id.clone()).collect();
    assert_eq!(ids.len(), 2, "the second failure is a second span");
    let second = span_id("spiral", &format!("action_failed:{key}:2"));
    assert!(ids.contains(&second), "the attempt number moved");
}

#[test]
fn three_failures_append_action_abandoned_and_stop_the_key() {
    let store = store();
    let gh = FakeGitHub::new().with_failing_repo("masoudghanbarii/spiral");
    let action = action();
    let key = action.key();

    for attempt in 1..=RETRY_LIMIT {
        let outcome = execute(&action, Mode::On, &store, &gh, NOW, FACTORY);
        assert_eq!(outcome, Outcome::Failed);
        let spans = spans_of(&store, &action);
        assert_eq!(
            spans.iter().filter(|s| s.kind == "action_failed").count(),
            attempt as usize,
            "failure {attempt} is recorded"
        );
        if attempt < RETRY_LIMIT {
            assert!(
                !spans.iter().any(|s| s.kind == "action_abandoned"),
                "attempt {attempt} must not abandon yet"
            );
        } else {
            let abandoned: Vec<&Span> = spans
                .iter()
                .filter(|s| s.kind == "action_abandoned")
                .collect();
            assert_eq!(abandoned.len(), 1, "the abandonment marker is there");
            assert_eq!(
                abandoned[0].id,
                span_id("spiral", &format!("action_abandoned:{key}:3"))
            );
        }
    }

    // No further attempts: the key is abandoned.
    let outcome = execute(&action, Mode::On, &store, &gh, NOW, FACTORY);
    assert_eq!(outcome, Outcome::Skipped);
    assert!(gh.statuses().is_empty());
    let spans = spans_of(&store, &action);
    assert_eq!(
        spans
            .iter()
            .filter(|s| s.kind == "action_abandoned")
            .count(),
        1
    );
    assert_eq!(
        spans.iter().filter(|s| s.kind == "action_failed").count(),
        3
    );
}

// ----------------------------------------------------------------- attempts

#[test]
fn a_key_that_failed_twice_succeeds_as_attempt_three() {
    let store = store();
    let action = action();
    let key = action.key();

    let failing = FakeGitHub::new().with_failing_repo("masoudghanbarii/spiral");
    assert_eq!(
        execute(&action, Mode::On, &store, &failing, NOW, FACTORY),
        Outcome::Failed
    );
    let working = FakeGitHub::new();
    let outcome = execute(&action, Mode::On, &store, &working, NOW, FACTORY);
    assert_eq!(outcome, Outcome::Done, "the retry goes through");
    assert_eq!(working.statuses().len(), 1);

    let spans = spans_of(&store, &action);
    let done: Vec<&Span> = spans.iter().filter(|s| s.kind == "action_done").collect();
    assert_eq!(done.len(), 1);
    assert_eq!(
        done[0].id,
        span_id("spiral", &format!("action_done:{key}:2"))
    );
}
