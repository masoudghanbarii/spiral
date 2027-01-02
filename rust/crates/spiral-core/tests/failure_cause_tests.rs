//! Issue #4988: the cause of a failed step, one test per pitfall.

use serde_json::json;
use spiral_core::failure_cause::{cause_line, failure_cause};
use spiral_core::span::Span;

fn failed(ts: &str, step: &str, reason: Option<&str>) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("status".into(), json!("failed"));
    attrs.insert("action".into(), json!(step));
    if let Some(reason) = reason {
        attrs.insert("reason".into(), json!(reason));
    }
    Span::new(
        format!("action_failed:{ts}"),
        ts.to_string(),
        None,
        Some(1),
        spiral_core::span::Stage::Build,
        "action_failed".to_string(),
        "runner",
        "test",
        attrs,
    )
}

#[test]
fn a_generic_message_is_not_a_cause() {
    let span = failed("1", "pre-commit", Some("pre-commit hook failed\nerror:"));
    assert_eq!(
        failure_cause(&[&span]).as_deref(),
        Some("unknown cause: no cause line in the output of pre-commit")
    );
}

#[test]
fn the_real_error_beats_progress_and_an_earlier_quote() {
    let output = "> error: from last week\ncheck error handling ... ok\n\
        error[E0425]: cannot find value `x`\nfmt....Passed\n\
        error: could not compile `shop` due to 1 previous error\n";
    assert_eq!(
        cause_line(output).as_deref(),
        Some("error[E0425]: cannot find value `x`")
    );
}

#[test]
fn the_newest_failed_step_is_blamed_in_any_order() {
    let lint = failed("1", "lint", Some("error: unused import"));
    let test = failed("2", "test", Some("test cart::adds ... FAILED"));
    assert_eq!(
        failure_cause(&[&lint, &test]).as_deref(),
        Some("test cart::adds ... FAILED")
    );
}

#[test]
fn hints_and_locale_warnings_are_stripped() {
    let output = "fatal: bad object HEAD\nhint: run with --error for more\n\
        warning: setlocale: LC_ALL: cannot change locale: No such file or directory\n";
    assert_eq!(
        cause_line(output).as_deref(),
        Some("fatal: bad object HEAD")
    );
}

#[test]
fn silence_and_an_unknown_runner_say_so() {
    for reason in [None, Some(""), Some("zzz 17\nbye")] {
        let span = failed("1", "hook", reason);
        assert_eq!(
            failure_cause(&[&span]).as_deref(),
            Some("unknown cause: no cause line in the output of hook")
        );
    }
    assert_eq!(failure_cause(&[]), None);
}

#[test]
fn a_secret_is_struck_and_the_line_is_cut() {
    let token = format!("ghp_{}", "a1B2".repeat(9));
    let said = cause_line(&format!("error: push with {token} {}", "x ".repeat(300)));
    let said = said.unwrap_or_default();
    assert!(!said.contains(&token) && said.starts_with("error: push with"));
    assert!(said.chars().count() <= 201, "{said}");
}
