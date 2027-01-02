//! `spiral models plan` end-to-end (issue #254): the resolved dispatch
//! plan printed as one JSON line - the routes stamped, a legacy alias
//! resolved, an explicit selection standing alone, and a resolution
//! problem as `{"ok": false, "errors"}` at exit 2 (the factory check
//! shape). Fixtures live in temporary directories; the committed
//! definition is exercised from the checkout root.
//!
//! The panicking-call budget counts expect calls, so every fallible step
//! here spells its failure with `panic!`.

use serde_json::{Value, Value as Json};
use spiral_store::factory_files::load_factory;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-models-plan-{label}-{}-{id}",
        std::process::id() as u64 + (id as u64) * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The committed checkout: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// A fixture factory with the given `[models]` table.
fn fixture_factory(models: &str) -> String {
    format!(
        "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\n\
         release = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\n\
         intake = \"off\"\n[promotion]\nafter = 5\n[budgets]\n\
         retries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n{models}\n\
         [release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\n\
         max_open = 3\ntrial_items = 10\n[frozen]\npaths = [\"factory/\
         invariants.toml\"]\n[[target]]\nrepo = \"owner/name\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n"
    )
}

/// A fixture with `[models]` resolved: a ref chain, the providers'
/// routes table and one legacy alias (issue #254).
const MODELS_RESOLVED: &str = "[models]\nchain = [\"prov/a\", \"bare-old\"]\n\
     routes = { prov = \"subscription\" }\naliases = { bare-old = \"prov/b\" }\n";

/// A fixture with `[models]` that resolves to nothing: the aliases
/// cycle.
const MODELS_CYCLE: &str = "[models]\nchain = [\"q\"]\naliases = { q = \"r\", r = \"q\" }\n";

/// The minimal invariants matching the fixture's own `[frozen] paths`:
/// the ceiling names, the frozen list the fixture lists too.
fn fixture_invariants() -> String {
    "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\n\
     runs_per_hour = 10\nimprove_max_open = 5\n[frozen]\n\
     paths = [\"factory/invariants.toml\"]\n"
        .to_string()
}

/// A fixture root with the two committed-shaped files.
fn fixture_root(label: &str, models: &str) -> PathBuf {
    let root = temp_dir(label);
    let factory_dir = root.join("factory");
    match fs::create_dir_all(&factory_dir) {
        Ok(()) => {}
        Err(e) => panic!("the fixture factory dir exists: {e}"),
    }
    let write = |name: &str, text: &str| {
        let path = factory_dir.join(name);
        match fs::write(&path, text) {
            Ok(()) => {}
            Err(e) => panic!("{} exists: {e}", path.display()),
        }
    };
    write("factory.toml", &fixture_factory(models));
    write("invariants.toml", &fixture_invariants());
    root
}

/// Run the binary with full args.
fn run(args: &[&str]) -> Output {
    match Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(args)
        .output()
    {
        Ok(output) => output,
        Err(e) => panic!("spiral binary runs: {e}"),
    }
}

/// One JSON line from stdout.
fn report_of(output: &Output) -> (i32, Json) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one JSON line expected, got {stdout:?}");
    let report: Value =
        serde_json::from_str(lines[0]).unwrap_or_else(|e| panic!("the line is a JSON object: {e}"));
    let code = output
        .status
        .code()
        .unwrap_or_else(|| panic!("an exit code"));
    (code, report)
}

/// The resolved plan entries of a report.
fn plan_entries(report: &Json) -> Vec<(String, String, String)> {
    report
        .get("plan")
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("the plan is an array: {report:?}"))
        .iter()
        .map(|entry| {
            let field = |name: &str| {
                entry
                    .get(name)
                    .and_then(Json::as_str)
                    .unwrap_or_else(|| panic!("{name} is a string: {entry:?}"))
                    .to_string()
            };
            (field("model"), field("route"), field("origin"))
        })
        .collect()
}

#[test]
fn the_plan_resolves_routes_and_the_legacy_alias_in_priority_order() {
    let root = fixture_root("resolved", MODELS_RESOLVED);
    let root_str = root.to_str().unwrap_or_else(|| panic!("utf-8 root"));
    let (code, report) = report_of(&run(&["models", "plan", "--root", root_str]));
    assert_eq!(code, 0);

    let keys: Vec<String> = report
        .as_object()
        .unwrap_or_else(|| panic!("a JSON object"))
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        keys,
        vec!["ok", "version", "explicit", "plan"],
        "exactly the four keys"
    );
    assert_eq!(report.get("ok").and_then(Json::as_bool), Some(true));
    assert_eq!(
        report.get("explicit"),
        Some(&Json::Null),
        "the key stands, null: no selection"
    );
    let entries = plan_entries(&report);
    assert_eq!(
        entries,
        vec![
            (
                "prov/a".to_string(),
                "subscription".to_string(),
                "primary".to_string()
            ),
            (
                "prov/b".to_string(),
                "subscription".to_string(),
                "fallback".to_string()
            ),
        ],
        "the alias resolves, the provider's route rides: {entries:?}"
    );
}

#[test]
fn an_explicit_selection_stands_alone() {
    let root = fixture_root("explicit", MODELS_RESOLVED);
    let root_str = root.to_str().unwrap_or_else(|| panic!("utf-8 root"));
    let (code, report) = report_of(&run(&[
        "models", "plan", "--root", root_str, "--model", "bare-old",
    ]));
    assert_eq!(code, 0);
    assert_eq!(
        report.get("explicit").and_then(Json::as_str),
        Some("bare-old")
    );
    let entries = plan_entries(&report);
    assert_eq!(
        entries,
        vec![(
            "prov/b".to_string(),
            "subscription".to_string(),
            "explicit".to_string(),
        )],
        "the selection resolves through the alias, the chain not walked: {entries:?}"
    );
}

#[test]
fn an_unresolvable_selection_and_a_cycle_fail_with_exit_two() {
    let root = fixture_root("ghost", MODELS_RESOLVED);
    let root_str = root.to_str().unwrap_or_else(|| panic!("utf-8 root"));
    let (code, report) = report_of(&run(&[
        "models", "plan", "--root", root_str, "--model", "ghost",
    ]));
    assert_eq!(code, 2, "never a silent fallback");
    assert_eq!(report.get("ok").and_then(Json::as_bool), Some(false));
    let errors = report
        .get("errors")
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("the errors are an array: {report:?}"));
    assert!(
        errors.iter().any(|e| e
            .as_str()
            .is_some_and(|t| t.contains("explicit model selection"))),
        "{errors:?}"
    );

    // The cycle fixture: every path reads as a problem, not a plan.
    let root = fixture_root("cycle", MODELS_CYCLE);
    let root_str = root.to_str().unwrap_or_else(|| panic!("utf-8 root"));
    let (code, report) = report_of(&run(&["models", "plan", "--root", root_str]));
    assert_eq!(code, 2);
    assert_eq!(report.get("ok").and_then(Json::as_bool), Some(false));
    let errors = report
        .get("errors")
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("the errors are an array: {report:?}"));
    assert!(
        errors
            .iter()
            .any(|e| e.as_str().is_some_and(|t| t.contains("cycles"))),
        "{errors:?}"
    );
}

#[test]
fn the_committed_definition_plans_with_routes() {
    // The real definition resolves: the subscription route rides the
    // first entry, the plan is the chain the runs walk.
    let root = repo_root();
    let root_str = root.to_str().unwrap_or_else(|| panic!("utf-8 root"));
    let (code, report) = report_of(&run(&["models", "plan", "--root", root_str]));
    assert_eq!(code, 0);
    let entries = plan_entries(&report);
    let first = entries
        .first()
        .unwrap_or_else(|| panic!("the plan is not empty: {entries:?}"));
    assert_eq!(
        first.1, "subscription",
        "the committed route rides: {entries:?}"
    );
    assert_eq!(first.2, "primary");

    // And the version in the line is the loader's version.
    let (_, _, version) = match load_factory(&repo_root()) {
        Ok(loaded) => loaded,
        Err(e) => panic!("the committed definition loads: {e:?}"),
    };
    assert_eq!(
        report.get("version").and_then(Json::as_str),
        Some(version.as_str())
    );
}
