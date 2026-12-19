//! spiral_cli::error_slots — per-agent-role error slot isolation (issue #334).
//!
//! When multiple agents encounter errors, each agent's error is stored in
//! its own slot keyed by agent role (planner, main, verifier, etc.). This
//! prevents one agent's error from silently overwriting another's.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// An error in a specific agent role's slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentError {
    /// The agent role that produced this error (planner, main, verifier, etc.).
    pub agent_role: String,
    /// The error message.
    pub message: String,
    /// When this error occurred.
    pub occurred_at: DateTime<Utc>,
}

/// The per-agent-role error slot registry.
#[derive(Debug, Default)]
pub struct ErrorSlotRegistry {
    slots: Arc<Mutex<HashMap<String, AgentError>>>,
}

impl ErrorSlotRegistry {
    pub fn new() -> Self {
        Self {
            slots: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Record an error for a specific agent role.
    pub fn record_error(&self, agent_role: String, message: String) {
        let error = AgentError {
            agent_role: agent_role.clone(),
            message,
            occurred_at: Utc::now(),
        };
        
        let mut slots = self.slots.lock().unwrap();
        slots.insert(agent_role, error);
    }

    /// Clear the error for a specific agent role.
    pub fn clear_error(&self, agent_role: &str) -> bool {
        let mut slots = self.slots.lock().unwrap();
        slots.remove(agent_role).is_some()
    }

    /// Clear all error slots (reset-all action).
    pub fn reset_all(&self) {
        let mut slots = self.slots.lock().unwrap();
        slots.clear();
    }

    /// List all active error slots.
    pub fn list_errors(&self) -> Vec<AgentError> {
        let slots = self.slots.lock().unwrap();
        slots.values().cloned().collect()
    }

    /// Check if a specific agent role has an error.
    pub fn has_error(&self, agent_role: &str) -> bool {
        let slots = self.slots.lock().unwrap();
        slots.contains_key(agent_role)
    }

    /// Get the error for a specific agent role.
    pub fn get_error(&self, agent_role: &str) -> Option<AgentError> {
        let slots = self.slots.lock().unwrap();
        slots.get(agent_role).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_slots_isolation() {
        let registry = ErrorSlotRegistry::new();
        
        // Record errors for two agents
        registry.record_error("planner".to_string(), "planner error".to_string());
        registry.record_error("main".to_string(), "main error".to_string());
        
        // Both should be present
        assert!(registry.has_error("planner"));
        assert!(registry.has_error("main"));
        
        let errors = registry.list_errors();
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn test_clear_one_agent_leaves_others() {
        let registry = ErrorSlotRegistry::new();
        
        registry.record_error("planner".to_string(), "planner error".to_string());
        registry.record_error("main".to_string(), "main error".to_string());
        
        // Clear planner's error
        let cleared = registry.clear_error("planner");
        assert!(cleared);
        
        // Planner should be gone, main should remain
        assert!(!registry.has_error("planner"));
        assert!(registry.has_error("main"));
    }

    #[test]
    fn test_reset_all() {
        let registry = ErrorSlotRegistry::new();
        
        registry.record_error("planner".to_string(), "planner error".to_string());
        registry.record_error("main".to_string(), "main error".to_string());
        
        registry.reset_all();
        
        assert!(!registry.has_error("planner"));
        assert!(!registry.has_error("main"));
    }
}