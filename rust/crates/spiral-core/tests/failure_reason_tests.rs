//! Issue #5100: why a run stopped. Issue #5069: what the operator has not seen.

use std::str::FromStr;

use serde_json::{json, Value};
use spiral_core::app::{is_error_row, unread_count, update, AppState, Effect, Msg};
use spiral_core::failure_reason::{classify, excerpt, ReasonClass};
use spiral_core::scorecard::{reason_class_breakdown, scorecards, Outcome};
use spiral_core::span::{ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState, ItemView};
use spiral_core::supersession::Request;

type Tested = Result<(), Box<dyn std::error::Error>>;

fn span(n: u32, kind: &str, attrs: Value) -> Span {
    Span::new(
        format!("{n:016x}"),
        format!("2026-12-30T10:00:{n:02}Z"),
        ItemRef::from_str("acme/app#1").ok(),
        Some(1),
        Stage::Build,
        kind,
        "runner",
        "",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn class(spans: &[Span]) -> ReasonClass {
    classify(&spans.iter().collect::<Vec<_>>())
}

fn failed(n: u32) -> Span {
    span(n, "run_finished", json!({"status": "failed"}))
}

#[test]
fn each_kind_of_evidence_has_its_class_and_none_is_unknown() {
    use ReasonClass::*;
    let with = |kind: &str, attrs: Value| class(&[span(1, kind, attrs), failed(2)]);
    assert_eq!(with("agent_startup_failed", json!({})), Setup);
    assert_eq!(with("merge_refused", json!({})), MergeFailure);
    assert_eq!(
        with("ci_completed", json!({"conclusion": "failure"})),
        CiFailure
    );
    assert_eq!(
        with("verdict", json!({"overall": "fail"})),
        VerificationRejected
    );
    assert_eq!(with("empty_run", json!({})), NoReply);
    assert_eq!(with("run_started", json!({})), Unknown);
    let mut budget = span(1, "parked", json!({}));
    budget.id = "budget_parked:acme/app#1:1".into();
    assert_eq!(class(&[budget]), BudgetExhausted);
    assert_eq!(class(&[span(1, "agent_exit", json!({}))]), Interrupted);
    for name in [Setup, Suppressed, Unknown] {
        assert_eq!(serde_json::to_value(name).ok(), Some(json!(name.as_str())));
    }
}

#[test]
fn the_excerpt_is_the_newest_words_redacted_and_capped() -> Tested {
    let said = |text: &str| json!({"type": "text", "part": {"text": text}}).to_string();
    let secret = format!("ghp_{}", "a1".repeat(18));
    let log = [
        said("old words"),
        said(&format!(
            "I could   not finish.\n```\nraw output\n```\nSee /Users/me/repo/a.rs with {secret}"
        )),
        json!({"type": "tool_use"}).to_string(),
        "not json".into(),
    ]
    .join("\n");
    let words = excerpt(&log).ok_or("no words")?;
    assert!(
        words.starts_with("I could not finish.\nSee [path] with "),
        "{words}"
    );
    assert!(!words.contains(&secret) && !words.contains("raw output"));

    let long = excerpt(&said(&"line\n".repeat(40))).ok_or("no words")?;
    assert_eq!(long, format!("…{}", ["line"; 5].join("\n")));
    assert!(excerpt(&said(&"x".repeat(900))).is_some_and(|w| w.chars().count() == 401));

    let error = |message: Value| json!({"type": "error", "error": {"message": message}});
    let log = format!("{}\n{}", said("before"), error(json!("quota exceeded")));
    assert_eq!(excerpt(&log).as_deref(), Some("quota exceeded"));
    let log = format!("{}\n{}", said("before"), error(json!(7)));
    assert_eq!(excerpt(&log).as_deref(), Some("before"));
    assert_eq!(excerpt(""), None);
    Ok(())
}

#[test]
fn linked_and_url_paths_are_masked() {
    for word in [
        "[x](/Users/me/a.rs)",
        "[x](~/a.rs)",
        "file:///Users/me/a.rs",
    ] {
        let line = json!({"type": "text", "part": {"text": word}}).to_string();
        assert_eq!(excerpt(&line).as_deref(), Some("[path]"), "{word}");
    }
}

#[test]
fn a_preview_never_quotes_chat_or_raw_attributes() {
    let secret = json!({"author": "me", "text": "private words"});
    let mut chat = secret.clone();
    chat["session_kind"] = json!("chat");
    let view = fold(&[
        span(1, "run_started", json!({})),
        span(2, "chat_message", secret.clone()),
        span(3, "chat_turn", chat),
    ]);
    assert_eq!(view.preview, "run 1 started");
    let view = fold(&[span(1, "future_kind", secret)]);
    assert_eq!(view.preview, "future_kind");
}

#[test]
fn a_stopped_run_carries_its_class_and_words_and_is_counted() -> Tested {
    let cards = scorecards(&[
        span(1, "run_started", json!({})),
        span(2, "verdict", json!({"overall": "fail"})),
        span(
            3,
            "run_finished",
            json!({"status": "failed", "last_reply": "tests fail"}),
        ),
    ]);
    let card = cards.first().ok_or("no card")?;
    assert_eq!(card.outcome, Outcome::Failed);
    assert_eq!(card.reason_class, Some(ReasonClass::VerificationRejected));
    assert_eq!(card.last_reply.as_deref(), Some("tests fail"));
    assert!(spiral_core::app::scorecard_line(card)
        .ends_with(" · reason verification rejected\n“tests fail”"));
    assert_eq!(
        reason_class_breakdown(&cards).get("verification_rejected"),
        Some(&1)
    );

    // An older trace has no words; a good run has no class.
    let old = scorecards(&[span(1, "run_started", json!({})), failed(2)]);
    assert!(old
        .iter()
        .all(|c| c.reason_class.is_some() && c.last_reply.is_none()));
    let good = scorecards(&[span(1, "run_finished", json!({"status": "success"}))]);
    assert!(good.iter().all(|c| c.reason_class.is_none()));
    Ok(())
}

fn load(state: &mut AppState, view: ItemView) -> Vec<Effect> {
    let token = state.loads.items.begin();
    update(state, Msg::ItemsLoaded(Request::new(token, vec![view])))
}

#[test]
fn new_spans_are_unread_until_the_timeline_opens() -> Tested {
    let mut spans = vec![span(1, "run_started", json!({}))];
    let mut state = AppState::default();
    state.settings.onboarding_done = true;
    let saved = |effects: &[Effect]| effects.iter().any(|e| matches!(e, Effect::SaveSettings(_)));
    // What already exists at the first load is not news.
    assert!(saved(&load(&mut state, fold(&spans))));
    let unread = |state: &AppState| {
        state
            .items
            .first()
            .map(|view| unread_count(state.settings.seen.as_ref(), view))
    };
    assert_eq!(unread(&state), Some(0));
    assert!(!saved(&load(&mut state, fold(&spans))));

    spans.push(failed(2));
    let view = fold(&spans);
    assert_eq!(view.preview, "run finished · failed · ?s");
    assert_eq!(view.last_ts.as_deref(), Some("2026-12-30T10:00:02Z"));
    load(&mut state, view);
    assert_eq!(unread(&state), Some(1));

    let item = ItemRef::from_str("acme/app#1")?;
    assert!(saved(&update(&mut state, Msg::Select(item))));
    assert_eq!(unread(&state), Some(0));
    // While the timeline is open, what lands is seen.
    spans.push(span(3, "verdict", json!({"overall": "fail"})));
    assert!(saved(&load(&mut state, fold(&spans))));
    assert_eq!(unread(&state), Some(0));
    // A compacted trace lowers the mark, so the next span still shows.
    update(&mut state, Msg::ClearSelection);
    assert!(saved(&load(&mut state, fold(&spans[..1]))));
    load(&mut state, fold(&spans[..2]));
    assert_eq!(unread(&state), Some(1));
    Ok(())
}

#[test]
fn only_the_attention_states_take_the_error_treatment() {
    use ItemState::*;
    let row = |state| {
        is_error_row(&ItemView {
            state: Some(state),
            ..ItemView::default()
        })
    };
    assert!([Failed, Parked, RolledBack].into_iter().all(row));
    assert!(![Building, Merged].into_iter().any(row));
}
