//! Stage-action CLI contract tests (issue #188): `spiral stage` through
//! the built binary - `actions` prints the generated catalog (a raw
//! merge named on no action), `move` lands and `view` reports the
//! facts, the exit-code semantics the USAGE promises (0 a moved item, 1
//! the store failed, 2 usage, 3 the 409-style conflict, 4 a refused
//! move), the mode gate, the missing factory's documented refusal, the
//! cooldown, the scope cover, the held state lock and the stale caller.
//!
//! Every test drives the commit's factory through `--root` (the
//! committed `factory/factory.toml`, `stage = "on"`) and its seeded
//! store through `--home`, so no test depends on the test process's
//! cwd.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::stage_action as sa;
use spiral_store::trace::TraceStore;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

// ------------------------------------------------------------- the harness

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "spiral-stage-cli-{}-{}-{label}",
        std::process::id(),
        id
    ));
    // A reused pid (long-lived self-hosted runner) names an earlier run's
    // leftovers: every test starts from nothing.
    match std::fs::remove_dir_all(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("clearing {path:?}: {e}"),
        _ => path,
    }
}

fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).unwrap()
}

/// The committed checkout: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// The committed factory's text with the stage mode substituted.
fn factory_text(stage: &str) -> String {
    let text =
        std::fs::read_to_string(repo_root().join("factory/factory.toml")).expect("factory reads");
    text.replacen("stage = \"on\"", &format!("stage = \"{stage}\""), 1)
}

/// A root whose factory carries the given stage mode (with the
/// invariants file copied - `load_factory` needs both).
fn mode_root(label: &str, stage: &str) -> PathBuf {
    let root = unique(label);
    std::fs::create_dir_all(root.join("factory")).unwrap();
    std::fs::write(root.join("factory/factory.toml"), factory_text(stage)).unwrap();
    std::fs::copy(
        repo_root().join("factory/invariants.toml"),
        root.join("factory/invariants.toml"),
    )
    .unwrap_or_else(|e| panic!("the invariants copy: {e}"));
    root
}

/// One seeded `run_started` fact (the fold answers building, the
/// item's active run is this run).
fn seed_started(home: &std::path::Path, it: &ItemRef, run: u64, ts: &str) {
    let store = TraceStore::open(home).unwrap();
    store
        .append(&Span::new(
            span_id("github", &format!("seed-run-{run}-{ts}")),
            ts.to_string(),
            Some(it.clone()),
            Some(run),
            Stage::Intake,
            "run_started",
            "github",
            "stage-cli-tests",
            serde_json::Map::new(),
        ))
        .unwrap();
}

/// One seeded `stage_moved` fact (the cooldown test's earlier move).
fn seed_move(home: &std::path::Path, it: &ItemRef, to: &str, ts: &str) {
    let mut attrs = serde_json::Map::new();
    attrs.insert(sa::TO_ATTR.into(), serde_json::json!(to));
    let store = TraceStore::open(home).unwrap();
    store
        .append(&Span::new(
            span_id("spiral", &format!("seed-move-{to}-{ts}")),
            ts.to_string(),
            Some(it.clone()),
            Some(1),
            Stage::Build,
            sa::STAGE_MOVED_KIND,
            "spiral",
            "stage-cli-tests",
            attrs,
        ))
        .unwrap();
}

/// The active-run lock file's escaped name (the store's spelling: the
/// item's `/` and `#` both escaped).
fn lock_name(it: &ItemRef, run: u64) -> String {
    format!("{it}+{run}.lock")
        .replace('/', "%2F")
        .replace('#', "%23")
}

/// One `spiral stage …` subprocess invocation.
fn stage(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["stage"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spiral binary runs")
}

/// One JSON line from stdout, with the exit code.
fn report_of(output: &Output) -> (i32, serde_json::Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "one JSON line expected, got {stdout:?} (stderr: {:?})",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_str(lines[0]).expect("a JSON object");
    (output.status.code().unwrap_or(-1), report)
}

// ------------------------------------------------------------------ actions

/// `spiral stage actions` prints the generated catalog from the one
/// typed construction: `stage_move` and the guarded `merge`, schemas
/// complete - and a raw merge named on no action.
#[test]
fn the_actions_verb_prints_the_one_catalog() {
    let output = stage(&["actions"]);
    let (code, report) = report_of(&output);
    assert_eq!(code, 0);
    assert_eq!(report["ok"], serde_json::json!(true));
    let actions = report["actions"].as_array().expect("the actions list");
    let names: Vec<&str> = actions.iter().filter_map(|a| a["name"].as_str()).collect();
    assert_eq!(names, vec!["stage_move", "merge"]);
    assert!(!serde_json::to_string(&report)
        .unwrap()
        .contains("raw_merge"));
    assert_eq!(
        actions[0]["input_schema"]["required"],
        serde_json::json!(["item", "to", "run"])
    );
    assert_eq!(
        actions[1]["input_schema"]["required"],
        serde_json::json!(["item", "run"])
    );
}

// --------------------------------------------------------------- move + view

/// A seeded item's active run moves through the CLI: exit 0 with the
/// moved payload (hooks included), the store carries the span, and
/// `stage view` afterwards reports the new state, the run and the
/// move's timestamp.
#[test]
fn a_move_through_the_cli_lands_and_the_view_reports_it() {
    let root = repo_root();
    let root = root.to_str().expect("utf-8 root");
    let home = unique("cli-move");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");

    let (code, report) = report_of(&stage(&[
        "move",
        "--item",
        &it.to_string(),
        "--to",
        "verifying",
        "--run",
        "1",
        "--reason",
        "cli handoff",
        "--root",
        root,
        "--home",
        &home.to_string_lossy(),
    ]));
    assert_eq!(code, 0, "the move lands: {report}");
    assert_eq!(report["ok"], serde_json::json!(true));
    assert_eq!(report["result"], serde_json::json!("moved"));
    assert_eq!(report["from"], serde_json::json!("building"));
    assert_eq!(report["to"], serde_json::json!("verifying"));
    assert_eq!(report["run"], serde_json::json!(1));
    assert_eq!(
        report["hooks"][0],
        serde_json::json!("leave:builder_started")
    );
    assert_eq!(
        report["hooks"][1],
        serde_json::json!("enter:verify_requested")
    );

    // The store carries it: the fold answers verifying.
    let trace = TraceStore::open(&home).unwrap().read_item(&it);
    assert_eq!(
        spiral_core::state::fold(&trace.spans).state,
        Some(spiral_core::state::ItemState::Verifying)
    );
    let last_move_ts = trace
        .spans
        .iter()
        .rev()
        .find(|span| span.kind == sa::STAGE_MOVED_KIND)
        .map(|span| span.ts.clone())
        .expect("the move span");
    assert_eq!(
        trace
            .spans
            .iter()
            .find(|span| span.kind == sa::STAGE_MOVED_KIND)
            .and_then(|span| span.attrs.get(sa::REASON_ATTR))
            .and_then(serde_json::Value::as_str),
        Some("cli handoff")
    );

    // And `stage view` reports the facts a caller needs before moving.
    let (code, view) = report_of(&stage(&[
        "view",
        "--item",
        &it.to_string(),
        "--home",
        &home.to_string_lossy(),
    ]));
    assert_eq!(code, 0);
    assert_eq!(view["ok"], serde_json::json!(true));
    assert_eq!(view["state"], serde_json::json!("verifying"));
    assert_eq!(view["runs"], serde_json::json!([1]));
    assert_eq!(
        view["last_move_ts"],
        serde_json::json!(last_move_ts.clone())
    );

    // The seeded item with no moves reports a nil last move.
    let other = item("masoudghanbarii/spiral#189");
    seed_started(&home, &other, 2, "2026-01-02T10:00:00Z");
    let (code, view) = report_of(&stage(&[
        "view",
        "--item",
        &other.to_string(),
        "--home",
        &home.to_string_lossy(),
    ]));
    assert_eq!(code, 0);
    assert_eq!(view["state"], serde_json::json!("building"));
    assert_eq!(view["runs"], serde_json::json!([2]));
    assert_eq!(
        view["last_move_ts"],
        serde_json::json!(serde_json::Value::Null)
    );
}

// ------------------------------------------------------------------- usage

/// The usage contract: an unknown subcommand, a missing verb, the
/// move's missing facts, unspellable item/stage/run spellings and the
/// view's missing item - all exit 2 with the usage text, never a
/// partial action.
#[test]
fn the_usage_refusals_are_exit_two() {
    // An unknown subcommand and a missing verb.
    let output = stage(&["bogus"]);
    assert_eq!(output.status.code().unwrap_or(-1), 2);
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage:"));
    let output = stage(&[]);
    assert_eq!(output.status.code().unwrap_or(-1), 2);
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage:"));

    // The move's required flags, then the bad spellings.
    for args in [
        vec!["move"],
        vec!["move", "--item"],
        vec!["move", "--item", "masoudghanbarii/spiral#188"],
        vec![
            "move",
            "--item",
            "masoudghanbarii/spiral#188",
            "--to",
            "raw_merge",
            "--run",
            "1",
        ],
        vec![
            "move",
            "--item",
            "not an item",
            "--to",
            "verifying",
            "--run",
            "1",
        ],
        vec![
            "move",
            "--item",
            "masoudghanbarii/spiral#188",
            "--to",
            "verifying",
            "--run",
            "one",
        ],
    ] {
        let output = stage(&args);
        assert_eq!(
            output.status.code().unwrap_or(-1),
            2,
            "usage, for {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // The view's missing or unspellable item, too.
    for args in [vec!["view"], vec!["view", "--item", "not an item"]] {
        let output = stage(&args);
        assert_eq!(output.status.code().unwrap_or(-1), 2, "for {args:?}");
    }
}

// ------------------------------------------------------------- refusals

/// The refusals are exit 4: the mode gate (`stage = "off"`), the
/// missing factory's documented refusal (stderr, before any plan), the
/// per-item cooldown and the scope cover - each refuses whole.
#[test]
fn the_refusals_are_exit_four() {
    let home = unique("cli-refused");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    let home_text = home.to_string_lossy().to_string();

    // The mode gate: a root whose factory sets stage = "off".
    let off_root = mode_root("cli-mode-off", "off");
    let (code, report) = report_of(&stage(&[
        "move",
        "--item",
        &it.to_string(),
        "--to",
        "verifying",
        "--run",
        "1",
        "--root",
        &off_root.to_string_lossy(),
        "--home",
        &home_text,
    ]));
    assert_eq!(code, 4, "mode off refuses: {report}");
    assert_eq!(report["error"], serde_json::json!("mode_off"));

    // The missing factory: the documented refusal (no default open).
    let no_factory = unique("cli-no-factory");
    let output = stage(&[
        "move",
        "--item",
        &it.to_string(),
        "--to",
        "verifying",
        "--run",
        "1",
        "--root",
        &no_factory.to_string_lossy(),
        "--home",
        &home_text,
    ]);
    assert_eq!(output.status.code().unwrap_or(-1), 4);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no factory definition"),
        "the refusal explains the mode gate"
    );

    // The scope cover: a presented move scope that misses the repo.
    let root = repo_root();
    let root = root.to_str().expect("utf-8 root");
    let (code, report) = report_of(&stage(&[
        "move",
        "--item",
        &it.to_string(),
        "--to",
        "verifying",
        "--run",
        "1",
        "--scopes",
        "move:other/repo",
        "--root",
        root,
        "--home",
        &home_text,
    ]));
    assert_eq!(code, 4, "out of scope: {report}");
    assert_eq!(report["error"], serde_json::json!("scope"));

    // The store: untouched by every refusal.
    let trace = TraceStore::open(&home).unwrap().read_item(&it);
    assert!(!trace
        .spans
        .iter()
        .any(|span| span.kind == sa::STAGE_MOVED_KIND));

    // The cooldown: a move long after a seeded one lands, then an
    // immediate second advance refuses inside the budget.
    seed_move(&home, &it, "building", "2026-01-01T10:00:00Z");
    let (code, report) = report_of(&stage(&[
        "move",
        "--item",
        &it.to_string(),
        "--to",
        "verifying",
        "--run",
        "1",
        "--root",
        root,
        "--home",
        &home_text,
    ]));
    assert_eq!(code, 0, "past the budget the move lands: {report}");
    let (code, report) = report_of(&stage(&[
        "move",
        "--item",
        &it.to_string(),
        "--to",
        "building",
        "--run",
        "1",
        "--root",
        root,
        "--home",
        &home_text,
    ]));
    assert_eq!(code, 4, "inside the budget: {report}");
    assert_eq!(report["error"], serde_json::json!("admission"));
}

/// The stale caller is exit 4 with the typed `stale_run` refusal: a
/// run behind the item's active run never moves (the double-advance
/// guard, all the way out).
#[test]
fn a_stale_caller_is_exit_four_stale_run() {
    let root = repo_root();
    let root = root.to_str().expect("utf-8 root");
    let home = unique("cli-stale");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    seed_started(&home, &it, 2, "2026-01-01T10:02:00Z");
    let (code, report) = report_of(&stage(&[
        "move",
        "--item",
        &it.to_string(),
        "--to",
        "verifying",
        "--run",
        "1",
        "--root",
        root,
        "--home",
        &home.to_string_lossy(),
    ]));
    assert_eq!(code, 4, "run 1 is stale: {report}");
    assert_eq!(report["error"], serde_json::json!("stale_run"));
    let trace = TraceStore::open(&home).unwrap().read_item(&it);
    assert!(!trace
        .spans
        .iter()
        .any(|span| span.kind == sa::STAGE_MOVED_KIND));
}

/// The held state lock is exit 3, the 409-style conflict (NOWAIT,
/// never a wait): the test holds the active-run lock file the way a
/// concurrent mover holds it, the move answers the conflict within
/// moments, the store is untouched.
#[test]
fn a_held_lock_is_exit_three_the_conflict() {
    let root = repo_root();
    let root = root.to_str().expect("utf-8 root");
    let home = unique("cli-conflict");
    let it = item("masoudghanbarii/spiral#188");
    seed_started(&home, &it, 1, "2026-01-01T10:00:00Z");
    let before = TraceStore::open(&home).unwrap().read_item(&it).spans;

    // Hold the lock the way a concurrent mover holds it.
    let lock_dir = home.join("state-locks");
    std::fs::create_dir_all(&lock_dir).unwrap();
    let held = std::fs::File::options()
        .create(true)
        .append(true)
        .open(lock_dir.join(lock_name(&it, 1)))
        .unwrap();
    held.try_lock().expect("the test takes the lock first");

    let started = std::time::Instant::now();
    let (code, report) = report_of(&stage(&[
        "move",
        "--item",
        &it.to_string(),
        "--to",
        "verifying",
        "--run",
        "1",
        "--root",
        root,
        "--home",
        &home.to_string_lossy(),
    ]));
    assert_eq!(code, 3, "the held lock conflicts: {report}");
    assert_eq!(report["error"], serde_json::json!("conflict"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "the NOWAIT policy never waits: {:?}",
        started.elapsed()
    );
    assert_eq!(
        TraceStore::open(&home).unwrap().read_item(&it).spans,
        before
    );
}

/// An item no spans answer still views: the nil state, the nil last
/// move - the facts, not a crash.
#[test]
fn an_unknown_item_view_is_a_nil_state() {
    let home = unique("cli-view-nil");
    let (code, view) = report_of(&stage(&[
        "view",
        "--item",
        "masoudghanbarii/spiral#190",
        "--home",
        &home.to_string_lossy(),
    ]));
    assert_eq!(code, 0);
    assert_eq!(view["ok"], serde_json::json!(true));
    assert_eq!(view["state"], serde_json::json!(serde_json::Value::Null));
    assert_eq!(view["runs"], serde_json::json!([]));
    assert_eq!(
        view["last_move_ts"],
        serde_json::json!(serde_json::Value::Null)
    );
}
