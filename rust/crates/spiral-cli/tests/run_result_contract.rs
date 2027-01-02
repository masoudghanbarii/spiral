//! Route contract test for the run result endpoint (issue #2033):
//! `GET /api/runs/{item}/result` returns the workflow's top-level output
//! for finished runs. The result is persisted only at terminal states
//! (merged, released, closed, failed, rolled back); parked or suspended
//! runs have no result. Pre-existing bad-shape rows (step-shaped records)
//! are normalized at read time.

use spiral_store::run_results::{write_result, RunOutput};
use tempfile::TempDir;

/// Test that the result can be written and read back.
#[test]
fn write_and_read_result_roundtrip() {
    let temp_dir = TempDir::new().unwrap();
    let root = temp_dir.path();
    let item = "owner/repo#123";
    let run = 1;

    // Write a result.
    let output = RunOutput::new(serde_json::json!({
        "status": "success",
        "message": "done"
    }));
    write_result(root, item, run, output).unwrap();

    // Read it back.
    let stored = spiral_store::run_results::read_result(root, item, run)
        .unwrap()
        .expect("result should be stored");
    assert!(spiral_store::run_results::is_workflow_output(
        stored.as_value()
    ));
}

/// Test that a bad-shape row (step record) is rejected at read time.
#[test]
fn bad_shape_row_normalized_at_read() {
    let temp_dir = TempDir::new().unwrap();
    let root = temp_dir.path();
    let item = "owner/repo#123";
    let run = 1;

    // Write a bad-shape row (step record with span_id but no output).
    let bad_output = RunOutput::new(serde_json::json!({
        "span_id": "abc123",
        "kind": "step_finished",
        "status": "ok"
    }));
    write_result(root, item, run, bad_output).unwrap();

    // Read it back and normalize.
    let stored = spiral_store::run_results::read_result(root, item, run)
        .unwrap()
        .expect("result should be stored");

    // The normalization should reject the bad-shape row.
    assert!(spiral_store::run_results::normalize_result_row_for_output(&stored).is_none());
}

/// Test that a valid workflow output is accepted at read time.
#[test]
fn valid_workflow_output_accepted_at_read() {
    let temp_dir = TempDir::new().unwrap();
    let root = temp_dir.path();
    let item = "owner/repo#123";
    let run = 1;

    // Write a valid workflow output.
    let output = RunOutput::new(serde_json::json!({
        "status": "success",
        "message": "completed successfully"
    }));
    write_result(root, item, run, output).unwrap();

    // Read it back and normalize.
    let stored = spiral_store::run_results::read_result(root, item, run)
        .unwrap()
        .expect("result should be stored");

    // The normalization should accept the valid output.
    assert!(spiral_store::run_results::normalize_result_row_for_output(&stored).is_some());
}

/// Test that a missing result returns None.
#[test]
fn missing_result_returns_none() {
    let temp_dir = TempDir::new().unwrap();
    let root = temp_dir.path();
    let item = "owner/repo#123";
    let run = 999; // No result for this run.

    let result = spiral_store::run_results::read_result(root, item, run).unwrap();
    assert!(result.is_none());
}

/// Test that results are stored per-item and per-run.
#[test]
fn results_are_isolated_per_item_and_run() {
    let temp_dir = TempDir::new().unwrap();
    let root = temp_dir.path();
    let item1 = "owner/repo1#123";
    let item2 = "owner/repo2#456";
    let run1 = 1;
    let run2 = 2;

    // Write results for different items and runs.
    let output1 = RunOutput::new(serde_json::json!({"item": "1"}));
    let output2 = RunOutput::new(serde_json::json!({"item": "2"}));
    write_result(root, item1, run1, output1).unwrap();
    write_result(root, item2, run2, output2).unwrap();

    // Read them back and verify isolation.
    let stored1 = spiral_store::run_results::read_result(root, item1, run1)
        .unwrap()
        .expect("result should be stored");
    let stored2 = spiral_store::run_results::read_result(root, item2, run2)
        .unwrap()
        .expect("result should be stored");

    assert_ne!(stored1, stored2);
    assert_eq!(stored1.as_value()["item"], "1");
    assert_eq!(stored2.as_value()["item"], "2");
}
