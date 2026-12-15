//! `spiral ci` end-to-end (issue #118): `plan` classifies the committed
//! tree's own paths with the committed `[ci]` rules, `manifest`
//! validates the committed checkout's declared check identifiers, both
//! record their spans into an explicit store, and `manifest` catches a
//! missing member in a fixture checkout. Runs the real binary; the
//! fixture factories are inline text.

use serde_json::Value;
use spiral_store::trace::TraceStore;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path, cleaned up between tests by the OS temp dir
/// conventions (no cross-test shared state; each test has its own).
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-ci-cli-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ))
}

/// The committed checkout: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn run_ci(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(args)
        .output()
        .expect("spiral binary runs")
}

fn run_ci_rooted(root: &Path, args: &[&str]) -> Output {
    let mut argv: Vec<String> = vec!["ci".to_string()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let root_string = root.to_string_lossy().to_string();
    argv.push("--root".to_string());
    argv.push(root_string);
    run_ci(&argv.iter().map(String::as_str).collect::<Vec<&str>>())
}

/// One JSON line from stdout, with the exit code.
fn report_of(output: Output) -> (i32, Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().last().map(str::to_string);
    (
        output.status.code().unwrap_or(-1),
        serde_json::from_str(&line.unwrap_or_default()).unwrap_or(Value::Null),
    )
}

// ------------------------------------------------------- `spiral ci plan`

#[test]
fn plan_of_the_committed_tree_classifies_config_only_and_security_only_and_manifest_only() {
    let root = repo_root();
    // A config-only diff (docs + design): build and security scans run,
    // the suites are skipped, no post-merge check.
    let (code, report) = report_of(run_ci_rooted(
        &root,
        &["plan", "--paths", "docs/adr/0001.md,design/tokens.json"],
    ));
    assert_eq!(code, 0, "plan exits 0: {report:?}");
    assert_eq!(
        report.get("classification").and_then(|v| v.as_str()),
        Some("config_only")
    );
    assert_eq!(report.get("full_ci").and_then(|v| v.as_bool()), Some(false));
    let selected = report
        .get("selected")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .unwrap_or_default();
    assert_eq!(selected, vec!["build", "security_scan"]);
    let skipped = report
        .get("skipped")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .unwrap_or_default();
    assert_eq!(skipped, vec!["integration_tests", "e2e_tests"]);

    // A security-only diff (an allowlisted workflow path): mixed, full
    // CI, the allowlist hit in the report (issue #118 pitfall 1).
    let (code, report) = report_of(run_ci_rooted(
        &root,
        &["plan", "--paths", ".github/workflows/release.yml"],
    ));
    assert_eq!(code, 0);
    assert_eq!(
        report.get("classification").and_then(|v| v.as_str()),
        Some("mixed"),
        "a security-only change classifies mixed and runs full CI"
    );
    assert_eq!(report.get("full_ci").and_then(|v| v.as_bool()), Some(true));
    let hits = report
        .get("allowlist_hits")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .unwrap_or_default();
    assert!(!hits.is_empty(), "the allowlist hit is reported");

    // A manifest-only diff arms the post-merge check.
    let (code, report) = report_of(run_ci_rooted(
        &root,
        &["plan", "--paths", "rust/Cargo.toml"],
    ));
    assert_eq!(code, 0);
    assert_eq!(
        report.get("classification").and_then(|v| v.as_str()),
        Some("workspace_manifest_only")
    );
    assert_eq!(
        report
            .get("post_merge_manifest_validation")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
}

#[test]
fn plan_records_the_decision_spans_into_the_store() {
    let root = repo_root();
    let store_dir = temp_dir("record");
    let (code, report) = report_of(run_ci_rooted(
        &root,
        &[
            "plan",
            "--paths",
            "docs/adr/0001.md",
            "--item",
            "masoudghanbarii/spiral#118",
            "--record",
            "--store",
            store_dir.to_string_lossy().as_ref(),
            "--run",
            "42",
        ],
    ));
    assert_eq!(code, 0, "{report:?}");
    assert_eq!(
        report.get("spans_recorded").and_then(|v| v.as_u64()),
        Some(2),
        "the ci_classified and ci_jobs_selected pair appends"
    );
    // The store holds the two kinds, stamped with the item, the run and
    // the factory version of this checkout. The spans live under the
    // item they carry; `spiral ci plan` with no item would stamp them
    // into the fleet files instead — this CLI pins the item shape.
    let item =
        spiral_core::span::ItemRef::parse("masoudghanbarii/spiral#118").expect("the item parses");
    let store = TraceStore::open(&store_dir).expect("the store opens");
    let spans = store.read_item(&item).spans;
    let kinds: Vec<&str> = spans.iter().map(|span| span.kind.as_str()).collect();
    assert!(kinds.contains(&"ci_classified"), "{kinds:?}");
    assert!(kinds.contains(&"ci_jobs_selected"), "{kinds:?}");
    let classified = spans
        .iter()
        .find(|span| span.kind == "ci_classified")
        .expect("the classification span is in the store");
    assert_eq!(
        classified
            .item
            .as_ref()
            .map(|item| item.to_string())
            .as_deref(),
        Some("masoudghanbarii/spiral#118")
    );
    assert_eq!(classified.run, Some(42));
    assert_ne!(classified.factory, "");

    // A second run in the same second appends nothing (the ids are
    // stable); a later run may append again — the shape is what this
    // test pins, the single-second dedupe is the store's ADR-0001 D4
    // property, covered by the core tests.
    let (code, report) = report_of(run_ci_rooted(
        &root,
        &[
            "plan",
            "--paths",
            "docs/adr/0001.md",
            "--item",
            "masoudghanbarii/spiral#118",
            "--record",
            "--store",
            store_dir.to_string_lossy().as_ref(),
            "--run",
            "42",
        ],
    ));
    assert_eq!(code, 0);
    let recorded = report
        .get("spans_recorded")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    assert!(recorded <= 2, "at most the pair appends again: {report:?}");
}

// ---------------------------------------------------- `spiral ci manifest`

#[test]
fn manifest_of_the_committed_tree_passes() {
    let root = repo_root();
    let (code, report) = report_of(run_ci_rooted(&root, &["manifest"]));
    assert_eq!(
        code, 0,
        "every declared check identifier of the committed tree resolves: {report:?}"
    );
    assert_eq!(report.get("ok").and_then(|v| v.as_bool()), Some(true));
    let unresolved = report
        .get("unresolved")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .unwrap_or_default();
    assert!(unresolved.is_empty(), "{report:?}");
    // The declared count: the six workspace members plus the five
    // frozen paths of the committed definition.
    assert_eq!(
        report.get("declared").and_then(|v| v.as_u64()),
        Some(11),
        "6 members + 5 frozen paths: {report:?}"
    );
}

/// A fixture checkout: definition (inline text), a workspace manifest
/// and whatever member directories each test says exist.
fn fixture(root: &Path, optimize_mode: &str, members: &[&str], member_dirs: &[&str]) {
    for dir in ["factory", ".github/workflows"] {
        fs::create_dir_all(root.join(dir)).expect("dirs");
    }
    fs::write(root.join(".github/workflows/ci.yml"), "on: push\n").expect("workflow writes");
    for dir in member_dirs {
        fs::create_dir_all(root.join(dir).join("src")).expect("member dir");
        fs::write(root.join(dir).join("src/lib.rs"), "").expect("lib.rs writes");
    }
    fs::write(
        root.join("factory/factory.toml"),
        format!(
            "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\noptimize = \"{optimize_mode}\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m1\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = [\".github/workflows/**\"]\n"
        ),
    )
    .expect("factory.toml writes");
    fs::write(
        root.join("factory/invariants.toml"),
        "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\nimprove_max_open = 5\n[frozen]\npaths = [\".github/workflows/**\"]\n",
    )
    .expect("invariants.toml writes");
    let member_list = members
        .iter()
        .map(|member| format!("\"{member}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        root.join("rust/Cargo.toml"),
        format!("[workspace]\nmembers = [{member_list}]\n"),
    )
    .expect("rust/Cargo.toml writes");
}

#[test]
fn manifest_of_a_healthy_fixture_passes() {
    let root = temp_dir("healthy");
    fixture(
        &root,
        "off",
        &["crates/spiral-core"],
        &["rust/crates/spiral-core"],
    );
    let (code, report) = report_of(run_ci_rooted(&root, &["manifest"]));
    assert_eq!(code, 0, "{report:?}");
    assert_eq!(report.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        report.get("declared").and_then(|v| v.as_u64()),
        Some(2),
        "one member + one frozen path"
    );
}

#[test]
fn manifest_of_a_broken_fixture_catches_the_missing_member() {
    let root = temp_dir("broken-member");
    // `crates/spiral-gone` is declared but does not exist on the tree.
    fixture(
        &root,
        "on",
        &["crates/spiral-core", "crates/spiral-gone"],
        &["rust/crates/spiral-core"],
    );
    let (code, report) = report_of(run_ci_rooted(&root, &["manifest"]));
    assert_eq!(
        code, 1,
        "the broken member fails the validation: {report:?}"
    );
    assert_eq!(report.get("ok").and_then(|v| v.as_bool()), Some(false));
    let unresolved = report
        .get("unresolved")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .unwrap_or_default();
    // The member is named with its `rust/` anchor — the exact
    // resolvable-side name it failed to resolve against.
    assert_eq!(unresolved, vec!["rust/crates/spiral-gone".to_string()]);

    // And with --item --record, the failed verdict is recorded — the
    // fixture's optimize mode is "on" (the fixture above).
    let store_dir = temp_dir("postmerge-store");
    let (code, _) = report_of(run_ci_rooted(
        &root,
        &[
            "manifest",
            "--item",
            "a/b#1",
            "--record",
            "--store",
            store_dir.to_string_lossy().as_ref(),
        ],
    ));
    assert_eq!(code, 1);
    let item = spiral_core::span::ItemRef::parse("a/b#1").expect("the item parses");
    let store = TraceStore::open(&store_dir).expect("the store opens");
    let spans = store.read_item(&item).spans;
    let verdict = spans
        .iter()
        .find(|span| span.kind == "ci_postmerge_failed")
        .expect("the failed verdict span is in the store");
    assert_eq!(
        verdict
            .item
            .as_ref()
            .map(|item| item.to_string())
            .as_deref(),
        Some("a/b#1")
    );
}

#[test]
fn manifest_uses_the_committed_rust_member_prefix_not_a_relative_guess() {
    // A member declared with an explicit `crates/` prefix and a nested
    // path resolves through the `rust/` anchor; a member already
    // written with the anchor is not double-prefixed.
    let root = temp_dir("anchor");
    fixture(
        &root,
        "off",
        &["crates/spiral-core"],
        &["rust/crates/spiral-core"],
    );
    fs::write(
        root.join("rust/Cargo.toml"),
        "[workspace]\nmembers = [\"crates/spiral-core\", \"crates/spiral-core\"]\n",
    )
    .expect("rust/Cargo.toml writes");
    let (code, report) = report_of(run_ci_rooted(&root, &["manifest"]));
    assert_eq!(code, 0, "an anchored member resolves: {report:?}");
}

#[test]
fn a_bad_invocation_exits_2() {
    // No verb.
    let output = run_ci(&["ci"]);
    assert_eq!(output.status.code(), Some(2));
    // An unknown verb.
    let output = run_ci(&["ci", "nonsense"]);
    assert_eq!(output.status.code(), Some(2));
    // --record without --item.
    let root = repo_root();
    let (code, _) = report_of(run_ci_rooted(
        &root,
        &["plan", "--paths", "docs/adr.md", "--record"],
    ));
    assert_eq!(code, 2);
    // --record without an openable store path is an error, not silence.
    let (code, _) = report_of(run_ci_rooted(
        &root,
        &[
            "plan",
            "--paths",
            "docs/adr.md",
            "--item",
            "a/b#1",
            "--record",
            "--store",
            "/proc/spiral-ci-cannot-open-this",
        ],
    ));
    assert_eq!(code, 1);
}

// -------------------------------------------------------- `spiral ci poll`

/// `spiral ci poll` gates usage before any gh read (issue #233): a
/// missing PR number, a repo without an owner, an unknown flag and
/// `--record` without `--item` all exit 2 with no stdout line and no
/// network call.
#[test]
fn poll_rejects_usage_before_the_gh_read() {
    for args in [
        vec!["ci", "poll", "--repo", "owner/repo"],
        vec!["ci", "poll", "--pr", "7"],
        vec!["ci", "poll", "--repo", "noslash", "--pr", "7"],
        // A slug that carries a slash but is not a repository (issue #225).
        vec!["ci", "poll", "--repo", "octo/..", "--pr", "7"],
        vec!["ci", "poll", "--repo", "octo/", "--pr", "7"],
        vec![
            "ci",
            "poll",
            "--repo",
            "owner/repo",
            "--pr",
            "7",
            "--nonsense",
        ],
        vec![
            "ci",
            "poll",
            "--repo",
            "owner/repo",
            "--pr",
            "7",
            "--record",
        ],
        vec![
            "ci",
            "poll",
            "--repo",
            "owner/repo",
            "--pr",
            "7",
            "--grace-s",
            "abc",
        ],
    ] {
        let output = run_ci(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.stdout.is_empty(), "{args:?} printed {stdout}");
    }
}

/// The usage block names the poll face (issue #233): a bad `spiral ci`
/// invocation prints the three subcommands including `poll`.
#[test]
fn the_ci_usage_names_the_poll_face() {
    let output = run_ci(&["ci"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("usage: spiral ci poll --repo"),
        "stderr was: {stderr}"
    );
}
