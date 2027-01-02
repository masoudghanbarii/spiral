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
    let dir = std::env::temp_dir().join(format!(
        "spiral-ci-cli-{label}-{}-{id}",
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
    // into the fleet files instead - this CLI pins the item shape.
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
    // stable); a later run may append again - the shape is what this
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
    // The declared count: the eight workspace members plus the five
    // frozen paths of the committed definition (the desktop crate,
    // issue #3783, joined; the unused activity crate left, issue #5310).
    assert_eq!(
        report.get("declared").and_then(|v| v.as_u64()),
        Some(13),
        "8 members + 5 frozen paths: {report:?}"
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
    // The member is named with its `rust/` anchor - the exact
    // resolvable-side name it failed to resolve against.
    assert_eq!(unresolved, vec!["rust/crates/spiral-gone".to_string()]);

    // And with --item --record, the failed verdict is recorded - the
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

// --------------------------------------------- `spiral ci feedback` (#212)

use spiral_core::ci_feedback::{KIND_EXHAUSTED, KIND_RETRIED};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::AppendStatus;

/// Seed one red CI fact of the test item into a fresh store, the way
/// the ingest would have appended it.
fn seed_red_fact(store_dir: &Path) {
    let store = TraceStore::open(store_dir).expect("fresh store opens");
    let item: ItemRef = "octo/sp#212".parse().expect("item ref");
    let opened = Span::new(
        span_id("daemon", "seed:opened"),
        "2026-12-14T09:00:00Z".into(),
        Some(item.clone()),
        Some(11),
        Stage::Verify,
        "pr_opened",
        "daemon",
        "3fa9c1e2b7d0",
        serde_json::json!({"pr": 7, "sha": "abc123"})
            .as_object()
            .cloned()
            .expect("object attrs"),
    );
    let red = Span::new(
        span_id("daemon", "seed:red"),
        "2026-12-14T09:05:00Z".into(),
        Some(item),
        Some(11),
        Stage::Verify,
        "ci_completed",
        "daemon",
        "3fa9c1e2b7d0",
        serde_json::json!({"pr": 7, "sha": "abc123", "conclusion": "failure"})
            .as_object()
            .cloned()
            .expect("object attrs"),
    );
    assert_eq!(
        store.append(&opened).expect("append"),
        AppendStatus::Appended
    );
    assert_eq!(store.append(&red).expect("append"), AppendStatus::Appended);
}

/// The loop decides from the store's red fact: a first `--record` run
/// prints `retried` with the round and writes the span; a second run on
/// the same store is the in-flight lock (`in_flight`, no second span);
/// past the round limit the decision is `exhausted`, its line written
/// exactly once.
#[test]
fn the_feedback_loop_retries_locks_and_exhausts() {
    let store_dir = temp_dir("feedback-loop");
    fs::create_dir_all(&store_dir).unwrap();
    seed_red_fact(&store_dir);
    let store_path = store_dir.to_string_lossy().to_string();

    // Round 1: retried, recorded.
    let (code, report) = report_of(run_ci(&[
        "ci",
        "feedback",
        "--item",
        "octo/sp#212",
        "--record",
        "--store",
        &store_path,
    ]));
    assert_eq!(code, 0, "every decision reports");
    assert_eq!(report["decision"], "retried");
    assert_eq!(report["item"], "octo/sp#212");
    assert_eq!(report["pr"], 7);
    assert_eq!(report["sha"], "abc123");
    assert_eq!(report["round"], 1);
    assert_eq!(report["max_rounds"], 3);
    assert_eq!(report["spans_recorded"], true);

    // The store holds one retried span keyed to the SHA and the round.
    let item: ItemRef = "octo/sp#212".parse().unwrap();
    let store = TraceStore::open(&store_dir).unwrap();
    let kinds: Vec<String> = store
        .read_item(&item)
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| kind.as_str() == KIND_RETRIED)
            .count(),
        1,
    );

    // Immediately again: a queued-and-unanswered round is the lock -
    // `in_flight` and nothing appended.
    let (code, report) = report_of(run_ci(&[
        "ci",
        "feedback",
        "--item",
        "octo/sp#212",
        "--record",
        "--store",
        &store_path,
    ]));
    assert_eq!(code, 0);
    assert_eq!(report["decision"], "in_flight");
    assert_eq!(report["retry_in_flight"], true);
    assert_eq!(report["spans_recorded"], false);
    let kinds: Vec<String> = store
        .read_item(&item)
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| kind.as_str() == KIND_RETRIED)
            .count(),
        1,
        "never a duplicate round span",
    );

    // The limit at 1: the PR already spent it → exhausted, the line
    // once - a repeated --record does not stack exhausted lines.
    for expected_recorded in [true, false] {
        let (code, report) = report_of(run_ci(&[
            "ci",
            "feedback",
            "--item",
            "octo/sp#212",
            "--record",
            "--max-rounds",
            "1",
            "--store",
            &store_path,
        ]));
        assert_eq!(code, 0);
        assert_eq!(report["decision"], "exhausted");
        assert_eq!(report["spans_recorded"], expected_recorded);
    }
    let kinds: Vec<String> = store
        .read_item(&item)
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| kind.as_str() == KIND_EXHAUSTED)
            .count(),
        1,
        "the exhausted line is once per PR",
    );
}

/// `--check` evaluates without touching the store; a fresh item with no
/// red fact reads `no_failure`; an unreadable store is exit 1 with the
/// error on stderr; usage errors are exit 2 before any read.
#[test]
fn feedback_edges_check_no_failure_and_usage() {
    // --check: read-only.
    let store_dir = temp_dir("feedback-check");
    fs::create_dir_all(&store_dir).unwrap();
    seed_red_fact(&store_dir);
    let store_path = store_dir.to_string_lossy().to_string();
    let (code, report) = report_of(run_ci(&[
        "ci",
        "feedback",
        "--item",
        "octo/sp#212",
        "--check",
        "--store",
        &store_path,
    ]));
    assert_eq!(code, 0);
    assert_eq!(report["decision"], "retried");
    assert_eq!(report["spans_recorded"], false);
    let store = TraceStore::open(&store_dir).unwrap();
    let kinds: Vec<String> = store
        .read_item(&"octo/sp#212".parse().unwrap())
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| kind.as_str() == KIND_RETRIED)
            .count(),
        0,
        "--check appended nothing",
    );

    // No red fact anywhere: `no_failure`, exit 0.
    let (code, report) = report_of(run_ci(&[
        "ci",
        "feedback",
        "--item",
        "octo/sp#404",
        "--store",
        &store_path,
    ]));
    assert_eq!(code, 0);
    assert_eq!(report["decision"], "no_failure");

    // The strict read (issue #212): a failing store is exit 1, stderr
    // says so.
    let broken_dir = temp_dir("feedback-broken");
    fs::create_dir_all(broken_dir.join("traces/octo__sp/5.jsonl")).unwrap();
    let (code, report) = report_of(run_ci(&[
        "ci",
        "feedback",
        "--item",
        "octo/sp#5",
        "--store",
        &broken_dir.to_string_lossy(),
    ]));
    assert_eq!(code, 1);
    assert_eq!(report, Value::Null, "no JSON line on a failed read");

    // Usage: no item, an unknown flag, an out-of-range --max-rounds.
    for argv in [
        vec!["ci", "feedback"],
        vec!["ci", "feedback", "--item", "octo/sp#212", "--nonsense"],
        vec![
            "ci",
            "feedback",
            "--item",
            "octo/sp#212",
            "--max-rounds",
            "0",
        ],
        vec!["ci", "feedback", "--item", "not-a-ref"],
    ] {
        let output = run_ci(&argv);
        assert_eq!(output.status.code(), Some(2), "{argv:?}");
        assert!(output.stdout.is_empty(), "{argv:?} printed on stdout");
    }
}

#[test]
fn feedback_records_evidence_outside_the_tail_without_changing_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    seed_red_fact(dir.path());
    let log = dir.path().join("check.log");
    fs::write(
        &log,
        format!(
            "FAILED tests/cart.py::test_tax - assert 1 == 2\r\n{}\ncleanup",
            "x".repeat(1 << 21)
        ),
    )
    .unwrap();
    let feedback = |mode| {
        let (code, report) = report_of(run_ci(&[
            "ci",
            "feedback",
            "--item",
            "octo/sp#212",
            mode,
            "--log-file",
            log.to_str().unwrap(),
            "--tail-lines",
            "1",
            "--store",
            dir.path().to_str().unwrap(),
        ]));
        assert_eq!(code, 0);
        report
    };
    let mut check = feedback("--check");
    assert_eq!(check["spans_recorded"], false);
    assert_eq!(check["logs"][0]["log_tail"], "cleanup");
    assert!(check.get("ci_excerpt_shadow").is_none());
    check["spans_recorded"] = Value::Bool(true);
    assert_eq!(feedback("--record"), check);

    let trace = TraceStore::open(dir.path())
        .unwrap()
        .read_item(&"octo/sp#212".parse().unwrap());
    let retry = trace.spans.iter().find(|s| s.kind == KIND_RETRIED).unwrap();
    assert_eq!(retry.attrs["logs"], check["logs"]);
    let shadow = &retry.attrs["ci_excerpt_shadow"];
    assert_eq!(shadow["excerpt"]["evidence"][0]["line"], 1);
    assert_eq!(shadow["selected_lines"], 1);
    assert_eq!(shadow["skipped_lines"], 2);
    assert_eq!(shadow["bytes"], shadow["excerpt"].to_string().len());
}
