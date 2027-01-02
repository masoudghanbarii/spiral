//! `spiral factory validate` / `diff` / `merge` end-to-end (issue #215):
//! the schema-first check with the cross-field warnings (`--strict`
//! turns them into failures), the upgrade diff against a reference
//! definition (added/removed/changed, diff(1) exit codes) and the
//! upgrade merge (applied/preserved/local_only, nothing lost, `--out`
//! guarded by `--force`). Runs the real binary; fixtures are inline
//! strings over the committed `factory/` text.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path, cleaned up between tests by the OS temp dir
/// conventions (no cross-test shared state; each test has its own).
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-factory-215-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The committed checkout: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn committed_factory_text() -> String {
    fs::read_to_string(repo_root().join("factory/factory.toml"))
        .expect("factory/factory.toml exists on the default branch")
}

fn committed_invariants_text() -> String {
    fs::read_to_string(repo_root().join("factory/invariants.toml"))
        .expect("factory/invariants.toml exists on the default branch")
}

/// Run one `spiral factory <verb>` line.
fn run_verb(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["factory"])
        .args(args)
        .output()
        .expect("spiral binary runs")
}

/// One JSON line from stdout, with the exit code.
fn report_of(output: &Output) -> (i32, Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one JSON line expected, got {stdout:?}");
    let report: Value = serde_json::from_str(lines[0]).expect("the line is a JSON object");
    (output.status.code().unwrap_or(-1), report)
}

/// A temp checkout with the committed factory files, plus the edits
/// each test hands in as factory.toml text.
fn temp_checkout(root: &Path, factory_text: &str) {
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir).expect("factory dir");
    fs::write(factory_dir.join("factory.toml"), factory_text).expect("factory.toml");
    fs::write(
        factory_dir.join("invariants.toml"),
        committed_invariants_text(),
    )
    .expect("invariants.toml");
}

// ------------------------------------------------------- the validate verb

#[test]
fn validate_passes_the_committed_definition_with_its_warnings() {
    let root = repo_root();
    let (code, report) = report_of(&run_verb(&[
        "validate",
        "--root",
        root.to_str().expect("utf-8"),
    ]));
    assert_eq!(code, 0);
    let keys: Vec<String> = report
        .as_object()
        .expect("a JSON object")
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        keys,
        vec!["ok", "version", "errors", "warnings"],
        "the four keys, always carried"
    );
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));
    let version = report
        .get("version")
        .and_then(Value::as_str)
        .expect("a version string");
    assert_eq!(version.len(), 12);
    // The warnings array is present and every entry is a string that
    // names the section it speaks about.
    for warning in report
        .get("warnings")
        .and_then(Value::as_array)
        .expect("a warnings array")
    {
        assert!(warning
            .as_str()
            .expect("a string")
            .contains("factory.toml:"));
    }
}

#[test]
fn validate_reports_the_parked_section_and_strict_fails_it() {
    // The fixture: the committed definition with the CI optimizer's
    // mode parked to off while its [ci] table stays configured - the
    // parked half-configuration the validate verb speaks about. The
    // budget section is dropped (a temp checkout has no codebase to
    // measure); every other table rides along untouched, so the
    // definition parses.
    let parked = committed_factory_without_budget().replacen(
        "optimize = \"shadow\"",
        "optimize = \"off\"",
        1,
    );
    assert!(parked.contains("optimize = \"off\""), "the mode is parked");
    assert!(
        !parked.contains("[quality_budget]"),
        "the fixture is budget-less"
    );
    let root = temp_dir("parked");
    temp_checkout(&root, &parked);
    let root_str = root.to_str().expect("utf-8 root");

    // Warnings alone are never a failure: exit 0, ok true, the warning
    // names the section and its gating mode.
    let (code, report) = report_of(&run_verb(&["validate", "--root", root_str]));
    assert_eq!(code, 0, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));
    assert!(
        report
            .get("errors")
            .and_then(Value::as_array)
            .expect("errors")
            .is_empty(),
        "an empty errors array on the green report"
    );
    let warnings = report
        .get("warnings")
        .and_then(Value::as_array)
        .expect("a warnings array");
    let all = warnings
        .iter()
        .map(|w| w.as_str().expect("a string"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all.contains("[ci]"), "the parked section named: {all}");
    assert!(
        all.contains("modes.optimize"),
        "the gating mode named: {all}"
    );

    // `--strict` turns the warnings into the failure (empty errors, the
    // warnings still carried): the pre-restart gate's contract.
    let (code, report) = report_of(&run_verb(&["validate", "--root", root_str, "--strict"]));
    assert_eq!(code, 2, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));
    assert!(
        report
            .get("errors")
            .and_then(Value::as_array)
            .expect("errors")
            .is_empty(),
        "no schema error: the failure is the warnings"
    );
    assert!(!report
        .get("warnings")
        .and_then(Value::as_array)
        .expect("warnings")
        .is_empty());
    fs::remove_dir_all(&root).ok();
}

#[test]
fn validate_carries_the_errors_of_a_broken_definition() {
    let root = temp_dir("invalid");
    let text = committed_factory_text().replacen("schema = 1", "schema = 1\nsurprise = true", 1);
    temp_checkout(&root, &text);
    let (code, report) = report_of(&run_verb(&[
        "validate",
        "--root",
        root.to_str().expect("utf-8"),
    ]));
    assert_eq!(code, 2);
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));
    let errors = report
        .get("errors")
        .and_then(Value::as_array)
        .expect("errors")
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<&str>>>()
        .expect("strings")
        .join("\n");
    assert!(errors.contains("unknown field `surprise`"), "{errors}");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn validate_rejects_unknown_flags() {
    let output = run_verb(&["validate", "--against", "nothing"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "usage errors go to stderr");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unrecognized flag: --against"), "{stderr}");
}

// ------------------------------------------------------- the validate verb

/// The committed definition with its `[quality_budget]` section removed:
/// a temp checkout has no codebase under it, so the budget would fail
/// the check for the wrong reason (no .rs files). The diff and merge
/// verbs never run the budget, but fixtures built on the committed text
/// stay round-trippable through `factory check` only without it.
fn committed_factory_without_budget() -> String {
    let text = committed_factory_text();
    let mut kept: Vec<&str> = Vec::new();
    let mut skipping = false;
    for line in text.lines() {
        if line == "[quality_budget]" {
            skipping = true;
            continue;
        }
        if skipping {
            if line.starts_with("[[")
                || line.is_empty()
                || line.trim_start().starts_with("name =")
                || line.trim_start().starts_with("limit =")
                || line.trim_start().starts_with("since =")
                || line.trim_start().starts_with('#')
            {
                continue; // a metrics entry (or a comment among them) of the dropped section
            }
            skipping = false; // any other line: the section is over
        }
        kept.push(line);
    }
    let mut text = kept.join("\n");
    text.push('\n');
    text
}

/// The reference fixture: the definition with one changed value and one
/// added table. The added default is a schema table the committed
/// definition does not carry (`[builder]`, all-optional fields), so the
/// merged definition stays readable by the current reader.
fn modified_reference() -> String {
    let mut text = committed_factory_without_budget();
    // Change one leaf: the [promotion] after value.
    let marker = "[promotion]\nafter = 5";
    assert!(text.contains(marker), "the fixture speaks [promotion]");
    text = text.replacen(marker, "[promotion]\nafter = 7", 1);
    // Add a reference-side default table the local reader knows.
    text += "\n[builder]\ncontext_expression = \"the shared context\"\n";
    text
}

#[test]
fn diff_self_is_empty_and_a_modified_reference_is_named_by_path() {
    let committed = committed_factory_without_budget();
    let root = temp_dir("diff-local");
    temp_checkout(&root, &committed);
    let root_str = root.to_str().expect("utf-8 root");

    // Against itself: same, exit 0, all buckets empty.
    let self_ref = root.join("factory").join("factory.toml");
    let (code, report) = report_of(&run_verb(&[
        "diff",
        "--root",
        root_str,
        "--against",
        self_ref.to_str().expect("utf-8"),
    ]));
    assert_eq!(code, 0, "{report}");
    assert_eq!(report.get("same").and_then(Value::as_bool), Some(true));
    assert!(report
        .get("added")
        .and_then(Value::as_array)
        .expect("added")
        .is_empty());
    assert!(report
        .get("removed")
        .and_then(Value::as_array)
        .expect("removed")
        .is_empty());
    assert!(report
        .get("changed")
        .and_then(Value::as_array)
        .expect("changed")
        .is_empty());

    // Against the modified reference: exit 1, the paths named - the
    // changed leaf with both values, the added default with its value.
    let reference = temp_dir("diff-ref");
    temp_checkout(&reference, &modified_reference());
    let (code, report) = report_of(&run_verb(&[
        "diff",
        "--root",
        root_str,
        "--against",
        reference
            .join("factory")
            .join("factory.toml")
            .to_str()
            .expect("utf-8"),
    ]));
    assert_eq!(code, 1, "{report}");
    assert_eq!(report.get("same").and_then(Value::as_bool), Some(false));
    let added: Vec<String> = report
        .get("added")
        .and_then(Value::as_array)
        .expect("added")
        .iter()
        .map(|entry| {
            entry
                .get("path")
                .and_then(Value::as_str)
                .expect("a path")
                .to_string()
        })
        .collect();
    assert_eq!(added, vec!["builder.context_expression"], "{report}");
    let changed = report
        .get("changed")
        .and_then(Value::as_array)
        .expect("changed");
    assert_eq!(changed.len(), 1, "{report}");
    let change = &changed[0];
    assert_eq!(
        change.get("path").and_then(Value::as_str),
        Some("promotion.after")
    );
    assert_eq!(change.get("local").and_then(Value::as_i64), Some(5));
    assert_eq!(change.get("reference").and_then(Value::as_i64), Some(7));
    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&reference).ok();
}

#[test]
fn diff_errors_are_exit_two_and_missing_against_is_a_usage_error() {
    let committed = committed_factory_text();
    let root = temp_dir("diff-err");
    temp_checkout(&root, &committed);
    let root_str = root.to_str().expect("utf-8 root");

    // An unreadable reference: exit 2 with the error named.
    let (code, report) = report_of(&run_verb(&[
        "diff",
        "--root",
        root_str,
        "--against",
        root.join("nowhere.toml").to_str().expect("utf-8"),
    ]));
    assert_eq!(code, 2, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));
    let errors = report
        .get("errors")
        .and_then(Value::as_array)
        .expect("errors")
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<&str>>>()
        .expect("strings")
        .join("\n");
    assert!(errors.contains("--against"), "{errors}");

    // No --against at all: a usage error, not an empty report.
    let output = run_verb(&["diff", "--root", root_str]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "usage errors go to stderr");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--against <path> is required"), "{stderr}");
    fs::remove_dir_all(&root).ok();
}

// --------------------------------------------------------- the merge verb

#[test]
fn merge_applies_defaults_preserves_the_local_and_never_loses_a_field() {
    // Local: the codebase-checkable definition (no budget section; two
    // temp checkouts have no code tree for it to measure) plus one
    // operator table the reference does not know - a real schema table
    // with all-default fields ([permissions], empty = absent), so the
    // merged definition still parses for the end-to-end check. The
    // reference's changed value meets the operator's local say -
    // preserved.
    let local = committed_factory_without_budget() + "\n[permissions]\n";
    let root = temp_dir("merge-local");
    temp_checkout(&root, &local);
    let root_str = root.to_str().expect("utf-8 root");
    let reference = temp_dir("merge-ref");
    temp_checkout(&reference, &modified_reference());

    let (code, report) = report_of(&run_verb(&[
        "merge",
        "--root",
        root_str,
        "--against",
        reference
            .join("factory")
            .join("factory.toml")
            .to_str()
            .expect("utf-8"),
    ]));
    assert_eq!(code, 0, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));
    let applied: Vec<String> = report
        .get("applied")
        .and_then(Value::as_array)
        .expect("applied")
        .iter()
        .map(|p| p.as_str().expect("a path").to_string())
        .collect();
    assert!(
        applied.contains(&String::from("builder.context_expression")),
        "{applied:?}"
    );
    // The reference's changed value is NOT silently taken: the local
    // 5 stands and the conflict is the flagged preserved entry with
    // both values named.
    assert_eq!(
        report
            .get("preserved")
            .and_then(Value::as_array)
            .expect("preserved")
            .len(),
        1,
        "{report}"
    );
    let preserved = &report
        .get("preserved")
        .and_then(Value::as_array)
        .expect("preserved")[0];
    assert_eq!(
        preserved.get("path").and_then(Value::as_str),
        Some("promotion.after")
    );
    assert_eq!(preserved.get("local").and_then(Value::as_i64), Some(5));
    assert_eq!(preserved.get("reference").and_then(Value::as_i64), Some(7));
    // The operator-only table went through, flagged.
    let local_only: Vec<String> = report
        .get("local_only")
        .and_then(Value::as_array)
        .expect("local_only")
        .iter()
        .map(|p| p.as_str().expect("a path").to_string())
        .collect();
    assert_eq!(local_only, vec!["permissions"]);

    // The merged text parses back to the factory the merged doc speaks:
    // the local value in, the new default in, the operator table in -
    // nothing lost. `factory check` over the merged definition green is
    // the end-to-end proof.
    let merged_text = report
        .get("merged_toml")
        .and_then(Value::as_str)
        .expect("text");
    let merged_root = temp_dir("merged");
    temp_checkout(&merged_root, merged_text);
    let (code, check) = report_of(&run_verb(&[
        "check",
        "--root",
        merged_root.to_str().expect("utf-8"),
    ]));
    assert_eq!(code, 0, "{check}");
    assert_eq!(check.get("ok").and_then(Value::as_bool), Some(true));
    let remerged = fs::read_to_string(merged_root.join("factory").join("factory.toml"))
        .expect("the merged definition");
    assert!(
        remerged.contains("[builder]"),
        "the operator table survives: {remerged}"
    );
    assert!(
        remerged.contains("context_expression = \"the shared context\""),
        "the adopted default survives"
    );
    assert!(
        remerged.contains("[permissions]"),
        "the local-only table survives"
    );
    assert!(
        remerged.contains("after = 5"),
        "the preserved local value survives"
    );

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&reference).ok();
    fs::remove_dir_all(&merged_root).ok();
}

#[test]
fn merge_writes_to_out_and_never_overwrites_without_force() {
    let committed = committed_factory_without_budget();
    let root = temp_dir("merge-out");
    temp_checkout(&root, &committed);
    let root_str = root.to_str().expect("utf-8 root");
    let reference = temp_dir("merge-out-ref");
    temp_checkout(&reference, &modified_reference());
    let against = reference
        .join("factory")
        .join("factory.toml")
        .to_str()
        .expect("utf-8")
        .to_string();

    // `--out` to a fresh file: the file holds the merged definition,
    // and the report names the target without an inline text.
    let out = temp_dir("out").join("merged.toml");
    fs::create_dir_all(out.parent().expect("the out parent")).expect("out dir");
    let (code, report) = report_of(&run_verb(&[
        "merge",
        "--root",
        root_str,
        "--against",
        &against,
        "--out",
        out.to_str().expect("utf-8"),
    ]));
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        report.get("merged").and_then(Value::as_str),
        Some(out.to_str().expect("utf-8"))
    );
    assert!(
        report.get("merged_toml").is_none(),
        "no inline text with --out"
    );
    assert!(out.is_file(), "the merged definition is written");
    let written = fs::read_to_string(&out).expect("written");
    assert!(
        written.contains("promotion") || written.contains("new_field"),
        "{written}"
    );

    // Re-writing over it without --force: refused, the file untouched.
    let (code, report) = report_of(&run_verb(&[
        "merge",
        "--root",
        root_str,
        "--against",
        &against,
        "--out",
        out.to_str().expect("utf-8"),
    ]));
    assert_eq!(code, 2, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));
    let errors = report
        .get("errors")
        .and_then(Value::as_array)
        .expect("errors")
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<&str>>>()
        .expect("strings")
        .join("\n");
    assert!(errors.contains("--force"), "{errors}");
    assert_eq!(
        fs::read_to_string(&out)
            .expect("still the first merge")
            .len(),
        written.len(),
        "the guarded file is untouched"
    );

    // --force takes the write deliberately.
    let (code, report) = report_of(&run_verb(&[
        "merge",
        "--root",
        root_str,
        "--against",
        &against,
        "--out",
        out.to_str().expect("utf-8"),
        "--force",
    ]));
    assert_eq!(code, 0, "{report}");
    assert_eq!(fs::read_to_string(&out).expect("rewritten"), written);

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&reference).ok();
    fs::remove_dir_all(out.parent().expect("the out temp root")).ok();
}

#[test]
fn merge_without_against_is_a_usage_error() {
    let output = run_verb(&["merge", "--root", "nowhere"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "usage errors go to stderr");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--against <path> is required"), "{stderr}");
}
