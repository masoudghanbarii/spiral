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
    std::env::temp_dir().join(format!(
        "spiral-factory-cli-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ))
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
    // below the checkout, where `factory/` does not exist — the command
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
    // checkout — the same the loader computes for it.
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
