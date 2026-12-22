//! spiral_core::task_chat acceptance tests (issue #187): the pure
//! policy's contracts, fakes only — no I/O, no clock (ADR-0001 D2).
//!
//! The regressions the issue's per-task chat layer names:
//!
//! 1. **The classification is vocabulary-bound and computed at intake.**
//!    Every shipped verb names a class, an unknown verb asks before it
//!    acts (the most restrictive read), and a plain conversational
//!    message names nothing.
//! 2. **The recorded class only ever rises** ([`raise_class`]): a later
//!    recomputation raises the gate, never lowers it (pitfall 1).
//! 3. **The request ids are content-addressed** ([`intake_request`]):
//!    the same id + payload is the duplicate verdict — idempotent,
//!    never re-executed — the same id with a different payload is a
//!    conflict, refused (pitfall 2).
//! 4. **The run bindings validate at both ends** ([`bind`] and
//!    [`revalidate`]): a live action refuses a terminal run, a
//!    resubmission refuses an in-flight one, and the execution-time
//!    revalidation recomputes from the latest spans — the enqueue-time
//!    check never stands alone (pitfall 5).
//! 5. **The questions expire** ([`review_questions`]): a past-expiry
//!    hold releases with its recorded fallback, unexpired holds stay,
//!    the pass is idempotent (pitfall 4).
//! 6. **The final reply dedupes** ([`final_reply_once`]): a closing
//!    reply that repeats the last tool output records once, not twice
//!    (pitfall 6).
//! 7. **The conversation never moves the work item**: every
//!    [`message_span`] carries `attrs.session_kind = "chat"` (the
//!    fold's write barrier) and the folded state before and after is
//!    the same, while the entries still ride the timeline.

use spiral_core::action_class::payload_sha;
use spiral_core::chat::{is_chat_span, SOURCE};
use spiral_core::serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::stage_history::{run_statuses, RunStatus};
use spiral_core::state::{fold, ItemState};
use spiral_core::task_chat::{
    action_verb, bind, binding_mode, classify_action, final_reply_once, intake_request,
    message_entry_id, message_span, names_action, observe_reply, raise_class, request_entry_id,
    review_questions, target_run, BindingMode, BindingRefusal, Intake, LifecycleClass,
    PendingQuestion, Policy, RequestStatus,
};

const REF: &str = "masoudghanbarii/spiral#187";

/// The item the tests talk to.
fn item_ref() -> ItemRef {
    REF.parse().unwrap()
}

/// One pipeline span, the shape ingest appends.
fn run_span(id_text: &str, ts: &str, run: u64, kind: &str, attrs: Value) -> Span {
    Span::new(
        span_id("test", id_text),
        ts.into(),
        Some(item_ref()),
        Some(run),
        Stage::Run,
        kind,
        "daemon",
        "test-factory",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// An in-flight run 4 and a failed run 3, the statuses the bindings read.
fn spans() -> Vec<Span> {
    vec![
        run_span("s1", "2026-12-14T09:00:00Z", 3, "run_started", json!({})),
        run_span(
            "s2",
            "2026-12-14T09:05:00Z",
            3,
            "run_finished",
            json!({"status": "failed"}),
        ),
        run_span("s3", "2026-12-15T09:00:00Z", 4, "run_started", json!({})),
    ]
}

// ------------------------------------------------------- classification

/// The classification is vocabulary-bound, `/`-tolerant and
/// punctuation-tolerant; the unknown reads as the most restrictive
/// class (an unrecognized request asks before it acts).
#[test]
fn the_classifier_names_one_class_per_verb() {
    for verb in ["show", "list", "status", "timeline", "/logs"] {
        assert_eq!(classify_action(verb), LifecycleClass::Observe, "{verb}");
    }
    for verb in ["note", "tag", "set x=1", "/save this"] {
        assert_eq!(classify_action(verb), LifecycleClass::Mutate, "{verb}");
    }
    for verb in [
        "retry", "rerun", "requeue", "/restart", "cancel", "stop it", "pause", "resume", "park it",
        "force",
    ] {
        assert_eq!(classify_action(verb), LifecycleClass::RunCommand, "{verb}");
    }
    // An unknown verb asks before it acts.
    assert_eq!(classify_action("mull it over"), LifecycleClass::RunCommand);
    // The word is normalized: slashes and trailing punctuation drop.
    assert_eq!(action_verb("/pause!").as_deref(), Some("pause"));
    assert!(action_verb("").is_none());
    // A plain conversation names no action verb.
    assert!(!names_action("what happened in run 4?"));
    assert!(names_action("status of run 4"));
}

/// The run number a request's text targets: the mention the binding
/// acts on, punctuation and case forgiven, the last mention winning;
/// no mention is no target.
#[test]
fn the_target_run_reads_the_text() {
    assert_eq!(target_run("cancel run 7"), Some(7));
    assert_eq!(target_run("/retry RUN 6,"), Some(6));
    assert_eq!(target_run("pause run 12!"), Some(12));
    assert_eq!(target_run("note run 44 fixed"), Some(44));
    assert_eq!(
        target_run("run away from run 8"),
        Some(8),
        "the last mention wins"
    );
    assert_eq!(target_run("cancel"), None);
    assert_eq!(target_run("the run"), None);
    assert_eq!(target_run(""), None);
}

/// Pitfall 1: the recorded class only ever rises — a recomputation
/// that names a more restrictive class raises the gate; one that names
/// a less restrictive class leaves the recorded one standing.
#[test]
fn the_recorded_class_only_ever_rises() {
    // An `Observe` intake recomputed as a run command raises.
    assert_eq!(
        raise_class(LifecycleClass::Observe, "cancel run 5"),
        LifecycleClass::RunCommand
    );
    // A `RunCommand` recording never drops, whatever the recompute.
    assert_eq!(
        raise_class(LifecycleClass::RunCommand, "show status"),
        LifecycleClass::RunCommand
    );
    // The merge is the max of the two ranks, in both spellings.
    assert_eq!(
        LifecycleClass::merge(LifecycleClass::Observe, LifecycleClass::Mutate),
        LifecycleClass::Mutate
    );
    assert_eq!(
        LifecycleClass::merge(LifecycleClass::Mutate, LifecycleClass::Observe),
        LifecycleClass::Mutate
    );
    // And the rank ordering reads least to most restrictive.
    assert!(LifecycleClass::Observe < LifecycleClass::Mutate);
    assert!(LifecycleClass::Mutate < LifecycleClass::RunCommand);
}

/// The shipped policy: observations execute at once; mutations and run
/// commands owe their confirmation.
#[test]
fn the_policy_gates_the_effective_class() {
    let policy = Policy::default();
    assert!(!policy.needs_confirmation(LifecycleClass::Observe));
    assert!(policy.needs_confirmation(LifecycleClass::Mutate));
    assert!(policy.needs_confirmation(LifecycleClass::RunCommand));
    // The wire forms round-trip.
    for class in [
        LifecycleClass::Observe,
        LifecycleClass::Mutate,
        LifecycleClass::RunCommand,
    ] {
        assert_eq!(LifecycleClass::parse(class.as_str()), Some(class));
        assert_eq!(LifecycleClass::parse("bogus"), None);
    }
}

// --------------------------------------------------------------- intake

/// Pitfall 2: the request ids are content-addressed — the same id with
/// the same payload is the duplicate verdict, the same id with a
/// different payload is the conflict, and nothing re-executes.
#[test]
fn the_intake_addresses_content_and_refuses_conflicts() {
    let mut ledger = std::collections::BTreeMap::new();
    let payload = json!({"action": "cancel run 5", "run": 5});
    let sha = payload_sha(Some(&payload));

    // A new request records Pending with its class fingerprinted.
    let first = intake_request(
        &mut ledger,
        "req-1",
        "cancel run 5",
        Some(&payload),
        Some(5),
        "2026-12-16T09:00:00Z",
    );
    match first {
        Intake::New(record) => {
            assert_eq!(record.status, RequestStatus::Pending);
            assert_eq!(record.class, LifecycleClass::RunCommand);
            assert_eq!(record.payload_sha, sha);
            assert_eq!(record.run, Some(5));
        }
        other => panic!("the first intake is new, got {other:?}"),
    }

    // The same id + payload: the duplicate verdict.
    let again = intake_request(
        &mut ledger,
        "req-1",
        "cancel run 5",
        Some(&payload),
        Some(5),
        "2026-12-16T09:00:05Z",
    );
    assert!(matches!(again, Intake::Duplicate(record) if record.status == RequestStatus::Pending));

    // The same id + a different payload: refused.
    let conflict = intake_request(
        &mut ledger,
        "req-1",
        "park run 5",
        Some(&json!({"action": "park run 5", "run": 5})),
        Some(5),
        "2026-12-16T09:00:10Z",
    );
    assert_eq!(
        conflict,
        Intake::Conflict {
            recorded_sha: sha,
            payload_sha: payload_sha(Some(&json!({"action": "park run 5", "run": 5}))),
        }
    );
}

/// A different id with the same payload is a different request — the
/// content addressing rides the id, and the id gates the ledger.
#[test]
fn the_intake_keys_on_the_id() {
    let mut ledger = std::collections::BTreeMap::new();
    let payload = json!({"action": "note fixed the typo"});
    for request_id in ["req-a", "req-b"] {
        intake_request(
            &mut ledger,
            request_id,
            "note fixed the typo",
            Some(&payload),
            None,
            "2026-12-16T09:00:00Z",
        );
    }
    assert_eq!(ledger.len(), 2);
}

// -------------------------------------------------------------- bindings

/// Pitfall 5, the enqueue-time leg: a live action refuses a terminal
/// run, a resubmission refuses an in-flight or unknown run, nothing
/// acts on a bare verb.
#[test]
fn the_bind_checks_the_lifecycle_point() {
    let spans = spans();

    // A cancel binds the in-flight run.
    assert!(bind(&spans, Some(4), BindingMode::LiveAction).is_ok());
    // ... and refuses the finished one.
    assert_eq!(
        bind(&spans, Some(3), BindingMode::LiveAction),
        Err(BindingRefusal::TerminalRun { run: 3 })
    );
    // A resubmission binds the finished run and refuses the live one.
    assert!(bind(&spans, Some(3), BindingMode::Resubmission).is_ok());
    assert_eq!(
        bind(&spans, Some(4), BindingMode::Resubmission),
        Err(BindingRefusal::RunInFlight { run: 4 })
    );
    // A run-affecting command names no run: refused unread (it does
    // not guess).
    assert_eq!(
        bind(&spans, None, BindingMode::LiveAction),
        Err(BindingRefusal::MissingRun)
    );
    // A run no span carries is not the item's run to act on.
    assert_eq!(
        bind(&spans, Some(9), BindingMode::LiveAction),
        Err(BindingRefusal::UnknownRun { run: 9 })
    );
    // A resubmission against an unknown run is a refusal too (there is
    // nothing to resubmit).
    assert_eq!(
        bind(&spans, Some(9), BindingMode::Resubmission),
        Err(BindingRefusal::RunInFlight { run: 9 })
    );
}

/// Pitfall 5, the execution-time leg: the binding the intake accepted
/// is revalidated against the **latest** spans — a run that finished
/// in between is refused at execution, its enqueue-time check never
/// standing alone.
#[test]
fn the_revalidation_refuses_a_run_that_finished_in_between() {
    let spans = spans();
    // The enqueue-time check passed (run 4 in flight).
    let binding = bind(&spans, Some(4), BindingMode::LiveAction).unwrap();
    // ... the run finished in between ...
    let mut latest = spans.clone();
    latest.push(run_span(
        "s4",
        "2026-12-15T09:10:00Z",
        4,
        "run_finished",
        json!({"status": "success"}),
    ));
    assert_eq!(run_statuses(&latest).get(&4), Some(&RunStatus::Success));
    // ... and the execution-time revalidation refuses.
    assert_eq!(
        spiral_core::task_chat::revalidate(&latest, &binding, BindingMode::LiveAction),
        Err(BindingRefusal::TerminalRun { run: 4 })
    );
    // A binding that stayed valid revalidates clean.
    assert!(spiral_core::task_chat::revalidate(&spans, &binding, BindingMode::LiveAction).is_ok());
}

/// The verb-to-mode map of the shipped surface: the re-queue verbs
/// resubmit, everything else a live action.
#[test]
fn the_binding_mode_reads_the_verb() {
    for verb in ["retry", "rerun", "restart", "requeue"] {
        assert_eq!(binding_mode(verb), BindingMode::Resubmission, "{verb}");
    }
    for verb in [
        "cancel", "stop", "pause", "resume", "park", "force", "unknown",
    ] {
        assert_eq!(binding_mode(verb), BindingMode::LiveAction, "{verb}");
    }
}

// ------------------------------------------------------------- questions

/// Pitfall 4: the questions expire — a past-expiry hold releases with
/// its recorded fallback, an unexpired hold stays, and the pass is
/// idempotent. A born-expired question (its expiry at or past its
/// asking moment) releases on the very next pass.
#[test]
fn the_question_expiry_releases_the_hold_and_resumes_the_fallback() {
    let mut questions = vec![
        PendingQuestion {
            question_id: "q-live".into(),
            prompt: "which run should I stop?".into(),
            asked_ts: "2026-12-16T09:00:00Z".into(),
            expires_at: 100.5,
            run: Some(4),
            fallback: "leave it running".into(),
        },
        PendingQuestion {
            question_id: "q-expired".into(),
            prompt: "shall I retry?".into(),
            asked_ts: "2026-12-16T08:00:00Z".into(),
            expires_at: 99.0,
            run: Some(3),
            fallback: "resume queued".into(),
        },
    ];
    let review = review_questions(&mut questions, 100.0);
    // The expired hold released with its run and its fallback; the
    // live hold stayed.
    assert_eq!(review.released, vec!["q-expired".to_string()]);
    assert_eq!(review.resumed, vec![(Some(3), "resume queued".to_string())]);
    assert_eq!(
        questions
            .iter()
            .map(|q| q.question_id.as_str())
            .collect::<Vec<_>>(),
        vec!["q-live"]
    );
    // Idempotent: the released one is gone, second pass releases nothing.
    let second = review_questions(&mut questions, 100.0);
    assert!(second.released.is_empty() && second.resumed.is_empty());
    assert_eq!(questions.len(), 1);
    // At the live hold's own expiry, it too releases.
    let third = review_questions(&mut questions, 100.5);
    assert_eq!(third.released, vec!["q-live".to_string()]);
    assert_eq!(
        third.resumed,
        vec![(Some(4), "leave it running".to_string())]
    );
    assert!(questions.is_empty());
}

/// A question born past its expiry releases on the pass that first
/// sees it, never holding the run for a stale answer.
#[test]
fn a_born_expired_question_releases_at_once() {
    let mut questions = vec![PendingQuestion {
        question_id: "q-born".into(),
        prompt: "answer?".into(),
        asked_ts: "2026-12-16T09:00:00Z".into(),
        expires_at: 10.0,
        run: None,
        fallback: "continue".into(),
    }];
    let review = review_questions(&mut questions, 10.0);
    assert_eq!(review.released, vec!["q-born".to_string()]);
    assert!(questions.is_empty());
}

// ------------------------------------------------------------------ reply

/// Pitfall 6: the final reply that repeats the last tool output
/// verbatim is suppressed; anything else records once. An empty tool
/// text never trips a duplicate.
#[test]
fn the_final_reply_dedupes_against_the_last_tool_output() {
    // A verbatim repeat suppresses.
    assert_eq!(
        final_reply_once(Some("run 4 was cancelled"), "run 4 was cancelled"),
        None
    );
    // Whitespace differences do not create a reply (the verbatim
    // repeat compares trimmed texts).
    assert_eq!(
        final_reply_once(Some("  run 4 was cancelled "), "run 4 was cancelled"),
        None
    );
    // A different closing records.
    assert_eq!(
        final_reply_once(Some("run 4 was cancelled"), "done — the run is stopped"),
        Some("done — the run is stopped".to_string())
    );
    // An empty tool text is never a duplicate to trip over.
    assert_eq!(final_reply_once(Some("   "), "ok"), Some("ok".to_string()));
    assert_eq!(
        final_reply_once(None, "the only reply"),
        Some("the only reply".into())
    );
    // An empty closing is not a reply (but does not trip either).
    assert_eq!(final_reply_once(None, "   "), Some(String::new()));
}

// ------------------------------------------------------------ observations

/// The observation reply is a deterministic read of the folded state
/// and the runs' statuses — the same spans fold the same words.
#[test]
fn the_observe_reply_is_deterministic() {
    let spans = spans();
    let reply = observe_reply(&spans);
    assert_eq!(
        reply,
        "observation: state building, run 3: failed, run 4: in_flight"
    );
    assert_eq!(observe_reply(&spans), reply);
    // Empty traces read safely.
    assert_eq!(observe_reply(&[]), "observation: state unknown, no runs");
}

// ----------------------------------------------------------------- spans

/// The timeline span carries the fold's chat write barrier: the fold
/// skips every chat span wholesale, so the conversation never moves
/// the work item it talks about — while the span still rides the
/// trace's timeline with the entry's provenance.
#[test]
fn the_timeline_spans_carry_the_write_barrier_and_never_move_the_item() {
    let item = item_ref();
    let spans = spans();
    let before = fold(&spans);
    assert_eq!(before.state, Some(ItemState::Building));

    // One entry of each shape: a plain message, a request record.
    let entry_id = message_entry_id(REF, "human", "message", "status please", "ts", "1");
    let span = message_span(
        "spiral",
        &item,
        &entry_id,
        "2026-12-16T09:00:00Z",
        "human",
        Some("ci-bot"),
        "message",
        Some("status please"),
        serde_json::Map::new(),
    );
    assert!(is_chat_span(&span));
    assert_eq!(span.attrs["session_kind"].as_str(), Some("chat"));
    assert_eq!(span.attrs["author"].as_str(), Some("human"));
    assert_eq!(span.attrs["identity"].as_str(), Some("ci-bot"));
    assert_eq!(span.attrs["message_kind"].as_str(), Some("message"));
    assert_eq!(span.item, Some(item.clone()));
    // The span is no run record: the bound run rides attrs, never the
    // span's `run` field.
    assert_eq!(span.run, None);

    let mut with_chat = spans.clone();
    with_chat.push(span);
    let after = fold(&with_chat);
    assert_eq!(after.state, before.state);
    assert_eq!(
        run_statuses(&with_chat).get(&4),
        run_statuses(&spans).get(&4)
    );
}

/// The entry ids and the transition ids are deterministic: a re-send
/// of the same content lands on the same id (the dedup key), a
/// genuinely new message (a different nonce) does not, and every
/// (request, transition) pairs one id.
#[test]
fn the_entry_ids_are_deterministic() {
    let one = message_entry_id(
        REF,
        "human",
        "message",
        "hello",
        "2026-12-16T09:00:00Z",
        "n1",
    );
    let again = message_entry_id(
        REF,
        "human",
        "message",
        "hello",
        "2026-12-16T09:00:00Z",
        "n1",
    );
    assert_eq!(one, again);
    let other_nonce = message_entry_id(
        REF,
        "human",
        "message",
        "hello",
        "2026-12-16T09:00:00Z",
        "n2",
    );
    assert_ne!(one, other_nonce);
    // Two genuinely identical messages stay distinct by their nonce
    // while a replay of the same call rides one id.
    assert_ne!(
        one,
        message_entry_id(
            REF,
            "agent",
            "message",
            "hello",
            "2026-12-16T09:00:00Z",
            "n1"
        )
    );

    let requested = request_entry_id("req-1", "requested");
    let executed = request_entry_id("req-1", "executed");
    let replayed = request_entry_id("req-1", "requested");
    assert_eq!(requested, replayed);
    assert_ne!(requested, executed);
    assert_ne!(
        requested,
        request_entry_id("req-2", "requested"),
        "the request ids do not collide"
    );
}

/// The timeline body clips with the truncation note, like the session
/// spans' text.
#[test]
fn the_timeline_body_clips() {
    let long = "x".repeat(2500);
    let clipped = spiral_core::task_chat::timeline_body(&long);
    assert_eq!(clipped.chars().count(), 2000 + "\n...(truncated)".len());
    assert!(clipped.ends_with("\n...(truncated)"));
    assert_eq!(
        spiral_core::task_chat::timeline_body("  trimmed  "),
        "trimmed"
    );
    // And the span records the clipped text.
    let span = message_span(
        "spiral",
        &item_ref(),
        &message_entry_id(REF, "human", "message", &long, "ts", "1"),
        "2026-12-16T09:00:00Z",
        "human",
        None,
        "message",
        Some(&long),
        serde_json::Map::new(),
    );
    assert_eq!(span.attrs["text"].as_str(), Some(clipped.as_str()));
    // The pure module still cites its shared source string.
    assert_eq!(SOURCE, "spiral");
    // RequestStatus round-trips its wire form.
    assert_eq!(RequestStatus::Pending.as_str(), "pending");
    assert_eq!(RequestStatus::Confirmed.as_str(), "confirmed");
    assert_eq!(RequestStatus::Executed.as_str(), "executed");
    assert_eq!(RequestStatus::Denied.as_str(), "denied");
}
