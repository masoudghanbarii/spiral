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
//! use spiral_core::supersession::{Request, RequestSupersession};
//!
//! let mut supersession = RequestSupersession::new();
//!
//! // When initiating a request:
//! let token = supersession.begin();
//! send_request(token);
//!
//! // When a response arrives, wrapped in its ticket:
//! fn on_response(answer: Request<MyData>, supersession: &RequestSupersession) {
//!     if supersession.is_latest(answer.token) {
//!         // Apply answer.value to state, then:
//!         supersession.settle();
//!     }
//!     // If not latest, discard
//! }
//!
//! // The loading indicator reads from the same counter:
//! if supersession.loading() {
//!     show_spinner();
//! }
//! ```

/// A monotonically increasing counter for async request supersession,
/// tracking whether a response is still the latest and whether a request is
/// in flight (so a loading indicator never gets stuck).
///
/// Each call to [`begin`](Self::begin) increments the counter and returns the
/// current token, marking the request as in flight. When the response arrives,
/// [`is_latest`](Self::is_latest) checks whether the token is still the most
/// recent one issued; if so, [`settle`](Self::settle) clears the in-flight
/// marker, and [`loading`](Self::loading) reports whether any request is still
/// outstanding. If the response is stale, it is discarded without touching
/// state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestSupersession {
    next_token: u64,
    answered: bool,
}

/// A worker's answer to a request, tagged with the token the fold's
/// [`RequestSupersession::begin`](crate::supersession::RequestSupersession::begin)
/// handed out when the request went out. The fold checks the token before
/// applying `value`, so a stale answer never overwrites fresh data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request<T> {
    /// The generation token the request went out with.
    pub token: u64,
    /// The answer the worker returned.
    pub value: T,
}

impl<T> Request<T> {
    /// Wrap an answer with the token it belongs to.
    pub fn new(token: u64, value: T) -> Self {
        Self { token, value }
    }
}

impl Default for RequestSupersession {
    /// A fresh counter with nothing in flight: `new()`'s exact value.
    fn default() -> Self {
        Self::new()
    }
}

impl RequestSupersession {
    /// Create a new supersession counter starting at zero, with nothing in
    /// flight: `loading()` is `false` until the first [`begin`](Self::begin).
    pub fn new() -> Self {
        Self {
            next_token: 0,
            answered: true,
        }
    }

    /// Begin a new request: increment the counter, return the current token
    /// and mark the request in flight (`loading()` turns `true`).
    ///
    /// The returned token can be used to check whether the request's response
    /// is still the latest one when it arrives.
    pub fn begin(&mut self) -> u64 {
        let token = self.next_token;
        self.next_token += 1;
        self.answered = false;
        token
    }

    /// Check whether a given token is still the latest issued.
    ///
    /// Returns `true` if the token is the most recent one (i.e., no newer
    /// request has been initiated since). Returns `false` if the token has
    /// been superseded by a newer request.
    pub fn is_latest(&self, token: u64) -> bool {
        self.next_token > 0 && token == self.next_token - 1
    }

    /// The token the fold's next [`begin`](Self::begin) will hand out —
    /// the newest one so far, minus one. Exposed for tests that pin the
    /// token an answer or effect must carry.
    pub fn latest_token(&self) -> Option<u64> {
        self.next_token.checked_sub(1)
    }

    /// Whether a request is still in flight: `true` from the first
    /// [`begin`](Self::begin) until its answer — the latest one — settles.
    ///
    /// This is the loading indicator's single source of truth: a stale
    /// answer never touches it, and the newest answer clears it.
    pub fn loading(&self) -> bool {
        !self.answered
    }

    /// Mark the latest request as answered: the in-flight flag clears and
    /// [`loading`](Self::loading) goes `false`.
    pub fn settle(&mut self) {
        self.answered = true;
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
    fn test_default_equals_new() {
        assert_eq!(RequestSupersession::default(), RequestSupersession::new());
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

        // Request 1 starts.
        let token1 = s.begin();

        // Request 2 starts (supersedes request 1).
        let token2 = s.begin();

        // Request 2 completes.
        if s.is_latest(token2) {
            s.settle();
        }

        // Request 1 completes (superseded).
        if s.is_latest(token1) {
            // This should not execute.
            panic!("Superseded request should not update state");
        }

        // Loading should be false (cleared by request 2).
        assert!(!s.loading());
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
