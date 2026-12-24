//! spiral_core::action_class acceptance tests (issue #255): the pure
//! policy's contracts, fakes only — no I/O, no clock (ADR-0001 D2).
//!
//! The regressions the issue's action-class layer names:
//!
//! 1. **The classification is vocabulary-bound.** Every shipped tool
//!    names a class, unknown names name nothing.
//! 2. **The backend only raises, never lowers** ([`effective`]): the
//!    claimed class is a floor, a higher claim is honoured, nothing can
//!    demote a mutating tool's gate away.
//! 3. **A read-only dispatch flows without a gate**; a `propose` or
//!    `execute` dispatch refuses until a live confirmation for the
//!    tool stands, at a class at least its effective class.
//! 4. **The gate expires.** A confirmation placed at `T` is released
//!    after its `expires_ts` — the held answer never deadlocks the
//!    session against its class — and a dispatch past expiry refuses.
//! 5. **The gate is single-use.** The dispatch records the token it
//!    consumed; a second dispatch of the same tool needs a fresh
//!    confirmation, not the first one's ghost.
//! 6. **The idempotent replay with hash comparison.** The same
//!    (session, request id, payload sha) replays; the same id with a
//!    different payload hash is a conflicting reuse, refused.
//! 7. **The final reply never repeats the last tool call's text.**
//! 8. **An unclassifiable tool is refused everywhere**, and a read-only
//!    tool is never confirmable.
//! 9. **The policy never moves the work item**: confirm and dispatch
//!    spans carry `session_kind = "chat"` (the fold's write barrier)
//!    and the folded state before and after is the same.

use spiral_core::action_class::{
    confirm_action, dedupe_final_reply, dispatch_action, effective, live_gate, payload_sha,
    tool_class, ActionClass, ActionError, ActionRequest, Dispatched, CONFIRMED, DISPATCHED,
    GATE_TTL_SECONDS,
};
use spiral_core::chat::{is_chat_span, open_session};
use spiral_core::serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::fold;

const REF: &str = "masoudghanbarii/spiral#255";
const FACTORY: &str = "test-factory";
const T0: &str = "2026-12-14T09:00:00Z";
/// `T0` plus `GATE_TTL_SECONDS` (600 s: the confirmation's expiry).
const T0_EXPIRES: &str = "2026-12-14T09:10:00Z";
/// Still inside the window.
const T0_LATE: &str = "2026-12-14T09:09:59Z";
/// Past the window.
const T1: &str = "2026-12-14T09:20:00Z";

fn item() -> ItemRef {
    ItemRef::parse(REF).expect("the test item parses")
}

/// One pipeline span appended the way ingest does (the run's trail).
fn run_span(id: &str, kind: &str, ts: &str, run: u64) -> Span {
    Span::new(
        span_id("daemon", id),
        ts.into(),
        Some(item()),
        Some(run),
        Stage::Run,
        kind,
        "daemon",
        FACTORY,
        serde_json::Map::new(),
    )
}

/// A session trail: the run's two spans plus one open chat session on
/// run 7 (completed). Answers the spans and the session id.
fn opened_session() -> (Vec<Span>, String) {
    let spans = vec![
        run_span("d1", "run_started", "2026-12-14T08:00:00Z", 7),
        run_span("d2", "run_finished", "2026-12-14T08:10:00Z", 7),
    ];
    let opened = open_session(&spans, &item(), 7, T0, "n1", FACTORY).expect("the session opens");
    let id = opened.session.session_id.clone();
    let mut spans = spans;
    spans.push(opened.span);
    (spans, id)
}

/// One confirmation appended, its span handed back.
fn confirm(
    spans: &mut Vec<Span>,
    session_id: &str,
    tool: &str,
    now: &str,
    now_expires: &str,
    nonce: &str,
) -> Span {
    let span = confirm_action(spans, session_id, tool, now, nonce, now_expires, FACTORY)
        .expect("the confirmation is placed");
    spans.push(span.clone());
    span
}

/// One allowed dispatch appended (the policy's happy path).
fn dispatch(spans: &mut Vec<Span>, request: &ActionRequest<'_>, now: &str) -> Dispatched {
    let decided =
        dispatch_action(spans, request, now, FACTORY).expect("the dispatch is gated through");
    if let Dispatched::Span(span) = &decided {
        spans.push(span.as_ref().clone());
    }
    decided
}

/// A plain request: the session, the tool, the id, no claim, no payload.
fn request<'a>(session_id: &'a str, tool: &'a str, request_id: &'a str) -> ActionRequest<'a> {
    ActionRequest {
        session_id,
        tool,
        request_id,
        claimed: None,
        payload: None,
    }
}

// ------------------------------------------------------- the vocabulary

#[test]
fn the_classification_is_vocabulary_bound() {
    // The chat sessions' reads: read-only, all of them.
    for tool in [
        "read_issue",
        "read_trace",
        "read_run_log",
        "search",
        "ask_user",
        "reply",
    ] {
        assert_eq!(tool_class(tool), Some(ActionClass::ReadOnly), "{tool}");
    }
    // The proposal artifacts.
    assert_eq!(tool_class("post_comment"), Some(ActionClass::Propose));
    assert_eq!(tool_class("gh_pr_create"), Some(ActionClass::Propose));
    // The world mutations.
    for tool in ["write_file", "run_command", "git_commit", "git_push"] {
        assert_eq!(tool_class(tool), Some(ActionClass::Execute), "{tool}");
    }
    // An unknown name names no class — every gate refuses it.
    assert_eq!(tool_class("deploy_to_production"), None);
    assert_eq!(tool_class(""), None);
}

#[test]
fn classes_round_trip_their_wire_form() {
    for class in [
        ActionClass::ReadOnly,
        ActionClass::Propose,
        ActionClass::Execute,
    ] {
        assert_eq!(ActionClass::parse(class.as_str()), Some(class));
        assert_eq!(
            ActionClass::parse(class.json().as_str().expect("the json holds the wire form")),
            Some(class)
        );
    }
    // The rank order is the gate's vocabulary:
    // ReadOnly < Propose < Execute.
    assert!(ActionClass::ReadOnly.rank() < ActionClass::Propose.rank());
    assert!(ActionClass::Propose.rank() < ActionClass::Execute.rank());
    assert_eq!(ActionClass::parse("admin"), None);
}

// ----------------------------------------------------- the raise-only rule

#[test]
fn the_backend_only_raises_never_lowers() {
    // A claim below the tool's real class never lowers the gate away.
    assert_eq!(
        effective(Some(ActionClass::ReadOnly), ActionClass::Execute),
        ActionClass::Execute
    );
    assert_eq!(
        effective(Some(ActionClass::ReadOnly), ActionClass::Propose),
        ActionClass::Propose
    );
    assert_eq!(
        effective(Some(ActionClass::Propose), ActionClass::Execute),
        ActionClass::Execute
    );
    // A claim above the backend's classification is honoured — the
    // stricter reading stands.
    assert_eq!(
        effective(Some(ActionClass::Execute), ActionClass::ReadOnly),
        ActionClass::Execute
    );
    assert_eq!(
        effective(Some(ActionClass::Execute), ActionClass::Propose),
        ActionClass::Execute
    );
    // No claim reads as the backend's classification.
    assert_eq!(effective(None, ActionClass::Propose), ActionClass::Propose);
}

// ------------------------------------------------- read-only flows freely

#[test]
fn a_read_only_tool_dispatches_without_a_gate() {
    let (mut spans, session) = opened_session();
    let decided = dispatch(&mut spans, &request(&session, "search", "r1"), T0);
    let span = match decided {
        Dispatched::Span(span) => *span,
        Dispatched::Replayed { .. } => panic!("the first dispatch is a fresh receipt"),
    };
    assert_eq!(span.kind, DISPATCHED);
    assert!(
        is_chat_span(&span),
        "the receipt sits behind the write barrier"
    );
    assert_eq!(span.attrs.get("class"), Some(&json!("read_only")));
    assert_eq!(span.attrs.get("tool"), Some(&json!("search")));
    assert_eq!(span.attrs.get("request_id"), Some(&json!("r1")));
    // A read-only receipt carries no gate token — there was none.
    assert!(span.attrs.get("token").is_none());
}

// ---------------------------------------------------- the gated dispatches

#[test]
fn a_propose_dispatch_requires_the_confirmation_first() {
    let (spans, session) = opened_session();
    // Without a confirmation the gate refuses naming the class.
    let refused = dispatch_action(
        &spans,
        &request(&session, "gh_pr_create", "r1"),
        T0,
        FACTORY,
    )
    .expect_err("no gate, no propose");
    assert_eq!(
        refused,
        ActionError::ConfirmationRequired {
            tool: "gh_pr_create".into(),
            class: ActionClass::Propose,
        }
    );

    // The confirmation is placed; the dispatch rides the gate's token.
    let (mut spans, session) = (spans, session.clone());
    let gate_span = confirm(&mut spans, &session, "gh_pr_create", T0, T0_EXPIRES, "g1");
    assert_eq!(gate_span.kind, CONFIRMED);
    assert!(is_chat_span(&gate_span));
    let gate = live_gate(&spans, &session, T0_LATE).expect("the gate stands");
    assert_eq!(gate.tool, "gh_pr_create");
    assert_eq!(gate.class, ActionClass::Propose);

    let decided = dispatch(
        &mut spans,
        &request(&session, "gh_pr_create", "r2"),
        T0_LATE,
    );
    let span = match decided {
        Dispatched::Span(span) => *span,
        Dispatched::Replayed { .. } => panic!("the gated dispatch is a fresh receipt"),
    };
    assert_eq!(span.attrs.get("class"), Some(&json!("propose")));
    assert_eq!(
        span.attrs.get("token"),
        gate_span.attrs.get("token"),
        "the dispatch records the token it consumed"
    );
}

#[test]
fn the_gate_is_single_use() {
    let (mut spans, session) = opened_session();
    confirm(&mut spans, &session, "post_comment", T0, T0_EXPIRES, "g1");
    dispatch(
        &mut spans,
        &request(&session, "post_comment", "r1"),
        T0_LATE,
    );
    // The second dispatch of the same tool is a fresh gate requirement:
    // the first token is spent, nothing stands behind it any more.
    let refused = dispatch_action(
        &spans,
        &request(&session, "post_comment", "r2"),
        T0_LATE,
        FACTORY,
    )
    .expect_err("the spent gate is gone");
    assert_eq!(
        refused,
        ActionError::ConfirmationRequired {
            tool: "post_comment".into(),
            class: ActionClass::Propose,
        }
    );
}

#[test]
fn the_gate_expires_and_then_blocks_again() {
    let (mut spans, session) = opened_session();
    confirm(&mut spans, &session, "gh_pr_create", T0, T0_EXPIRES, "g1");
    // Past the expiry the gate reads as none: released, never held.
    assert!(live_gate(&spans, &session, T1).is_none());
    let refused = dispatch_action(
        &spans,
        &request(&session, "gh_pr_create", "r1"),
        T1,
        FACTORY,
    )
    .expect_err("an expired gate authorizes nothing");
    assert_eq!(
        refused,
        ActionError::ConfirmationRequired {
            tool: "gh_pr_create".into(),
            class: ActionClass::Propose,
        }
    );
}

#[test]
fn an_execute_dispatch_needs_its_own_tool_and_class() {
    let (mut spans, session) = opened_session();
    // A propose-class gate for one tool does not arm an execute action
    // of another: gates cover their tool and at least their class.
    confirm(&mut spans, &session, "gh_pr_create", T0, T0_EXPIRES, "g1");
    let refused = dispatch_action(
        &spans,
        &request(&session, "run_command", "r1"),
        T0_LATE,
        FACTORY,
    )
    .expect_err("the propose gate does not cover a command");
    assert_eq!(
        refused,
        ActionError::ConfirmationRequired {
            tool: "run_command".into(),
            class: ActionClass::Execute,
        }
    );

    // Once the execute-class confirmation for *this* tool stands,
    // the dispatch goes through at the execute class.
    confirm(
        &mut spans,
        &session,
        "run_command",
        T0_LATE,
        T0_EXPIRES,
        "g2",
    );
    let (mut spans, session) = (spans, session);
    let decided = dispatch(&mut spans, &request(&session, "run_command", "r2"), T0_LATE);
    let span = match decided {
        Dispatched::Span(span) => *span,
        Dispatched::Replayed { .. } => panic!("the gated dispatch is a fresh receipt"),
    };
    assert_eq!(span.attrs.get("class"), Some(&json!("execute")));
}

#[test]
fn a_claimed_class_is_only_ever_a_floor() {
    let (mut spans, session) = opened_session();
    // The escalation attempt claims the quietest class on a mutating
    // tool: the backend raises it back to the tool's real class and
    // the gate refuses until that class is confirmed — the claimed
    // read-only never waves the gate off.
    let claimed_read_only = request(&session, "write_file", "r1");
    let escalated = ActionRequest {
        claimed: Some(ActionClass::ReadOnly),
        ..claimed_read_only
    };
    let refused = dispatch_action(&spans, &escalated, T0, FACTORY)
        .expect_err("the claim is raised, not lowered");
    assert_eq!(
        refused,
        ActionError::ConfirmationRequired {
            tool: "write_file".into(),
            class: ActionClass::Execute,
        }
    );

    // With the execute gate standing the dispatch lands executing: the
    // receipt shows the claimed floor and the effective class.
    confirm(&mut spans, &session, "write_file", T0, T0_EXPIRES, "g1");
    let decided = dispatch(&mut spans, &escalated, T0_LATE);
    let span = match decided {
        Dispatched::Span(span) => *span,
        Dispatched::Replayed { .. } => panic!("the gated dispatch is a fresh receipt"),
    };
    assert_eq!(span.attrs.get("claimed_class"), Some(&json!("read_only")));
    assert_eq!(span.attrs.get("class"), Some(&json!("execute")));
}

// ------------------------------------------------------- the allowlists

#[test]
fn an_unclassifiable_tool_is_refused_everywhere() {
    let (spans, session) = opened_session();
    // An unclassifiable name names no class — both edges refuse it,
    // whatever else the request carries.
    let refused = confirm_action(
        &spans,
        &session,
        "deploy_to_production",
        T0,
        "g1",
        T0_EXPIRES,
        FACTORY,
    )
    .expect_err("an unknown tool names no class");
    assert_eq!(
        refused,
        ActionError::UnknownTool("deploy_to_production".into())
    );
    let refused = dispatch_action(&spans, &request(&session, "not_a_tool", "r2"), T0, FACTORY)
        .expect_err("an unknown tool names no class");
    assert_eq!(refused, ActionError::UnknownTool("not_a_tool".into()));
}

#[test]
fn a_read_only_tool_is_never_confirmable() {
    let (spans, session) = opened_session();
    let refused = confirm_action(&spans, &session, "search", T0, "g1", T0_EXPIRES, FACTORY)
        .expect_err("reads need no gate");
    assert_eq!(refused, ActionError::NotConfirmable("search".into()));
}

// ----------------------------------------------------- the session gates

#[test]
fn the_session_gates_refuse_unknown_and_closed_sessions() {
    let (spans, session) = opened_session();
    // Unknown.
    assert_eq!(
        confirm_action(
            &spans,
            "no-such-session",
            "gh_pr_create",
            T0,
            "",
            T0_EXPIRES,
            FACTORY
        ),
        Err(ActionError::UnknownSession("no-such-session".into()))
    );
    assert_eq!(
        dispatch_action(
            &spans,
            &request("no-such-session", "search", "r1"),
            T0,
            FACTORY
        ),
        Err(ActionError::UnknownSession("no-such-session".into()))
    );
    // Closed: close the session, then both edges refuse.
    let closed = spiral_core::chat::close_session(&spans, &session, "done", T0_LATE, FACTORY)
        .expect("the session closes");
    let mut spans = spans;
    spans.push(closed);
    assert_eq!(
        confirm_action(&spans, &session, "gh_pr_create", T1, "", T1, FACTORY),
        Err(ActionError::Closed(session.clone()))
    );
    assert_eq!(
        dispatch_action(&spans, &request(&session, "search", "r3"), T1, FACTORY),
        Err(ActionError::Closed(session.clone()))
    );
}

#[test]
fn the_newest_live_confirmation_wins() {
    let (mut spans, session) = opened_session();
    confirm(&mut spans, &session, "gh_pr_create", T0, T0_EXPIRES, "g1");
    confirm(&mut spans, &session, "post_comment", T0, T0_EXPIRES, "g2");
    // The newest confirmation is the session's live gate.
    let gate = live_gate(&spans, &session, T0_LATE).expect("a gate stands");
    assert_eq!(gate.tool, "post_comment");
    assert_eq!(gate.class, ActionClass::Propose);
    // A session with no confirmations holds no gate.
    let (spans2, session2) = opened_session();
    assert!(live_gate(&spans2, &session2, T0).is_none());
}

// ---------------------------------------------------------- idempotency

#[test]
fn the_same_request_replays_and_the_reused_id_conflicts() {
    let (mut spans, session) = opened_session();
    let payload = json!({"comment": "the verifier flagged one criterion"});
    let body = ActionRequest {
        session_id: &session,
        tool: "post_comment",
        request_id: "req-1",
        claimed: None,
        payload: Some(&payload),
    };
    confirm(&mut spans, &session, "post_comment", T0, T0_EXPIRES, "g1");
    let first = dispatch(&mut spans, &body, T0_LATE);
    let span_id_first = match &first {
        Dispatched::Span(span) => span.id.clone(),
        Dispatched::Replayed { .. } => panic!("the first dispatch is a fresh receipt"),
    };

    // The identical request replays with the original receipt — the
    // idempotency contract: no second span, the same answer.
    let replay = dispatch(&mut spans, &body, T1);
    match replay {
        Dispatched::Replayed { span } => assert_eq!(span.id, span_id_first),
        other => panic!("the identical request replays, got {other:?}"),
    }

    // The same id with a different payload hash is a conflicting
    // reuse: refused, never a second dispatch under one name.
    let other_payload = json!({"comment": "the verifier flagged two criteria"});
    let hijacked = ActionRequest {
        payload: Some(&other_payload),
        ..body
    };
    assert_eq!(
        dispatch_action(&spans, &hijacked, T1, FACTORY),
        Err(ActionError::Conflicting {
            request_id: "req-1".into()
        })
    );

    // A different id is a different request: dispatching (gates aside)
    // is a fresh attempt — here it needs its own confirmation, which
    // is the single-use contract, not the idempotency one.
    let fresh = ActionRequest {
        request_id: "req-2",
        ..body
    };
    let refused = dispatch_action(&spans, &fresh, T1, FACTORY);
    assert!(matches!(
        refused,
        Err(ActionError::ConfirmationRequired { .. })
    ));
}

#[test]
fn the_payload_hash_is_key_order_stable() {
    let a: Value = serde_json::from_str(r#"{"a":1,"b":{"z":2,"y":3}}"#).expect("the json parses");
    let b: Value = serde_json::from_str(r#"{"b":{"y":3,"z":2},"a":1}"#).expect("the json parses");
    assert_eq!(payload_sha(Some(&a)), payload_sha(Some(&b)));
    let c: Value = serde_json::from_str(r#"{"a":2,"b":{"z":2,"y":3}}"#).expect("the json parses");
    assert_ne!(payload_sha(Some(&a)), payload_sha(Some(&c)));
    assert_eq!(payload_sha(None), payload_sha(Some(&Value::Null)));
    assert_eq!(payload_sha(Some(&a)).len(), 64, "a sha256 is 64 hex");
}

// ------------------------------------------------------- the final reply

#[test]
fn the_final_reply_never_repeats_the_last_tool_text() {
    assert_eq!(
        dedupe_final_reply(Some("five criteria passed\n"), "five criteria passed"),
        None,
        "the verbatim repeat is dropped"
    );
    assert_eq!(
        dedupe_final_reply(Some("five criteria passed"), "four criteria passed"),
        Some("four criteria passed".into())
    );
    assert_eq!(
        dedupe_final_reply(None, "anything"),
        Some("anything".into())
    );
    assert_eq!(dedupe_final_reply(Some(""), "empty"), Some("empty".into()));
}

// ------------------------------------------------------- the fold barrier

#[test]
fn the_policy_spans_never_move_the_work_item() {
    let (mut spans, session) = opened_session();
    let before = fold(&spans).state;
    confirm(&mut spans, &session, "gh_pr_create", T0, T0_EXPIRES, "g1");
    dispatch(
        &mut spans,
        &request(&session, "gh_pr_create", "r1"),
        T0_LATE,
    );
    // Every policy span chats, and the fold reads exactly what it read
    // before them: no confirmation, no dispatch, no state.
    for span in spans.iter().skip(2).skip(1) {
        assert!(
            is_chat_span(span),
            "{} must sit behind the write barrier",
            span.kind
        );
    }
    assert_eq!(fold(&spans).state, before, "the fold is unmoved");
    // The kinds are the module's own.
    assert!(spans.iter().any(|span| span.kind == CONFIRMED));
    assert!(spans.iter().any(|span| span.kind == DISPATCHED));
    assert_eq!(GATE_TTL_SECONDS, 600);
}
