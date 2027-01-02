//! `spiral run` end-to-end (ADR-0001 D5, issue #26): `--once` is exactly
//! one pass and exits 0, the pass line is one JSON object on stderr, and
//! an invalid factory exits 2. Runs the real binary with a temp factory
//! checkout and a temp store home; the store starts empty, so nothing
//! calls `gh` and no test touches the network (ADR-0001 D2).

use serde_json::{json, Value};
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
    let dir = std::env::temp_dir().join(format!(
        "spiral-run-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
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

/// Run `spiral release-check <repo>` in `workdir` with the same
/// isolated env as [`run_once`]: the store home under a temp dir, HOME
/// pointed there; the empty store answers before any `gh` read, so no
/// test touches the network (ADR-0001 D2).
fn release_check(workdir: &Path, repo: &str) -> Output {
    let home = temp_dir("home");
    fs::create_dir_all(&home).expect("home");
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["release-check", repo])
        .current_dir(workdir)
        .env("SPIRAL_HOME", &home)
        .env("HOME", &home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

#[test]
fn release_check_prints_one_hold_line_and_reads_nothing_from_github() {
    let workdir = temp_dir("release-check");
    make_factory_dir(&workdir, None);
    let output = release_check(&workdir, "masoudghanbarii/spiral");

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Exactly one JSON line on stdout: the Hold. With the store empty
    // there is no candidate, so the answer is the no-candidate reason
    // alone - a second reason would mean GitHub was read (unreadable
    // in tests): the decision is gh-free.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one JSON line, got {stdout:?}");
    let decision: Value = serde_json::from_str(lines[0]).expect("the line parses");
    assert_eq!(decision["decision"], "hold");
    assert_eq!(
        decision["reasons"].as_array().map(Vec::len),
        Some(1),
        "only the no-candidate reason: {decision}"
    );
    assert!(
        decision["reasons"][0]
            .as_str()
            .expect("the reason")
            .contains("no merged and unreleased item"),
        "the no-candidate reason is named: {decision}"
    );
}

#[test]
fn release_check_of_a_repo_that_is_no_target_exits_two() {
    let workdir = temp_dir("release-check-unknown");
    make_factory_dir(&workdir, None);
    let output = release_check(&workdir, "octo/other");

    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no target octo/other"),
        "the unknown target is named"
    );
}

#[test]
fn release_check_of_a_bad_repo_argument_exits_two() {
    let workdir = temp_dir("release-check-args");
    make_factory_dir(&workdir, None);
    // No argument, two arguments, a flag: all usage problems before
    // anything loads.
    for args in [
        Vec::new(),
        vec!["a/b".to_string(), "c/d".to_string()],
        vec!["--nope".to_string()],
    ] {
        let home = temp_dir("home");
        fs::create_dir_all(&home).expect("home");
        let output = Command::new(env!("CARGO_BIN_EXE_spiral"))
            .args(["release-check"])
            .args(&args)
            .current_dir(&workdir)
            .env("SPIRAL_HOME", &home)
            .env("HOME", &home)
            .output()
            .expect("spiral binary runs");
        assert_eq!(
            output.status.code(),
            Some(2),
            "args {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("usage: spiral release-check"),
            "the usage line is printed, args {args:?}"
        );
    }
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

/// A factory for the linking pass (issue #35): the full factory minus
/// `[[target]]`, so the ingest reads no repo at all and the seeded
/// store's items are the only facts. Every capability `off`, so no
/// action performs anything.
const NO_TARGET_TOML: &str = r#"schema = 1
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
"#;

/// Run `spiral run --once` in `workdir` with `SPIRAL_HOME`/`HOME` at the
/// same `home` across calls (the double-run test).
fn run_once_at(workdir: &Path, home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["run", "--once"])
        .current_dir(workdir)
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

/// A work item that shipped and then reopened, seeded into the store (the
/// reactor's own span store as in production): `issue_seen` with
/// acceptance-criteria body (`github` source), `pr_merged`, and a
/// `release_published` - the release keeps the item out of the ingest's
/// considered states, so no pass touches `gh`; and `issue_reopened` as
/// the escape. No `[[target]]` in the factory, so no repo is read.
fn seed_shipped_and_reopened(home: &Path) {
    use spiral_core::span::{span_id, ItemRef, Span, Stage};
    use spiral_store::trace::TraceStore;
    let store = TraceStore::open(home).expect("the store opens");
    let it: ItemRef = "masoudghanbarii/spiral#16".parse().expect("an item ref");
    let mut facts = vec![
        ("issue_seen", "2026-12-01T10:00:00Z"),
        ("pr_merged", "2026-12-05T11:00:00Z"),
        ("release_published", "2026-12-06T09:00:00Z"),
        ("issue_reopened", "2026-12-10T08:00:00Z"),
    ];
    for (kind, ts) in facts.drain(..) {
        let attrs = match kind {
            "issue_seen" => json!({
                "title": "the change broke the gate",
                "body": "## Acceptance criteria\n- [ ] the gate stays green for #44",
            })
            .as_object()
            .cloned()
            .unwrap(),
            "pr_merged" => json!({"pr": 44, "sha": "ba5eba11cafe"})
                .as_object()
                .cloned()
                .unwrap(),
            _ => json!({}).as_object().cloned().unwrap(),
        };
        let span = Span::new(
            span_id("test", &format!("{it}:{kind}")),
            ts.to_string(),
            Some(it.clone()),
            None,
            Stage::Run,
            kind,
            "github",
            "testfactory",
            attrs,
        );
        store.append(&span).expect("the seed appends");
    }
}

/// The ledger line of one escaped defect, counted: the pass appends one
/// `escaped_defect` span on the item and one regression line with the
/// cause's criteria and the merged SHA. Running the pass twice appends
/// one span and one line in total (issue #35 acceptance).
#[test]
fn run_twice_appends_one_escaped_defect_span_and_one_ledger_line() {
    use spiral_core::span::Stage;
    use spiral_store::trace::TraceStore;
    let workdir = temp_dir("linking");
    make_factory_dir(&workdir, Some(NO_TARGET_TOML));
    let home = temp_dir("home");
    fs::create_dir_all(&home).expect("home");
    seed_shipped_and_reopened(&home);

    let ledger = home.join("regressions/masoudghanbarii__spiral.jsonl");
    let escaped_count = || -> u64 {
        TraceStore::open(&home)
            .expect("the store opens")
            .read_item(&"masoudghanbarii/spiral#16".parse().unwrap())
            .spans
            .iter()
            .filter(|span| span.kind == "escaped_defect")
            .count() as u64
    };

    // First pass: the reopen links, one span, one line.
    let first = run_once_at(&workdir, &home);
    assert_eq!(
        first.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(escaped_count(), 1);
    let ledger_text = fs::read_to_string(&ledger).expect("the ledger exists");
    let lines: Vec<&str> = ledger_text.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "one line after the first pass: {ledger_text:?}"
    );
    let line: Value = serde_json::from_str(lines[0]).expect("one JSON line");
    assert_eq!(
        line.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["cause", "kind", "evidence", "criteria", "sha"]
    );
    assert_eq!(line["cause"], "masoudghanbarii/spiral#16");
    assert_eq!(line["kind"], "reopened");
    assert_eq!(line["evidence"], 16);
    assert_eq!(
        line["criteria"], "the gate stays green for #44",
        "the acceptance-criteria text of the cause issue's body"
    );
    assert_eq!(line["sha"], "ba5eba11cafe", "the merged SHA");
    // The span on the item: kind `escaped_defect`, stage `improve`.
    let store = TraceStore::open(&home).expect("the store opens");
    let spans = store
        .read_item(&"masoudghanbarii/spiral#16".parse().unwrap())
        .spans;
    let escaped = spans
        .iter()
        .find(|span| span.kind == "escaped_defect")
        .expect("the escaped_defect span");
    assert_eq!(escaped.stage, Stage::Improve);
    assert_eq!(escaped.source, "spiral");
    // The pass named the linking on stderr (the warning line, not the
    // pass line).
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(
        stderr.contains("1 escaped defect(s) linked, 1 ledger line(s) written"),
        "the linking line is printed: {stderr:?}"
    );

    // Second pass: the span's id is settled, the ledger records the
    // `(cause, kind, evidence)` - nothing appends again.
    let second = run_once_at(&workdir, &home);
    assert_eq!(
        second.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(escaped_count(), 1, "the store dropped the repeat");
    let ledger_text = fs::read_to_string(&ledger).expect("the ledger");
    assert_eq!(
        ledger_text.lines().count(),
        1,
        "the ledger dropped the repeat"
    );
    assert!(
        !String::from_utf8_lossy(&second.stderr).contains("escaped defect"),
        "the second pass has nothing to link: {stderr:?}"
    );
}

// ------------------------------------------------- run lifecycle (#339)

/// The lifecycle seam of the batch runner: the per-item action loop
/// reads the item's trail before each dispatch (run.rs), so a
/// `run_cancelled` span denies the next action through the catalog's
/// cancellation flag - the refusal is a record on the trail, never an
/// effect - and a `run_paused` span holds the item at the boundary:
/// its actions are not dispatched this pass.
///
/// The factory runs every mode off (NO_TARGET_TOML), so the only
/// difference a cancel makes to the store is the `action_denied`
/// span the cancellation check appends (the check precedes the mode
/// check in the catalog); the pause's difference is the absence of
/// any action span.
fn seed_verifying_item(home: &Path, item: &str) {
    use spiral_core::span::{span_id, ItemRef, Span, Stage};
    use spiral_store::trace::TraceStore;
    let store = TraceStore::open(home).expect("the store opens");
    let it: ItemRef = item.parse().expect("an item ref");
    let facts = vec![
        (
            "pr_opened",
            "2026-12-01T10:00:00Z",
            json!({"pr": 71, "sha": "cafebabe1234"}),
        ),
        (
            "run_paused",
            "2026-12-02T09:00:00Z",
            json!({"command": "pause"}),
        ),
    ];
    for (kind, ts, attrs) in facts {
        let span = Span::new(
            span_id("test", &format!("{it}:{kind}")),
            ts.to_string(),
            Some(it.clone()),
            None,
            Stage::Run,
            kind,
            "github",
            "testfactory",
            attrs.as_object().cloned().expect("an attrs map"),
        );
        store.append(&span).expect("the seed appends");
    }
}

#[test]
fn a_cancelled_item_refuses_the_next_action_and_records_the_denial() {
    use spiral_store::trace::TraceStore;
    let workdir = temp_dir("cancel");
    make_factory_dir(&workdir, Some(NO_TARGET_TOML));
    let home = temp_dir("home");
    fs::create_dir_all(&home).expect("home");
    seed_verifying_item(&home, "masoudghanbarii/spiral#71");
    let it: spiral_core::span::ItemRef = "masoudghanbarii/spiral#71".parse().expect("an item ref");
    let cancel = spiral_core::run_control::control_span(
        // A run number is only read off `run_started` spans; this seed
        // carries none, so the span names no run - the cancel steers
        // the item's trail, not a numbered run.
        //
        // The ts must sort AFTER the seed spans (2026-12-02T09:00:00Z):
        // the store reads spans in (ts_key, id) order and
        // `latest_command` scans from the end, so an earlier-dated
        // cancel would be hidden behind the seed's `run_paused`.
        // 2026-12-19T12:00:00Z: after the seed, well clear of it.
        &it,
        1797681600.0,
        spiral_core::run_control::RunCommand::Cancel,
        None,
        None,
        None,
        None,
    );
    TraceStore::open(&home)
        .expect("the store opens")
        .append(&cancel)
        .expect("the cancel appends");

    let output = run_once_at(&workdir, &home);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = pass_line(&output);
    assert_eq!(report["items"], 1);
    assert_eq!(report["actions"], 1, "the action was still decided");
    assert_eq!(report["done"], 0, "the cancel refused the dispatch");

    // The trail's record: one `action_denied` span on the item, the
    // cancellation reason named - the runner read the cancel's span
    // before dispatching.
    let spans = TraceStore::open(&home)
        .expect("the store opens")
        .read_item(&it)
        .spans;
    let denied: Vec<&spiral_core::span::Span> = spans
        .iter()
        .filter(|span| span.kind == "action_denied")
        .collect();
    assert_eq!(denied.len(), 1, "exactly one denial: {spans:#?}");
    assert_eq!(
        denied[0].attrs.get("denial").and_then(Value::as_str),
        Some("cancelled"),
        "the cancellation check fired: {:?}",
        denied[0].attrs
    );
    assert!(
        !spans.iter().any(|span| span.kind == "action_done"
            || span.kind == "action_shadow"
            || span.kind == "action_failed"),
        "the refused action performed no effect: {spans:#?}"
    );
}

#[test]
fn a_paused_item_holds_its_actions_at_the_boundary() {
    use spiral_store::trace::TraceStore;
    let workdir = temp_dir("pause");
    make_factory_dir(&workdir, Some(NO_TARGET_TOML));
    let home = temp_dir("home");
    fs::create_dir_all(&home).expect("home");
    seed_verifying_item(&home, "masoudghanbarii/spiral#71");

    let output = run_once_at(&workdir, &home);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = pass_line(&output);
    assert_eq!(report["items"], 1);
    assert_eq!(report["actions"], 1, "the action was still decided");
    assert_eq!(report["done"], 0, "the pause held the item");
    assert_eq!(report["shadow"], 0);
    assert_eq!(report["failed"], 0);

    // The trail: the seed spans and nothing else - the pause skipped
    // the dispatch entirely, no span, no denial. The `run_paused`
    // span is the record.
    let spans = TraceStore::open(&home)
        .expect("the store opens")
        .read_item(&"masoudghanbarii/spiral#71".parse().unwrap())
        .spans;
    assert!(
        !spans.iter().any(|span| span.kind == "action_denied"
            || span.kind == "action_done"
            || span.kind == "action_shadow"
            || span.kind == "action_failed"),
        "the paused item's actions were held, not refused: {spans:#?}"
    );
}
