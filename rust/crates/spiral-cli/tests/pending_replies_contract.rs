//! Pending-replies contract tests (issue #1605): the correlation-key
//! fold, submit disablement, timeout→failed, retry-by-id, and the
//! selection/focus survival across settle/retry.
//!
//! These tests exercise the `PendingReplies` store and the HTTP routes
//! that expose it. They verify the five regression scenarios the issue
//! names:
//!
//! 1. Host reply before queue update — no flicker (the record settles
//!    in place, not removed-then-re-added).
//! 2. Retry re-sends the original id, no duplicate content.
//! 3. Submit disabled during send (single in-flight per target).
//! 4. Selection/focus survive settle/retry (the record stays in the
//!    snapshot, state changes in place).
//! 5. No-host-response → failed after timeout (the lazy sweep marks
//!    stuck-sending records as failed).

use serde_json::{json, Value};
use spiral_cli::serve::Request;
use spiral_cli::serve::{
    api_pending_replies_list, api_pending_retry, api_pending_settle, api_pending_submit,
    PendingReplies, PENDING_TIMEOUT_S,
};

/// Helper: build a minimal `Request` with a JSON body.
fn make_request(body: &str) -> Request {
    Request {
        method: "POST".to_string(),
        path: String::new(),
        body: body.as_bytes().to_vec(),
        too_large: false,
        headers: Vec::new(),
    }
}

/// Helper: extract the JSON body from a full HTTP response (the
/// `send()` helper returns headers + body; tests only want the body).
fn http_body(resp: &[u8]) -> &[u8] {
    match resp.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(pos) => &resp[pos + 4..],
        None => resp, // No headers found; return the whole thing.
    }
}

/// Test 1: Host reply before queue update — no flicker.
///
/// The record is submitted (sending), then settled by its correlation
/// key before any "queue update" (a second snapshot read). The snapshot
/// shows the record as `confirmed` in place — no removal, no re-add,
/// no flicker.
#[test]
fn test_host_reply_before_queue_update_no_flicker() {
    let store = PendingReplies::new();
    let now = 1000.0;

    // Submit a reply.
    let (id, correlation_key) = store.submit("item#1", "Hello, world!", now);
    assert_eq!(id, "p1");
    assert_eq!(correlation_key, "corr-p1");

    // The record is sending.
    let snapshot = store.snapshot(now);
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0]["state"], json!("sending"));
    assert_eq!(snapshot[0]["id"], json!("p1"));

    // The host event arrives (settle by correlation key).
    assert!(store.settle(&correlation_key));

    // The record is confirmed — settled in place, no flicker.
    let snapshot = store.snapshot(now + 1.0);
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0]["state"], json!("confirmed"));
    assert_eq!(snapshot[0]["id"], json!("p1"));
    assert_eq!(snapshot[0]["content"], json!("Hello, world!"));

    // The target slot is freed (a new submit of the same target is
    // allowed).
    assert!(!store.is_target_in_flight("item#1"));
}

/// Test 2: Retry re-sends the original id, no duplicate.
///
/// A record is submitted, times out (failed), then retried by its id.
/// The retry re-sends the original content under the same id — no new
/// record, no duplicate content.
#[test]
fn test_retry_resends_original_id_no_duplicate() {
    let store = PendingReplies::new();
    let now = 1000.0;

    // Submit a reply.
    let (id, _) = store.submit("item#1", "Original content", now);
    assert_eq!(id, "p1");

    // Force it to failed (simulate timeout by manipulating the clock).
    let future = now + PENDING_TIMEOUT_S + 1.0;
    let snapshot = store.snapshot(future);
    assert_eq!(snapshot[0]["state"], json!("failed"));

    // Retry by id.
    let (retry_id, retry_corr) = store.retry(&id, future + 10.0).unwrap();
    assert_eq!(retry_id, "p1"); // Same id, no duplicate.
    assert_eq!(retry_corr, "corr-p1"); // Same correlation key pattern.

    // The record is sending again with the original content.
    let snapshot = store.snapshot(future + 11.0);
    assert_eq!(snapshot.len(), 1); // Still one record, no duplicate.
    assert_eq!(snapshot[0]["id"], json!("p1"));
    assert_eq!(snapshot[0]["state"], json!("sending"));
    assert_eq!(snapshot[0]["content"], json!("Original content"));

    // The target slot is re-reserved.
    assert!(store.is_target_in_flight("item#1"));
}

/// Test 3: Submit disabled during send (single in-flight per target).
///
/// A second submit of the same target while the first is still sending
/// supersedes the older record. The dashboard disables the submit
/// button, but the server enforces this too.
#[test]
fn test_submit_disabled_during_send_single_inflight() {
    let store = PendingReplies::new();
    let now = 1000.0;

    // Submit the first reply.
    let (id1, _corr1) = store.submit("item#1", "First reply", now);
    assert!(store.is_target_in_flight("item#1"));

    // Submit the second reply of the same target (supersedes the first).
    let (id2, corr2) = store.submit("item#1", "Second reply", now + 1.0);
    assert_ne!(id1, id2);

    // The first record is superseded.
    let snapshot = store.snapshot(now + 2.0);
    assert_eq!(snapshot.len(), 2);

    let rec1 = snapshot.iter().find(|r| r["id"] == json!("p1")).unwrap();
    let rec2 = snapshot.iter().find(|r| r["id"] == json!("p2")).unwrap();

    assert_eq!(rec1["state"], json!("superseded"));
    assert_eq!(rec2["state"], json!("sending"));

    // The target slot now points to the second record.
    assert!(store.is_target_in_flight("item#1"));

    // Settling the second record frees the slot.
    assert!(store.settle(&corr2));
    assert!(!store.is_target_in_flight("item#1"));
}

/// Test 4: Selection/focus survive settle/retry.
///
/// The record stays in the snapshot across state transitions — the
/// dashboard's selection and focus (which key off the record id) are
/// preserved. No removal-then-re-add, no id change.
#[test]
fn test_selection_focus_survive_settle_retry() {
    let store = PendingReplies::new();
    let now = 1000.0;

    // Submit a reply.
    let (id, corr) = store.submit("item#1", "Focus test", now);
    let snapshot = store.snapshot(now);
    assert_eq!(snapshot[0]["id"], json!(id));

    // Settle it.
    assert!(store.settle(&corr));
    let snapshot = store.snapshot(now + 1.0);
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0]["id"], json!(id)); // Same id, selection preserved.
    assert_eq!(snapshot[0]["state"], json!("confirmed"));

    // Now submit a second record (the first is confirmed and stays).
    let (id2, _) = store.submit("item#2", "Second focus test", now + 2.0);
    let future = now + PENDING_TIMEOUT_S + 10.0;
    let snapshot = store.snapshot(future);
    assert_eq!(snapshot.len(), 2);

    // The second record is swept to failed (it was sending past the timeout).
    let rec2 = snapshot.iter().find(|r| r["id"] == json!(id2)).unwrap();
    assert_eq!(rec2["state"], json!("failed"));

    // The first record is still confirmed (settle is final).
    let rec1 = snapshot.iter().find(|r| r["id"] == json!(id)).unwrap();
    assert_eq!(rec1["state"], json!("confirmed"));

    // Retry the second record.
    let (retry_id, _) = store.retry(&id2, future + 1.0).unwrap();
    assert_eq!(retry_id, id2); // Same id, focus preserved.
    let snapshot = store.snapshot(future + 2.0);
    let rec2 = snapshot.iter().find(|r| r["id"] == json!(id2)).unwrap();
    assert_eq!(rec2["id"], json!(id2));
    assert_eq!(rec2["state"], json!("sending"));
}

/// Test 5: No-host-response → failed after timeout.
///
/// A record stuck in `sending` past [`PENDING_TIMEOUT_S`] is marked
/// `failed` by the lazy sweep on the next snapshot read. The record
/// retains its id for retry-by-id.
#[test]
fn test_no_host_response_failed_after_timeout() {
    let store = PendingReplies::new();
    let now = 1000.0;

    // Submit a reply.
    let (id, _) = store.submit("item#1", "Timeout test", now);

    // Immediately after: still sending.
    let snapshot = store.snapshot(now + 1.0);
    assert_eq!(snapshot[0]["state"], json!("sending"));
    assert!(snapshot[0]["timeout_remaining_s"].is_f64());

    // After the timeout: the lazy sweep marks it failed.
    let future = now + PENDING_TIMEOUT_S + 1.0;
    let snapshot = store.snapshot(future);
    assert_eq!(snapshot[0]["state"], json!("failed"));
    assert!(snapshot[0]["retryable"].as_bool().unwrap());

    // The target slot is freed (the record failed, not confirmed).
    assert!(!store.is_target_in_flight("item#1"));

    // The record can be retried.
    let (retry_id, _) = store.retry(&id, future + 10.0).unwrap();
    assert_eq!(retry_id, id);
    let snapshot = store.snapshot(future + 11.0);
    assert_eq!(snapshot[0]["state"], json!("sending"));
}

/// Test 6 (bonus): The HTTP routes work end-to-end.
///
/// Submit → settle → list, all through the API handlers. The retry
/// path is covered by the store-level tests (2 and 5); the handler
/// is a thin wrapper that delegates to `store.retry`.
#[test]
fn test_http_routes_end_to_end() {
    let store = PendingReplies::new();

    // Submit via the API handler.
    let req = make_request(r#"{"target":"item#1","content":"HTTP test"}"#);
    let resp = api_pending_submit(&store, &req);
    let body = http_body(&resp);
    let resp_json: Value = serde_json::from_slice(body).unwrap();
    assert_eq!(resp_json["ok"], json!(true));
    assert!(resp_json["id"].is_string());
    assert!(resp_json["correlation_key"].is_string());

    let id = resp_json["id"].as_str().unwrap();
    let corr = resp_json["correlation_key"].as_str().unwrap();

    // Settle via the API handler.
    let settle_req = make_request(&format!(r#"{{"correlation_key":"{corr}"}}"#));
    let settle_resp = api_pending_settle(&store, &settle_req);
    let settle_body = http_body(&settle_resp);
    let settle_json: Value = serde_json::from_slice(settle_body).unwrap();
    assert_eq!(settle_json["ok"], json!(true));

    // List via the API handler.
    let list_resp = api_pending_replies_list(&store);
    let list_body = http_body(&list_resp);
    let list_json: Value = serde_json::from_slice(list_body).unwrap();
    assert_eq!(list_json["records"].as_array().unwrap().len(), 1);
    assert_eq!(list_json["records"][0]["state"], json!("confirmed"));
    assert_eq!(list_json["records"][0]["id"], json!(id));

    // Settle a non-existent correlation key → 404.
    let bad_settle_req = make_request(r#"{"correlation_key":"corr-nonexistent"}"#);
    let bad_settle_resp = api_pending_settle(&store, &bad_settle_req);
    let bad_settle_body = http_body(&bad_settle_resp);
    let bad_settle_json: Value = serde_json::from_slice(bad_settle_body).unwrap();
    assert_eq!(bad_settle_json["error"], json!("not_found"));

    // Retry a non-existent id → 404.
    let bad_retry_resp = api_pending_retry(&store, "p999");
    let bad_retry_body = http_body(&bad_retry_resp);
    let bad_retry_json: Value = serde_json::from_slice(bad_retry_body).unwrap();
    assert_eq!(bad_retry_json["error"], json!("not_found"));

    // Retry a confirmed record → 409.
    let retry_confirmed_resp = api_pending_retry(&store, id);
    let retry_confirmed_body = http_body(&retry_confirmed_resp);
    let retry_confirmed_json: Value = serde_json::from_slice(retry_confirmed_body).unwrap();
    assert_eq!(retry_confirmed_json["error"], json!("not_retryable"));
}
