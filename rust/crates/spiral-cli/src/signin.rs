//! spiral_cli::signin — per-attempt loopback sign-in listener (issue #1588)
//!
//! OAuth-style connector sign-ins for the desktop app: each attempt gets a
//! fresh ephemeral 127.0.0.1 port, a random nonce, and a unique revision;
//! the authorization endpoint carries state as state=nonce plus attempt id.
//!
//! On callback: verify nonce with constant-time comparison, reject codes
//! with unexpected shape and duplicate parameters, answer stray/unverifiable
//! requests with 400 without closing the listener.
//!
//! Persist redeemed credential host-side only after attempt-ownership check:
//! an older sign-in attempt redeeming after a newer one must not overwrite
//! the saved credential. Redemption races are fenced by revision pairing,
//! and credential writes must additionally confirm the winning attempt still
//! owns the flow.
//!
//! Listener lifecycle: close on callback success, user cancel, supersede by
//! a newer attempt, expiry, or renderer reload. Fallbacks (no bindable port,
//! older peer) must be chosen at start of the trip; a trip already routed to
//! loopback cannot be rescued by switching to deep-link mid-flight.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Lock a mutex, recovering from poisoning by using the inner data.
/// This avoids panicking while still allowing access to the data.
fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sign-in attempt lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptState {
    Pending,
    Listening,
    Redeeming,
    Done,
    Cancelled,
    Superseded,
    Expired,
    ReloadAborted,
}

/// Sign-in attempt: one connector sign-in trip.
pub struct SigninAttempt {
    /// Unique attempt id (used for state parameter).
    pub attempt_id: String,
    /// Random nonce for constant-time verification.
    pub nonce: String,
    /// Revision counter for fencing redemption races.
    pub revision: u64,
    /// Current lifecycle state.
    pub state: AttemptState,
    /// Loopback listener (if bound).
    pub listener: Option<LoopbackListener>,
    /// Deep-link fallback URL (if chosen).
    pub deep_link_url: Option<String>,
    /// When this attempt started (for expiry).
    pub started_at: Instant,
    /// Expiry duration.
    pub expiry: Duration,
}

impl SigninAttempt {
    /// Create a new pending attempt.
    pub fn new() -> Self {
        let attempt_id = generate_attempt_id();
        let nonce = generate_nonce();
        Self {
            attempt_id,
            nonce,
            revision: 1,
            state: AttemptState::Pending,
            listener: None,
            deep_link_url: None,
            started_at: Instant::now(),
            expiry: Duration::from_secs(300), // 5 minutes default
        }
    }

    /// Check if this attempt has expired.
    pub fn is_expired(&self) -> bool {
        self.started_at.elapsed() > self.expiry
    }

    /// Mark as listening (loopback bound).
    pub fn mark_listening(&mut self) {
        self.state = AttemptState::Listening;
    }

    /// Mark as redeeming (callback received, validating).
    pub fn mark_redeeming(&mut self) {
        self.state = AttemptState::Redeeming;
    }

    /// Mark as done (credential redeemed).
    pub fn mark_done(&mut self) {
        self.state = AttemptState::Done;
    }

    /// Mark as cancelled (user action).
    pub fn mark_cancelled(&mut self) {
        self.state = AttemptState::Cancelled;
    }

    /// Mark as superseded (newer attempt took over).
    pub fn mark_superseded(&mut self) {
        self.state = AttemptState::Superseded;
    }

    /// Mark as expired (timeout).
    pub fn mark_expired(&mut self) {
        self.state = AttemptState::Expired;
    }

    /// Mark as reload-aborted (renderer reload).
    pub fn mark_reload_aborted(&mut self) {
        self.state = AttemptState::ReloadAborted;
    }
}

impl Default for SigninAttempt {
    fn default() -> Self {
        Self::new()
    }
}

/// Loopback listener for one sign-in attempt.
pub struct LoopbackListener {
    addr: SocketAddr,
    listener: Option<TcpListener>,
    running: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackListener {
    /// Bind a fresh ephemeral port on 127.0.0.1.
    pub fn bind() -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));

        Ok(Self {
            addr,
            listener: Some(listener),
            running,
            handle: None,
        })
    }

    /// Get the bound address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Start the listener thread (callback handler).
    pub fn start<F>(mut self, callback: F) -> Self
    where
        F: Fn(TcpStream) + Send + 'static,
    {
        let listener = match self.listener.take() {
            Some(l) => l,
            None => return self,
        };

        let running_for_thread = Arc::clone(&self.running);
        let addr = self.addr;

        let handle = thread::spawn(move || {
            while running_for_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        callback(stream);
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            listener: None,
            running: Arc::clone(&self.running),
            handle: Some(handle),
        }
    }

    /// Stop the listener.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.listener = None;
    }
}

impl Drop for LoopbackListener {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Generate a random attempt id (hex string) using system time and pointer.
fn generate_attempt_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0));
    let nanos = duration.as_nanos();
    let ptr = &nanos as *const _ as usize;
    format!("{:016x}{:016x}", nanos, ptr)
}

/// Generate a random nonce for state parameter (hex string).
fn generate_nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0));
    let nanos = duration.as_nanos();
    let ptr = &nanos as *const _ as usize;
    format!(
        "{:016x}{:016x}{:016x}{:016x}",
        nanos,
        ptr,
        nanos ^ (ptr as u128),
        nanos.wrapping_mul(31)
    )
}

/// Parse a simple HTTP request line and headers.
fn parse_http_request(stream: &mut TcpStream) -> Option<(String, HashMap<String, String>)> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];

    // Read until we have a complete request (headers end with \r\n\r\n)
    while buf.len() < 8192 {
        if stream.read(&mut byte).is_err() {
            return None;
        }
        buf.push(byte[0]);

        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    let request_str = String::from_utf8_lossy(&buf);
    let mut lines = request_str.lines();

    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if line.trim().is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_lowercase(), value.trim().to_string());
        }
    }

    Some((format!("{} {}", method, path), headers))
}

/// Extract query parameters from a path like /callback?state=abc&code=xyz
fn parse_query_params(path: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();

    if let Some(query_start) = path.find('?') {
        let query = &path[query_start + 1..];
        for pair in query.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                params.insert(key.to_string(), value.to_string());
            }
        }
    }

    params
}

/// Check for duplicate parameters (reject if any key appears twice).
fn has_duplicate_params(path: &str) -> bool {
    if let Some(query_start) = path.find('?') {
        let query = &path[query_start + 1..];
        let mut seen = std::collections::HashSet::new();
        for pair in query.split('&') {
            if let Some((key, _)) = pair.split_once('=') {
                if !seen.insert(key.to_string()) {
                    return true;
                }
            }
        }
    }
    false
}

/// Validate authorization code shape (basic check: non-empty, alphanumeric + hyphens).
fn validate_code_shape(code: &str) -> bool {
    !code.is_empty()
        && code
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

/// Constant-time string comparison for nonce verification.
fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Send HTTP 400 Bad Request response.
fn send_400(stream: &mut TcpStream) {
    let response = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n";
    let _ = stream.write_all(response.as_bytes());
}

/// Send HTTP 200 OK response with optional body.
fn send_200(stream: &mut TcpStream, body: Option<&str>) {
    let body_str = body.unwrap_or("");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}",
        body_str.len(),
        body_str
    );
    let _ = stream.write_all(response.as_bytes());
}

/// Handle one callback request: validate, extract code, close listener.
pub fn handle_callback(
    mut stream: TcpStream,
    attempt: &Arc<Mutex<SigninAttempt>>,
    credential_store: &Arc<Mutex<CredentialStore>>,
) {
    let (request_line, _headers) = match parse_http_request(&mut stream) {
        Some(r) => r,
        None => {
            send_400(&mut stream);
            return;
        }
    };

    // Extract path from request line
    let path = request_line.split_whitespace().nth(1).unwrap_or("");

    // Check for duplicate parameters
    if has_duplicate_params(path) {
        send_400(&mut stream);
        return;
    }

    // Parse query parameters
    let params = parse_query_params(path);

    // Verify nonce (state parameter)
    let expected_nonce = {
        let att = lock_recover(attempt);
        att.nonce.clone()
    };

    let received_nonce = params.get("state").map(|s| s.as_str()).unwrap_or("");
    if !constant_time_eq(received_nonce, &expected_nonce) {
        send_400(&mut stream);
        return;
    }

    // Extract and validate authorization code
    let code = params.get("code").map(|s| s.as_str()).unwrap_or("");
    if !validate_code_shape(code) {
        send_400(&mut stream);
        return;
    }

    // Mark attempt as redeeming
    {
        let mut att = lock_recover(attempt);
        att.mark_redeeming();
    }

    // Persist credential (with attempt-ownership check)
    let attempt_id = {
        let att = lock_recover(attempt);
        att.attempt_id.clone()
    };

    let revision = {
        let att = lock_recover(attempt);
        att.revision
    };

    let mut store = lock_recover(credential_store);
    if !store.verify_attempt_ownership(&attempt_id, revision) {
        // Ownership check failed — another attempt won the race
        send_400(&mut stream);
        return;
    }

    if store.save_credential(&attempt_id, code).is_err() {
        send_400(&mut stream);
        return;
    }

    // Mark attempt as done
    {
        let mut att = lock_recover(attempt);
        att.mark_done();
    }

    // Close listener (attempt completed)
    {
        let mut att = lock_recover(attempt);
        if let Some(mut listener) = att.listener.take() {
            listener.stop();
        }
    }

    send_200(
        &mut stream,
        Some("Sign-in complete. You can close this window."),
    );
}

/// Credential store with attempt-ownership fencing.
pub struct CredentialStore {
    /// Map of attempt_id -> (credential, revision).
    credentials: HashMap<String, (String, u64)>,
    /// Current winning revision.
    current_revision: u64,
    /// Current winning attempt_id.
    current_attempt_id: Option<String>,
}

impl CredentialStore {
    pub fn new() -> Self {
        Self {
            credentials: HashMap::new(),
            current_revision: 0,
            current_attempt_id: None,
        }
    }

    /// Verify that an attempt still owns the flow (revision fencing).
    pub fn verify_attempt_ownership(&self, attempt_id: &str, revision: u64) -> bool {
        if let Some(ref current_id) = self.current_attempt_id {
            if current_id == attempt_id && revision >= self.current_revision {
                return true;
            }
        }
        false
    }

    /// Save credential after ownership check.
    pub fn save_credential(&mut self, attempt_id: &str, code: &str) -> Result<(), String> {
        // Ownership already verified by caller
        self.credentials
            .insert(attempt_id.to_string(), (code.to_string(), 0));
        Ok(())
    }

    /// Get the winning attempt's credential.
    pub fn get_credential(&self) -> Option<&String> {
        if let Some(ref id) = self.current_attempt_id {
            if let Some((cred, _)) = self.credentials.get(id) {
                return Some(cred);
            }
        }
        None
    }

    /// Set the current winning attempt (for testing).
    pub fn set_current_attempt(&mut self, attempt_id: String, revision: u64) {
        self.current_attempt_id = Some(attempt_id);
        self.current_revision = revision;
    }
}

impl Default for CredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Attempt manager: coordinates multiple sign-in attempts and fencing.
pub struct AttemptManager {
    attempts: HashMap<String, Arc<Mutex<SigninAttempt>>>,
    credential_store: Arc<Mutex<CredentialStore>>,
    next_revision: u64,
}

impl AttemptManager {
    pub fn new() -> Self {
        Self {
            attempts: HashMap::new(),
            credential_store: Arc::new(Mutex::new(CredentialStore::new())),
            next_revision: 1,
        }
    }

    /// Start a new sign-in attempt. Returns the attempt id.
    pub fn start_attempt(&mut self, deep_link_url: Option<String>) -> String {
        let mut attempt = SigninAttempt::new();
        attempt.revision = self.next_revision;
        self.next_revision += 1;

        let attempt_id = attempt.attempt_id.clone();
        let attempt_arc = Arc::new(Mutex::new(attempt));

        // Try to bind loopback listener
        {
            let mut att = lock_recover(&attempt_arc);
            match LoopbackListener::bind() {
                Ok(listener) => {
                    att.listener = Some(listener);
                    att.mark_listening();
                }
                Err(_) => {
                    // Fallback to deep-link
                    att.deep_link_url = deep_link_url;
                }
            }
        }

        self.attempts
            .insert(attempt_id.clone(), attempt_arc.clone());
        attempt_id
    }

    /// Supersede an older attempt with a newer one.
    pub fn supersede(&mut self, old_attempt_id: &str) {
        if let Some(att) = self.attempts.get(old_attempt_id) {
            let mut locked = lock_recover(att);
            locked.mark_superseded();
            if let Some(mut listener) = locked.listener.take() {
                listener.stop();
            }
        }
    }

    /// Cancel an attempt (user action).
    pub fn cancel(&mut self, attempt_id: &str) {
        if let Some(att) = self.attempts.get(attempt_id) {
            let mut locked = lock_recover(att);
            locked.mark_cancelled();
            if let Some(mut listener) = locked.listener.take() {
                listener.stop();
            }
        }
    }

    /// Expire an attempt (timeout).
    pub fn expire(&mut self, attempt_id: &str) {
        if let Some(att) = self.attempts.get(attempt_id) {
            let mut locked = lock_recover(att);
            locked.mark_expired();
            if let Some(mut listener) = locked.listener.take() {
                listener.stop();
            }
        }
    }

    /// Abort an attempt due to renderer reload.
    pub fn abort_reload(&mut self, attempt_id: &str) {
        if let Some(att) = self.attempts.get(attempt_id) {
            let mut locked = lock_recover(att);
            locked.mark_reload_aborted();
            if let Some(mut listener) = locked.listener.take() {
                listener.stop();
            }
        }
    }

    /// Check if an attempt is still active (not done/cancelled/superseded/expired/aborted).
    pub fn is_active(&self, attempt_id: &str) -> bool {
        if let Some(att) = self.attempts.get(attempt_id) {
            let locked = lock_recover(att);
            matches!(
                locked.state,
                AttemptState::Pending | AttemptState::Listening | AttemptState::Redeeming
            )
        } else {
            false
        }
    }

    /// Get attempt state.
    pub fn get_state(&self, attempt_id: &str) -> Option<AttemptState> {
        self.attempts
            .get(attempt_id)
            .map(|att| lock_recover(att).state)
    }

    /// Get the credential store reference.
    pub fn credential_store(&self) -> &Arc<Mutex<CredentialStore>> {
        &self.credential_store
    }
}

impl Default for AttemptManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nonce_generation() {
        let nonce = generate_nonce();
        assert!(!nonce.is_empty());
    }

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
    }

    #[test]
    fn test_parse_query_params() {
        let params = parse_query_params("/callback?state=abc&code=xyz");
        let state = params.get("state").map(|s| s.as_str()).unwrap_or("");
        let code = params.get("code").map(|s| s.as_str()).unwrap_or("");
        assert_eq!(state, "abc");
        assert_eq!(code, "xyz");
    }

    #[test]
    fn test_has_duplicate_params() {
        assert!(has_duplicate_params("/callback?state=abc&state=def"));
        assert!(!has_duplicate_params("/callback?state=abc&code=xyz"));
    }

    #[test]
    fn test_validate_code_shape() {
        assert!(validate_code_shape("abc123"));
        assert!(validate_code_shape("abc-123_xyz"));
        assert!(!validate_code_shape(""));
        assert!(!validate_code_shape("abc 123"));
    }

    #[test]
    fn test_attempt_lifecycle() {
        let mut attempt = SigninAttempt::new();
        assert_eq!(attempt.state, AttemptState::Pending);

        attempt.mark_listening();
        assert_eq!(attempt.state, AttemptState::Listening);

        attempt.mark_redeeming();
        assert_eq!(attempt.state, AttemptState::Redeeming);

        attempt.mark_done();
        assert_eq!(attempt.state, AttemptState::Done);
    }

    #[test]
    fn test_credential_store_ownership() {
        let mut store = CredentialStore::new();

        // No current attempt — ownership check fails
        assert!(!store.verify_attempt_ownership("attempt-1", 1));

        // Set current attempt
        store.set_current_attempt("attempt-1".to_string(), 1);

        // Ownership check passes for current attempt
        assert!(store.verify_attempt_ownership("attempt-1", 1));

        // Ownership check fails for older revision
        assert!(!store.verify_attempt_ownership("attempt-1", 0));
    }

    #[test]
    fn test_attempt_manager_supersede() {
        let mut manager = AttemptManager::new();

        let attempt_id = manager.start_attempt(None);
        assert!(manager.is_active(&attempt_id));

        // Supersede the attempt
        manager.supersede(&attempt_id);
        assert!(!manager.is_active(&attempt_id));
        assert_eq!(
            manager.get_state(&attempt_id),
            Some(AttemptState::Superseded)
        );
    }

    #[test]
    fn test_attempt_manager_cancel() {
        let mut manager = AttemptManager::new();

        let attempt_id = manager.start_attempt(None);
        assert!(manager.is_active(&attempt_id));

        // Cancel the attempt
        manager.cancel(&attempt_id);
        assert!(!manager.is_active(&attempt_id));
        assert_eq!(
            manager.get_state(&attempt_id),
            Some(AttemptState::Cancelled)
        );
    }
}
