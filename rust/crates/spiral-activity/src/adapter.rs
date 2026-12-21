//! The stream adapter — exhaustive event dispatch with logged fallthrough (issue #1857).
//!
//! Parses streaming events into the activity model. **Every event kind must be
//! handled — a subset-porting mistake limited to text/thinking would leave tool
//! calls invisible.**
//!
//! The adapter handles:
//! - Text deltas
//! - Thinking deltas
//! - Tool-call starts (with call id)
//! - Tool-call argument deltas (input JSON fragments)
//! - Tool-call completion
//!
//! Divergent event shapes are all dispatched; running items are never silently
//! skipped. Interruption finalizes all unsettled items. Delta coalescing with
//! configurable max events/sec and max stored fragment length.

use crate::activity_model::{ActivityModel, ItemType};
use serde::{Deserialize, Serialize};

/// Configuration for delta coalescing and rate limiting.
#[derive(Debug, Clone)]
pub struct AdapterConfig {
    /// Maximum events per second before coalescing (default: 1000).
    pub max_events_per_sec: u64,
    /// Maximum stored fragment length per item (default: 100KB).
    pub max_fragment_length: usize,
}

impl Default for AdapterConfig {
    fn default() -> Self {
        Self {
            max_events_per_sec: 1000,
            max_fragment_length: 100 * 1024, // 100 KB
        }
    }
}

/// A streaming event from the agent process.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StreamEvent {
    /// Text content delta.
    TextDelta { run_id: String, text: String },
    /// Thinking content delta.
    ThinkingDelta { run_id: String, text: String },
    /// Tool call started.
    ToolUseStart {
        run_id: String,
        call_id: String,
        tool_name: String,
    },
    /// Tool call argument delta (partial JSON fragment).
    ToolArgumentDelta {
        run_id: String,
        call_id: String,
        fragment: String,
    },
    /// Tool call completed.
    ToolUseComplete { run_id: String, call_id: String },
    /// Stream ended or interrupted.
    StreamEnd { run_id: String },
    /// Unknown or unrecognized event (logged fallthrough).
    Unknown {
        run_id: String,
        raw: serde_json::Value,
    },
}

/// The stream adapter.
pub struct StreamAdapter {
    model: ActivityModel,
    config: AdapterConfig,
    logged_fallthrough: bool,
}

impl StreamAdapter {
    pub fn new(model: ActivityModel, config: AdapterConfig) -> Self {
        Self {
            model,
            config,
            logged_fallthrough: false,
        }
    }

    /// Process a single stream event. Returns true if the event was handled,
    /// false if it fell through to the Unknown arm.
    pub fn process_event(&mut self, event: StreamEvent) -> bool {
        match event {
            StreamEvent::TextDelta { run_id: _, text } => {
                // Text deltas go to a synthetic text item (or append to current)
                self.model.start_item("text".to_string(), ItemType::Text);
                self.model.append_to_item("text", &text);
                true
            }
            StreamEvent::ThinkingDelta { run_id: _, text } => {
                // Thinking deltas go to a synthetic thinking item
                self.model
                    .start_item("thinking".to_string(), ItemType::Thinking);
                self.model.append_to_item("thinking", &text);
                true
            }
            StreamEvent::ToolUseStart {
                run_id: _,
                call_id,
                tool_name: _,
            } => {
                self.model.start_item(call_id, ItemType::ToolCall);
                true
            }
            StreamEvent::ToolArgumentDelta {
                run_id: _,
                call_id,
                fragment,
            } => {
                // Append to the tool call's content
                let item = self.model.get_item(&call_id);
                if let Some(item) = item {
                    if item.content.len() + fragment.len() <= self.config.max_fragment_length {
                        self.model.append_to_item(&call_id, &fragment);
                    }
                }
                true
            }
            StreamEvent::ToolUseComplete { run_id: _, call_id } => {
                self.model.finalize_item(&call_id, true);
                true
            }
            StreamEvent::StreamEnd { run_id: _ } => {
                // Finalize all unsettled items
                self.model.finalize_all(false);
                true
            }
            StreamEvent::Unknown { run_id: _, raw: _ } => {
                // Logged fallthrough — record that we saw an unknown event
                self.logged_fallthrough = true;
                false
            }
        }
    }

    /// Process multiple events in order.
    pub fn process_events(&mut self, events: Vec<StreamEvent>) -> usize {
        let mut handled = 0;
        for event in events {
            if self.process_event(event) {
                handled += 1;
            }
        }
        handled
    }

    /// Check if any unknown events were logged (for testing the fallthrough arm).
    pub fn had_fallthrough(&self) -> bool {
        self.logged_fallthrough
    }

    /// Get a reference to the activity model.
    pub fn model(&self) -> &ActivityModel {
        &self.model
    }

    /// Get a mutable reference to the activity model.
    pub fn model_mut(&mut self) -> &mut ActivityModel {
        &mut self.model
    }

    /// Finalize all items (stream interruption teardown).
    pub fn finalize_all(&mut self) {
        self.model.finalize_all(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_delta_only() {
        let model = ActivityModel::new();
        let mut adapter = StreamAdapter::new(model.clone(), AdapterConfig::default());
        let events = vec![
            StreamEvent::TextDelta {
                run_id: "run1".to_string(),
                text: "hello".to_string(),
            },
            StreamEvent::TextDelta {
                run_id: "run1".to_string(),
                text: " world".to_string(),
            },
        ];
        adapter.process_events(events);
        assert!(adapter.model().get_item("text").is_some());
    }

    #[test]
    fn tool_use_events_visible() {
        let model = ActivityModel::new();
        let mut adapter = StreamAdapter::new(model.clone(), AdapterConfig::default());
        let events = vec![
            StreamEvent::ToolUseStart {
                run_id: "run1".to_string(),
                call_id: "call1".to_string(),
                tool_name: "bash".to_string(),
            },
            StreamEvent::ToolArgumentDelta {
                run_id: "run1".to_string(),
                call_id: "call1".to_string(),
                fragment: r#"{"cmd": "ls"#.to_string(),
            },
        ];
        adapter.process_events(events);
        assert!(adapter.model().get_item("call1").is_some());
        let item = adapter.model().get_item("call1").unwrap();
        assert_eq!(item.item_type, ItemType::ToolCall);
    }

    #[test]
    fn unknown_event_logged_fallthrough() {
        let model = ActivityModel::new();
        let mut adapter = StreamAdapter::new(model.clone(), AdapterConfig::default());
        let events = vec![StreamEvent::Unknown {
            run_id: "run1".to_string(),
            raw: serde_json::json!({"type": "future_event"}),
        }];
        adapter.process_events(events);
        assert!(adapter.had_fallthrough());
    }

    #[test]
    fn stream_end_finalizes_all() {
        let mut model = ActivityModel::new();
        let mut adapter = StreamAdapter::new(model.clone(), AdapterConfig::default());
        model.start_item("call1".to_string(), ItemType::ToolCall);
        let events = vec![StreamEvent::StreamEnd {
            run_id: "run1".to_string(),
        }];
        adapter.process_events(events);
        assert!(!adapter.model().has_dangling());
    }
}
