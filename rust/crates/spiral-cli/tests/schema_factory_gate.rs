//! The factory check's file-shape gate (issue #3914): the raw
//! `factory.toml`/`invariants.toml` documents go through the shared
//! declarations in `spiral_core::schema`, a broken declared shape
//! reports with the field named (alongside the loader's verdict), and
//! the valid committed files keep the check's exit 0. Runs the real
//! binary; fixtures are inline strings.

use serde_json::Value;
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
        "spiral-schema-gate-{label}-{}-{id}",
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
        .map_err(|error| format!("spiral binary runs: {error}"))
        .unwrap_or_else(|report| panic!("{report}"))
}

fn report(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .next()
        .and_then(|line| serde_json::from_str(line).ok())
        .unwrap_or(Value::Null)
}

#[test]
fn a_shape_broken_document_reports_the_field_named_beside_the_loader() {
    let root = temp_dir("shape");
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir)
        .map_err(|error| format!("factory dir: {error}"))
        .unwrap_or_else(|report| panic!("{report}"));
    let factory_text = fs::read_to_string(repo_root().join("factory/factory.toml"))
        .map_err(|error| format!("the committed file: {error}"))
        .unwrap_or_else(|report| panic!("{report}"));

    // The shape break: the integer-typed `schema` key as a string. The
    // loader refuses it, and the gate adds its field-named line to the
    // same verdict. (The committed text's exit 0 stays covered by the
    // factory check's own contract test, which runs against the real
    // checkout and exercises the same gate.)
    let broken = factory_text.replacen("schema = 1", "schema = \"x\"", 1);
    assert_ne!(broken, factory_text, "the fixture edit must apply");
    fs::write(factory_dir.join("factory.toml"), broken)
        .map_err(|error| format!("factory.toml: {error}"))
        .unwrap_or_else(|report| panic!("{report}"));
    let verdict = report(&run_check(&["--root", root.to_str().unwrap_or("")]));
    assert!(
        !verdict["ok"].as_bool().unwrap_or(true),
        "the broken shape must fail: {verdict}"
    );
    let errors = verdict["errors"]
        .as_array()
        .map(|errors| errors.to_vec())
        .unwrap_or_default();
    let all: Vec<String> = errors
        .iter()
        .filter_map(|error| error.as_str().map(|text| text.to_string()))
        .collect();
    assert!(
        all.iter().any(
            |error| error.starts_with("factory.toml: schema,") && error.contains("an integer")
        ),
        "the gate's error names the field and the expectation: {all:?}"
    );
    fs::remove_dir_all(&root).ok();
}

#[test]
fn the_missing_files_leave_the_gate_quiet() {
    // The loader's own verdict covers a missing factory directory; the
    // shape gate adds nothing.
    let root = temp_dir("missing");
    fs::create_dir_all(&root)
        .map_err(|error| format!("empty dir: {error}"))
        .unwrap_or_else(|report| panic!("{report}"));
    let output = run_check(&["--root", root.to_str().unwrap_or("")]);
    assert_eq!(output.status.code(), Some(2), "no factory/ here");
    fs::remove_dir_all(&root).ok();
}
