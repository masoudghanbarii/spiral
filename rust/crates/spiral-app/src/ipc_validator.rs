//! spiral-app::ipc_validator — IPC sender validation (issue #362): ensures every
//! IPC handler validates the sender before executing privileged operations.
//!
//! The egui desktop app communicates with the backend over a local bridge. This
//! module provides a token-based validation mechanism: a process-level token is
//! exchanged at connection time, and every IPC message must carry it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The IPC token: a random 64-bit value generated at startup. Messages without
/// this exact token are rejected.
static IPC_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Generate a new IPC token and store it globally. Call this once at
/// startup. The token is per-process: a later call in the same process
/// never replaces the first one, so concurrent initializations (a test
/// suite spawning several shells, say) all see one stable token.
pub fn init_token() {
    // Generate a token from the current time and process ID.
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id() as u128;
    // Mix them together.
    let token = ((time ^ pid) as u64) | 1; // Ensure non-zero.
                                           // First call wins: the token is per-process and must not rotate
                                           // under a live sender (issue #362).
    let _ = IPC_TOKEN.compare_exchange(0, token, Ordering::SeqCst, Ordering::SeqCst);
}

/// Get the current IPC token.
pub fn token() -> u64 {
    IPC_TOKEN.load(Ordering::SeqCst)
}

/// Validate an IPC message's token. Returns true if the token matches.
pub fn validate(sender_token: u64) -> bool {
    sender_token == token()
}

/// A wrapper around an IPC message that includes the sender's token.
#[derive(Debug, Clone)]
pub struct ValidatedMessage<T> {
    /// The payload.
    pub payload: T,
    /// The sender's token (already validated).
    pub _token: u64,
}

/// Try to validate and unwrap an IPC message. Returns None if the token is wrong.
pub fn validate_message<T>(msg: (u64, T)) -> Option<ValidatedMessage<T>> {
    let (sender_token, payload) = msg;
    if validate(sender_token) {
        Some(ValidatedMessage {
            payload,
            _token: sender_token,
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_token_generation() {
        init_token();
        let t = token();
        assert_ne!(t, 0, "token should be non-zero");
    }

    #[test]
    fn test_validation() {
        init_token();
        let t = token();
        assert!(validate(t));
        assert!(!validate(t + 1));
        assert!(!validate(0));
    }

    #[test]
    fn test_validated_message() {
        init_token();
        let t = token();
        let msg = (t, "hello");
        assert_eq!(
            validate_message(msg).map(|validated| validated.payload),
            Some("hello")
        );

        let bad_msg = (t + 1, "world");
        assert!(validate_message(bad_msg).is_none());
    }
}
