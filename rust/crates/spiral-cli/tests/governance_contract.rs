//! `spiral governance` end-to-end (issue #180): `intake` judges a
//! pull-request body's governance-proposal block, records the span
//! under an armed factory table, and enforces only under `mode = "on"`.
//! Runs the real binary; the fixture factories are inline text.

use serde_json::Value;
use spiral_core::span::ItemRef;
use spiral_store::trace::TraceStore;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A fresh temp dir, created here and so never one an earlier process
/// left behind: a name built from the pid comes back when the pid does.
fn temp_dir(label: &str) -> PathBuf {
    tempfile::Builder::new()
        .prefix(&format!("spiral-governance-cli-{label}-"))
        .tempdir()
        .expect("the temp dir is created")
        .keep()
}

/// The committed checkout: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// A complete proposal body, lane budget-raise serving G7 with the top
/// pillar named — everything the protocol proves, proved.
const COMPLETE: &str = "## Raise the budget\n\n\
    <!-- governance-proposal\n\
    lane: budget-raise\n\
    invariants: [G7]\n\
    pillar: correctness\n\
    evidence: panicking_calls 2476 -> 2490 measured by the quality capture\n\
    self-assessment: the tests carry the count, worth it\n\
    gate-report: substantive - 5 files, 210 added lines\n\
    -->\n";

/// A parseable block with an unranked pillar — the one-reason
/// rejection the verdict spells.
const UNSUPPORTED: &str = "<!-- governance-proposal\n\
    lane: frozen-path\n\
    invariants: [G1]\n\
    pillar: taste\n\
    evidence: the guard bit on run 700\n\
    self-assessment: one path, one reason\n\
    gate-report: substantive\n\
    -->\n";

fn body_file(dir: &Path, text: &str) -> PathBuf {
    let path = dir.join("body.md");
    fs::write(&path, text).expect("body writes");
    path
}

/// A fixture checkout: definition (inline text) with an optional
/// `[governance_intake]` mode.
fn fixture(root: &Path, intake_line: &str) {
    fs::create_dir_all(root.join("factory")).expect("factory dir");
    fs::write(
        root.join("factory/factory.toml"),
        format!(
            "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\noptimize = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m1\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = [\".github/workflows/**\"]\n{intake_line}\n"
        ),
    )
    .expect("factory.toml writes");
    fs::write(
        root.join("factory/invariants.toml"),
        "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\nimprove_max_open = 5\n[frozen]\npaths = [\".github/workflows/**\"]\n",
    )
    .expect("invariants.toml writes");
    fs::create_dir_all(root.join("rust")).expect("rust dir");
    fs::write(root.join("rust/Cargo.toml"), "[workspace]\nmembers = []\n")
        .expect("manifest writes");
}

fn run_governance(args: &[String]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(args)
        .output()
        .expect("spiral binary runs")
}

fn report_of(output: Output) -> (i32, Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().last().map(str::to_string);
    (
        output.status.code().unwrap_or(-1),
        serde_json::from_str(&line.unwrap_or_default()).unwrap_or(Value::Null),
    )
}

/// The intake argv over one body and one root, with the --store flag
/// appended when a store dir is given and --run when a run is named.
fn intake_argv(
    body: &Path,
    item: Option<&str>,
    root: &Path,
    store: Option<&Path>,
    run: Option<u64>,
) -> Vec<String> {
    let mut argv = vec!["governance".to_string(), "intake".to_string()];
    argv.push("--body-file".to_string());
    argv.push(body.to_string_lossy().into_owned());
    if let Some(item) = item {
        argv.push("--item".to_string());
        argv.push(item.to_string());
        argv.push("--record".to_string());
    }
    if let Some(run) = run {
        argv.push("--run".to_string());
        argv.push(run.to_string());
    }
    argv.push("--root".to_string());
    argv.push(root.to_string_lossy().into_owned());
    if let Some(store) = store {
        argv.push("--store".to_string());
        argv.push(store.to_string_lossy().into_owned());
    }
    argv
}

fn intake_span_of(store_dir: &Path, item: &ItemRef) -> spiral_core::span::Span {
    let store = TraceStore::open(store_dir).expect("the store opens");
    store
        .read_item(item)
        .spans
        .into_iter()
        .find(|span| span.kind == "governance_intake")
        .expect("the intake span rides the store")
}

// ------------------------------------------------------------- the verdict

/// A complete block passes, mode `on`: the accepted decision records
/// the span (idempotent, so a re-run appends nothing) and exits 0.
#[test]
fn intake_under_on_accepts_and_records() {
    let home = temp_dir("accept");
    let root = home.join("repo");
    let store_dir = home.join("store");
    let dir = home.join("body");
    fs::create_dir_all(&dir).expect("body dir");
    fixture(&root, "[governance_intake]\nmode = \"on\"");
    fs::create_dir_all(&store_dir).expect("store dir");
    let body = body_file(&dir, COMPLETE);
    let (code, report) = report_of(run_governance(&intake_argv(
        &body,
        Some("octo/sp#180"),
        &root,
        Some(&store_dir),
        Some(42),
    )));
    assert_eq!(code, 0, "accepted under on: {report:?}");
    assert_eq!(
        report.get("decision").and_then(|v| v.as_str()),
        Some("accepted")
    );
    assert_eq!(
        report.get("lane").and_then(|v| v.as_str()),
        Some("budget-raise")
    );
    assert_eq!(report.get("mode").and_then(|v| v.as_str()), Some("on"));
    assert_eq!(
        report.get("spans_recorded").and_then(|v| v.as_u64()),
        Some(1),
        "{report:?}"
    );
    // The span rides the store: kind, decision, run 42.
    let span = intake_span_of(&store_dir, &"octo/sp#180".parse().expect("item"));
    assert_eq!(span.run, Some(42));
    assert_eq!(
        span.attrs.get("decision").and_then(|v| v.as_str()),
        Some("accepted")
    );
    // A re-run appends nothing: the span-id dedup (ADR-0001 D4).
    let (code2, report2) = report_of(run_governance(&intake_argv(
        &body,
        Some("octo/sp#180"),
        &root,
        Some(&store_dir),
        Some(42),
    )));
    assert_eq!(code2, 0);
    assert_eq!(
        report2.get("spans_recorded").and_then(|v| v.as_u64()),
        Some(0)
    );
}

/// A body without a block is the no-proposal rejection, and under
/// `on` the exit enforces it: 1.
#[test]
fn intake_under_on_rejects_a_missing_block() {
    let home = temp_dir("no-block");
    let root = home.join("repo");
    let dir = home.join("body");
    fs::create_dir_all(&dir).expect("body dir");
    fixture(&root, "[governance_intake]\nmode = \"on\"");
    let body = body_file(&dir, "## Just a PR\n\nno block here\n");
    let (code, report) = report_of(run_governance(&intake_argv(&body, None, &root, None, None)));
    assert_eq!(
        code, 1,
        "the no-proposal rejection enforces under on: {report:?}"
    );
    assert_eq!(
        report.get("decision").and_then(|v| v.as_str()),
        Some("rejected")
    );
    assert_eq!(report.get("lane").and_then(|v| v.as_str()), None);
    let reasons = report
        .get("reasons")
        .and_then(|v| v.as_array())
        .expect("reasons");
    assert_eq!(reasons.len(), 1);
}

/// An unranked pillar is the one-reason rejection; under `shadow` the
/// span records but the exit stays 0 — decide and record, no effect.
#[test]
fn intake_under_shadow_records_a_rejection_without_enforcing() {
    let home = temp_dir("shadow");
    let root = home.join("repo");
    let store_dir = home.join("store");
    let dir = home.join("body");
    fs::create_dir_all(&dir).expect("body dir");
    fs::create_dir_all(&store_dir).expect("store dir");
    fixture(&root, "[governance_intake]\nmode = \"shadow\"");
    let body = body_file(&dir, UNSUPPORTED);
    let (code, report) = report_of(run_governance(&intake_argv(
        &body,
        Some("octo/sp#180"),
        &root,
        Some(&store_dir),
        Some(42),
    )));
    assert_eq!(code, 0, "shadow does not drive the caller: {report:?}");
    assert_eq!(
        report.get("decision").and_then(|v| v.as_str()),
        Some("rejected")
    );
    assert_eq!(
        report.get("spans_recorded").and_then(|v| v.as_u64()),
        Some(1),
        "{report:?}"
    );
    let span = intake_span_of(&store_dir, &"octo/sp#180".parse().expect("item"));
    assert_eq!(
        span.attrs.get("decision").and_then(|v| v.as_str()),
        Some("rejected")
    );
    let reasons = span
        .attrs
        .get("reasons")
        .and_then(|v| v.as_array())
        .expect("the reasons ride the span");
    assert_eq!(reasons.len(), 1, "{reasons:?}");
}

/// An un-armed table (`off`) prints the verdict and appends nothing.
#[test]
fn intake_under_off_prints_and_records_nothing() {
    let home = temp_dir("off");
    let root = home.join("repo");
    let store_dir = home.join("store");
    let dir = home.join("body");
    fs::create_dir_all(&dir).expect("body dir");
    fs::create_dir_all(&store_dir).expect("store dir");
    fixture(&root, "");
    let body = body_file(&dir, UNSUPPORTED);
    let (code, report) = report_of(run_governance(&intake_argv(
        &body,
        Some("octo/sp#180"),
        &root,
        Some(&store_dir),
        Some(42),
    )));
    assert_eq!(code, 0, "off never enforces: {report:?}");
    assert_eq!(report.get("mode").and_then(|v| v.as_str()), Some("off"));
    assert_eq!(
        report.get("spans_recorded").and_then(|v| v.as_u64()),
        Some(0),
        "{report:?}"
    );
    let store = TraceStore::open(&store_dir).expect("the store opens");
    let item: ItemRef = "octo/sp#180".parse().expect("item");
    assert!(
        store
            .read_item(&item)
            .spans
            .iter()
            .all(|span| span.kind != "governance_intake"),
        "off appends nothing"
    );
}

// ------------------------------------------------------------- usage errors

/// The usage errors: unknown flag, --record without --item, an
/// unreadable body file, a missing subcommand — all exit 2 with
/// nothing on stdout.
#[test]
fn intake_usage_errors_exit_2() {
    let home = temp_dir("usage");
    let root = home.join("repo");
    fs::create_dir_all(&root).expect("repo dir");
    fixture(&root, "");
    let body = body_file(&root, COMPLETE);
    let cases: Vec<Vec<String>> = vec![
        vec!["governance".into(), "intake".into(), "--nonsense".into()],
        vec![
            "governance".into(),
            "intake".into(),
            "--body-file".into(),
            body.to_string_lossy().into_owned(),
            "--record".into(),
        ],
        vec![
            "governance".into(),
            "intake".into(),
            "--body-file".into(),
            format!("{}", home.join("absent.md").display()),
        ],
        vec!["governance".into()],
    ];
    for argv in &cases {
        let output = run_governance(argv);
        assert_eq!(
            output.status.code(),
            Some(2),
            "usage error exits 2: {argv:?}",
        );
        assert!(
            output.stdout.is_empty(),
            "no JSON on a usage error: {argv:?}"
        );
    }
}

/// The committed checkout (no `[governance_intake]` table): the
/// complete block passes under the default `off` mode, spans_recorded 0.
#[test]
fn intake_of_the_committed_tree_defaults_to_off() {
    let home = temp_dir("committed");
    let dir = home.join("body");
    fs::create_dir_all(&dir).expect("body dir");
    let body = body_file(&dir, COMPLETE);
    let (code, report) = report_of(run_governance(&intake_argv(
        &body,
        None,
        &repo_root(),
        None,
        None,
    )));
    assert_eq!(code, 0, "{report:?}");
    assert_eq!(
        report.get("decision").and_then(|v| v.as_str()),
        Some("accepted")
    );
    assert_eq!(report.get("mode").and_then(|v| v.as_str()), Some("off"));
    assert_eq!(
        report.get("spans_recorded").and_then(|v| v.as_u64()),
        Some(0)
    );
}
