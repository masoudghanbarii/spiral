//! spiral-core::supersession — the async request supersession utility (issue #353).
//!
//! The desktop app continuously fetches data from the local JSON API to populate
//! the fleet list, item timeline, live run view, and command palette. These fetches
//! are asynchronous and can overlap: a user navigating quickly between views, or the
//! app polling on a timer while the user also triggers a manual refresh, can produce
//! out-of-order responses. Without a supersession mechanism, a slow response from an
//! earlier request can overwrite state that was already updated by a newer, faster response.
//!
//! This module provides a reusable `RequestSupersession` struct that assigns a monotonically
//! increasing sequence number (generation token) to each outgoing request. When a response
//! arrives, the caller checks whether its token is still the latest; if not, the response
//! is discarded. Loading indicators are tied to the same generation token so that a superseded
//! request's completion does not leave a spinner stuck.
//!
//! # Usage
//!
//! ```ignore
//! use spiral_core::supersession::RequestSupersession;
//!
//! let mut supersession = RequestSupersession::new();
//!
//! // When initiating a request:
//! let token = supersession.begin();
//! send_request(token);
//!
//! // When a response arrives:
//! fn on_response(token: u64, data: MyData, supersession: &RequestSupersession) {
//!     if supersession.is_latest(token) {
//!         // Apply data to state
//!     }
//!     // If not latest, discard
//! }
//! ```

/// A monotonically increasing counter for async request supersession.
///
/// Each call to [`begin`](Self::begin) increments the counter and returns the current
/// token. The caller stores this token alongside the request. When the response arrives,
/// [`is_latest`](Self::is_latest) checks whether the token is still the most recent one
/// issued; if not, the response should be discarded.
#[derive(Debug, Clone)]
pub struct RequestSupersession {
    next_token: u64,
}

impl RequestSupersession {
    /// Create a new supersession counter starting at zero.
    pub fn new() -> Self {
        Self { next_token: 0 }
    }

    /// Begin a new request: increment the counter and return the current token.
    ///
    /// The returned token can be used to check whether the request's response is still
    /// the latest one when it arrives.
    pub fn begin(&mut self) -> u64 {
        let token = self.next_token;
        self.next_token += 1;
        token
    }

    /// Check whether a given token is still the latest issued.
    ///
    /// Returns `true` if the token is the most recent one (i.e., no newer request has
    /// been initiated since). Returns `false` if the token has been superseded by a
    /// newer request.
    pub fn is_latest(&self, token: u64) -> bool {
        token == self.next_token - 1
    }
}

impl Default for RequestSupersession {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_starts_at_zero() {
        let s = RequestSupersession::new();
        assert_eq!(s.next_token, 0);
    }

    #[test]
    fn test_begin_increments_and_returns_token() {
        let mut s = RequestSupersession::new();
        assert_eq!(s.begin(), 0);
        assert_eq!(s.begin(), 1);
        assert_eq!(s.begin(), 2);
    }

    #[test]
    fn test_is_latest_for_current_token() {
        let mut s = RequestSupersession::new();
        let token = s.begin();
        assert!(s.is_latest(token));
    }

    #[test]
    fn test_is_latest_for_superseded_token() {
        let mut s = RequestSupersession::new();
        let old_token = s.begin();
        let _new_token = s.begin();
        assert!(!s.is_latest(old_token));
        assert!(s.is_latest(_new_token));
    }

    #[test]
    fn test_supersession_with_concurrent_requests() {
        // Simulate two overlapping requests where the first is slower.
        let mut s = RequestSupersession::new();
        let req1_token = s.begin();
        let req2_token = s.begin();

        // Second request completes first.
        assert!(s.is_latest(req2_token));

        // First request completes later, but is superseded.
        assert!(!s.is_latest(req1_token));
    }

    #[test]
    fn test_loading_indicator_not_stuck() {
        // Simulate a request that is superseded, then verify that the loading indicator
        // is not stuck after the newer request completes.
        let mut s = RequestSupersession::new();
        let mut loading = false;

        // Request 1 starts.
        let token1 = s.begin();
        loading = true;

        // Request 2 starts (supersedes request 1).
        let token2 = s.begin();

        // Request 2 completes.
        if s.is_latest(token2) {
            loading = false; // Clear loading flag.
        }

        // Request 1 completes (superseded).
        if s.is_latest(token1) {
            // This should not execute.
            panic!("Superseded request should not update state");
        }

        // Loading should be false (cleared by request 2).
        assert!(!loading);
    }

    #[test]
    fn test_secondary_state_writes_guarded() {
        // Simulate a superseded request that would write error state or secondary flags.
        let mut s = RequestSupersession::new();
        let mut error_flag = false;
        let mut timestamp = 0;

        // Request 1 starts.
        let token1 = s.begin();

        // Request 2 starts (supersedes request 1).
        let token2 = s.begin();

        // Request 2 completes successfully.
        if s.is_latest(token2) {
            error_flag = false;
            timestamp = 100;
        }

        // Request 1 completes with error (superseded).
        if s.is_latest(token1) {
            // These writes should not happen.
            error_flag = true;
            timestamp = 50;
        }

        // Error flag should remain false, timestamp should be 100.
        assert!(!error_flag);
        assert_eq!(timestamp, 100);
    }
}