//! `spiral run` end-to-end (ADR-0001 D5, issue #26): `--once` is exactly
//! one pass and exits 0, the pass line is one JSON object on stderr, and
//! an invalid factory exits 2. Runs the real binary with a temp factory
//! checkout and a temp store home; the store starts empty, so nothing
//! calls `gh` and no test touches the network (ADR-0001 D2).

use serde_json::Value;
use spiral_core::span::ts_key;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path, cleaned up between tests by the OS temp dir
/// conventions.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-run-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ))
}

/// A factory checkout under `dir`: `factory.toml` written as given (or
/// the valid default), `invariants.toml` always the valid pair partner.
/// verify is "off" so that even a surprise action can perform no effect
/// and no network call happens.
const FACTORY_TOML: &str = r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]            # off | shadow | on  (ADR-0001, D10)
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10

[improve]
max_open = 5
trial_items = 2

[frozen]
paths = ["scripts/ci.sh"]

[[target]]
repo = "masoudghanbarii/spiral"
default_branch = "master"
release = "tag"
cd = false
"#;

const INVARIANTS_TOML: &str = r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 90
runs_per_hour = 20
improve_max_open = 10

[frozen]
paths = ["scripts/ci.sh"]
"#;

/// Write `factory/` under `dir`: `factory.toml` as `factory` (a broken
/// fixture passes its own text), `invariants.toml` always valid.
fn make_factory_dir(dir: &Path, factory: Option<&str>) {
    fs::create_dir_all(dir.join("factory")).expect("factory dir");
    fs::write(
        dir.join("factory/factory.toml"),
        factory.unwrap_or(FACTORY_TOML),
    )
    .expect("factory.toml");
    fs::write(dir.join("factory/invariants.toml"), INVARIANTS_TOML).expect("invariants.toml");
}

/// Run `spiral run --once` in `workdir` with a fully isolated env: the
/// store home under the temp dir, and HOME pointed there too so the
/// daemon-home fallback and the default `~/.spiral` resolve nowhere.
fn run_once(workdir: &Path) -> Output {
    let home = temp_dir("home");
    fs::create_dir_all(&home).expect("home");
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["run", "--once"])
        .current_dir(workdir)
        .env("SPIRAL_HOME", &home)
        .env("HOME", &home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

/// The last JSON object line of stderr (the pass line; a warning line may
/// sit before it, so read from the end).
fn pass_line(output: &Output) -> Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr.lines().next_back().expect("stderr is not empty");
    serde_json::from_str(line).expect("the pass line is a JSON object")
}

#[test]
fn run_once_is_one_pass_and_exits_zero() {
    let workdir = temp_dir("checkout");
    make_factory_dir(&workdir, None);
    let output = run_once(&workdir);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // One pass is one report line, printed to stderr; stdout stays free.
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "the pass line goes to stderr, not stdout"
    );
    let report = pass_line(&output);
    assert_eq!(
        report.as_object().map(|map| map.len()),
        Some(6),
        "the pass line has exactly ts, items, actions, done, shadow, failed"
    );
    assert_eq!(report["items"], 0);
    assert_eq!(report["actions"], 0);
    assert_eq!(report["done"], 0);
    assert_eq!(report["shadow"], 0);
    assert_eq!(report["failed"], 0);
    let ts = report["ts"].as_str().expect("ts is a string");
    assert!(ts_key(ts).is_some(), "{ts:?} is an RFC 3339 UTC timestamp");
}

#[test]
fn run_once_with_an_invalid_factory_exits_two() {
    let workdir = temp_dir("broken");
    make_factory_dir(
        &workdir,
        Some("schema = 1\ntrusted_authors = []\nno-such-key = true\n"),
    );
    let output = run_once(&workdir);
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The problems are printed, and no pass line follows: no line of
    // stderr parses to the pass report (an object with `items`).
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("spiral run:"),
        "the error is named: {stderr:?}"
    );
    for line in stderr.lines() {
        if let Ok(parsed) = serde_json::from_str::<Value>(line) {
            assert!(
                parsed.get("items").is_none(),
                "no pass line after exit 2: {line:?}"
            );
        }
    }
}
