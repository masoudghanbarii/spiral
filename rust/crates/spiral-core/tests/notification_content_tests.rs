//! Issue #5007: what a stopped run's notification says.

use serde_json::{json, Value};
use spiral_core::notification_content::{build, recorded, Notice, Origin, NOTICE_ATTR};
use spiral_core::notifications::{detect, AttentionEvent, Watch};
use spiral_core::span::{span_id, ItemRef, Span, Stage};

type Tested = Result<(), Box<dyn std::error::Error>>;

fn said(text: &str) -> String {
    json!({"type": "text", "part": {"text": text}}).to_string()
}

fn ran(tool: &str, status: &str, output: &str) -> String {
    json!({"type": "tool_use", "part": {"tool": tool,
        "state": {"status": status, "output": output}}})
    .to_string()
}

fn notice(lines: &[String]) -> Notice {
    build(&lines.join("\n"))
}

#[test]
fn the_reply_is_said_and_a_tools_output_never_is() {
    let found = notice(&[
        said("Tests still fail\nin two places."),
        ran("bash", "completed", "All checks passed"),
    ]);
    assert_eq!(found.body, "Tests still fail in two places.");
    assert_eq!(
        (found.origin, found.tool_output),
        (Origin::Assistant, false)
    );
}

#[test]
fn an_earlier_attempts_words_are_stale() {
    let found = notice(&[
        "# run 7 model alpha".into(),
        said("old reply"),
        "# run 7 model beta".into(),
        ran("bash", "error", "STALE OUTPUT"),
    ]);
    assert_eq!(
        found.body,
        "the run's last step was the `bash` tool, which failed"
    );
    assert_eq!((found.origin, found.tool_output), (Origin::Tool, true));
}

#[test]
fn a_failed_turns_error_is_not_tool_output() {
    let error = json!({"type": "error", "error": {"data": {"message": "rate limited"}}});
    let found = notice(&[ran("read", "completed", "x"), error.to_string()]);
    assert_eq!(found.body, "rate limited");
    assert_eq!((found.origin, found.tool_output), (Origin::Error, false));
}

#[test]
fn the_fallback_states_completion_and_quotes_nothing() {
    for lines in [
        vec![said("  \n "), "raw output".into()],
        vec![ran("rm -rf /tmp", "completed", "raw output")],
    ] {
        let found = notice(&lines);
        assert_eq!(found.body, "the run ended with no message");
        assert_eq!(found.origin, Origin::Generic);
    }
    let cut = notice(&[ran("edit", "running", "raw output")]);
    assert!(cut.body.ends_with("`edit` tool, which did not finish"));
}

fn event(attrs: Value) -> Result<AttentionEvent, Box<dyn std::error::Error>> {
    let item: ItemRef = "owner/repo#5007".parse()?;
    let span = |ts: &str, kind: &str, attrs: Value| {
        Span::new(
            span_id("daemon", &format!("{ts}:{kind}")),
            ts.into(),
            Some(item.clone()),
            Some(1),
            Stage::Run,
            kind,
            "daemon",
            "3fa9c1e2b7d0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    };
    let spans = [
        span("2026-12-31T09:00:00Z", "run_started", json!({})),
        span("2026-12-31T09:01:00Z", "run_finished", attrs),
    ];
    let mut events = detect(&spans, &mut Watch::new());
    Ok(events.pop().ok_or("no event")?)
}

#[test]
fn a_failed_runs_alert_says_its_notice() -> Tested {
    let told = notice(&[said("I could not build it.")]);
    let mut found = event(json!({"status": "failed", NOTICE_ATTR: told}))?;
    assert_eq!(found.detail, "I could not build it.");
    assert_eq!(found.origin, Some(Origin::Assistant));
    assert_eq!(found.tool_output, Some(false));

    found.withhold_run_words();
    assert_eq!(found.detail, "the run failed");
    assert_eq!((found.origin, found.tool_output), (None, None));
    Ok(())
}

#[test]
fn a_finish_without_the_marker_quotes_nothing() -> Tested {
    for attrs in [
        json!({"status": "failed", "last_reply": "raw output"}),
        json!({"status": "failed", NOTICE_ATTR: {"body": "raw output", "origin": "assistant"}}),
        json!({"status": "failed",
            NOTICE_ATTR: {"body": "raw output", "origin": "assistant", "tool_output": true}}),
    ] {
        assert_eq!(recorded(attrs.get(NOTICE_ATTR)), None);
        let found = event(attrs)?;
        assert_eq!(found.detail, "the run failed");
        assert_eq!(found.origin, None);
    }
    Ok(())
}
