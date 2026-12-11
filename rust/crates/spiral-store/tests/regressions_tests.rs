//! Acceptance tests for the regression ledger (issue #35, ADR-0001
//! D12): file placement, the line's field order, the duplicate
//! `(cause, kind, evidence)` dropped, and owner-only permissions.

use spiral_core::span::ItemRef;
use spiral_store::regressions::{append_regression, ledger_path, RegressionLine};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary store home, unique per construction (process id + counter),
/// removed on drop — even when the test body panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-regressions-test-{}-{}-{label}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
        ));
        TempHome { path }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).expect("a valid item ref")
}

fn line(cause: &str, kind: &str, evidence: u64) -> RegressionLine {
    RegressionLine {
        cause: cause.into(),
        kind: kind.into(),
        evidence,
        criteria: String::from("works when the gate is red"),
        sha: Some(String::from("ba5eba11cafe")),
    }
}

/// The file sits in `regressions/<owner>__<repo>.jsonl`, one file per
/// repo, items of the same repo sharing it (issue #35).
#[test]
fn the_ledger_lives_per_repo_in_regressions() {
    let home = TempHome::new("placement");
    let sp = item("octo/sp#16");
    assert_eq!(
        ledger_path(&home.path, &sp),
        home.path.join("regressions").join("octo__sp.jsonl")
    );
    append_regression(&home.path, &sp, &line("octo/sp#16", "reopened", 16))
        .expect("the line appends");
    let other = item("octo/sp#7");
    append_regression(&home.path, &other, &line("octo/sp#7", "reverted", 45))
        .expect("the other item's line appends into the same file");
    assert_eq!(
        ledger_path(&home.path, &other),
        ledger_path(&home.path, &sp),
        "one file per repo"
    );
    let content = fs::read_to_string(ledger_path(&home.path, &sp)).unwrap();
    assert_eq!(content.lines().count(), 2);
}

/// One line as JSON in the spec's field order (`cause`, `kind`,
/// `evidence`, `criteria`, `sha`), a missing SHA serialising as no
/// field (issue #35).
#[test]
fn a_line_is_written_with_its_criteria_and_sha() {
    let home = TempHome::new("line-shape");
    let it = item("octo/sp#16");
    append_regression(&home.path, &it, &line("octo/sp#16", "reopened", 16))
        .expect("the line appends");
    let content = fs::read_to_string(ledger_path(&home.path, &it)).unwrap();
    let line_text = content.lines().next().unwrap();
    let value: serde_json::Value = serde_json::from_str(line_text).unwrap();
    let keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, vec!["cause", "kind", "evidence", "criteria", "sha"]);
    assert_eq!(value["cause"], "octo/sp#16");
    assert_eq!(value["kind"], "reopened");
    assert_eq!(value["evidence"], 16);
    assert_eq!(value["criteria"], "works when the gate is red");
    assert_eq!(value["sha"], "ba5eba11cafe");

    // A line without a SHA carries no `sha` field at all.
    let plain = RegressionLine {
        cause: String::from("octo/sp#16"),
        kind: String::from("follow_up"),
        evidence: 90,
        criteria: String::new(),
        sha: None,
    };
    append_regression(&home.path, &it, &plain).expect("the second line appends");
    let content = fs::read_to_string(ledger_path(&home.path, &it)).unwrap();
    let second = content.lines().nth(1).unwrap();
    let value: serde_json::Value = serde_json::from_str(second).unwrap();
    assert!(value.get("sha").is_none(), "no sha, no field");
}

/// The same `(cause, kind, evidence)` offered again — a second linking
/// pass always is — writes nothing (issue #35 acceptance: a pass run
/// twice appends one line per link).
#[test]
fn a_repeat_of_cause_kind_evidence_writes_nothing() {
    let home = TempHome::new("dedup");
    let it = item("octo/sp#16");
    assert!(
        append_regression(&home.path, &it, &line("octo/sp#16", "reopened", 16))
            .expect("the first append is new"),
        "newly appended"
    );
    let again = RegressionLine {
        criteria: String::from("edited later"),
        ..line("octo/sp#16", "reopened", 16)
    };
    assert!(
        !append_regression(&home.path, &it, &again).expect("the repeat appends nothing"),
        "the same cause, kind and evidence is already recorded"
    );
    // A different evidence number of the same cause is a different line.
    assert!(
        append_regression(&home.path, &it, &line("octo/sp#16", "reopened", 17))
            .expect("the different line appends"),
        "a different evidence appends"
    );
    let content = fs::read_to_string(ledger_path(&home.path, &it)).unwrap();
    assert_eq!(content.lines().count(), 2, "the repeat wrote nothing");
}

/// The directory is created `0700` and the file `0600` (ADR-0001 D12),
/// and a directory left too open by an earlier version is tightened.
#[test]
fn the_ledger_is_owner_only() {
    let home = TempHome::new("modes");
    let it = item("octo/sp#16");
    append_regression(&home.path, &it, &line("octo/sp#16", "reopened", 16))
        .expect("the line appends");
    let dir = home.path.join("regressions");
    let mode = |path: &std::path::Path| -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    };
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&ledger_path(&home.path, &it)), 0o600);

    // A pre-existing directory left group-readable is tightened before
    // the next append (trace.rs's `enforce_dir_mode` behaviour).
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    append_regression(&home.path, &it, &line("octo/sp#16", "reverted", 45))
        .expect("the second line appends");
    assert_eq!(mode(&dir), 0o700, "tightened back");
}

/// A malformed line in the ledger cannot match, and does not stop the
/// appends (reader tolerance, ADR-0001 D4): the new line still lands.
#[test]
fn a_malformed_line_never_matches() {
    let home = TempHome::new("malformed");
    let it = item("octo/sp#16");
    fs::create_dir_all(home.path.join("regressions")).unwrap();
    fs::write(
        ledger_path(&home.path, &it),
        "not json at all\n{\"cause\": \"octo/sp#16\"}\n",
    )
    .unwrap();
    assert!(
        append_regression(&home.path, &it, &line("octo/sp#16", "reopened", 16))
            .expect("the line appends"),
        "the partial object without kind or evidence does not match"
    );
    let content = fs::read_to_string(ledger_path(&home.path, &it)).unwrap();
    assert_eq!(content.lines().count(), 3);
}
