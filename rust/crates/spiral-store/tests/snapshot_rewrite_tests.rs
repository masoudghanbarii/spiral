//! Regression and end-to-end tests for guarded workflow snapshot rewrites
//! (issue #4936).
//!
//! Every known pitfall in the issue has a regression test that compares
//! the stored snapshot bytes on disk before and after a rejected request.

use serde_json::{json, Value};
use spiral_core::time_travel::{
    PathError, ResolveError, RewriteError, RewriteRequest, RunSnapshot, RunStatus, StepChange,
    StepNode, StepPath, TerminalOverride,
};
use spiral_store::snapshot_rewrite::{RunSnapshotStore, SnapshotRewriteError};
use spiral_store::trace::TraceStore;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Temporary store home, removed on drop even when a test panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Self {
            path: std::env::temp_dir().join(format!(
                "spiral-snap-rewrite-{}-{nanos}-{label}-{id}",
                std::process::id()
            )),
        }
    }

    fn store(&self) -> Result<TraceStore, std::io::Error> {
        TraceStore::open(&self.path)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// A non-trivial nested run: three top-level steps, deeper nesting under
/// `test`, so first-segment-only guards and later-step truncation bugs
/// both show up immediately.
fn rich_snapshot(run_id: u64, status: RunStatus) -> RunSnapshot {
    RunSnapshot::new(
        run_id,
        status,
        vec![
            StepNode::new("build", "completed")
                .with_detail(json!({"binary": "spiral"}))
                .with_children(vec![
                    StepNode::new("compile", "completed")
                        .with_children(vec![StepNode::new("codegen", "completed")]),
                    StepNode::new("lint", "completed"),
                ]),
            StepNode::new("test", "completed").with_children(vec![
                StepNode::new("unit", "completed").with_detail(json!({"passed": 120})),
                StepNode::new("integration", "completed"),
            ]),
            StepNode::new("deploy", "completed").with_detail(json!({"env": "prod"})),
        ],
    )
    .with_factory("0123456789ab")
}

fn seed(store: &TraceStore, snapshot: &RunSnapshot) -> Result<(), Box<dyn std::error::Error>> {
    store.create_run_snapshot(snapshot)?;
    Ok(())
}

fn stored_bytes(store: &TraceStore, run_id: u64) -> Result<Vec<u8>, std::io::Error> {
    store.run_snapshot_bytes(run_id)?.ok_or(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "expected snapshot file to exist",
    ))
}

fn load(store: &TraceStore, run_id: u64) -> Result<RunSnapshot, Box<dyn std::error::Error>> {
    Ok(store
        .run_snapshots()
        .load_snapshot(run_id)?
        .ok_or("expected snapshot to load")?)
}

/// Map each step path in the stored JSON to its `(status, detail)` so a
/// reported `changed_steps` / `unchanged_steps` list can be checked
/// against reality, not against the rewrite's own bookkeeping.
fn step_fields_from_value(value: &Value) -> BTreeMap<String, (String, Value)> {
    fn walk(nodes: &[Value], prefix: &str, out: &mut BTreeMap<String, (String, Value)>) {
        for node in nodes {
            let id = node.get("id").and_then(Value::as_str).unwrap_or("");
            let status = node
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let detail = node.get("detail").cloned().unwrap_or(Value::Null);
            let path = if prefix.is_empty() {
                id.to_string()
            } else {
                format!("{prefix}/{id}")
            };
            out.insert(path.clone(), (status, detail));
            if let Some(children) = node.get("children").and_then(Value::as_array) {
                walk(children, &path, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    if let Some(steps) = value.get("steps").and_then(Value::as_array) {
        walk(steps, "", &mut out);
    }
    out
}

// ── Pitfall 1: first-segment-only validation lets unknown tails through ──────

#[test]
fn valid_first_segment_with_unknown_tail_is_rejected_and_snapshot_unchanged() -> TestResult {
    let home = TempHome::new("unknown-tail");
    let store = home.store()?;
    seed(&store, &rich_snapshot(7, RunStatus::Running))?;
    let before = stored_bytes(&store, 7)?;

    for (path, expected_unknown, expected_index) in [
        ("build/unknown", "unknown", 1),
        ("test/unit/missing-deeper", "missing-deeper", 2),
        ("test/nonexistent/sub", "nonexistent", 1),
        ("build/compile/codegen/extra", "extra", 3),
    ] {
        let err = store
            .rewrite_run_snapshot_path(7, path, StepChange::status("failed"), None)
            .err()
            .ok_or("expected rejection of unknown tail")?;
        assert!(err.snapshot_unmodified());
        assert!(err.is_rejection());
        let msg = err.to_string();
        assert!(
            msg.contains(expected_unknown),
            "error {msg:?} must name first unknown segment {expected_unknown:?}"
        );
        assert!(
            msg.contains(&expected_index.to_string()),
            "error {msg:?} should include segment position {expected_index}"
        );
        assert!(
            msg.contains("unmodified"),
            "error {msg:?} must state snapshot state"
        );
        assert_eq!(stored_bytes(&store, 7)?, before, "bytes changed for {path}");
    }
    Ok(())
}

#[test]
fn unknown_first_segment_is_also_rejected_without_touching_disk() -> TestResult {
    let home = TempHome::new("unknown-root-seg");
    let store = home.store()?;
    seed(&store, &rich_snapshot(8, RunStatus::Running))?;
    let before = stored_bytes(&store, 8)?;

    let err = store
        .rewrite_run_snapshot_path(8, "ghost/build", StepChange::status("failed"), None)
        .err()
        .ok_or("expected rejection")?;
    assert!(matches!(
        err,
        SnapshotRewriteError::Rejected(RewriteError::Resolve(ResolveError::UnknownSegment {
            index: 0,
            ..
        }))
    ));
    assert_eq!(stored_bytes(&store, 8)?, before);
    Ok(())
}

// ── Pitfall 2: mutating before validating rewrites completed runs ────────────

#[test]
fn completed_run_remains_completed_and_byte_identical_after_rejected_rewrite() -> TestResult {
    let home = TempHome::new("completed-run");
    let store = home.store()?;
    seed(&store, &rich_snapshot(99, RunStatus::Completed))?;
    let before = stored_bytes(&store, 99)?;

    // Valid path, valid change, no override: must be rejected cleanly.
    let err = store
        .rewrite_run_snapshot_path(99, "build", StepChange::status("failed"), None)
        .err()
        .ok_or("completed run rewrite must fail")?;
    assert!(err.is_rejection());
    assert!(err.snapshot_unmodified());
    assert_eq!(err.code(), "terminal_run");
    assert!(err.to_string().contains("completed"));
    assert_eq!(stored_bytes(&store, 99)?, before);

    let after = load(&store, 99)?;
    assert_eq!(after.status, RunStatus::Completed);
    assert_eq!(after.steps[0].status, "completed");
    assert_eq!(after.version, 1);
    assert!(after.overrides.is_empty());

    // Failed and cancelled runs are terminal too.
    for (run_id, status) in [(100, RunStatus::Failed), (101, RunStatus::Cancelled)] {
        seed(&store, &rich_snapshot(run_id, status))?;
        let bytes = stored_bytes(&store, run_id)?;
        assert!(store
            .rewrite_run_snapshot_path(run_id, "test/unit", StepChange::status("completed"), None)
            .is_err());
        assert_eq!(stored_bytes(&store, run_id)?, bytes);
        assert_eq!(load(&store, run_id)?.status, status);
    }
    Ok(())
}

#[test]
fn path_resolution_errors_on_terminal_runs_also_leave_bytes_identical() -> TestResult {
    let home = TempHome::new("terminal-unknown-tail");
    let store = home.store()?;
    seed(&store, &rich_snapshot(55, RunStatus::Completed))?;
    let before = stored_bytes(&store, 55)?;

    // Unknown tail AND terminal: still rejected, still byte-identical.
    assert!(store
        .rewrite_run_snapshot_path(55, "build/not-a-step", StepChange::status("failed"), None,)
        .is_err());
    assert_eq!(stored_bytes(&store, 55)?, before);
    assert_eq!(load(&store, 55)?.status, RunStatus::Completed);
    Ok(())
}

// ── Explicit override is honored and recorded ────────────────────────────────

#[test]
fn explicit_override_on_terminal_run_is_recorded_and_preserves_later_steps() -> TestResult {
    let home = TempHome::new("override");
    let store = home.store()?;
    seed(&store, &rich_snapshot(77, RunStatus::Completed))?;
    let original = load(&store, 77)?;

    let report = store.rewrite_run_snapshot_path(
        77,
        "test/unit",
        StepChange::status("failed").with_detail(json!({"note": "flaky infra"})),
        Some(TerminalOverride::new(
            "release-captain",
            "postmortem correction",
        )),
    )?;

    assert!(report.override_applied);
    assert_eq!(report.changed_steps, vec!["test/unit".to_string()]);
    assert!(report.unchanged_steps.contains(&"test".to_string()));
    assert!(report
        .unchanged_steps
        .contains(&"test/integration".to_string()));
    assert!(report.unchanged_steps.contains(&"deploy".to_string()));

    let after = load(&store, 77)?;
    assert_eq!(
        after.status,
        RunStatus::Completed,
        "run status itself not flipped"
    );
    assert_eq!(after.version, original.version + 1);
    assert_eq!(after.overrides.len(), 1);
    let rec = &after.overrides[0];
    assert_eq!(rec.actor, "release-captain");
    assert_eq!(rec.reason, "postmortem correction");
    assert_eq!(rec.path, "test/unit");
    assert_eq!(rec.from_version, original.version);
    assert_eq!(after.steps[0], original.steps[0]);
    assert_eq!(after.steps[2], original.steps[2]);

    // A second rewrite WITHOUT override is still rejected, override or not.
    let persisted = stored_bytes(&store, 77)?;
    assert!(store
        .rewrite_run_snapshot_path(77, "deploy", StepChange::status("failed"), None)
        .is_err());
    assert_eq!(stored_bytes(&store, 77)?, persisted);

    // Blank override fields do not count as an explicit override.
    let err = store
        .rewrite_run_snapshot_path(
            77,
            "deploy",
            StepChange::status("failed"),
            Some(TerminalOverride::new("", "  ")),
        )
        .err()
        .ok_or("blank override must be rejected")?;
    assert_eq!(err.code(), "invalid_override");
    assert_eq!(stored_bytes(&store, 77)?, persisted);
    Ok(())
}

// ── Pitfall 3: rewriting an earlier step drops later step records ────────────

#[test]
fn rewrite_of_early_step_preserves_every_later_step_record() -> TestResult {
    let home = TempHome::new("later-steps");
    let store = home.store()?;
    let original = rich_snapshot(12, RunStatus::Running);
    seed(&store, &original)?;
    let before_bytes = stored_bytes(&store, 12)?;
    let before_json: Value = serde_json::from_slice(&before_bytes)?;

    let report =
        store.rewrite_run_snapshot_path(12, "build", StepChange::status("failed"), None)?;

    let after_bytes = stored_bytes(&store, 12)?;
    assert_ne!(after_bytes, before_bytes);
    let after_json: Value = serde_json::from_slice(&after_bytes)?;
    let after: RunSnapshot = serde_json::from_value(after_json.clone())?;

    // Later top-level step records are byte-for-byte identical in the JSON.
    assert_eq!(
        after.steps[1], original.steps[1],
        "test step record changed"
    );
    assert_eq!(
        after.steps[2], original.steps[2],
        "deploy step record changed"
    );
    assert_eq!(after.step_count(), original.step_count());
    // The target's own children and detail survive a status-only change.
    assert_eq!(after.steps[0].children, original.steps[0].children);
    assert_eq!(after.steps[0].detail, original.steps[0].detail);
    assert_eq!(after.steps[0].status, "failed");
    assert_eq!(after.factory, original.factory);

    // Report matches the real diff of the stored snapshots.
    let before_map = step_fields_from_value(&before_json);
    let after_map = step_fields_from_value(&after_json);
    assert_eq!(before_map.len(), after_map.len());
    let actual_changed: Vec<String> = before_map
        .iter()
        .filter(|(k, v)| after_map.get(*k).is_some_and(|a| a != *v))
        .map(|(k, _)| k.clone())
        .collect();
    assert_eq!(report.changed_steps, actual_changed);
    assert_eq!(
        report.unchanged_steps.len() + report.changed_steps.len(),
        original.step_count()
    );
    assert_eq!(report.version_before, 1);
    assert_eq!(report.version_after, 2);
    Ok(())
}

#[test]
fn nested_rewrite_preserves_siblings_children_and_later_top_level_steps() -> TestResult {
    let home = TempHome::new("nested-siblings");
    let store = home.store()?;
    let original = rich_snapshot(13, RunStatus::Running);
    seed(&store, &original)?;

    store.rewrite_run_snapshot_path(
        13,
        "build/compile/codegen",
        StepChange::detail(json!({"artifact": "v2"})),
        None,
    )?;
    let after = load(&store, 13)?;
    assert_eq!(
        after.steps[0].children[0].children[0].detail,
        json!({"artifact": "v2"})
    );
    assert_eq!(after.steps[0].children[0].status, "completed");
    assert_eq!(after.steps[0].children[1], original.steps[0].children[1]);
    assert_eq!(after.steps[1], original.steps[1]);
    assert_eq!(after.steps[2], original.steps[2]);
    Ok(())
}

// ── Pitfall 4 & 5: error truthfulness, empty/malformed paths ──────────────────

#[test]
fn empty_and_malformed_paths_never_resolve_to_run_root_and_change_nothing() -> TestResult {
    let home = TempHome::new("malformed-paths");
    let store = home.store()?;
    seed(&store, &rich_snapshot(21, RunStatus::Running))?;
    let before = stored_bytes(&store, 21)?;

    let malformed: &[&str] = &[
        "",
        "   ",
        "/",
        "//",
        "/build",
        "build/",
        "build//test",
        ".",
        "..",
        "build/.",
        "build/..",
        " build",
        "build ",
        "build/ unit",
        "build/\ttest",
        "build/\nstep",
    ];
    for raw in malformed {
        let err = store
            .rewrite_run_snapshot_path(21, raw, StepChange::status("failed"), None)
            .err()
            .ok_or_else(|| format!("malformed path {raw:?} was accepted"))?;
        assert_eq!(
            err.code(),
            "invalid_path",
            "path {raw:?} should fail path check"
        );
        assert!(err.snapshot_unmodified());
        assert!(err.is_rejection());
        assert!(err.to_string().contains("unmodified"));
        assert_eq!(
            stored_bytes(&store, 21)?,
            before,
            "bytes changed for {raw:?}"
        );
    }

    // Typed construction also refuses empty/malformed paths and never yields root.
    assert_eq!(StepPath::new(Vec::<String>::new()), Err(PathError::Empty));
    assert!(serde_json::from_str::<StepPath>("\"\"").is_err());

    let after = load(&store, 21)?;
    assert_eq!(after.steps.len(), 3);
    assert_eq!(after.version, 1);
    Ok(())
}

#[test]
fn run_mismatch_missing_snapshot_and_corrupt_file_all_leave_bytes_alone() -> TestResult {
    let home = TempHome::new("error-truth");
    let store = home.store()?;
    seed(&store, &rich_snapshot(31, RunStatus::Running))?;
    let before = stored_bytes(&store, 31)?;

    // Stored record's run id does not match the requested target run id.
    let mut other_run = rich_snapshot(999, RunStatus::Running);
    other_run.run_id = 999;
    fs::write(
        store.run_snapshots().snapshot_file_path(33),
        serde_json::to_vec_pretty(&other_run)?,
    )?;
    let mismatched_before = stored_bytes(&store, 33)?;
    let req = RewriteRequest::from_raw_path(33, "build", StepChange::status("failed"), None)?;
    let err = store
        .rewrite_run_snapshot(&req)
        .err()
        .ok_or("mismatched run id must be rejected")?;
    assert_eq!(err.code(), "run_mismatch");
    assert_eq!(stored_bytes(&store, 33)?, mismatched_before);
    assert_eq!(stored_bytes(&store, 31)?, before);
    assert!(err.to_string().contains("byte-identical"));

    // Missing snapshot.
    let missing_err = store
        .rewrite_run_snapshot_path(404, "build", StepChange::status("failed"), None)
        .err()
        .ok_or("missing run must fail")?;
    assert_eq!(missing_err.code(), "not_found");
    assert!(missing_err.snapshot_unmodified());
    assert!(store.run_snapshot_bytes(404)?.is_none());

    // Direct unguarded overwrite via create is refused and byte-identical.
    let dup_err = store
        .create_run_snapshot(&rich_snapshot(31, RunStatus::Failed))
        .err()
        .ok_or("create must not overwrite an existing snapshot")?;
    assert_eq!(dup_err.code(), "already_exists");
    assert_eq!(stored_bytes(&store, 31)?, before);

    // Corrupt stored file is never "repaired" by a partial write.
    let corrupt_path = store.run_snapshots().snapshot_file_path(32);
    fs::write(&corrupt_path, b"{not valid json")?;
    let corrupt_before = fs::read(&corrupt_path)?;
    let corrupt_err = store
        .rewrite_run_snapshot_path(32, "build", StepChange::status("failed"), None)
        .err()
        .ok_or("corrupt file must not be rewritten")?;
    assert_eq!(corrupt_err.code(), "corrupt_snapshot");
    assert_eq!(fs::read(&corrupt_path)?, corrupt_before);

    // Invalid proposed changes are rejected before any write too.
    let blank_status = store
        .rewrite_run_snapshot_path(31, "build", StepChange::status("   "), None)
        .err()
        .ok_or("blank status must be rejected")?;
    assert_eq!(blank_status.code(), "invalid_change");
    assert_eq!(stored_bytes(&store, 31)?, before);

    let no_op = store
        .rewrite_run_snapshot_path(31, "build", StepChange::default(), None)
        .err()
        .ok_or("empty change must be rejected")?;
    assert_eq!(no_op.code(), "invalid_change");
    assert_eq!(stored_bytes(&store, 31)?, before);
    Ok(())
}

#[test]
fn duplicate_sibling_ids_are_rejected_as_ambiguous_not_silently_guessed() -> TestResult {
    let home = TempHome::new("ambiguous");
    let store = home.store()?;
    let mut snap = rich_snapshot(61, RunStatus::Running);
    snap.steps[0]
        .children
        .push(StepNode::new("lint", "completed"));
    seed(&store, &snap)?;
    let before = stored_bytes(&store, 61)?;
    let err = store
        .rewrite_run_snapshot_path(61, "build/lint", StepChange::status("failed"), None)
        .err()
        .ok_or("ambiguous sibling id must be rejected")?;
    assert_eq!(err.code(), "unresolved_path");
    assert_eq!(stored_bytes(&store, 61)?, before);
    Ok(())
}

// ── Storage surface hygiene & end-to-end exercise ────────────────────────────

#[test]
fn snapshot_files_use_owner_only_permissions_and_atomic_replace_leaves_no_temp_files() -> TestResult
{
    let home = TempHome::new("perms");
    let store = home.store()?;
    seed(&store, &rich_snapshot(88, RunStatus::Running))?;
    for i in 0..10 {
        store.rewrite_run_snapshot_path(
            88,
            "test/unit",
            StepChange::detail(json!({"iteration": i})),
            None,
        )?;
    }
    let snaps = store.run_snapshots();
    let file_mode = fs::metadata(snaps.snapshot_file_path(88))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);
    let dir_mode = fs::metadata(snaps.home().join("run_snapshots"))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);

    let leftover: Vec<_> = fs::read_dir(snaps.home().join("run_snapshots"))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "88.json")
        .collect();
    assert!(leftover.is_empty(), "temp files left behind: {leftover:?}");
    assert_eq!(load(&store, 88)?.version, 11);
    Ok(())
}

/// Handoff step 12: end-to-end exercise of the rewrite surface on a
/// completed run through `TraceStore` and `RunSnapshotStore`.
#[test]
fn end_to_end_completed_run_rejected_and_reported_results_match_reality() -> TestResult {
    let home = TempHome::new("e2e");
    let trace_store = home.store()?;
    let completed = rich_snapshot(2026, RunStatus::Completed);
    trace_store.create_run_snapshot(&completed)?;

    let snapshots: RunSnapshotStore = trace_store.run_snapshots();
    let before_bytes = fs::read(snapshots.snapshot_file_path(2026))?;
    assert_eq!(
        trace_store.run_snapshot_bytes(2026)?.unwrap_or_default(),
        before_bytes
    );

    // Various callers on the same surface: all rejected, all truthful.
    for raw_path in ["build", "test/unit", "test/missing", "", "/"] {
        let result = trace_store.rewrite_run_snapshot_path(
            2026,
            raw_path,
            StepChange::status("failed"),
            None,
        );
        match result {
            Ok(report) => {
                return Err(format!("unexpectedly rewrote completed run: {report:?}").into())
            }
            Err(err) => {
                assert!(err.snapshot_unmodified());
                assert!(err.to_string().contains("unmodified"));
            }
        }
        assert_eq!(fs::read(snapshots.snapshot_file_path(2026))?, before_bytes);
        assert_eq!(
            load(&trace_store, 2026)?.status,
            RunStatus::Completed,
            "completed run must stay completed"
        );
    }
    assert_eq!(
        snapshots
            .load_snapshot(2026)?
            .unwrap_or_else(|| completed.clone()),
        completed
    );
    Ok(())
}
