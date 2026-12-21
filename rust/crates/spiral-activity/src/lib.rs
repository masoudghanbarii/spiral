//! spiral-activity — the live activity model for in-flight runs (issue #1857).
//!
//! This crate parses streaming events from the agent process and maintains
//! a per-run activity model, including tool calls whose arguments are
//! still arriving as partial JSON deltas. The model tracks:
//!
//! - Text deltas (streaming content)
//! - Thinking deltas (streaming reasoning)
//! - Tool-call starts (a tool is about to be invoked)
//! - Tool-call argument deltas (input JSON fragments streaming in)
//! - Tool-call completion (the call finished)
//!
//! **Crucially, the adapter handles tool-use events, not just content deltas** —
//! a porting mistake limited to text/thinking would leave tool calls invisible.
//!
//! The crate also handles:
//! - Finalizing unsettled items on stream end or interruption (no dangling entries)
//! - Capping per-argument-delta amplification (coalescing / truncation)
//! - Tolerant partial-JSON parsing with bounded input size

pub mod activity_model;
pub mod adapter;
pub mod partial_json;

pub use activity_model::{ActivityModel, ItemType, RunningItem};
pub use adapter::StreamAdapter;
