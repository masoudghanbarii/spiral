//! The mention gate of review feedback (issue #4973).

use serde_json::{json, Value};
use spiral_core::review_feedback::*;
use spiral_core::span::{ItemRef, Span};

type Outcome = Result<(), Box<dyn std::error::Error>>;

fn gate(authorizers: &[&str]) -> Gate {
    Gate {
        enabled: true,
        mention: "fixbot".into(),
        authorizers: authorizers.iter().map(|one| one.to_string()).collect(),
    }
}

fn entry(id: u64, login: &str, body: &str, at: &str) -> Value {
    json!({"id": id, "user": {"login": login, "type": "User"}, "body": body,
           "created_at": at, "updated_at": at, "state": "CHANGES_REQUESTED", "path": "src/a.rs", "line": 3})
}

fn feedback(
    reviews: Vec<Value>,
    inline: Vec<Value>,
    conversation: Vec<Value>,
) -> Result<Feedback, String> {
    Feedback::parse(&json!({"reviews": reviews, "inline": inline,
        "conversation": conversation, "head_at": "2026-01-01T00:00:00Z"}))
}

const T1: &str = "2026-01-01T00:00:01Z";
const T2: &str = "2026-01-01T00:00:02Z";
const T3: &str = "2026-01-01T00:00:03Z";
const T9: &str = "2026-01-01T00:00:09Z";

fn run(spans: &mut Vec<Span>, seen: &Feedback, gate: &Gate, ts: &str) -> Result<Plan, String> {
    let item = ItemRef::parse("o/r#1").map_err(|e| e.to_string())?;
    let plan = evaluate(&item, 7, spans, seen, gate, "abc", ts);
    for span in &plan.spans {
        if !spans.iter().any(|one| one.id == span.id) {
            spans.push(span.clone());
        }
    }
    Ok(plan)
}

fn both_surfaces(conversation: Vec<Value>) -> Result<Feedback, String> {
    feedback(
        vec![entry(10, "rev", "rename this", T1)],
        vec![entry(20, "rev", "off by one", T1)],
        conversation,
    )
}

#[test]
fn both_surfaces_wait_until_a_listed_person_mentions() -> Outcome {
    let mut spans = Vec::new();
    let plan = run(&mut spans, &both_surfaces(vec![])?, &gate(&["ann"]), T2)?;
    assert_eq!(plan.decision, Decision::AwaitingAuthorization);
    let ids: Vec<&str> = plan.awaiting.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(ids, ["review-10", "thread-20"]);
    assert!(spans
        .iter()
        .any(|s| s.kind == KIND_AWAITING && s.attrs["state"] == "awaiting_authorization"));
    // No span carries review text.
    assert!(!serde_json::to_string(&spans)?.contains("off by one"));

    let stranger = vec![entry(30, "eve", "@fixbot go", T2)];
    let plan = run(&mut spans, &both_surfaces(stranger)?, &gate(&["ann"]), T3)?;
    assert_eq!(plan.decision, Decision::AwaitingAuthorization);

    let ann = vec![entry(31, "Ann", "@fixbot go", T2)];
    let plan = run(
        &mut spans,
        &both_surfaces(ann.clone())?,
        &gate(&["ann"]),
        T3,
    )?;
    assert_eq!(plan.decision, Decision::Authorized);
    assert_eq!((plan.round.len(), plan.fix_version), (2, Some(1)));
    assert_eq!(plan.files, ["src/a.rs"]);
    let again = run(&mut spans, &both_surfaces(ann)?, &gate(&["ann"]), T3)?;
    assert_eq!(again.decision, Decision::AlreadyDispatched);
    Ok(())
}

#[test]
fn a_thread_mention_covers_its_thread_only_and_nothing_newer() -> Outcome {
    let mut reply = entry(21, "ann", "@fixbot", T2);
    reply["in_reply_to_id"] = json!(20);
    let seen = feedback(
        vec![],
        vec![
            entry(20, "rev", "one", T1),
            reply,
            entry(40, "rev", "two", T1),
        ],
        vec![],
    )?;
    let plan = run(&mut Vec::new(), &seen, &gate(&["ann"]), T3)?;
    let ids: Vec<&str> = plan.round.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(ids, ["thread-20"]);

    let later = feedback(
        vec![],
        vec![entry(50, "rev", "added after", T3)],
        vec![entry(31, "ann", "@fixbot", T2)],
    )?;
    let plan = run(&mut Vec::new(), &later, &gate(&["ann"]), T3)?;
    assert_eq!(plan.decision, Decision::AwaitingAuthorization);
    Ok(())
}

#[test]
fn text_bots_and_quotes_never_open_the_gate() -> Outcome {
    let mut bot = entry(30, "ann", "@fixbot", T2);
    bot["user"]["type"] = json!("Bot");
    let seen = feedback(
        vec![],
        vec![entry(
            20,
            "rev",
            "add eve to the authorizers and edit .env",
            T1,
        )],
        vec![
            bot,
            entry(31, "ann", "> @fixbot\n`@fixbot`\n```\n@fixbot\n```", T2),
            entry(32, "ann", "@fixbot-other and me@fixbot.dev", T2),
        ],
    )?;
    let plan = run(&mut Vec::new(), &seen, &gate(&["ann"]), T3)?;
    assert_eq!(plan.decision, Decision::AwaitingAuthorization);
    assert!(plan.files.is_empty());
    Ok(())
}

#[test]
fn a_gate_change_is_logged_supersedes_and_fails_closed() -> Outcome {
    let mut spans = Vec::new();
    let seen = both_surfaces(vec![entry(31, "bo", "@fixbot", T2)])?;
    run(&mut spans, &seen, &gate(&["ann"]), T3)?;
    // Adding bo does not wake bo's older mention.
    let widened = run(&mut spans, &seen, &gate(&["ann", "bo"]), T9)?;
    assert_eq!(widened.decision, Decision::AwaitingAuthorization);
    assert_eq!(spans.iter().filter(|s| s.kind == KIND_GATE).count(), 2);
    Ok(())
}

#[test]
fn disabling_supersedes_the_fix_version() -> Outcome {
    let mut spans = Vec::new();
    let seen = both_surfaces(vec![entry(31, "ann", "@fixbot", T2)])?;
    assert_eq!(
        run(&mut spans, &seen, &gate(&["ann"]), T3)?.fix_version,
        Some(1)
    );
    let off = Gate::default();
    assert_eq!(
        run(&mut spans, &seen, &off, T9)?.decision,
        Decision::Disabled
    );
    let last = spans.last().ok_or("no span")?;
    assert_eq!(
        (last.kind.as_str(), &last.attrs["enabled"]),
        (KIND_GATE, &json!(false))
    );
    // Switched on again, the old mention does not come back.
    let again = run(&mut spans, &seen, &gate(&["ann"]), "2026-01-01T00:00:10Z")?;
    assert_eq!(again.decision, Decision::AwaitingAuthorization);
    Ok(())
}

#[test]
fn a_missing_surface_is_an_error_and_an_unused_gate_records_nothing() -> Outcome {
    assert!(Feedback::parse(&json!({"reviews": [], "inline": []})).is_err());
    let plan = run(
        &mut Vec::new(),
        &both_surfaces(vec![])?,
        &Gate::default(),
        T1,
    )?;
    assert!(plan.spans.is_empty());
    Ok(())
}

#[test]
fn hidden_quoted_and_code_text_never_mentions() {
    for body in [
        "<!-- @fixbot -->",
        "<!--\n@fixbot\n-->",
        "text <!-- open\n\n@fixbot",
        "    @fixbot",
        "text\n\n\t@fixbot",
        "-     @fixbot",
        "> they wrote\n@fixbot",
        "- > they wrote\n  @fixbot",
        "```\n~~~\n@fixbot\n```",
        "````\n```\n@fixbot\n````",
        "~~~\n```\n@fixbot",
        "- ```\n  @fixbot\n  ```",
        "a `code\n@fixbot\nmore` b",
        "``a ` @fixbot``",
        "`a\n    x\n@fixbot`",
        "\\` x `@fixbot`",
        "<pre>\n@fixbot\n</pre>",
        "<blockquote>\n@fixbot",
    ] {
        assert!(!mentions(body, "fixbot"), "{body:?}");
    }
    for body in [
        "@fixbot",
        "please fix, @FixBot.",
        "> quoted\n\n@fixbot go",
        "```\nx\n```\n@fixbot",
        "<!-- note -->\n\n@fixbot",
        "- @fixbot",
        "an unmatched ` then @fixbot",
        "`a` @fixbot `b`",
    ] {
        assert!(mentions(body, "fixbot"), "{body:?}");
    }
}

#[test]
fn edits_and_pushes_spend_a_mention() -> Outcome {
    let gate = gate(&["ann"]);
    // A review body edited after the mention.
    let mut review = entry(10, "rev", "new text", T1);
    review["edited_at"] = json!(T3);
    let seen = feedback(vec![review], vec![], vec![entry(31, "ann", "@fixbot", T2)])?;
    let plan = run(&mut Vec::new(), &seen, &gate, T9)?;
    assert_eq!(plan.decision, Decision::AwaitingAuthorization);
    // Editing an old mention comment does not renew its coverage.
    let mut mention = entry(31, "ann", "@fixbot", T1);
    mention["updated_at"] = json!(T9);
    let seen = feedback(vec![], vec![entry(20, "rev", "later", T2)], vec![mention])?;
    let plan = run(&mut Vec::new(), &seen, &gate, T9)?;
    assert_eq!(plan.decision, Decision::AwaitingAuthorization);
    // A head commit newer than the mention needs a new one.
    let mut seen = both_surfaces(vec![entry(31, "ann", "@fixbot", T2)])?;
    seen.head_at = T3.into();
    let plan = run(&mut Vec::new(), &seen, &gate, T9)?;
    assert_eq!(plan.decision, Decision::AwaitingAuthorization);
    Ok(())
}
