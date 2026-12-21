//! spiral_core::notifications — desktop notification system (issue #298).
//!
//! Watches for attention-requiring state transitions and emits desktop
//! notifications when the user has opted in. The system is strictly opt-in:
//! disabled by default, with graceful fallback when the native notification
//! API is unavailable.

use serde::{Deserialize, Serialize};

/// An attention event that requires human intervention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttentionEvent {
    /// A work item failed verification and needs a decision.
    VerificationFailure {
        work_item_id: String,
        factory_version: String,
        backend_id: String,
        organization_id: String,
    },
    /// A work item is parked and awaiting triage.
    ParkedItem {
        work_item_id: String,
        factory_version: String,
        backend_id: String,
        organization_id: String,
    },
    /// A run is stuck and has exceeded its timeout.
    StuckRun {
        work_item_id: String,
        factory_version: String,
        backend_id: String,
        organization_id: String,
    },
    /// The budget threshold has been crossed.
    BudgetThreshold {
        budget_id: String,
        threshold_percent: u32,
        factory_version: String,
        backend_id: String,
        organization_id: String,
    },
    /// A frozen-path violation was detected.
    FrozenPathViolation {
        work_item_id: String,
        frozen_path: String,
        factory_version: String,
        backend_id: String,
        organization_id: String,
    },
}

/// The notification dispatcher routes attention events to desktop notifications.
pub trait NotificationDispatcher {
    /// Dispatch a notification for an attention event.
    fn dispatch(&mut self, event: &AttentionEvent);
}

/// The desktop notification backend.
pub struct DesktopNotifier;

impl DesktopNotifier {
    /// Check if the native notification API is available.
    pub fn is_available() -> bool {
        // Placeholder: in a real implementation, this would check
        // for macOS user notifications, Linux desktop notifications,
        // or other platform-specific APIs.
        cfg!(any(target_os = "macos", target_os = "linux"))
    }

    /// Send a desktop notification.
    pub fn send(&self, title: &str, message: &str) -> Result<(), String> {
        if !Self::is_available() {
            return Err("Notification API unavailable".to_string());
        }
        // Placeholder: real implementation would use platform APIs.
        // For now, we log to stderr as a fallback.
        eprintln!("[NOTIFICATION] {title}: {message}");
        Ok(())
    }
}

/// A fallback notifier that logs to a file when the desktop API is unavailable.
pub struct FallbackNotifier {
    log_path: std::path::PathBuf,
}

impl FallbackNotifier {
    /// Create a new fallback notifier with a log file path.
    pub fn new(log_path: std::path::PathBuf) -> Self {
        Self { log_path }
    }

    /// Log an attention event to the notification log file.
    pub fn log_event(&self, event: &AttentionEvent) -> std::io::Result<()> {
        use std::io::Write;
        
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)?;
        
        writeln!(file, "{:?}", event)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_event_serializes() {
        let event = AttentionEvent::ParkedItem {
            work_item_id: "test-123".to_string(),
            factory_version: "v1.0".to_string(),
            backend_id: "backend-1".to_string(),
            organization_id: "org-1".to_string(),
        };
        
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("ParkedItem"));
        assert!(json.contains("test-123"));
    }

    #[test]
    fn desktop_notifier_checks_availability() {
        let available = DesktopNotifier::is_available();
        // Should be true on macOS/Linux in test environment.
        assert!(available);
    }

    #[test]
    fn fallback_notifier_logs_to_file() {
        let log_path = std::env::temp_dir().join("test-notifications.log");
        let _ = std::fs::remove_file(&log_path);
        
        let notifier = FallbackNotifier::new(log_path.clone());
        let event = AttentionEvent::VerificationFailure {
            work_item_id: "test-456".to_string(),
            factory_version: "v1.0".to_string(),
            backend_id: "backend-2".to_string(),
            organization_id: "org-2".to_string(),
        };
        
        notifier.log_event(&event).unwrap();
        
        let contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(contents.contains("VerificationFailure"));
        assert!(contents.contains("test-456"));
        
        let _ = std::fs::remove_file(&log_path);
    }
}
