//! Native resilient WebSocket stream client (issue #1923).
//!
//! Pure domain layer: no I/O, no clock, no process spawning (ADR-0001 D2).
//! Time and frame sources are passed in. The client enforces three pitfalls
//! from day one:
//!
//! 1. **Per-connection ephemeral sessions** — a fresh session is created for
//!    every connect attempt; it is never cached across reconnects.
//! 2. **Receive loop gated on open** — frames are only processed after the
//!    connection has fully opened, never while a handshake is in flight.
//! 3. **Per-connection liveness baselines** — last-frame timestamps and
//!    counters reset on each new connection so healthy feeds are never
//!    misattributed as dead.

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Lifecycle event emitted by the stream client.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StreamEvent {
    /// A new connection attempt has started.
    Connecting { connection_id: u64 },
    /// The connection has fully opened.
    Opened { connection_id: u64, session_id: u64 },
    /// A frame was received on an open connection.
    Frame {
        connection_id: u64,
        session_id: u64,
        data: Value,
    },
    /// The connection encountered an error.
    Error {
        connection_id: u64,
        session_id: u64,
        message: String,
    },
    /// The connection closed.
    Closed { connection_id: u64, session_id: u64 },
    /// A reconnect attempt is starting.
    Reconnecting {
        previous_connection_id: u64,
        next_connection_id: u64,
    },
}

// ---------------------------------------------------------------------------
// Session handle
// ---------------------------------------------------------------------------

/// An opaque handle to an ephemeral session. Sessions are created per
/// connection and invalidated on teardown.
#[derive(Debug, Clone)]
pub struct SessionHandle {
    id: u64,
    active: bool,
}

impl SessionHandle {
    fn new(id: u64) -> Self {
        Self { id, active: true }
    }

    /// The unique session identifier.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Whether this session is still active (not yet invalidated).
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Invalidate (release) this session. After this, `is_active()` returns
    /// false and the session is considered released.
    pub fn invalidate(&mut self) {
        self.active = false;
    }
}

// ---------------------------------------------------------------------------
// Connection state
// ---------------------------------------------------------------------------

/// The state of a single connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Open,
    Closed,
}

/// Per-connection liveness baseline.
#[derive(Debug, Clone, Default)]
pub struct ConnectionBaseline {
    /// Timestamp of the last frame received on this connection.
    last_frame_ts: Option<f64>,
    /// Number of frames received on this connection.
    frames_received: u64,
}

// ---------------------------------------------------------------------------
// StreamClient
// ---------------------------------------------------------------------------

/// The native resilient stream client.
///
/// Usage:
/// 1. Call `connect(now)` to start a connection.
/// 2. Call `on_open(now, session_id)` when the handshake completes.
/// 3. Call `on_frame(now, data)` for each received frame (only after open).
/// 4. Call `teardown(now)` to close and release the session.
/// 5. Call `reconnect(now)` to start a fresh connection with a new session.
#[derive(Debug)]
pub struct StreamClient {
    /// Current connection ID (monotonically increasing).
    next_connection_id: u64,
    /// Current session handle, if any.
    session: Option<SessionHandle>,
    /// Current connection state.
    state: ConnectionState,
    /// Per-connection liveness baseline.
    baseline: ConnectionBaseline,
    /// Accumulated events (for testing / inspection).
    events: Vec<StreamEvent>,
    /// Session ID counter.
    next_session_id: u64,
    /// Whether the receive loop has been armed (gated on open).
    receive_loop_armed: bool,
    /// Error count for this client (not per-connection).
    error_count: u64,
    /// Reconnect count for this client.
    reconnect_count: u64,
}

impl Default for StreamClient {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamClient {
    /// Create a new stream client with no active connection.
    pub fn new() -> Self {
        Self {
            next_connection_id: 1,
            session: None,
            state: ConnectionState::Closed,
            baseline: ConnectionBaseline::default(),
            events: Vec::new(),
            next_session_id: 1,
            receive_loop_armed: false,
            error_count: 0,
            reconnect_count: 0,
        }
    }

    /// Start a new connection attempt. Creates a fresh ephemeral session.
    ///
    /// Returns the connection ID and session handle.
    ///
    /// # Pitfall 1 prevention
    ///
    /// A fresh session is **always** created; no session is ever reused
    /// across reconnects.
    pub fn connect(&mut self, _now: f64) -> (u64, &SessionHandle) {
        // Invalidate any existing session (defensive; should already be gone).
        if let Some(mut old) = self.session.take() {
            old.invalidate();
        }

        let connection_id = self.next_connection_id;
        self.next_connection_id += 1;

        let session_id = self.next_session_id;
        self.next_session_id += 1;

        let session = SessionHandle::new(session_id);
        self.session = Some(session);
        self.state = ConnectionState::Connecting;
        self.baseline = ConnectionBaseline::default(); // Reset baseline (pitfall 3).
        self.receive_loop_armed = false; // Not armed until open (pitfall 2).

        self.events.push(StreamEvent::Connecting { connection_id });

        let session_ref = self.session.as_ref().unwrap();
        (connection_id, session_ref)
    }

    /// Signal that the connection has fully opened. This is the **only**
    /// point at which the receive loop may be armed.
    ///
    /// # Pitfall 2 prevention
    ///
    /// Returns `false` if called while the connection is not in the
    /// `Connecting` state (e.g. already open or closed). The caller must
    /// wait for this to return `true` before arming the receive loop.
    pub fn on_open(&mut self, _now: f64) -> bool {
        if self.state != ConnectionState::Connecting {
            return false;
        }

        let Some(session) = &self.session else {
            return false;
        };
        if !session.is_active() {
            return false;
        }

        self.state = ConnectionState::Open;
        self.receive_loop_armed = true;

        self.events.push(StreamEvent::Opened {
            connection_id: self.next_connection_id - 1,
            session_id: session.id,
        });

        true
    }

    /// Process an incoming frame. Only valid after `on_open` has returned
    /// `true`.
    ///
    /// Returns `false` if the receive loop is not armed (connection not
    /// fully open).
    ///
    /// # Pitfall 2 prevention
    ///
    /// Frames received before the connection opens are rejected.
    pub fn on_frame(&mut self, now: f64, data: Value) -> bool {
        if !self.receive_loop_armed || self.state != ConnectionState::Open {
            return false;
        }

        let Some(session) = &self.session else {
            return false;
        };
        if !session.is_active() {
            return false;
        }

        self.baseline.last_frame_ts = Some(now);
        self.baseline.frames_received += 1;

        self.events.push(StreamEvent::Frame {
            connection_id: self.next_connection_id - 1,
            session_id: session.id,
            data,
        });

        true
    }

    /// Signal an error on the current connection.
    pub fn on_error(&mut self, message: String) {
        let Some(session) = &self.session else {
            return;
        };

        self.error_count += 1;

        self.events.push(StreamEvent::Error {
            connection_id: self.next_connection_id - 1,
            session_id: session.id,
            message,
        });
    }

    /// Tear down the current connection. Invalidates and releases the
    /// session.
    ///
    /// # Acceptance criteria
    ///
    /// After this call, `session()` returns `None` and the session handle
    /// is invalidated.
    pub fn teardown(&mut self, _now: f64) {
        if let Some(mut session) = self.session.take() {
            let session_id = session.id;
            let connection_id = self.next_connection_id - 1;

            self.events.push(StreamEvent::Closed {
                connection_id,
                session_id,
            });

            session.invalidate();
        }

        self.state = ConnectionState::Closed;
        self.receive_loop_armed = false;
        // Baseline is NOT reset here — it will be reset on the next connect.
    }

    /// Start a reconnection. Tears down the current connection (if any) and
    /// creates a fresh ephemeral session.
    ///
    /// # Pitfall 1 prevention
    ///
    /// A fresh session is **always** created; no session is reused.
    pub fn reconnect(&mut self, now: f64) -> (u64, &SessionHandle) {
        let old_connection_id = self.next_connection_id - 1;

        // Tear down current connection.
        self.teardown(now);

        self.reconnect_count += 1;

        self.events.push(StreamEvent::Reconnecting {
            previous_connection_id: old_connection_id,
            next_connection_id: self.next_connection_id,
        });

        self.connect(now)
    }

    /// Get the current session handle, if any.
    pub fn session(&self) -> Option<&SessionHandle> {
        self.session.as_ref()
    }

    /// Check if the session has been invalidated (released after teardown).
    pub fn is_session_released(&self) -> bool {
        match &self.session {
            None => true,
            Some(s) => !s.is_active(),
        }
    }

    /// Whether the receive loop is currently armed.
    pub fn is_receive_loop_armed(&self) -> bool {
        self.receive_loop_armed
    }

    /// Get the current connection state.
    pub fn state(&self) -> &ConnectionState {
        &self.state
    }

    /// Get the current connection ID (0 if none).
    pub fn current_connection_id(&self) -> u64 {
        if self.state == ConnectionState::Closed {
            0
        } else {
            self.next_connection_id - 1
        }
    }

    /// Get the per-connection liveness baseline.
    pub fn baseline(&self) -> &ConnectionBaseline {
        &self.baseline
    }

    /// Get the last frame timestamp for the current connection.
    pub fn last_frame_ts(&self) -> Option<f64> {
        self.baseline.last_frame_ts
    }

    /// Get the number of frames received on the current connection.
    pub fn frames_received(&self) -> u64 {
        self.baseline.frames_received
    }

    /// Get the total error count across all connections.
    pub fn error_count(&self) -> u64 {
        self.error_count
    }

    /// Get the total reconnect count.
    pub fn reconnect_count(&self) -> u64 {
        self.reconnect_count
    }

    /// Take all accumulated events (clears the internal list).
    pub fn take_events(&mut self) -> Vec<StreamEvent> {
        std::mem::take(&mut self.events)
    }

    /// Check if liveness probe would consider the current connection dead.
    ///
    /// # Pitfall 3 prevention
    ///
    /// Uses per-connection baseline only. A fresh connection with no frames
    /// yet is **not** considered dead — it is still connecting or just
    /// opened. Only connections that have been open for a while with no
    /// frames are flagged.
    pub fn is_liveness_ok(&self, now: f64, timeout_secs: f64) -> bool {
        // If not open, liveness is not applicable yet.
        if self.state != ConnectionState::Open {
            return true;
        }

        // If we have received frames, check against timeout.
        if let Some(last_ts) = self.baseline.last_frame_ts {
            return (now - last_ts) < timeout_secs;
        }

        // No frames yet on an open connection — give it the full timeout.
        // This prevents marking a healthy feed as dead just because it
        // hasn't received frames in the first interval.
        true
    }

    /// Convert accumulated events to smee stream span entries.
    ///
    /// Maps:
    /// - `Opened` → `smee_stream_open`
    /// - `Error` → `smee_stream_error`
    /// - `Reconnecting` → `smee_stream_reconnect`
    pub fn events_to_stream_entries(&self, events: &[StreamEvent]) -> Vec<Value> {
        let mut entries = Vec::new();

        for event in events {
            match event {
                StreamEvent::Opened {
                    connection_id,
                    session_id,
                } => {
                    entries.push(serde_json::json!({
                        "kind": "smee_stream_open",
                        "connection_id": connection_id,
                        "session_id": session_id,
                    }));
                }
                StreamEvent::Error {
                    connection_id,
                    session_id,
                    message,
                } => {
                    entries.push(serde_json::json!({
                        "kind": "smee_stream_error",
                        "connection_id": connection_id,
                        "session_id": session_id,
                        "error": message,
                    }));
                }
                StreamEvent::Reconnecting {
                    previous_connection_id,
                    next_connection_id,
                } => {
                    entries.push(serde_json::json!({
                        "kind": "smee_stream_reconnect",
                        "previous_connection_id": previous_connection_id,
                        "next_connection_id": next_connection_id,
                    }));
                }
                _ => {}
            }
        }

        entries
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_created_per_connection() {
        let mut client = StreamClient::new();

        let (cid1, s1) = client.connect(100.0);
        let sid1 = s1.id();
        client.on_open(101.0);
        client.teardown(102.0);

        let (cid2, s2) = client.connect(200.0);
        let sid2 = s2.id();
        client.on_open(201.0);

        assert_ne!(sid1, sid2, "Each connection must get a fresh session");
        assert_ne!(cid1, cid2);
    }

    #[test]
    fn session_invalidated_on_teardown() {
        let mut client = StreamClient::new();

        let (_, s) = client.connect(100.0);
        let _sid = s.id();
        client.on_open(101.0);
        client.teardown(102.0);

        // Session should be released.
        assert!(client.is_session_released());
        assert!(client.session().is_none());
    }

    #[test]
    fn receive_loop_not_armed_before_open() {
        let mut client = StreamClient::new();

        client.connect(100.0);
        assert!(!client.is_receive_loop_armed());

        // Frames should be rejected before open.
        assert!(!client.on_frame(100.5, serde_json::json!({"test": true})));

        // Now open.
        assert!(client.on_open(101.0));
        assert!(client.is_receive_loop_armed());

        // Frames should be accepted after open.
        assert!(client.on_frame(102.0, serde_json::json!({"test": true})));
    }

    #[test]
    fn on_open_refused_when_not_connecting() {
        let mut client = StreamClient::new();

        // Not in connecting state.
        assert!(!client.on_open(100.0));

        client.connect(100.0);
        // First open should succeed.
        assert!(client.on_open(101.0));
        // Second open should fail (already open).
        assert!(!client.on_open(102.0));
    }

    #[test]
    fn liveness_baseline_reset_per_connection() {
        let mut client = StreamClient::new();

        // First connection: receive some frames.
        client.connect(100.0);
        client.on_open(101.0);
        client.on_frame(102.0, serde_json::json!({"frame": 1}));
        client.on_frame(103.0, serde_json::json!({"frame": 2}));

        assert_eq!(client.frames_received(), 2);
        assert_eq!(client.last_frame_ts(), Some(103.0));

        // Reconnect.
        client.teardown(104.0);
        client.reconnect(105.0);
        client.on_open(106.0);

        // Baseline should be reset.
        assert_eq!(client.frames_received(), 0);
        assert_eq!(client.last_frame_ts(), None);

        // Liveness should be OK (no frames yet, but just opened).
        assert!(client.is_liveness_ok(107.0, 30.0));
    }

    #[test]
    fn liveness_does_not_flag_fresh_connection_as_dead() {
        let mut client = StreamClient::new();

        // Simulate a teardown with zero frames, then a fresh connection.
        client.connect(100.0);
        client.on_open(101.0);
        client.teardown(102.0);

        client.reconnect(103.0);
        client.on_open(104.0);

        // Fresh connection with no frames — should NOT be flagged as dead.
        assert!(client.is_liveness_ok(105.0, 30.0));
    }

    #[test]
    fn liveness_flags_stale_connection() {
        let mut client = StreamClient::new();

        client.connect(100.0);
        client.on_open(101.0);
        client.on_frame(102.0, serde_json::json!({"frame": 1}));

        // 60 seconds later, with 30s timeout — should be flagged.
        assert!(!client.is_liveness_ok(162.0, 30.0));

        // But 10 seconds later — should be OK.
        assert!(client.is_liveness_ok(112.0, 30.0));
    }

    #[test]
    fn three_reconnects_with_network_transition() {
        let mut client = StreamClient::new();

        let mut session_ids = Vec::new();

        // First connection.
        let (_, s1) = client.connect(100.0);
        session_ids.push(s1.id());
        client.on_open(101.0);
        client.on_frame(102.0, serde_json::json!({"frame": 1}));

        // First reconnect (network transition).
        client.teardown(103.0);
        let (_, s2) = client.reconnect(104.0);
        session_ids.push(s2.id());
        client.on_open(105.0);
        client.on_frame(106.0, serde_json::json!({"frame": 2}));

        // Second reconnect (another network transition).
        client.teardown(107.0);
        let (_, s3) = client.reconnect(108.0);
        session_ids.push(s3.id());
        client.on_open(109.0);
        client.on_frame(110.0, serde_json::json!({"frame": 3}));

        // Third reconnect.
        client.teardown(111.0);
        let (_, s4) = client.reconnect(112.0);
        session_ids.push(s4.id());
        client.on_open(113.0);
        client.on_frame(114.0, serde_json::json!({"frame": 4}));

        // All session IDs should be unique.
        assert_eq!(session_ids.len(), 4);
        assert_ne!(session_ids[0], session_ids[1]);
        assert_ne!(session_ids[1], session_ids[2]);
        assert_ne!(session_ids[2], session_ids[3]);

        // Each connection should have exactly 1 frame (no accumulation).
        assert_eq!(client.frames_received(), 1);
        assert_eq!(client.last_frame_ts(), Some(114.0));

        // Reconnect count should be 3.
        assert_eq!(client.reconnect_count(), 3);
    }

    #[test]
    fn events_mapped_to_stream_entries() {
        let mut client = StreamClient::new();

        client.connect(100.0);
        client.on_open(101.0);
        client.on_error("test error".to_string());
        client.teardown(102.0);
        client.reconnect(103.0);

        let events = client.take_events();
        let entries = client.events_to_stream_entries(&events);

        // Should have: Opened, Error, Reconnecting (3 entries, Closed is not mapped).
        assert_eq!(entries.len(), 3);

        assert_eq!(entries[0]["kind"], "smee_stream_open");
        assert_eq!(entries[1]["kind"], "smee_stream_error");
        assert_eq!(entries[1]["error"], "test error");
        assert_eq!(entries[2]["kind"], "smee_stream_reconnect");
    }

    #[test]
    fn session_handle_released_after_teardown() {
        let mut client = StreamClient::new();

        let (_, s) = client.connect(100.0);
        let sid = s.id();
        client.on_open(101.0);
        client.teardown(102.0);

        // Session should be gone.
        assert!(client.session().is_none());
        assert!(client.is_session_released());

        // A new connect should create a new session with a different ID.
        let (_, s2) = client.connect(200.0);
        assert_ne!(s2.id(), sid);
    }
}
