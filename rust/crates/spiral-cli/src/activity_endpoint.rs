//! Live activity endpoint for the dashboard (issue #1857).
//!
//! Exposes `/api/runs/{item}/activity` to surface in-flight tool calls
//! and their streaming arguments in the dashboard.

use serde_json::{json, Value};

/// GET /api/runs/{item}/activity — the live activity model for one run.
/// Returns the current items (text, thinking, tool calls) with their
/// streaming content and finalization state.
pub fn api_run_activity(item_text: &str, _query: &str) -> Vec<u8> {
    let json_response = |code: u16, value: Value| {
        let body = value.to_string();
        let mut response = format!(
            "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            code,
            body.len(),
            body
        )
        .into_bytes();
        response
    };

    // For now, return a stub response. The actual implementation will
    // integrate with the spiral-activity crate's ActivityModel.
    // This will be expanded in a follow-up commit to wire in the
    // stream adapter and maintain per-run state.
    json_response(
        200,
        json!({
            "ok": true,
            "item": item_text,
            "items": [],
            "message": "activity model integration pending"
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_endpoint_returns_stub() {
        let result = api_run_activity("item#123", "");
        assert!(!result.is_empty());
    }
}