//! spiral-core — the pure domain layer of the ADR-0001 D2 workspace.
//!
//! Takes data and returns data: no I/O, no clock, no process spawning; time
//! is passed in as a parameter. Enforced by `tests/purity.rs`.

pub mod action_catalog;
pub mod action_class;
pub mod admission;
pub mod app;
pub mod archive;
pub mod assignment;
pub mod attribution;
pub mod authz;
pub mod automation;
pub mod automation_yaml;
pub mod batch;
pub mod capabilities;
pub mod chat;
pub mod ci;
pub mod ci_feedback;
pub mod ci_poll;
pub mod commit_attribution;
pub mod confidence;
pub mod confidence_gate;
pub mod context;
pub mod cost;
pub mod decide;
pub mod defects;
pub mod delivery;
pub mod delivery_gaps;
pub mod diff_guard;
pub mod dora;
pub mod error_classification;
pub mod evidence;
pub mod experiment;
pub mod factory;
pub mod factory_diff;
pub mod failed_step;
pub mod flags;
pub mod force_start;
pub mod governance;
pub mod hooks;
pub mod ingest_daemon;
pub mod intake;
pub mod intake_registry;
pub mod lifecycle;
pub mod loop_guard;
pub mod merge_gate;
pub mod merge_permissions;
pub mod metrics;
pub mod migrate;
pub mod model_fallback;
pub mod observability;
pub mod owners;
pub mod permissions;
pub mod pipeline;
pub mod pr_import;
pub mod provenance;
pub mod quality;
pub mod reconcile;
pub mod refresh;
pub mod release;
pub mod repair_intake;
pub mod repo_slug;
pub mod retry;
pub mod review;
pub mod review_history;
pub mod run_summary;
pub mod runbook;
pub mod runner;
pub mod runner_image;
pub mod runner_log;
pub mod runner_resolve;
pub mod scheduler;
pub mod scorecard;
pub mod settings_sync;
pub mod signatures;
pub mod skills;
pub mod span;
pub mod stage_history;
pub mod stage_pipeline;
pub mod state;
pub mod stdout_sanitizer;
pub mod stuck;
pub mod switches;
pub mod sync;
pub mod sync_plan;
pub mod transcript;
pub mod trigger_engine;
pub mod verify;
pub mod watch;
pub mod workspace;
pub mod workspace_scope;

/// The JSON vocabulary `span.attrs` is spelt in, re-exported so tests and
/// tools that build spans can name it as `spiral_core::serde_json` without
/// their own dependency on it.
pub use serde_json;
