//! The `spiral` dispatcher contract (issue #236): the grouped help
//! categories and the structured error edge. Runs the real binary —
//! the top-level help renders under category headings, `help <cmd>`
//! still answers per command, and every dispatcher-level failure exits
//! 2 with one structured JSON error line on stderr and never prints
//! the help text (automation must never mistake usage output for a
//! failure class or a success).

use serde_json::Value;
use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(args)
        .output()
        .expect("the spiral binary runs")
}

/// The exit code (a signal death reads as `-1` and fails the asserts).
fn code(out: &Output) -> i32 {
    out.status.code().unwrap_or(-1)
}

/// The whole human-readable output, stdout and stderr.
fn text(out: &Output) -> String {
    let mut all = String::from_utf8_lossy(&out.stdout).into_owned();
    all.push_str(&String::from_utf8_lossy(&out.stderr));
    all
}

/// The last stderr line parsed as one JSON object (the structured error).
fn error_line(out: &Output) -> Value {
    let err = String::from_utf8_lossy(&out.stderr);
    let line = err.lines().last().unwrap_or_default().trim();
    serde_json::from_str(line).expect("the error edge prints one JSON line")
}

#[test]
fn top_level_help_renders_the_grouped_categories() {
    for args in [["--help"], ["help"]] {
        let out = run(&args);
        assert_eq!(code(&out), 0, "help exits zero on {args:?}");
        let body = text(&out);
        // Each heading renders on its own line, above its entries.
        for heading in [
            "dashboard:",
            "factory:",
            "fleet:",
            "diagnostics:",
            "delivery:",
        ] {
            assert!(
                body.contains(&format!("\n{heading}\n")),
                "help misses the group heading {heading}"
            );
        }
        // One representative command per category renders under it.
        for cmd in ["serve", "factory", "ingest", "score", "ci"] {
            assert!(body.contains(cmd), "help misses the {cmd} entry");
        }
    }
}

#[test]
fn help_on_a_subcommand_prints_that_entry() {
    let out = run(&["help", "serve"]);
    assert_eq!(code(&out), 0);
    let body = text(&out);
    assert!(body.contains("serve"), "the serve entry is printed");
    assert!(
        body.contains("category: dashboard"),
        "the entry names its category: {body}"
    );

    // A mistyped name in `help` is the same structured error edge.
    let out = run(&["help", "not-a-command"]);
    assert_eq!(code(&out), 2);
    let value = error_line(&out);
    assert_eq!(value["error"].as_str(), Some("unknown_subcommand"));
    assert!(value["message"]
        .as_str()
        .unwrap_or("")
        .contains("not-a-command"));
    assert!(
        !text(&out).contains("categories"),
        "no grouped help on the error"
    );
}

#[test]
fn unknown_subcommand_prints_a_structured_error_never_help() {
    let out = run(&["frobnicate"]);
    assert_eq!(code(&out), 2, "an unknown subcommand must fail");
    let value = error_line(&out);
    assert_eq!(value["error"].as_str(), Some("unknown_subcommand"));
    assert_eq!(value["context"]["subcommand"].as_str(), Some("frobnicate"));
    assert!(
        value["message"]
            .as_str()
            .unwrap_or("")
            .contains("frobnicate"),
        "the message names the offender: {:?}",
        value["message"]
    );
    let body = text(&out);
    assert!(
        !body.contains("categories"),
        "the error must not print the grouped help"
    );
    assert!(
        !body.contains("usage:"),
        "the error must not print help text"
    );
}

#[test]
fn missing_subcommand_prints_a_structured_error_never_help() {
    let out = run(&[]);
    assert_eq!(code(&out), 2, "a bare invocation must fail");
    let value = error_line(&out);
    assert_eq!(value["error"].as_str(), Some("missing_subcommand"));
    let body = text(&out);
    assert!(
        !body.contains("categories"),
        "the error must not print the grouped help"
    );
    assert!(
        !body.contains("usage:"),
        "the error must not print help text"
    );
}

#[test]
fn serve_keeps_its_own_long_form_help() {
    let out = run(&["serve", "--help"]);
    assert_eq!(code(&out), 0);
    let body = text(&out);
    assert!(
        body.contains("usage: spiral serve"),
        "serve's own reference"
    );
}

#[test]
fn version_still_answers() {
    let out = run(&["--version"]);
    assert_eq!(code(&out), 0);
    assert!(text(&out).contains('.'));
}
