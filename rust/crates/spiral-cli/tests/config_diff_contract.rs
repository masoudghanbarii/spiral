//! `spiral factory config-diff` and `spiral factory config-merge`
//! end-to-end
//! (issue #163): the release's default configuration
//! (`factory/factory.toml` under `--root`) against the user's local
//! configuration (`$SPIRAL_HOME/local.toml`). The two regressions the
//! issue names are the contract:
//!
//!   - **silent misconfiguration** - every divergence the upgrade can
//!     hide (a default the release dropped, a budget that moved, a
//!     mode flipped) is one visible line of the diff, never a surprise;
//!   - **customization loss** - the merge preserves every value the
//!     local file carries, on top of every default it fills in, and the
//!     merged document re-parses.
//!
//! Plus the edge cases: identical documents, an absent local file,
//! structural differences (a scalar where a table was), and the error
//! shape of an unparseable local document. Runs the real binary;
//! fixtures are inline strings.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path, cleaned up at the end of each test.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-config-diff-{label}-{}-{id}",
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

/// Run `spiral <args>` with `SPIRAL_HOME` pinned to `home`, so the
/// local.toml under test is the fixture's and the developer's home is
/// never read.
fn spiral_with(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(args)
        .env("SPIRAL_HOME", home)
        .output()
        .expect("spiral binary runs")
}

/// The JSON verdict line of stdout (the diff line, the merge verdict)
/// parsed, with the exit code.
fn verdict_of(output: &Output) -> (i32, Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().expect("a first line");
    let verdict: Value = serde_json::from_str(line).expect("the first line is a JSON object");
    (output.status.code().unwrap_or(-1), verdict)
}

/// A fixture checkout whose defaults are the committed factory
/// definition's serialised form (the same `load_factory` + `to_toml`
/// the command itself produces), plus an isolated home for local.toml.
fn fixture(label: &str) -> (PathBuf, PathBuf) {
    let root = temp_dir(label);
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir).expect("factory dir");
    let committed = fs::read_to_string(repo_root().join("factory/factory.toml"))
        .expect("committed factory.toml");
    let invariants = fs::read_to_string(repo_root().join("factory/invariants.toml"))
        .expect("committed invariants.toml");
    fs::write(factory_dir.join("factory.toml"), &committed).expect("factory.toml");
    fs::write(factory_dir.join("invariants.toml"), &invariants).expect("invariants.toml");
    let home = temp_dir(&format!("{label}-home"));
    fs::create_dir_all(&home).expect("home dir");
    (root, home)
}

/// One entry of the diff, looked up by its dotted key.
fn entry_of<'a>(report: &'a Value, key: &str) -> &'a Value {
    report
        .get("diff")
        .and_then(Value::as_array)
        .expect("a diff array")
        .iter()
        .find(|entry| entry.get("key").and_then(Value::as_str) == Some(key))
        .unwrap_or_else(|| panic!("the diff names {key}: {report}"))
}

// ------------------------------------------------- the silent-misconfiguration regressions

#[test]
fn identical_documents_diff_clean_with_exit_zero() {
    let (root, home) = fixture("identical");
    // The local document equal to the defaults: the export of the same
    // checkout - the strongest clean case, every key on both sides.
    let export = spiral_with(
        &home,
        &[
            "factory",
            "export",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    );
    let body = String::from_utf8_lossy(&export.stdout).to_string();
    fs::write(home.join("local.toml"), &body).expect("local.toml");

    let (code, report) = verdict_of(&spiral_with(
        &home,
        &[
            "factory",
            "config-diff",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    ));
    assert_eq!(code, 0, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));
    let summary = report.get("summary").expect("a summary");
    assert_eq!(summary.get("clean").and_then(Value::as_bool), Some(true));
    assert_eq!(summary.get("added").and_then(Value::as_u64), Some(0));
    assert_eq!(summary.get("removed").and_then(Value::as_u64), Some(0));
    assert_eq!(summary.get("changed").and_then(Value::as_u64), Some(0));
    let diff: Vec<Value> = report
        .get("diff")
        .and_then(Value::as_array)
        .expect("diff")
        .clone();
    assert!(diff.is_empty(), "an identical pair has no lines: {report}");

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

#[test]
fn a_changed_default_value_is_one_changed_line_never_a_silent_surprise() {
    // The regression the issue names: the release's budget moves, the
    // user's local file still carries the old value - the diff must
    // name it, so the upgrade's default change is visible instead of
    // silently misconfiguring the run.
    let (root, home) = fixture("changed");
    fs::write(home.join("local.toml"), "[budgets]\nrun_minutes = 45\n").expect("local.toml");

    let (code, report) = verdict_of(&spiral_with(
        &home,
        &[
            "factory",
            "config-diff",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    ));
    assert_eq!(code, 2, "a divergence is not clean: {report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));
    let summary = report.get("summary").expect("a summary");
    assert_eq!(summary.get("changed").and_then(Value::as_u64), Some(1));
    assert_eq!(summary.get("clean").and_then(Value::as_bool), Some(false));

    // The changed key is named with both values: the old default and
    // the user's override.
    let entry = entry_of(&report, "budgets.run_minutes");
    assert_eq!(entry.get("kind").and_then(Value::as_str), Some("changed"));
    assert_eq!(entry.get("from").and_then(Value::as_i64), Some(60));
    assert_eq!(entry.get("into").and_then(Value::as_i64), Some(45));

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

#[test]
fn a_dropped_default_is_a_removed_line_and_a_local_only_key_an_added_line() {
    // Both directions of the vocabulary, in one run: the release dropped
    // a knob (removed), the user carries a key the defaults never had
    // (added) - every silent-misconfiguration shape visible as a line.
    let (root, home) = fixture("shapes");
    fs::write(
        home.join("local.toml"),
        "agent_login = \"hmac\"\nopencode_path = \"/opt/bin/opencode\"\n",
    )
    .expect("local.toml");

    let (code, report) = verdict_of(&spiral_with(
        &home,
        &[
            "factory",
            "config-diff",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    ));
    assert_eq!(code, 2, "{report}");
    let summary = report.get("summary").expect("a summary");
    let removed = summary
        .get("removed")
        .and_then(Value::as_u64)
        .expect("removed");
    let added = summary.get("added").and_then(Value::as_u64).expect("added");
    assert!(removed > 0, "the defaults' keys are removed: {report}");
    assert_eq!(added, 2, "the two local-only keys: {report}");

    // A default the local file lacks: named, with its default value,
    // the missing side explicit as null.
    let entry = entry_of(&report, "budgets.runs_per_hour");
    assert_eq!(entry.get("kind").and_then(Value::as_str), Some("removed"));
    assert_eq!(
        entry.get("into"),
        Some(&Value::Null),
        "a removed key carries no local value: {entry}"
    );
    assert!(entry.get("from").is_some(), "{entry}");

    // A key only the local file carries: named, with its local value.
    let entry = entry_of(&report, "agent_login");
    assert_eq!(entry.get("kind").and_then(Value::as_str), Some("added"));
    assert_eq!(
        entry.get("from"),
        Some(&Value::Null),
        "an added key carries no default value: {entry}"
    );
    assert_eq!(entry.get("into").and_then(Value::as_str), Some("hmac"));

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

// ------------------------------------------------- the customization-loss regressions

#[test]
fn the_merge_preserves_every_local_value_on_top_of_the_defaults() {
    // The regression the issue names: the merge fills in the defaults
    // the local file lacks and preserves every value the local file
    // carries - nothing clobbered, nothing lost.
    let (root, home) = fixture("merge");
    let local = "agent_login = \"hmac\"\nopencode_path = \"/opt/bin/opencode\"\n\n[repos]\n\"owner/repo\" = \"shadow\"\n\n[intake]\nrelay_url = \"https://smee.io/test\"\nhook_secret = \"shh\"\n\n[budgets]\nrun_minutes = 90\n";
    fs::write(home.join("local.toml"), local).expect("local.toml");

    let output = spiral_with(
        &home,
        &[
            "factory",
            "config-merge",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    // The verdict line first: one JSON object, the merge completed, and
    // the count of defaults filled in.
    let (code, report) = verdict_of(&output);
    assert_eq!(code, 0);
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(report.get("merged").and_then(Value::as_bool), Some(true));
    assert!(
        report
            .get("added_defaults")
            .and_then(Value::as_u64)
            .expect("added_defaults")
            > 0,
        "the defaults the local file lacks are counted: {report}"
    );

    // The rest of stdout is the merged TOML document: re-parsed with
    // the same parser the command uses, it carries every local value
    // and every default the local file lacked.
    let merged = stdout.lines().skip(1).collect::<Vec<_>>().join("\n");
    let value: toml::Value = toml::from_str(&merged).expect("the merged document parses");

    // Customizations preserved (the top-level insert): the user's values
    // win over the defaults' at every key both carry.
    assert_eq!(
        value.get("agent_login").and_then(toml::Value::as_str),
        Some("hmac")
    );
    assert_eq!(
        value.get("opencode_path").and_then(toml::Value::as_str),
        Some("/opt/bin/opencode")
    );
    assert_eq!(
        value
            .get("budgets")
            .and_then(|b| b.get("run_minutes"))
            .and_then(toml::Value::as_integer),
        Some(90),
        "the user's override survives: {merged}"
    );
    // A whole local table preserved structurally.
    assert_eq!(
        value
            .get("repos")
            .and_then(|r| r.get("owner/repo"))
            .and_then(toml::Value::as_str),
        Some("shadow")
    );
    assert_eq!(
        value
            .get("intake")
            .and_then(|i| i.get("hook_secret"))
            .and_then(toml::Value::as_str),
        Some("shh")
    );

    // Defaults filled in: every dotted key the local file does not
    // carry is present in the merged document.
    for key in ["schema", "trusted_authors"] {
        assert!(
            value.get(key).is_some(),
            "the default {key} was filled in: {merged}"
        );
    }
    assert!(
        value
            .get("budgets")
            .and_then(|b| b.get("runs_per_hour"))
            .is_some(),
        "the default the local table lacks was filled in: {merged}"
    );
    assert!(value.get("models").and_then(|m| m.get("chain")).is_some());

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

#[test]
fn a_missing_local_file_merges_to_pure_defaults() {
    // A fresh home carries no local.toml: the diff names every default
    // key removed (nothing to diverge from is still visible), and the
    // merge is the defaults themselves.
    let (root, home) = fixture("empty");

    let (code, report) = verdict_of(&spiral_with(
        &home,
        &[
            "factory",
            "config-diff",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    ));
    assert_eq!(code, 2, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));

    let output = spiral_with(
        &home,
        &[
            "factory",
            "config-merge",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let merged = stdout.lines().skip(1).collect::<Vec<_>>().join("\n");
    let value: toml::Value = toml::from_str(&merged).expect("the merged document parses");
    assert_eq!(
        value.get("schema").and_then(toml::Value::as_integer),
        Some(1)
    );

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

// ------------------------------------------------- structural and error edge cases

#[test]
fn a_type_flip_under_a_key_both_carry_is_a_changed_line() {
    // The structural difference the diff must survive: the local file
    // flips a type under a key both carry - one changed line naming
    // both sides, never a parse crash, never a dropped key.
    let (root, home) = fixture("structural");
    fs::write(
        home.join("local.toml"),
        "[budgets]\nrun_minutes = \"fast\"\n",
    )
    .expect("local.toml");

    let (code, report) = verdict_of(&spiral_with(
        &home,
        &[
            "factory",
            "config-diff",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    ));
    assert_eq!(code, 2, "{report}");
    let entry = entry_of(&report, "budgets.run_minutes");
    assert_eq!(entry.get("kind").and_then(Value::as_str), Some("changed"));
    assert_eq!(entry.get("from").and_then(Value::as_i64), Some(60));
    assert_eq!(entry.get("into").and_then(Value::as_str), Some("fast"));

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

#[test]
fn an_unparseable_local_document_fails_closed_with_a_named_error() {
    // Neither verb guesses: a local.toml that is not valid TOML fails
    // with the parse error named, exit 2, never a partial document.
    let (root, home) = fixture("invalid");
    fs::write(home.join("local.toml"), "this is not [ valid toml\n").expect("local.toml");

    let (code, report) = verdict_of(&spiral_with(
        &home,
        &[
            "factory",
            "config-diff",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    ));
    assert_eq!(code, 2, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));
    let errors: Vec<&str> = report
        .get("errors")
        .and_then(Value::as_array)
        .expect("an errors array")
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
        .expect("strings");
    assert!(
        errors.iter().any(|e| e.contains("local")),
        "the local file is named: {errors:?}"
    );

    let (code, report) = verdict_of(&spiral_with(
        &home,
        &[
            "factory",
            "config-merge",
            "--root",
            root.to_str().expect("utf-8 root"),
        ],
    ));
    assert_eq!(code, 2, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));
    assert!(
        !report
            .get("errors")
            .and_then(Value::as_array)
            .expect("errors")
            .is_empty(),
        "{report}"
    );

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

#[test]
fn a_missing_factory_directory_fails_both_verbs_with_exit_two() {
    let root = temp_dir("missing-root");
    fs::create_dir_all(&root).expect("empty dir");
    let home = temp_dir("missing-root-home");
    fs::create_dir_all(&home).expect("home dir");
    fs::write(home.join("local.toml"), "agent_login = \"hmac\"\n").expect("local.toml");

    let root_str = root.to_str().expect("utf-8 root");
    let (code, report) = verdict_of(&spiral_with(
        &home,
        &["factory", "config-diff", "--root", root_str],
    ));
    assert_eq!(code, 2, "no factory/ here: {report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));

    let (code, report) = verdict_of(&spiral_with(
        &home,
        &["factory", "config-merge", "--root", root_str],
    ));
    assert_eq!(code, 2, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}
