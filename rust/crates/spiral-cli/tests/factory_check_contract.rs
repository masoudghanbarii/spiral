//! `spiral factory check` end-to-end (issue #15, ADR-0001 D9/D14): exit 0
//! with `{"ok": true, "version"}` on the committed files, exit 2 with
//! `{"ok": false, "errors"}` on an invalid or missing definition, and
//! `spiral ingest` stamping the real factory version on the spans it
//! writes. Runs the real binary; fixtures are inline strings.

use serde_json::Value;
use spiral_store::factory_files::load_factory;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path, cleaned up between tests by the OS temp dir
/// conventions (no cross-test shared state; each test has its own).
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-factory-cli-{label}-{}-{id}",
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

fn run_check(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["factory", "check"])
        .args(args)
        .output()
        .expect("spiral binary runs")
}

/// Run the binary with full args (`factory export` and friends).
fn run_check_exit(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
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

#[test]
fn the_committed_factory_definition_passes_with_exit_zero() {
    let root = repo_root();
    let root = root.to_str().expect("utf-8 root");
    let (code, report) = report_of(&run_check(&["--root", root]));
    assert_eq!(code, 0);

    let keys: Vec<String> = report
        .as_object()
        .expect("a JSON object")
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, vec!["ok", "version"], "exactly the two keys");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));
    let version = report
        .get("version")
        .and_then(Value::as_str)
        .expect("a version string")
        .to_string();
    assert_eq!(version.len(), 12);
    assert!(
        version
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "12 lowercase hex characters: {version}"
    );

    // And the version is the one the loader computes for that root.
    let (_, _, loaded) = load_factory(&repo_root()).expect("loads");
    assert_eq!(version, loaded);
}

#[test]
fn an_invalid_definition_fails_with_every_error_and_exit_two() {
    let root = temp_dir("invalid");
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir).expect("factory dir");
    let factory_text =
        fs::read_to_string(repo_root().join("factory/factory.toml")).expect("committed file");
    // An unknown key at the top level: a parse error, reported by name.
    let unknown = factory_text.replacen("schema = 1", "schema = 1\nsurprise = true", 1);
    let invariants_text =
        fs::read_to_string(repo_root().join("factory/invariants.toml")).expect("committed file");
    fs::write(factory_dir.join("factory.toml"), &unknown).expect("factory.toml");
    fs::write(factory_dir.join("invariants.toml"), &invariants_text).expect("invariants.toml");

    let root_str = root.to_str().expect("utf-8 root");
    let (code, report) = report_of(&run_check(&["--root", root_str]));
    assert_eq!(code, 2);
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));
    let errors: Vec<&str> = report
        .get("errors")
        .and_then(Value::as_array)
        .expect("an errors array")
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
        .expect("strings");
    assert!(!errors.is_empty());
    let all = errors.join("\n");
    assert!(all.contains("unknown field `surprise`"), "{all}");

    // A parsing file that only violates an invariant: the budget above
    // its ceiling, as a validation problem.
    let budget = factory_text.replace("retries_per_item = 3", "retries_per_item = 99");
    fs::write(factory_dir.join("factory.toml"), &budget).expect("factory.toml");
    let (code, report) = report_of(&run_check(&["--root", root_str]));
    assert_eq!(code, 2);
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));
    let errors: Vec<&str> = report
        .get("errors")
        .and_then(Value::as_array)
        .expect("an errors array")
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
        .expect("strings");
    let all = errors.join("\n");
    assert!(
        all.contains("retries_per_item") && all.contains("above the invariants.toml ceiling"),
        "the budget problem is named: {all}"
    );

    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_missing_factory_directory_fails_with_exit_two() {
    let root = temp_dir("missing");
    fs::create_dir_all(&root).expect("empty dir");
    let root_str = root.to_str().expect("utf-8 root");
    let (code, report) = report_of(&run_check(&["--root", root_str]));
    assert_eq!(code, 2, "no factory/ here");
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
}

#[test]
fn the_root_flag_has_a_default_and_rejects_unknown_flags() {
    // No --root: the current directory. The test crate runs two levels
    // below the checkout, where `factory/` does not exist - the command
    // must fail cleanly rather than crash.
    let (code, report) = report_of(&run_check(&[]));
    assert_eq!(code, 2);
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(false));

    // `--root=<dir>` parses like a bare `--root <dir>`.
    let (code, report) = report_of(&run_check(&[&format!("--root={}", repo_root().display())]));
    assert_eq!(code, 0, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));

    // An unknown flag is a usage error, not garbage about a bad tree.
    let output = run_check(&["--port", "1"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "usage errors go to stderr");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unrecognized flag: --port"), "{stderr}");
}

const FACTORY_TOML: &str = "schema = 1\ntrusted_authors = [\"masoudghanbarii\"]\n\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n\n[promotion]\nafter = 5\n\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\n[models]\nchain = [\"ollama-cloud/glm-5.3-flash:cloud\"]\n\n[release]\nquiet_minutes = 60\n\n[watch]\nminutes = 10\n\n[improve]\nmax_open = 3\ntrial_items = 10\n\n[frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n\n[[target]]\nrepo = \"masoudghanbarii/spiral\"\ndefault_branch = \"master\"\nrelease = \"tag\"\ncd = false\n";
const INVARIANTS_TOML: &str = "schema = 1\n\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\nimprove_max_open = 5\n\n[frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n";
const RUN_STARTED: &str = r#"{"ts":"2026-12-10T08:00:00+00:00","kind":"run_started","run_id":8,"repo":"masoudghanbarii/spiral","issue":15,"event":"issues","action":"labeled"}"#;

#[test]
fn ingest_stamps_the_real_factory_version_on_its_spans() {
    // A fake checkout: factory/ at the root, the daemon log inside.
    let checkout = temp_dir("checkout");
    let daemon = checkout.join("daemon");
    fs::create_dir_all(daemon.join("logs")).expect("daemon logs dir");
    fs::create_dir_all(checkout.join("factory")).expect("factory dir");
    fs::write(checkout.join("factory/factory.toml"), FACTORY_TOML).expect("factory.toml");
    fs::write(checkout.join("factory/invariants.toml"), INVARIANTS_TOML).expect("invariants.toml");
    fs::write(
        daemon.join("logs").join("daemon.jsonl"),
        format!("{RUN_STARTED}\n"),
    )
    .expect("log");

    let home = temp_dir("home");
    let output = Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["ingest", "--daemon-dir", daemon.to_str().unwrap()])
        .current_dir(&checkout) // the factory the command runs in
        .env("SPIRAL_HOME", &home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs");
    assert_eq!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "no warning when the factory loads: {stderr}"
    );

    // Every span in the trace store carries the factory version of that
    // checkout - the same the loader computes for it.
    let (factory, _, version) = load_factory(&checkout).expect("the fake checkout loads");
    assert_eq!(factory.trusted_authors, vec!["masoudghanbarii"]);
    let trace = home
        .join("traces")
        .join("masoudghanbarii__spiral")
        .join("15.jsonl");
    let text = fs::read_to_string(&trace).expect("the span was written");
    let lines: Vec<&str> = text.lines().collect();
    assert!(!lines.is_empty());
    for line in lines {
        let span: Value = serde_json::from_str(line).expect("a span line");
        assert_eq!(
            span.get("factory").and_then(Value::as_str),
            Some(version.as_str()),
            "span carries the factory version: {span}"
        );
    }

    // Without a loadable factory, the same pass stamps "unversioned" and
    // warns on stderr (the pass itself still succeeds).
    let bare = temp_dir("bare");
    let bare_daemon = bare.join("daemon");
    fs::create_dir_all(bare_daemon.join("logs")).expect("bare logs dir");
    fs::write(
        bare_daemon.join("logs").join("daemon.jsonl"),
        format!("{RUN_STARTED}\n"),
    )
    .expect("log");
    let home_bare = temp_dir("home-bare");
    let output = Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["ingest", "--daemon-dir", bare_daemon.to_str().unwrap()])
        .current_dir(&bare) // no factory/ here
        .env("SPIRAL_HOME", &home_bare)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unversioned"),
        "the fallback is announced: {stderr}"
    );
    let trace = home_bare
        .join("traces")
        .join("masoudghanbarii__spiral")
        .join("15.jsonl");
    let text = fs::read_to_string(&trace).expect("the span was written");
    for line in text.lines() {
        let span: Value = serde_json::from_str(line).expect("a span line");
        assert_eq!(
            span.get("factory").and_then(Value::as_str),
            Some("unversioned"),
            "stamped unversioned: {span}"
        );
    }

    fs::remove_dir_all(&checkout).ok();
    fs::remove_dir_all(&home).ok();
    fs::remove_dir_all(&bare).ok();
    fs::remove_dir_all(&home_bare).ok();
}

// ------------------------------------------------------- the owner (issue #126)

/// Run `spiral <verb> <args>` with `SPIRAL_HOME`/`HOME` pinned to
/// `home` - the verbs that read the account directory.
fn spiral_with(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(args)
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .output()
        .expect("spiral binary runs")
}

/// A fixture root with `factory.toml` + `invariants.toml`, the target
/// carrying `owner = <owner>` when given.
fn owner_fixture_root(label: &str, owner: Option<&str>) -> PathBuf {
    let root = temp_dir(label);
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir).expect("factory dir");
    let mut factory = FACTORY_TOML.to_string();
    if let Some(owner) = owner {
        factory = factory.replace("cd = false", &format!("cd = false\nowner = \"{owner}\""));
    }
    fs::write(factory_dir.join("factory.toml"), factory).expect("factory.toml");
    fs::write(factory_dir.join("invariants.toml"), INVARIANTS_TOML).expect("invariants.toml");
    root
}

#[test]
fn the_committed_factory_never_touches_the_account_directory() {
    // The committed definition names no owner: the check passes with
    // the home's directory absent - CI-safe on a runner with no
    // accounts (issue #126). `run_check` inherits the test's
    // environment; the empty default home is exactly the case.
    let root = repo_root();
    let (code, report) = report_of(&run_check(&["--root", root.to_str().expect("utf-8 root")]));
    assert_eq!(code, 0);
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));

    // And the committed definition itself carries no owner line, the
    // property the CI-safety rests on.
    let committed = fs::read_to_string(root.join("factory/factory.toml")).expect("committed file");
    assert!(
        !committed.contains("\nowner ="),
        "the shipped factory declares no owner: {committed}"
    );
}

#[test]
fn a_factory_whose_owner_resolves_passes_the_check() {
    let home = temp_dir("owner-ok-home");
    let root = owner_fixture_root("owner-ok", Some("who@example.com"));
    let home_str = home.to_str().expect("utf-8 home");
    let root_str = root.to_str().expect("utf-8 root");

    // Seed the directory with the CLI verb itself: the operator's path.
    let added = spiral_with(
        std::path::Path::new(home_str),
        &["owner", "add", "who@example.com", "--id", "42"],
    );
    assert_eq!(added.status.code(), Some(0), "{added:?}");

    let (code, report) = report_of(&spiral_with(
        std::path::Path::new(home_str),
        &["factory", "check", "--root", root_str],
    ));
    assert_eq!(code, 0, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

#[test]
fn an_unresolved_owner_fails_the_check_by_target_name() {
    // No directory at all: known-but-absent - one error per target,
    // named `owner directory: target "repo" owner: …` and pointing at
    // the fix (issue #126).
    let home = temp_dir("owner-missing-home");
    let root = owner_fixture_root("owner-missing", Some("who@example.com"));
    let home_str = home.to_str().expect("utf-8 home");
    let root_str = root.to_str().expect("utf-8 root");
    let (code, report) = report_of(&spiral_with(
        std::path::Path::new(home_str),
        &["factory", "check", "--root", root_str],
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
    let all = errors.join("\n");
    assert!(
        all.contains(
            "owner directory: target \"masoudghanbarii/spiral\" owner: \
             no account carries the email",
        ),
        "{all}"
    );
    assert!(all.contains("spiral owner add"), "the fix is named: {all}");

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

#[test]
fn an_opaque_id_owner_is_refused_by_the_pure_validate_alone() {
    // The shape failure needs no directory: the load's validate names
    // the opaque-id pitfall and the check still fails closed (issue
    // #126).
    let home = temp_dir("owner-opaque-home");
    let root = owner_fixture_root("owner-opaque", Some("424242"));
    let home_str = home.to_str().expect("utf-8 home");
    let root_str = root.to_str().expect("utf-8 root");
    let (code, report) = report_of(&spiral_with(
        std::path::Path::new(home_str),
        &["factory", "check", "--root", root_str],
    ));
    assert_eq!(code, 2, "{report}");
    let errors: Vec<&str> = report
        .get("errors")
        .and_then(Value::as_array)
        .expect("an errors array")
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
        .expect("strings");
    let all = errors.join("\n");
    assert!(
        all.contains("is an internal account id, not an email address"),
        "{all}"
    );
    assert!(all.contains("use an email address"), "{all}");
    assert!(all.contains("opaque ids are not portable"), "{all}");

    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(&home).ok();
}

#[test]
fn the_export_round_trips_through_the_real_parser() {
    let root = owner_fixture_root("export", Some("owner@example.com"));
    let root_str = root.to_str().expect("utf-8 root");
    let output = run_check_exit(&["factory", "export", "--root", root_str]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let body = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(body.contains("owner = \"owner@example.com\""), "{body}");

    // `parse(export(parse(text)))` equals the first parse: the loaded
    // definition and the reparsed export are `PartialEq`-equal.
    let loaded = load_factory(&root).expect("loads").0;
    let reparsed =
        spiral_core::factory::Factory::parse(&body).expect("the export parses as factory.toml");
    assert_eq!(reparsed, loaded, "the round-trip is lossless");

    fs::remove_dir_all(&root).ok();
}

#[test]
fn the_export_of_a_missing_definition_is_one_json_error_line() {
    let root = temp_dir("export-missing");
    fs::create_dir_all(&root).expect("empty dir");
    let root_str = root.to_str().expect("utf-8 root");
    let (code, report) = report_of(&run_check_exit(&["factory", "export", "--root", root_str]));
    assert_eq!(code, 2);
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
}

// ---------------------------------------------------- issue #185: the
// simplified definition - agent defaults, duration timeouts, explicit
// run contexts, the legacy renames and the credentials refusal.

/// The committed definition (no legacy keys, no agent block) checks with
/// exactly the two JSON keys it always had - the `hints` key is a
/// pure addition that appears only when the loader has something to
/// migrate.
#[test]
fn the_committed_definition_check_names_exactly_the_two_keys() {
    let root = repo_root();
    let Some(root_str) = root.to_str() else {
        panic!("utf-8 root")
    };
    let (code, report) = report_of(&run_check(&["--root", root_str]));
    assert_eq!(code, 0);
    let Some(object) = report.as_object() else {
        panic!("a JSON object: {report}")
    };
    let keys: Vec<String> = object.keys().cloned().collect();
    assert_eq!(keys, vec!["ok", "version"], "{report}");
}

/// A fixture root built on the inline minimal definition (no
/// quality budget - the committed one measures the real checkout,
/// which a temp root cannot satisfy) with `extra` at the root level
/// (before the first table header) and `trailing` appended after the
/// last table, where an `[agent]` block belongs.
fn legacy_fixture_root(label: &str, extra: &str, trailing: &str) -> PathBuf {
    let root = temp_dir(label);
    let factory_dir = root.join("factory");
    let Ok(()) = fs::create_dir_all(&factory_dir) else {
        panic!("factory dir")
    };
    let mut factory = FACTORY_TOML.to_string();
    if !extra.is_empty() {
        factory = factory.replacen("schema = 1", &format!("schema = 1\n{extra}"), 1);
    }
    if !trailing.is_empty() {
        factory = format!("{factory}{trailing}");
    }
    let Ok(()) = fs::write(factory_dir.join("factory.toml"), &factory) else {
        panic!("factory.toml")
    };
    let Ok(()) = fs::write(factory_dir.join("invariants.toml"), INVARIANTS_TOML) else {
        panic!("invariants.toml")
    };
    root
}

#[test]
fn a_legacy_definition_imports_with_hints_on_the_check() {
    let root = legacy_fixture_root(
        "legacy-hints",
        "timeout_seconds = 5400\ntask_target = \"worktree\"",
        "",
    );
    let Some(root_str) = root.to_str() else {
        panic!("utf-8 root")
    };
    let (code, report) = report_of(&run_check(&["--root", root_str]));
    assert_eq!(code, 0, "{report}");
    assert_eq!(report.get("ok").and_then(Value::as_bool), Some(true));
    let hints: Vec<String> = report
        .get("hints")
        .and_then(Value::as_array)
        .map(|hints| {
            hints
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(hints.len(), 2, "{report}");
    assert!(hints[0].contains("[agent] timeout"), "{hints:?}");
    assert!(hints[1].contains("[agent] run_context"), "{hints:?}");
    // The renamed values compiled into the modern spelling: the export
    // carries the duration, never the legacy key.
    let output = run_check_exit(&["factory", "export", "--root", root_str]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let body = String::from_utf8_lossy(&output.stdout);
    assert!(body.contains("timeout = \"90m\""), "{body}");
    assert!(body.contains("run_context = \"worktree\""), "{body}");
    assert!(!body.contains("timeout_seconds"), "{body}");
    assert!(!body.contains("task_target"), "{body}");
    fs::remove_dir_all(&root).ok();
}

/// The removed parallelism cap refuses the check with the named
/// replacement, never the generic unknown-field error.
#[test]
fn the_removed_parallelism_field_refuses_the_check_naming_its_replacement() {
    let root = legacy_fixture_root("removed-field", "max_parallelism = 4", "");
    let Some(root_str) = root.to_str() else {
        panic!("utf-8 root")
    };
    let (code, report) = report_of(&run_check(&["--root", root_str]));
    assert_eq!(code, 2, "{report}");
    let all = report
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    assert!(all.contains("`max_parallelism`"), "{all}");
    assert!(all.contains("max_simultaneous_runs"), "{all}");
    assert!(!all.contains("unknown field"), "{all}");
    fs::remove_dir_all(&root).ok();
}

/// The definition-level timeout next to the agent's own is a load
/// error: the loader refuses to guess which one feeds the budget.
#[test]
fn the_conflicting_timeouts_refuse_the_load() {
    let root = legacy_fixture_root(
        "conflicting-timeouts",
        "timeout_seconds = 5400",
        "\n[agent]\ntimeout = \"30m\"\n",
    );
    let Some(root_str) = root.to_str() else {
        panic!("utf-8 root")
    };
    let (code, report) = report_of(&run_check(&["--root", root_str]));
    assert_eq!(code, 2, "{report}");
    let all = report
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    assert!(all.contains("refuses to guess"), "{all}");
    fs::remove_dir_all(&root).ok();
}

/// The credentials in a definition are omitted on import - the check
/// stays green, the export carries none of the material, and the
/// stderr names the omission (the stdout stays pure TOML).
#[test]
fn the_credential_keys_in_a_definition_are_omitted_and_never_exported() {
    let root = legacy_fixture_root(
        "credentials",
        "",
        "\n[agent]\napi_key = \"sk-super-secret\"\n",
    );
    let Some(root_str) = root.to_str() else {
        panic!("utf-8 root")
    };
    let (code, report) = report_of(&run_check(&["--root", root_str]));
    assert_eq!(code, 0, "{report}");
    let hints: Vec<String> = report
        .get("hints")
        .and_then(Value::as_array)
        .map(|hints| {
            hints
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    assert!(
        hints.iter().any(|hint| hint.contains("`api_key`")),
        "{hints:?}"
    );
    let output = run_check_exit(&["factory", "export", "--root", root_str]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let body = String::from_utf8_lossy(&output.stdout);
    assert!(!body.contains("sk-super-secret"), "{body}");
    assert!(!body.contains("api_key"), "{body}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("`api_key`"), "{stderr}");
    fs::remove_dir_all(&root).ok();
}

/// The duration grammar's distinct refusals, at the definition level:
/// a fractional, a negative and an overflow timeout each reject the
/// load with their own message.
#[test]
fn the_duration_timeouts_refuse_their_own_failures() {
    for (text, message) in [
        ("timeout_seconds = \"1.5s\"", "is fractional"),
        ("timeout_seconds = \"-5s\"", "is negative"),
        ("timeout_seconds = \"999999999999999999h\"", "overflows"),
    ] {
        let root = legacy_fixture_root("duration-errors", text, "");
        let Some(root_str) = root.to_str() else {
            panic!("utf-8 root")
        };
        let (code, report) = report_of(&run_check(&["--root", root_str]));
        assert_eq!(code, 2, "{text}: {report}");
        let all = report
            .get("errors")
            .and_then(Value::as_array)
            .map(|errors| {
                errors
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        assert!(all.contains(message), "{text}: {all}");
        fs::remove_dir_all(&root).ok();
    }
}
