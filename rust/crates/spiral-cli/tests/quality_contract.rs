//! `spiral verify quality` end-to-end (issue #116): the real binary
//! drives capture / check / propose against a fixture checkout, and
//! `spiral factory check` enforces the captured budget - the CI gate.
//! One consistent measurement method serves capture and check
//! ([`spiral_cli::quality::measure`]), so locally-captured baselines and
//! CI enforcement compare like against like; the pure half is
//! `spiral-core/tests/quality_tests.rs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use spiral_cli::quality::{count_metric, measure};
use spiral_core::quality::Measurement;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; each test cleans its own dirs up.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-quality-cli-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The checkout fixture: the proven factory pair of `intake_tests.rs`,
/// the quality section appended when given (valid TOML wherever it
/// falls, `[[target]]` last on the tail).
const FACTORY_HEAD: &str = r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]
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
"#;

const FACTORY_TAIL: &str = r#"[release]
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

/// The fixture code: one of every counter pattern except `#[expect(`
/// and `unimplemented!(` - lint 1, panicking 3, unsafe 2, todo 1.
const FIXTURE_RS: &str = r#"fn main() {
    #[allow(dead_code)]
    let one = Some(1).unwrap();
    let two = vec![1, 2];
    let _ = two.first().unwrap();
    let _ = two.first().expect("m");
    unsafe { println!("x"); }
    unsafe fn raw() {}
    todo!("later");
}
"#;

/// The measured values of [`FIXTURE_RS`], the reference baseline, in the
/// alphabetical order `measure` reports.
fn fixture_measurements() -> Vec<Measurement> {
    [
        ("lint_suppressions", 1),
        ("panicking_calls", 3),
        ("todo_marks", 1),
        ("unsafe_blocks", 2),
    ]
    .into_iter()
    .map(|(name, value)| Measurement {
        name: name.to_string(),
        value,
    })
    .collect()
}

/// A checkout under `root`: `factory/` (the proven pair, the quality
/// section appended when given) and the fixture `.rs` in the scope.
fn write_checkout(root: &Path, quality_section: Option<&str>) {
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir).expect("the factory dir creates");
    let mut factory = format!("{FACTORY_HEAD}\n{FACTORY_TAIL}");
    if let Some(section) = quality_section {
        factory.push_str(section);
    }
    fs::write(factory_dir.join("factory.toml"), factory).expect("factory.toml writes");
    fs::write(factory_dir.join("invariants.toml"), INVARIANTS_TOML).expect("invariants writes");
    write_source(root, FIXTURE_RS);
}

/// One `.rs` file under the default scope (`rust/crates/fixture/src/`).
fn write_source(root: &Path, text: &str) {
    let src = root.join("rust/crates/fixture/src");
    fs::create_dir_all(&src).expect("the scope dir creates");
    fs::write(src.join("lib.rs"), text).expect("the fixture writes");
}

/// A `[quality_budget]` section with every limit at `limit`.
fn flat_budget_section(limit: u64) -> String {
    let mut section = String::from("[quality_budget]\n");
    for name in [
        "lint_suppressions",
        "panicking_calls",
        "unsafe_blocks",
        "todo_marks",
    ] {
        section.push_str(&format!(
            "[[quality_budget.metrics]]\nname = \"{name}\"\nlimit = {limit}\n"
        ));
    }
    section
}

/// The spiral binary. `home` pins `$SPIRAL_HOME` so a capture's span
/// writes land in a disposable store; `None` leaves the process env
/// alone (check / propose never write spans).
fn spiral(args: &[&str], home: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_spiral"));
    command.args(args);
    if let Some(home) = home {
        command.env("SPIRAL_HOME", home);
    }
    command.output().expect("spiral binary runs")
}

/// The exit code and the one stdout JSON line.
fn json_of(output: &Output) -> (i32, serde_json::Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one JSON line expected, got {stdout:?}");
    let report: serde_json::Value = serde_json::from_str(lines[0]).expect("the line is JSON");
    (output.status.code().unwrap_or(-1), report)
}

/// The limit one metric budgets in factory.toml text (`None` unbudgeted).
fn limit_of(text: &str, name: &str) -> Option<u64> {
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if line.trim() == format!("name = \"{name}\"") {
            let limit = lines.next()?;
            return limit
                .trim()
                .strip_prefix("limit = ")?
                .trim()
                .parse::<u64>()
                .ok();
        }
    }
    None
}

// ---------------------------------------------------------------- counters

#[test]
fn the_counters_count_their_patterns_exactly() {
    // Each count is an exact text count: partial words do not match, the
    // two/three patterns per metric add, an unknown metric is None.
    assert_eq!(count_metric("lint_suppressions", FIXTURE_RS), Some(1));
    assert_eq!(count_metric("panicking_calls", FIXTURE_RS), Some(3));
    assert_eq!(count_metric("unsafe_blocks", FIXTURE_RS), Some(2));
    assert_eq!(count_metric("todo_marks", FIXTURE_RS), Some(1));
    assert_eq!(count_metric("not_a_metric", FIXTURE_RS), None);
    assert_eq!(count_metric("lint_suppressions", ""), Some(0));
    assert_eq!(count_metric("lint_suppressions", "#[expect( o )]"), Some(1));
    assert_eq!(count_metric("panicking_calls", "x.unwrap_or(1)"), Some(0));
}

#[test]
fn the_measurement_is_consistent_across_runs_and_junk() {
    let root = temp_dir("measure");
    write_checkout(&root, None);
    let first = measure(&root, None).expect("the scope is measured");
    let second = measure(&root, None).expect("the scope is measured");
    assert_eq!(first, second, "the same tree measures the same twice");
    assert_eq!(first, fixture_measurements(), "{first:?}");

    // The walk skips non-.rs files and `target` directories (build
    // cache, never source): junk carrying counter patterns is ignored.
    fs::create_dir_all(root.join("rust/crates/fixture/target/debug"))
        .expect("the target dir creates");
    fs::write(
        root.join("rust/crates/fixture/target/debug/junk.rs"),
        "let x = o.unwrap();\n#[allow(x)]\n",
    )
    .expect("the junk writes");
    fs::write(root.join("rust/crates/fixture/src/notes.md"), "todo!(").expect("the note writes");
    assert_eq!(
        measure(&root, None).expect("the scope is measured"),
        fixture_measurements()
    );

    // An empty scope is a measurement error, never a silent zero.
    let empty = temp_dir("measure-empty");
    fs::create_dir_all(empty.join("rust/crates")).expect("the empty scope creates");
    assert!(measure(&empty, None).is_err());
}

// ----------------------------------------------------------------- capture

#[test]
fn the_capture_lowes_the_stale_baseline_without_ceremony() {
    let root = temp_dir("capture-lower");
    let home = temp_dir("capture-lower-home");
    write_checkout(&root, Some(&flat_budget_section(9)));
    let output = spiral(
        &[
            "verify",
            "quality",
            "capture",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        Some(&home),
    );
    let (code, report) = json_of(&output);
    assert_eq!(
        code,
        0,
        "stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(report["ok"], serde_json::json!(true));
    assert_eq!(report["action"], serde_json::json!("captured"));
    assert_eq!(report["logged_raises"], serde_json::json!(0));

    // The baseline is the measured values; the old loose section is
    // replaced wholesale, exactly one section left in the file.
    let text = fs::read_to_string(root.join("factory/factory.toml")).expect("the file reads");
    assert_eq!(limit_of(&text, "lint_suppressions"), Some(1), "{text}");
    assert_eq!(limit_of(&text, "panicking_calls"), Some(3), "{text}");
    assert_eq!(limit_of(&text, "unsafe_blocks"), Some(2), "{text}");
    assert_eq!(limit_of(&text, "todo_marks"), Some(1), "{text}");
    assert_eq!(text.matches("[quality_budget]").count(), 1, "{text}");

    // A second capture at the same values is a keep: still one section.
    let output = spiral(
        &[
            "verify",
            "quality",
            "capture",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        Some(&home),
    );
    let (code, keep) = json_of(&output);
    assert_eq!(
        code,
        0,
        "stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(keep["action"], serde_json::json!("captured"));
    let kept = fs::read_to_string(root.join("factory/factory.toml")).expect("the file reads");
    assert_eq!(limit_of(&kept, "lint_suppressions"), Some(1));
    assert_eq!(kept.matches("[quality_budget]").count(), 1, "{kept}");
}

#[test]
fn the_capture_routes_writes_through_the_guarded_store_save(
) -> Result<(), Box<dyn std::error::Error>> {
    // Issue #5987: `quality capture` is a writer of `factory/factory.toml`
    // and must go through `save_factory_file` — never overwriting a store
    // that fails to load, and leaving corrupt or zero-byte bytes untouched.
    for corrupt_bytes in [
        &b""[..],
        &b"schema = [broken\n"[..],
        &b"\xff\xfe\x00not utf8"[..],
    ] {
        let root = temp_dir("capture-guarded");
        let home = temp_dir("capture-guarded-home");
        write_checkout(&root, Some(&flat_budget_section(9)));
        let target = root.join("factory/factory.toml");
        fs::write(&target, corrupt_bytes)?;

        let output = spiral(
            &[
                "verify",
                "quality",
                "capture",
                "--root",
                root.to_str().ok_or("utf-8 root")?,
            ],
            Some(&home),
        );
        assert_ne!(
            output.status.code(),
            Some(0),
            "corrupt store refuses capture"
        );
        assert_eq!(fs::read(&target)?, corrupt_bytes, "byte-identical");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&home);
    }
    Ok(())
}

#[test]
fn the_capture_declines_a_raise_without_the_override() {
    let root = temp_dir("capture-raise");
    let home = temp_dir("capture-raise-home");
    // Every fixture count sits above a zero limit: a raise without the
    // override is declined, the file stays untouched, and the declines
    // explain the override on stderr.
    write_checkout(&root, Some(&flat_budget_section(0)));
    let before = fs::read_to_string(root.join("factory/factory.toml")).expect("the file reads");
    let output = spiral(
        &[
            "verify",
            "quality",
            "capture",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        Some(&home),
    );
    assert_eq!(output.status.code(), Some(2), "declined");
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "no JSON on a decline"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("would rise from 0 to 3"), "{stderr}");
    assert!(stderr.contains("--allow-raise"), "{stderr}");
    assert_eq!(
        fs::read_to_string(root.join("factory/factory.toml")).expect("the file reads"),
        before,
        "the declined capture changes nothing"
    );
}

#[test]
fn the_capture_takes_a_raise_with_the_override_and_logs_a_span() {
    let root = temp_dir("capture-override");
    let home = temp_dir("capture-override-home");
    write_checkout(&root, Some(&flat_budget_section(0)));
    let output = spiral(
        &[
            "verify",
            "quality",
            "capture",
            "--allow-raise",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        Some(&home),
    );
    let (code, report) = json_of(&output);
    assert_eq!(
        code,
        0,
        "stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        report["logged_raises"],
        serde_json::json!(4),
        "every metric raised"
    );

    let text = fs::read_to_string(root.join("factory/factory.toml")).expect("the file reads");
    assert_eq!(limit_of(&text, "panicking_calls"), Some(3), "{text}");

    // The override is auditable: one quality_budget_raised span per
    // raised metric in the pinned store's fleet file, old and new.
    let traces = home.join("traces/_fleet");
    let mut logged = 0;
    for entry in fs::read_dir(&traces).expect("the fleet dir exists") {
        let body = fs::read_to_string(entry.expect("the entry reads").path())
            .expect("the fleet file reads");
        logged += body.matches("\"quality_budget_raised\"").count();
        assert!(body.contains("\"old\":0"), "{body}");
        assert!(body.contains("panicking_calls"), "{body}");
    }
    assert_eq!(logged, 4, "one span per raised metric");
}

// ------------------------------------------------------------------- check

#[test]
fn the_check_passes_the_baseline_and_fails_a_regression() {
    let root = temp_dir("check");
    let home = temp_dir("check-home");
    write_checkout(&root, None);

    // Capture first: the baseline is the fixture's own measurement.
    let output = spiral(
        &[
            "verify",
            "quality",
            "capture",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        Some(&home),
    );
    let (code, captured) = json_of(&output);
    assert_eq!(code, 0, "{captured}");

    // At the baseline: one JSON report, `ok`, every metric passing with
    // a zero delta, and nothing to propose (the baseline is tight).
    let (code, report) = json_of(&spiral(
        &[
            "verify",
            "quality",
            "check",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        Some(&home),
    ));
    assert_eq!(code, 0);
    assert_eq!(report["ok"], serde_json::json!(true));
    assert!(report["version"].is_string(), "{report}");
    let metrics = report["metrics"].as_array().expect("the metrics list");
    assert_eq!(metrics.len(), 4);
    assert!(metrics.iter().all(|m| m["pass"] == serde_json::json!(true)));
    assert!(report["refresh_proposals"]
        .as_array()
        .expect("proposals")
        .is_empty());

    // A regression: one more panicking call breaks exactly that metric -
    // exit 1, `ok` false, the value, the budget and the delta +1.
    write_source(
        &root,
        &format!("{FIXTURE_RS}    let _ = Some(9).unwrap();\n"),
    );
    let (code, regressed) = json_of(&spiral(
        &[
            "verify",
            "quality",
            "check",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        Some(&home),
    ));
    assert_eq!(code, 1);
    assert_eq!(regressed["ok"], serde_json::json!(false));
    let panicking = regressed["metrics"]
        .as_array()
        .expect("the metrics list")
        .iter()
        .find(|m| m["name"] == serde_json::json!("panicking_calls"))
        .expect("the metric is reported");
    assert_eq!(panicking["pass"], serde_json::json!(false));
    assert_eq!(panicking["value"], serde_json::json!(4));
    assert_eq!(panicking["limit"], serde_json::json!(3));
    assert_eq!(panicking["delta"], serde_json::json!(1));

    // The regression is also a proposal: strip the marks below the fresh
    // baseline's limits and the drift guard names every lowering - here
    // the whole fixture reduced to one panicking call.
    write_source(&root, "fn main() {\n    let one = Some(1).unwrap();\n}\n");
    let (code, improved) = json_of(&spiral(
        &[
            "verify",
            "quality",
            "check",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        Some(&home),
    ));
    assert_eq!(code, 0);
    assert_eq!(improved["ok"], serde_json::json!(true));
    let proposals = improved["refresh_proposals"].as_array().expect("proposals");
    assert_eq!(
        proposals.len(),
        4,
        "every limit sits above the marks: {improved}"
    );
    assert_eq!(
        proposals
            .iter()
            .find(|p| p["name"] == serde_json::json!("panicking_calls"))
            .expect("the metric is proposed")["proposed_limit"],
        serde_json::json!(1)
    );
}

#[test]
fn the_check_without_a_budget_is_a_skipped_pass() {
    let root = temp_dir("check-skip");
    write_checkout(&root, None);
    let (code, report) = json_of(&spiral(
        &[
            "verify",
            "quality",
            "check",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        None,
    ));
    assert_eq!(code, 0);
    assert_eq!(report["ok"], serde_json::json!(true));
    assert_eq!(
        report["skipped"],
        serde_json::json!("no quality budget configured")
    );
}

#[test]
fn the_check_on_a_missing_factory_is_an_error() {
    let root = temp_dir("check-nofactory");
    let output = spiral(
        &[
            "verify",
            "quality",
            "check",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot load"),
        "stderr names it: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ----------------------------------------------------------------- propose

#[test]
fn the_propose_suggests_the_lowering_and_the_section() {
    let root = temp_dir("propose");
    write_checkout(&root, Some(&flat_budget_section(10)));
    let (code, report) = json_of(&spiral(
        &[
            "verify",
            "quality",
            "propose",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        None,
    ));
    assert_eq!(code, 0, "advisory: always a pass");
    let proposals = report["proposals"].as_array().expect("the proposals list");
    assert_eq!(proposals.len(), 4, "{report}");
    for proposal in proposals {
        assert_eq!(proposal["limit"], serde_json::json!(10));
        assert!(proposal["proposed_limit"].as_u64().expect("a number") > 0);
        assert_eq!(proposal["measured"], proposal["proposed_limit"]);
    }
    let section = report["section"].as_str().expect("the section text");
    assert!(section.starts_with("[quality_budget]"), "{section}");
    assert_eq!(limit_of(section, "lint_suppressions"), Some(1), "{section}");
}

#[test]
fn the_propose_without_a_budget_is_a_skipped_pass() {
    let root = temp_dir("propose-skip");
    write_checkout(&root, None);
    let (code, report) = json_of(&spiral(
        &[
            "verify",
            "quality",
            "propose",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        None,
    ));
    assert_eq!(code, 0);
    assert_eq!(
        report["skipped"],
        serde_json::json!("no quality budget configured")
    );
}

// --------------------------------------------------- the CI factory check

#[test]
fn the_factory_check_enforces_the_budget() {
    let root = temp_dir("factory-check");
    let home = temp_dir("factory-check-home");
    write_checkout(&root, None);

    // The captured baseline: the factory step stays a pass (the same
    // `{"ok": true, "version"}` shape as a definition without a budget).
    let output = spiral(
        &[
            "verify",
            "quality",
            "capture",
            "--root",
            root.to_str().expect("utf-8"),
        ],
        Some(&home),
    );
    let (code, captured) = json_of(&output);
    assert_eq!(code, 0, "{captured}");
    let (code, passing) = json_of(&spiral(
        &["factory", "check", "--root", root.to_str().expect("utf-8")],
        Some(&home),
    ));
    assert_eq!(code, 0, "{passing}");
    assert_eq!(passing["ok"], serde_json::json!(true));

    // One regression in the scope: the factory step fails with the
    // quality-budget message among the errors (exit 2).
    write_source(
        &root,
        &format!("{FIXTURE_RS}    let _ = Some(9).unwrap();\n"),
    );
    let output = spiral(
        &["factory", "check", "--root", root.to_str().expect("utf-8")],
        Some(&home),
    );
    assert_eq!(output.status.code(), Some(2));
    let report: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim())
            .expect("the factory check still prints one JSON line");
    assert_eq!(report["ok"], serde_json::json!(false));
    let errors = report["errors"].as_array().expect("the errors list");
    assert!(
        errors.iter().any(|error| error
            .as_str()
            .expect("an error string")
            .contains("quality budget: panicking_calls is 4, above the budget 3")),
        "{errors:?}"
    );

    // Without a budget: the factory check is the old pass.
    let root = temp_dir("factory-check-no-budget");
    write_checkout(&root, None);
    let (code, plain) = json_of(&spiral(
        &["factory", "check", "--root", root.to_str().expect("utf-8")],
        Some(&home),
    ));
    assert_eq!(code, 0, "{plain}");
    assert_eq!(plain["ok"], serde_json::json!(true));
}

// ------------------------------------------------------------------- usage

#[test]
fn the_quality_edge_exits_two_on_usage_errors() {
    for args in [
        vec!["verify"],
        vec!["verify", "nonsense"],
        vec!["verify", "quality"],
        vec!["verify", "quality", "nonsense"],
        vec!["verify", "quality", "capture", "--root"],
    ] {
        let output = spiral(&args, None);
        assert!(String::from_utf8_lossy(&output.stderr).contains("usage"));
        assert_eq!(output.status.code(), Some(2), "{args:?} is a usage error");
    }
}
